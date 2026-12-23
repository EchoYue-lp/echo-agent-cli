//! 定时触发携带接纳时的定义与工作区。通过框架调度器把实际执行交给该工作区的 TaskRuntime。
//! 应用不复制调度循环，不根据界面焦点重新选择执行目标。
//!
//! # Idempotent occurrences
//!
//! The framework may deliver one durable occurrence more than once (owner loss,
//! duplicate tick) and gives every physical attempt a fresh `attempt_id`. Cron
//! delivery therefore never derives the run from the delivery moment:
//! [`OccurrenceIdentity`] hashes only the scheduling slot (workspace,
//! occurrence id, scheduler task, scheduled time — attempt and trigger fields
//! are excluded by construction), and
//! [`TaskRuntimeStore::get_or_create_occurrence_run`] admits exactly one run per
//! slot. A re-delivery reports `created == false` and must not execute the
//! prompt, change status, or append journal facts. The run id is the
//! idempotency key, so a duplicate cannot execute even when the two deliveries
//! race: the second one either reads the committed run or is refused by the
//! run-level admission fence — never by timing.

use crate::agent_handle::AgentHandle;
use crate::agent_pool::AgentPool;
use crate::tasks::task_runtime::executor::{
    ExecError, create_unattended_run, drive_existing_cron_run,
};
use crate::tasks::task_runtime::store::RunDriverFailure;
use crate::tasks::task_runtime::weixin_delivery::WeixinCronDelivery;
use crate::tasks::task_runtime::{
    AttendedMode, DomainProfile, OccurrenceIdentity, OccurrenceRunRequest, TaskRun,
    TaskRunExecutionProfile, TaskRunStatus, TaskRuntimeStore,
};
use echo_agent::agent::CancellationToken;
use echo_agent::scheduler::{
    CronTask, OccurrenceFireFn, SchedulerInvocation, SchedulerRunner as FrameworkSchedulerRunner,
};
use std::sync::Arc;

/// The CLI's scheduler runner is the framework's `SchedulerRunner`.
pub type SchedulerRunner = FrameworkSchedulerRunner;

struct CronRuntimeTarget {
    agent: AgentHandle,
    store: Option<Arc<TaskRuntimeStore>>,
    pool: Option<Arc<AgentPool>>,
    review_integration: Option<Arc<crate::evolution::ReviewIntegration>>,
    original: Option<Arc<crate::state::ScopedChatRuntime>>,
}

#[derive(Clone)]
enum CronRuntimeSource {
    #[cfg(test)]
    Fixed {
        agent: AgentHandle,
        store: Option<Arc<TaskRuntimeStore>>,
        pool: Option<Arc<AgentPool>>,
        review_integration: Option<Arc<crate::evolution::ReviewIntegration>>,
        original: Option<Arc<crate::state::ScopedChatRuntime>>,
    },
    Workspace {
        binding: Arc<crate::scheduler::CronRuntimeBinding>,
    },
}

async fn resolve_cron_runtime(
    source: &CronRuntimeSource,
    invocation: &SchedulerInvocation,
) -> echo_agent::error::Result<CronRuntimeTarget> {
    match source {
        #[cfg(test)]
        CronRuntimeSource::Fixed {
            agent,
            store,
            pool,
            review_integration,
            original,
        } => Ok(CronRuntimeTarget {
            agent: agent.clone(),
            store: store.clone(),
            pool: pool.clone(),
            review_integration: review_integration.clone(),
            original: original.clone(),
        }),
        CronRuntimeSource::Workspace { binding, .. } => {
            let workspace_id = crate::scheduler::task_workspace_id(&invocation.task)
                .map_err(echo_agent::error::ReactError::Other)?;
            let runtime = binding.resolve(&workspace_id).await?;
            let store = runtime.task_runtime().ok_or_else(|| {
                echo_agent::error::ReactError::Other(format!(
                    "cron workspace '{workspace_id}' has no TaskRuntimeStore"
                ))
            })?;
            let actual = store.active_workspace_id();
            if actual != workspace_id {
                return Err(echo_agent::error::ReactError::Other(format!(
                    "cron workspace '{workspace_id}' resolved to TaskRuntime workspace '{actual}'"
                )));
            }
            Ok(CronRuntimeTarget {
                agent: runtime.primary_agent(),
                store: Some(store),
                pool: runtime.pool(),
                review_integration: runtime.review_integration(),
                original: Some(runtime),
            })
        }
    }
}

fn build_occurrence_fire_fn_with_source(
    runtime_source: CronRuntimeSource,
    webhook_emitter: Option<Arc<crate::webhook::WebhookEmitter>>,
    scheduler_cancel: CancellationToken,
    notifications: Option<Arc<dyn WeixinCronDelivery>>,
) -> OccurrenceFireFn {
    Arc::new(move |invocation: SchedulerInvocation| {
        let runtime_source = runtime_source.clone();
        let webhook_emitter = webhook_emitter.clone();
        let scheduler_cancel = scheduler_cancel.clone();
        let notifications = notifications.clone();
        Box::pin(async move {
            let CronRuntimeTarget {
                agent: fallback_agent,
                store,
                pool,
                review_integration,
                original,
            } = resolve_cron_runtime(&runtime_source, &invocation).await?;
            let store = store.ok_or_else(|| {
                echo_agent::error::ReactError::Other(
                    "TaskRuntimeStore not configured — cron cannot run".into(),
                )
            })?;
            // Capture the task definition carried by the occurrence. It is the
            // definition that was durable when the slot was persisted, not the
            // mutable current definition.
            let task = invocation.task.clone();
            let prompt = task.prompt.clone();
            if prompt.trim().is_empty() {
                return Err(echo_agent::error::ReactError::Other(
                    "cron prompt is empty".into(),
                ));
            }
            // The slot identity is derived from the durable occurrence only;
            // `attempt_id`, `attempt`, and `trigger` are deliberately ignored so
            // every retry of this slot lands on the same run.
            let identity = OccurrenceIdentity::from_scheduler_invocation(
                store.active_workspace_id(),
                &invocation,
            );
            let run_id = identity.run_id();
            // `attempt_id` remains the physical attempt identity for pool keys
            // and logs; it must never influence the run.
            let fire_id = invocation.attempt_id.clone();
            let request = cron_occurrence_request(&identity, &task, &prompt);
            let cancel = scheduler_cancel.child_token();
            // Keep the canonical driver reservation first so shutdown cannot
            // overtake this accepted fire before it is registered with the
            // supervisor. The reservation also refuses a second driver for the
            // same run while the first one is still unsettled.
            let admission = store
                .reserve_run_driver_admission(run_id.clone(), cancel.clone())
                .map_err(|error| {
                    echo_agent::error::ReactError::Other(format!(
                        "cron TaskRun driver admission failed: {error}"
                    ))
                })?;
            // Keep TaskRun creation/execution, memory and pool acquisition, and
            // final projection on one workspace generation.
            let generation_lease = store.lease_active_workspace_generation().map_err(|error| {
                echo_agent::error::ReactError::Other(format!(
                    "task runtime generation admission failed: {error}"
                ))
            })?;
            if store.active_workspace_id() != identity.workspace_id {
                return Err(echo_agent::error::ReactError::Other(
                    "cron workspace changed before generation admission".to_string(),
                ));
            }
            // Existing admissions own their original snapshot, including None.
            // In the create race, only the first RunCreated frame wins.
            let notification = if store
                .find_occurrence_run(&identity)
                .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?
                .is_none()
            {
                match (&runtime_source, notifications.as_deref()) {
                    (_, None) => None,
                    (CronRuntimeSource::Workspace { .. }, _)
                        if super::is_plugin_monitor_task(&task) =>
                    {
                        None
                    }
                    (CronRuntimeSource::Workspace { binding }, Some(sender)) => {
                        super::binding::freeze_from_host_snapshot(
                            binding,
                            sender,
                            &invocation,
                            &identity.workspace_id,
                        )
                        .await
                        .map_err(echo_agent::error::ReactError::Other)?
                    }
                    #[cfg(test)]
                    (CronRuntimeSource::Fixed { .. }, Some(sender)) => sender
                        .freeze_target(&invocation, &identity.workspace_id)
                        .await
                        .map_err(echo_agent::error::ReactError::Other)?,
                }
            } else {
                None
            };
            if notification
                .as_ref()
                .is_some_and(|target| target.definition_id != task.definition_id)
            {
                return Err(echo_agent::error::ReactError::Other(
                    "Weixin notification definition does not match the frozen scheduler occurrence"
                        .to_string(),
                ));
            }
            let mut registration = store
                .register_observed_run_driver::<String>(admission, generation_lease)
                .map_err(|error| {
                    echo_agent::error::ReactError::Other(format!(
                        "cron TaskRun driver registration failed: {error}"
                    ))
                })?;
            // Authoritative admission: one run per occurrence slot. This is the
            // only place a cron run comes into existence. A re-delivery reads the
            // existing run and must not touch it, so it rejects the driver slot
            // instead of starting a driver; `Reject` performs no settlement.
            match store.get_or_create_occurrence_run_with_weixin(&request, notification.as_ref()) {
                Ok((_run, true)) => {
                    // This delivery owns the new run: bind continuation and
                    // Pending → Running through the shared unattended launcher
                    // contract before driving it. The occurrence admission above
                    // already created this exact run, so the helper's create
                    // step only re-validates the immutable run identity; it
                    // cannot create a second run for the slot.
                    registration.mark_preparation_started();
                    if let Err(error) = create_unattended_run(
                        &store,
                        &run_id,
                        "cron",
                        &task.id,
                        identity.occurrence_id.as_str(),
                        &prompt,
                    ) {
                        registration.fail_preparation(error.to_string());
                        return Err(echo_agent::error::ReactError::Other(format!(
                            "cron TaskRun admission failed: {error}"
                        )));
                    }
                }
                Ok((run, false)) => {
                    // Duplicate delivery of the same slot. Rejecting the
                    // reservation releases it without settlement, so the run's
                    // status, journal, and events stay exactly as the first
                    // delivery left them.
                    // A completion-to-intent crash can leave a finished run
                    // without notification facts. Recover only that obligation;
                    // never drive the prompt or read current route config.
                    #[cfg(feature = "channels")]
                    if run.status == TaskRunStatus::Completed {
                        deliver_weixin_without_changing_run(
                            &store,
                            &identity,
                            notifications.as_deref(),
                        )
                        .await;
                    }
                    registration.reject(format!(
                        "cron occurrence {} is already admitted as run {}",
                        identity.occurrence_id, run.run_id
                    ));
                    return duplicate_occurrence_outcome(&run, &identity.occurrence_id, &task.id);
                }
                Err(error) => {
                    // No run was created by this delivery; reject instead of
                    // failing preparation so no settlement debt is fabricated
                    // for a run that does not exist.
                    registration.reject(format!(
                        "cron occurrence {} admission failed: {error}",
                        identity.occurrence_id
                    ));
                    return Err(echo_agent::error::ReactError::Other(format!(
                        "cron TaskRun creation failed: {error}"
                    )));
                }
            }
            let owned_store = store.clone();
            let owned_run_id = run_id.clone();
            let owned_task = task.clone();
            let owned_fire_id = fire_id.clone();
            let owned_prompt = prompt.clone();
            let owned_cancel = cancel.clone();
            #[cfg(feature = "channels")]
            let owned_identity = identity.clone();
            let waiter = registration.start(move |mut receipt_owner| async move {
                if let Some(original) = original.as_ref() {
                    receipt_owner.retain(original.as_ref().clone())?;
                }
                // The exact driver owns memory settlement before pool
                // admission. A configured integration never falls back
                // to an unpinned manager while a rebind is in progress.
                let memory_generation = review_integration
                    .as_ref()
                    .map(|integration| integration.lease_generation())
                    .transpose()
                    .map_err(|error| format!("cron memory generation unavailable: {error}"))?;
                if let Some(generation) = memory_generation.as_ref() {
                    receipt_owner.retain(generation.clone())?;
                }
                let layer_manager = memory_generation
                    .as_ref()
                    .map(crate::evolution::ReviewGenerationLease::layer_manager)
                    .transpose()
                    .map_err(|error| format!("cron memory layer unavailable: {error}"))?;

                // Pool admission follows TaskRuntime and memory generation admission.
                let run_agent = match &pool {
                    Some(pool) => {
                        let run_key = format!("__cron__:{}:{owned_fire_id}", owned_task.id);
                        let admission = if owned_store.project_environment().is_some() {
                            pool.acquire_for_turn(&run_key).await
                        } else {
                            pool.acquire(&run_key).await
                        };
                        let acquired = admission
                            .map_err(|error| format!("cron pool acquire failed: {error}"))?;
                        let agent = acquired.agent();
                        receipt_owner.retain(pool.retain_for_supervised_run(run_key, acquired))?;
                        agent
                    }
                    None => fallback_agent,
                };
                if let Some(layer_manager) = layer_manager {
                    run_agent
                        .write(|agent| agent.install_memory_layer_manager(layer_manager))
                        .await
                        .map_err(|error| {
                            format!("cron memory layer installation failed: {error}")
                        })?;
                }
                let result = if let Some(original) = original {
                    crate::tasks::task_runtime::executor::drive_existing_cron_run_with_runtime(
                        owned_store.clone(),
                        run_agent,
                        owned_run_id.clone(),
                        &owned_task.id,
                        &owned_fire_id,
                        &owned_prompt,
                        owned_cancel,
                        original,
                    )
                    .await
                } else {
                    drive_existing_cron_run(
                        owned_store.clone(),
                        run_agent,
                        owned_run_id.clone(),
                        &owned_task.id,
                        &owned_fire_id,
                        &owned_prompt,
                        owned_cancel,
                    )
                    .await
                }
                .map_err(cron_execution_error);
                match result {
                    Ok(settled_run_id) => {
                        #[cfg(feature = "channels")]
                        deliver_weixin_without_changing_run(
                            &owned_store,
                            &owned_identity,
                            notifications.as_deref(),
                        )
                        .await;
                        if let Some(emitter) = webhook_emitter.as_ref() {
                            emitter.emit(crate::webhook::WebhookEvent::CronTaskCompleted {
                                task_id: owned_task.id.clone(),
                                task_name: owned_task.name.clone(),
                                result_summary: format!("cron run {settled_run_id} finished"),
                            });
                        }
                        Ok(format!(
                            "cron run {settled_run_id} finished for task {}",
                            owned_task.id
                        ))
                    }
                    Err(error) => {
                        // The original failure is the execution fact. A failed
                        // run may still own an independently durable result
                        // notification; its delivery never changes the run or
                        // retries the prompt.
                        #[cfg(feature = "channels")]
                        deliver_weixin_without_changing_run(
                            &owned_store,
                            &owned_identity,
                            notifications.as_deref(),
                        )
                        .await;
                        Err(error)
                    }
                }
            });
            match waiter.await {
                Ok(Ok(result)) => Ok(result),
                Ok(Err(error)) => Err(error.into_react_error()),
                Err(error) => Err(echo_agent::error::ReactError::Other(format!(
                    "cron TaskRun result waiter failed: {error}"
                ))),
            }
        }) as futures::future::BoxFuture<'static, echo_agent::error::Result<String>>
    })
}

/// Immutable run request for one cron scheduling slot.
///
/// `conversation_id` is derived from the durable occurrence id, never from the
/// attempt id, so a retry reconstructs the same immutable run identity. The
/// remaining fields mirror the ordinary unattended launcher so both paths share
/// one executor and one completion gate.
fn cron_occurrence_request(
    identity: &OccurrenceIdentity,
    task: &CronTask,
    prompt: &str,
) -> OccurrenceRunRequest {
    OccurrenceRunRequest {
        identity: identity.clone(),
        conversation_id: crate::scheduler::cron_conversation_id(
            task.id.as_str(),
            identity.occurrence_id.as_str(),
        ),
        root_message_id: String::new(),
        domain_profile: DomainProfile::General,
        goal: prompt.to_string(),
        route: "parallel_readonly_delegation".to_string(),
        attended_mode: AttendedMode::Unattended,
        execution_profile: TaskRunExecutionProfile::long_running(),
    }
}

/// Result of a re-delivered occurrence whose run already exists.
///
/// A completed slot settles the callback with the same summary shape the first
/// delivery returned, so the cron task projection is not rewritten with a
/// synthetic message. Every other status stays an error: the framework must keep
/// the occurrence unsettled rather than record success for work its owner has
/// not finished (a fence-rejected, paused, or still-running run must never look
/// settled — R1).
fn duplicate_occurrence_outcome(
    run: &TaskRun,
    occurrence_id: &str,
    scheduler_task_id: &str,
) -> echo_agent::error::Result<String> {
    match run.status {
        TaskRunStatus::Completed => {
            tracing::info!(
                occurrence_id = %occurrence_id,
                run_id = %run.run_id,
                "cron occurrence re-delivered; reusing the completed run without re-executing"
            );
            Ok(format!(
                "cron run {} finished for task {scheduler_task_id}",
                run.run_id
            ))
        }
        TaskRunStatus::Failed => {
            tracing::warn!(
                occurrence_id = %occurrence_id,
                run_id = %run.run_id,
                "cron occurrence re-delivered after failure; refusing to re-execute"
            );
            Err(echo_agent::error::ReactError::Other(format!(
                "cron occurrence {occurrence_id} already failed as run {}; duplicate delivery never re-executes",
                run.run_id
            )))
        }
        TaskRunStatus::Cancelled => {
            tracing::warn!(
                occurrence_id = %occurrence_id,
                run_id = %run.run_id,
                "cron occurrence re-delivered after cancellation; refusing to re-execute"
            );
            Err(echo_agent::error::ReactError::Other(format!(
                "cron occurrence {occurrence_id} was cancelled as run {}; duplicate delivery never re-executes",
                run.run_id
            )))
        }
        TaskRunStatus::Interrupted => {
            tracing::warn!(
                occurrence_id = %occurrence_id,
                run_id = %run.run_id,
                "cron occurrence re-delivered after its original owner was interrupted; refusing to fire again"
            );
            Err(echo_agent::error::ReactError::Other(format!(
                "cron occurrence {occurrence_id} belongs to interrupted run {}; duplicate delivery never fires a new attempt",
                run.run_id
            )))
        }
        TaskRunStatus::Pending | TaskRunStatus::Running | TaskRunStatus::Paused => {
            tracing::warn!(
                occurrence_id = %occurrence_id,
                run_id = %run.run_id,
                status = %run.status.as_str(),
                "cron occurrence re-delivered while its run is non-terminal; leaving the run to its owning driver"
            );
            Err(echo_agent::error::ReactError::Other(format!(
                "cron occurrence {occurrence_id} is already owned by non-terminal run {} ({}); duplicate delivery refused without touching it",
                run.run_id,
                run.status.as_str()
            )))
        }
    }
}

// Add ordinary cron context only after preserving the typed observation.
// The existing supervisor must see unknown ownership before any failure policy.
fn cron_execution_error(error: ExecError) -> RunDriverFailure {
    let ordinary = format!("cron run failed: {error}");
    match RunDriverFailure::from(error) {
        observation @ RunDriverFailure::Observation { .. } => observation,
        RunDriverFailure::Error(_) => RunDriverFailure::Error(ordinary),
    }
}

/// Production resolves the captured task workspace for each occurrence. The
/// scheduler owns occurrence policy; Agent execution uses the shared owner of
/// that workspace, never the currently focused GUI workspace.
pub(crate) async fn new_scheduler_runner_for_runtime(
    store: echo_agent::scheduler::SqliteScheduleStore,
    cancel: CancellationToken,
    runtime: Arc<crate::scheduler::CronRuntimeBinding>,
    webhook_emitter: Option<Arc<crate::webhook::WebhookEmitter>>,
    notifications: Option<Arc<dyn WeixinCronDelivery>>,
) -> echo_agent::error::Result<SchedulerRunner> {
    let fire_fn = build_occurrence_fire_fn_with_source(
        CronRuntimeSource::Workspace {
            binding: runtime.clone(),
        },
        webhook_emitter,
        cancel.clone(),
        notifications,
    );
    // 05b: format 12 has no persistent binding table. The admission host stores
    // a configuration proof in the occurrence `host_snapshot`; the fire path
    // re-checks it before freezing the target. This is not a same-transaction
    // binding commit (see 05b handoff).
    let host: Arc<dyn echo_agent::scheduler::ScheduleAdmissionHost> =
        Arc::new(super::binding::BindingAdmissionHost::new(runtime));
    SchedulerRunner::new_with_sqlite_definitions(store, cancel, fire_fn, Some(host)).await
}

#[cfg(feature = "channels")]
async fn deliver_weixin_without_changing_run(
    store: &Arc<TaskRuntimeStore>,
    identity: &OccurrenceIdentity,
    sender: Option<&dyn WeixinCronDelivery>,
) {
    if let Some(sender) = sender
        && let Err(error) = store.deliver_weixin_completion(identity, sender).await
    {
        // Completed or failed TaskRuns stay terminal. Delivery owns its
        // independent outcome; neither scheduler retry nor failure changes it.
        tracing::warn!(run_id = %identity.run_id(), %error, "cron Weixin notification remains independently unsettled");
    }
}

#[cfg(test)]
mod tests;
