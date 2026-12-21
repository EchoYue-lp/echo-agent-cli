//! 07a：从 ChatDriver 分离的输入准备、模式核验、窗口与资源取得。
//!
//! 这里只接收调用者已经捕获的 `ChatResources`；不重新查找 AppState、不二次
//! 捕获工作区、不打开新数据库。实际模型调用仍由 `chat_driver::drive_chat_inner`
//! 通过唯一 `AgentTurnDriver` 发起，调用期授权仍由 04c `FrozenInvocation` 冻结。

use std::collections::HashSet;
use std::sync::Arc;

use echo_agent::agent::{Agent, AgentEvent, AgentHandle, EventEnvelope, EventIdentity, ReactAgent};
use echo_agent::prelude::Message;
use echo_agent::runtime::TurnReceipt;
use echo_agent::tools::{InvocationResourceGuard, NestedDelegationPolicy};

use crate::tasks::task_runtime::executor::ExecEvent;
use crate::tasks::task_runtime::types::{
    RunStateSnapshot, RunTurnBinding, RunTurnOrigin, RuntimeEventKind, TurnVisibility,
};
use crate::turn_context::{TurnPromptContextRegistration, TurnPromptContextRegistry};

use super::{ChatDriverEvent, ChatSink, ChatTurnError, subagent_trace_sink_for};

pub(super) enum ChatExecutionPreparation {
    Ready(Box<PreparedChatExecution>),
    Settled(Box<TurnReceipt>),
    Deferred,
}
pub(super) struct PreparedChatExecution {
    pub(super) turn_id: String,
    pub(super) formal_run_id: String,
    pub(super) binding: RunTurnBinding,
    pub(super) task_driver_registration:
        Option<crate::tasks::task_runtime::store::RegisteredRunDriver<TurnReceipt, ChatTurnError>>,
    pub(super) resources: std::sync::Arc<crate::chat_resources::ChatResources>,
    pub(super) cancel: echo_agent::agent::CancellationToken,
    pub(super) sink: std::sync::Arc<dyn ChatSink>,
    pub(super) trace_sink: crate::tasks::task_runtime::task_tools::TraceSink,
    pub(super) drives_task_run: bool,
    pub(super) store: Option<std::sync::Arc<crate::tasks::task_runtime::TaskRuntimeStore>>,
    pub(super) foreground_progress: Option<crate::foreground_turn::ForegroundTurnProgress>,
    pub(super) domain_admission: Option<crate::agent_pool::AgentPoolExecutionLease>,
    pub(super) domain_projection: Option<crate::agent_pool::AgentPoolExecutionProjection>,
}

impl PreparedChatExecution {
    /// A pool/configuration rejection happens after the RunTurn claim but
    /// before model execution. Preserve the controlling intent: application
    /// shutdown is boot-recoverable and explicit cancellation is terminal.
    /// Untyped admission failures require input; only typed LLM failures enter
    /// durable provider retry.
    pub(super) async fn reject_before_driver_start(mut self, detail: &str) -> Result<(), String> {
        if !self.drives_task_run {
            if let Some(registration) = self.task_driver_registration.take() {
                registration.reject(detail.to_string());
            }
            return Ok(());
        }
        let Some(store) = self.store.as_ref() else {
            if let Some(registration) = self.task_driver_registration.take() {
                registration.reject(detail.to_string());
            }
            return Ok(());
        };
        let rejection = if !store.is_run_driver_admission_open() {
            crate::tasks::task_runtime::turn_lifecycle::PreDriverRejection::Shutdown
        } else if self.cancel.is_cancelled() {
            crate::tasks::task_runtime::turn_lifecycle::PreDriverRejection::Cancelled
        } else {
            crate::tasks::task_runtime::turn_lifecycle::PreDriverRejection::Admission
        };
        let blocking = crate::tasks::task_runtime::TaskRuntimeOperation::new(store.clone());
        let settlement = crate::tasks::task_runtime::turn_lifecycle::reject_before_driver_start(
            &blocking,
            store,
            &self.formal_run_id,
            &self.turn_id,
            detail,
            rejection,
        )
        .await;
        if let Some(registration) = self.task_driver_registration.take() {
            registration.reject(detail.to_string());
        }
        settlement
    }
}
pub(super) fn check_resume_domain_selection(
    requested: Option<&str>,
    prepared: Option<&crate::domain_plugin::DomainBinding>,
    original: Option<&crate::domain_plugin::DomainBinding>,
) -> Result<(), String> {
    let Some(requested) = requested else {
        return Ok(());
    };
    let Some(original) = original else {
        return Err("an existing General TaskRun cannot acquire a domain through resume; create a new domain-bound task".to_string());
    };
    if original.snapshot.plugin.plugin_id != requested
        || prepared.is_some_and(|prepared| prepared != original)
    {
        return Err(
            "explicit resume domain selection conflicts with the original TaskRun binding"
                .to_string(),
        );
    }
    Ok(())
}
pub(super) async fn prepare_chat_execution(
    turn: &crate::prepared_turn::PreparedUserTurn,
    res: std::sync::Arc<crate::chat_resources::ChatResources>,
    binding: Option<RunTurnBinding>,
) -> Result<ChatExecutionPreparation, ChatTurnError> {
    prepare_chat_execution_with_source(turn, res, binding, None).await
}

pub(super) async fn prepare_chat_execution_with_source(
    turn: &crate::prepared_turn::PreparedUserTurn,
    res: std::sync::Arc<crate::chat_resources::ChatResources>,
    binding: Option<RunTurnBinding>,
    input_source: Option<crate::conversation_input::BoundRunInput>,
) -> Result<ChatExecutionPreparation, ChatTurnError> {
    let foreground_progress = crate::foreground_turn::current_foreground_progress();
    if let Some(store) = res.store.as_ref() {
        let active_workspace_id = store.active_workspace_id();
        if active_workspace_id != res.execution_scope.workspace_id() {
            return Err(format!(
                "Chat execution scope {} does not match TaskRuntime workspace {}",
                res.execution_scope.workspace_id(),
                active_workspace_id
            )
            .into());
        }
    }
    // Scope a per-turn run_id so task tools (task_create /
    // current Run tools) can read it via require_run_id().
    // Use root_message_id (unique per turn, set by all callers); fall back to
    // a fresh uuid if a caller forgot to set it (defensive, never panics).
    let default_turn_id = if res.root_message_id.trim().is_empty() {
        tracing::warn!("drive_chat: root_message_id empty — using fallback uuid as turn_id");
        uuid::Uuid::new_v4().to_string()
    } else {
        res.root_message_id.clone()
    };
    // ADR 0037: every turn eagerly drives its own TaskRun. The default
    // binding carries the turn-derived formal run id so ordinary chat goes
    // through the same admission, projection, and recovery semantics as
    // explicit task/resume turns; a run that never commits a plan revision
    // settles as Completed at turn end instead of entering continuation.
    // A store-less degraded execution (task runtime not yet bound) physically
    // cannot own a TaskRun and keeps the legacy unbound path.
    let mut binding = binding.unwrap_or_else(|| RunTurnBinding {
        domain_plugin: None,
        run_id: res.store.is_some().then(|| {
            crate::tasks::task_runtime::task_tools::formal_run_id_for_turn(&default_turn_id)
        }),
        turn_id: default_turn_id.clone(),
        root_message_id: default_turn_id,
        origin: RunTurnOrigin::User,
        transcript_visibility: TurnVisibility::Visible,
        expected_resume: None,
    });
    // Normalize any caller-supplied run-less binding the same way so no
    // store-backed turn can execute outside the unified runtime (ADR 0037).
    if binding.run_id.is_none() && res.store.is_some() {
        binding.run_id =
            Some(crate::tasks::task_runtime::task_tools::formal_run_id_for_turn(&binding.turn_id));
    }
    if binding.turn_id.trim().is_empty() || binding.root_message_id.trim().is_empty() {
        return Err("RunTurn binding requires non-empty turn and root message ids".into());
    }
    if let Some(expected) = binding.expected_resume.as_ref() {
        let binding_matches = binding.origin == RunTurnOrigin::Resume
            && binding.run_id.as_deref() == Some(expected.run_id.as_str())
            && binding.root_message_id == expected.root_message_id
            && res.execution_scope.workspace_id() == expected.workspace_id
            && res.conv_id.as_deref() == Some(expected.conversation_id.as_str());
        if !binding_matches {
            return Err(format!(
                "TaskRun '{}' expected resume binding does not match its execution scope",
                expected.run_id
            )
            .into());
        }
    }
    let turn_id = binding.turn_id.clone();
    let drives_task_run = binding.run_id.is_some();
    let formal_run_id = binding.run_id.clone().unwrap_or_else(|| {
        crate::tasks::task_runtime::task_tools::formal_run_id_for_turn(&turn_id)
    });
    if let Some(input) = input_source.as_ref() {
        input.snapshot.validate()?;
        if !drives_task_run
            || input.target.run_id != formal_run_id
            || input.target.turn_id != turn_id
            || input.target.identity != input.snapshot.identity
            || input.snapshot.identity.address.workspace_id != res.execution_scope.workspace_id()
            || res.conv_id.as_deref()
                != Some(input.snapshot.identity.address.conversation_id.as_str())
        {
            return Err("原输入来源与准确TaskRun执行作用域不匹配，未执行".into());
        }
    }
    // Reject a conflicting explicit selection alongside the original binding
    // checks, before registering an execution owner for an invalid request.
    let resume_domain = if binding.expected_resume.is_some() && binding.domain_plugin.is_some() {
        let store = res
            .store
            .as_ref()
            .ok_or_else(|| "domain resume requires its original TaskRun owner".to_string())?;
        let snapshot = store
            .get_run_state(&formal_run_id)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "domain resume original TaskRun is missing".to_string())?;
        check_resume_domain_selection(
            binding.domain_plugin.as_deref(),
            None,
            snapshot.domain_binding.as_ref(),
        )?;
        snapshot.domain_binding
    } else {
        None
    };
    // Every turn registers its run driver before memory admission; with the
    // eager default binding (ADR 0037) every ordinary turn owns a formal
    // TaskRun from the first model boundary.
    // Store admission can observe an original unresolved physical owner.
    // Preserve that existing typed cause; context belongs only to ordinary
    // errors, which retain their original presentation and settlement.
    let admission_error = |context: &str, error| match ChatTurnError::from(error) {
        ChatTurnError::Error(message) => ChatTurnError::Error(format!("{context}: {message}")),
        observation => observation,
    };
    let mut task_driver_registration = match res.store.as_ref() {
        Some(store) => {
            let admission = store
                .reserve_run_driver_admission(formal_run_id.clone(), res.cancel.clone())
                .map_err(|error| admission_error("chat driver admission failed", error))?;
            let generation = store.lease_active_workspace_generation().map_err(|error| {
                admission_error("task runtime generation admission failed", error)
            })?;
            let registration = store
                .register_observed_run_driver::<TurnReceipt>(admission, generation)
                .map_err(|error| admission_error("chat driver registration failed", error))?;
            Some(registration)
        }
        None if drives_task_run => {
            return Err("TaskRun-bound turn requires TaskRuntimeStore".into());
        }
        None => None,
    };
    let memory_generation = match resolve_turn_memory_generation(&res) {
        Ok(generation) => generation,
        Err(error) => {
            let message = format!("chat memory generation unavailable: {error}");
            let failure =
                echo_agent::error::AgentFailure::message("memory_generation", message.clone());
            match EventIdentity::for_chat(
                res.conv_id.clone(),
                turn_id.clone(),
                turn_id.clone(),
                None,
            )
            .and_then(|identity| {
                EventEnvelope::new(
                    &identity,
                    1,
                    None,
                    AgentEvent::Error {
                        source: "memory_generation".to_string(),
                        message: message.clone(),
                        failure: failure.clone(),
                    },
                )
            }) {
                Ok(event) => {
                    let _delivered = res.sink.on_event(ChatDriverEvent::Agent(Box::new(event)));
                }
                Err(envelope_error) => {
                    tracing::error!(%envelope_error, "failed to report memory admission failure");
                }
            }
            return Ok(ChatExecutionPreparation::Settled(Box::new(
                TurnReceipt::failed(turn_id, failure).map_err(|error| error.to_string())?,
            )));
        }
    };
    let res = std::sync::Arc::new(crate::chat_resources::ChatResources {
        notification_source: None,
        execution_scope: res.execution_scope.clone(),
        workspace_io_receipt: res.workspace_io_receipt.clone(),
        pool: res.pool.clone(),
        store: res.store.clone(),
        sink: res.sink.clone(),
        webhook_emitter: res.webhook_emitter.clone(),
        conv_id: res.conv_id.clone(),
        root_message_id: res.root_message_id.clone(),
        attachments: res.attachments.clone(),
        cancel: res.cancel.clone(),
        review_integration: res.review_integration.clone(),
        memory_generation,
        human_loop_provider: res.human_loop_provider.clone(),
    });
    let cancel = res.cancel.clone();
    let sink = res.sink.clone();
    let trace_sink = subagent_trace_sink_for(&sink);
    let store = res.store.clone();
    let mut domain_projection = None;
    let task_mode = input_source
        .as_ref()
        .and_then(|input| input.snapshot.payload.task_mode.as_ref());
    let plugin_id = binding.domain_plugin.as_deref();
    let (domain_admission, selected_domain) = if plugin_id.is_some() || task_mode.is_some() {
        if plugin_id.is_some_and(|id| id.trim().is_empty()) || !drives_task_run {
            return Err("domain selection requires a nonempty plugin id and TaskRun".into());
        }
        let pool = res
            .pool
            .as_ref()
            .ok_or_else(|| "domain selection requires the original AgentPool".to_string())?;
        let key = res
            .conv_id
            .as_deref()
            .ok_or_else(|| "domain selection requires a conversation identity".to_string())?;
        if let Some(projection) = super::foreground_pool_projection()? {
            let selected = pool
                .bind_task_rules(projection.execution(), plugin_id, task_mode)
                .await?;
            domain_projection = Some(projection);
            (None, Some(selected))
        } else {
            let lease = match pool
                .lease_existing(key)
                .await
                .map_err(|error| error.to_string())?
            {
                Some(lease) => lease,
                None => pool
                    .acquire_for_turn(key)
                    .await
                    .map_err(|error| error.to_string())?,
            };
            let selected = pool.bind_task_rules(&lease, plugin_id, task_mode).await?;
            (Some(lease), Some(selected))
        }
    } else {
        (None, None)
    };
    if binding.expected_resume.is_some() {
        check_resume_domain_selection(
            binding.domain_plugin.as_deref(),
            selected_domain.as_ref(),
            resume_domain.as_ref(),
        )?;
    }
    if drives_task_run {
        let registration = task_driver_registration.take().ok_or_else(|| {
            "TaskRun-bound turn lost its driver registration during preparation".to_string()
        })?;
        // 原输入载体保存完整Goal；PreparedUserTurn继续只负责模型使用的引用和资源。
        let task_store = store.as_ref().ok_or_else(|| {
            "TaskRun-bound turn lost its TaskRuntimeStore during preparation".to_string()
        })?;
        let owned_run_id = formal_run_id.clone();
        let owned_conversation_id = res.conv_id.clone();
        let owned_root_message_id = binding.root_message_id.clone();
        let owned_instruction = input_source
            .as_ref()
            .map(|input| input.snapshot.payload.text.clone())
            .unwrap_or_else(|| turn.instruction.clone());
        let owned_input_source = input_source.as_ref().map(|input| input.snapshot.clone());
        let owned_attachments = res.attachments.clone();
        let expected_resume = binding.expected_resume.clone();
        let origin = binding.origin;
        let visibility = binding.transcript_visibility;
        let owned_turn_id = turn_id.clone();
        let owned_trace_sink = trace_sink.clone();
        let owned_store = task_store.clone();
        let selected_domain = selected_domain.clone();
        let claim = crate::tasks::task_runtime::TaskRuntimeOperation::new(task_store.clone())
            .run_owned("prepare and claim chat TaskRun", move || {
                let mut registration = registration;
                registration.mark_preparation_started();
                if expected_resume.is_none() {
                    if let Err(error) = ensure_bound_task_run_with_domain_source(
                        &owned_store,
                        &owned_run_id,
                        owned_conversation_id.as_deref(),
                        &owned_root_message_id,
                        &owned_instruction,
                        &owned_attachments,
                        Some(&owned_trace_sink),
                        selected_domain.as_ref(),
                        owned_input_source.as_ref(),
                    ) {
                        registration.fail_preparation(error.to_string());
                        return Err(error);
                    }
                    let continuation = match owned_store.get_run_state(&owned_run_id) {
                        Ok(state) => state.and_then(|state| state.continuation),
                        Err(error) => {
                            registration.fail_preparation(error.to_string());
                            return Err(error);
                        }
                    };
                    if continuation.is_none()
                        && let Err(error) = owned_store.configure_run_continuation(
                            &owned_run_id,
                            true,
                            false,
                            None,
                            None,
                        )
                    {
                        registration.fail_preparation(error.to_string());
                        return Err(error);
                    }
                }
                let claim = if let Some(expected) = expected_resume.as_ref() {
                    match owned_input_source.as_ref() {
                        Some(input) => owned_store.resume_and_claim_run_turn_expected_with_input(
                            expected,
                            &owned_turn_id,
                            origin,
                            visibility,
                            input,
                        ),
                        None => owned_store.resume_and_claim_run_turn_expected(
                            expected,
                            &owned_turn_id,
                            origin,
                            visibility,
                        ),
                    }
                } else if origin == RunTurnOrigin::Resume {
                    Err(crate::tasks::task_runtime::StoreError::InvalidPlan(
                        "resume RunTurn requires an exact queued TaskRun identity".to_string(),
                    ))
                } else {
                    owned_store.claim_run_turn(&owned_run_id, &owned_turn_id, origin, visibility)
                };
                Ok((registration, claim))
            })
            .await;
        let claim = match claim {
            Ok((registration, Ok(claim))) => {
                task_driver_registration = Some(registration);
                claim
            }
            Ok((registration, Err(error))) => {
                if matches!(
                    &error,
                    crate::tasks::task_runtime::StoreError::ResumeOutcomeUnknown { .. }
                ) {
                    registration.fail_preparation(error.to_string());
                } else {
                    registration.reject(error.to_string());
                }
                return Err(error.into());
            }
            Err(error) => {
                return Err(error.into());
            }
        };
        match claim {
            crate::tasks::task_runtime::store::RunTurnClaimOutcome::Started(_) => {}
            crate::tasks::task_runtime::store::RunTurnClaimOutcome::NotSubmitted(reason) => {
                let deferred = reason
                    == crate::tasks::task_runtime::store::ContinuationNotSubmittedReason::Deferred
                    && matches!(
                        origin,
                        RunTurnOrigin::Continuation | RunTurnOrigin::Recovery
                    );
                if let Some(registration) = task_driver_registration.take() {
                    registration.reject(format!("RunTurn was not submitted: {reason:?}"));
                }
                if deferred {
                    return Ok(ChatExecutionPreparation::Deferred);
                }
                return Err(format!("RunTurn was not submitted: {reason:?}").into());
            }
        }
    }
    Ok(ChatExecutionPreparation::Ready(Box::new(
        PreparedChatExecution {
            turn_id,
            formal_run_id,
            binding,
            task_driver_registration,
            resources: res,
            cancel,
            sink,
            trace_sink,
            drives_task_run,
            store,
            foreground_progress,
            domain_admission,
            domain_projection,
        },
    )))
}
pub(super) async fn apply_task_mode(
    agent: &AgentHandle,
    mode: &crate::conversation_input::TaskMode,
) -> Result<(), String> {
    if let Some(builtin) = mode.builtin {
        agent
            .read_async(move |agent| Box::pin(builtin.activate_available(agent)))
            .await;
        return Ok(());
    }
    let (servers, registry, missing) = agent
        .read(|agent| {
            (
                agent.mcp_server_names(),
                agent.hook_registry().clone(),
                mode.skills
                    .iter()
                    .find(|name| !agent.has_skill(name))
                    .cloned(),
            )
        })
        .await;
    if let Some(name) = missing {
        return Err(format!("模式需要的技能 {name} 未启用"));
    }
    if let Some(name) = mode.mcp.iter().find(|name| !servers.contains(name)) {
        return Err(format!("模式需要的 MCP 服务 {name} 未连接"));
    }
    let sources = registry.read().await.list_sources();
    if let Some(name) = mode.hooks.iter().find(|name| {
        !sources
            .iter()
            .any(|(source, count)| source == *name && *count > 0)
    }) {
        return Err(format!("模式需要的 Hook 来源 {name} 未注册"));
    }
    for name in &mode.skills {
        let skill = name.clone();
        agent
            .read_async(move |agent| Box::pin(async move { agent.activate_skill(&skill).await }))
            .await
            .map_err(|error| format!("模式技能 {name} 激活失败，{error}"))?;
    }
    Ok(())
}
pub(super) fn resolve_turn_memory_generation(
    resources: &crate::chat_resources::ChatResources,
) -> Result<Option<crate::evolution::ReviewGenerationLease>, crate::evolution::ReviewGenerationError>
{
    if let Some(generation) = resources.memory_generation.clone() {
        return Ok(Some(generation));
    }
    resources
        .review_integration
        .as_ref()
        .map(|integration| integration.lease_generation())
        .transpose()
}
#[cfg(test)]
pub(super) fn ensure_bound_task_run(
    store: &crate::tasks::task_runtime::TaskRuntimeStore,
    run_id: &str,
    conversation_id: Option<&str>,
    turn_id: &str,
    goal: &str,
    attachments: &[crate::attachments::AttachmentRef],
    trace_sink: Option<&crate::tasks::task_runtime::task_tools::TraceSink>,
) -> Result<(), crate::tasks::task_runtime::StoreError> {
    ensure_bound_task_run_with_domain(
        store,
        run_id,
        conversation_id,
        turn_id,
        goal,
        attachments,
        trace_sink,
        None,
    )
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(super) fn ensure_bound_task_run_with_domain(
    store: &crate::tasks::task_runtime::TaskRuntimeStore,
    run_id: &str,
    conversation_id: Option<&str>,
    turn_id: &str,
    goal: &str,
    attachments: &[crate::attachments::AttachmentRef],
    trace_sink: Option<&crate::tasks::task_runtime::task_tools::TraceSink>,
    selected_domain: Option<&crate::domain_plugin::DomainBinding>,
) -> Result<(), crate::tasks::task_runtime::StoreError> {
    ensure_bound_task_run_with_domain_source(
        store,
        run_id,
        conversation_id,
        turn_id,
        goal,
        attachments,
        trace_sink,
        selected_domain,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn ensure_bound_task_run_with_domain_source(
    store: &crate::tasks::task_runtime::TaskRuntimeStore,
    run_id: &str,
    conversation_id: Option<&str>,
    turn_id: &str,
    goal: &str,
    attachments: &[crate::attachments::AttachmentRef],
    trace_sink: Option<&crate::tasks::task_runtime::task_tools::TraceSink>,
    selected_domain: Option<&crate::domain_plugin::DomainBinding>,
    input_source: Option<&crate::tasks::task_runtime::RunInputSnapshot>,
) -> Result<(), crate::tasks::task_runtime::StoreError> {
    use crate::tasks::task_runtime::{AttendedMode, DomainProfile, TaskRunStatus};

    let existing = store.get_run_state(run_id)?;
    // A continuation consumes the original run identity. Its internal prompt
    // is not a new attended request and must not rewrite route or domain.
    // The existing store validator still checks workspace/conversation/root.
    let (domain_profile, route, attended_mode, run_goal, execution_profile) =
        match existing.as_ref() {
            Some(snapshot) => (
                snapshot.run.domain_profile,
                snapshot.run.route.as_str(),
                snapshot.run.attended_mode,
                snapshot.run.goal.as_str(),
                snapshot.execution_profile,
            ),
            None => (
                DomainProfile::General,
                "agent_task_plan",
                AttendedMode::Attended,
                goal,
                selected_domain.map_or_else(
                    crate::tasks::task_runtime::TaskRunExecutionProfile::conversation_turn,
                    |_| crate::tasks::task_runtime::TaskRunExecutionProfile::long_running(),
                ),
            ),
        };
    let persisted_domain = existing
        .as_ref()
        .and_then(|state| state.domain_binding.as_ref());
    let effective_domain = selected_domain.or(persisted_domain);
    let run = if let Some(input) = input_source {
        store.create_run_for_active_workspace_with_source(
            run_id,
            conversation_id.unwrap_or("message:task"),
            turn_id,
            domain_profile,
            run_goal,
            route,
            attended_mode,
            execution_profile,
            effective_domain,
            input,
        )?
    } else {
        store.create_run_for_active_workspace_with_domain(
            run_id,
            conversation_id.unwrap_or("message:task"),
            turn_id,
            domain_profile,
            run_goal,
            route,
            attended_mode,
            execution_profile,
            effective_domain,
        )?
    };
    if !attachments.is_empty() {
        store.set_run_attachments(run_id, attachments)?;
    }
    if run.status == TaskRunStatus::Pending {
        store.transition_run(run_id, TaskRunStatus::Running)?;
        if let Some(trace_sink) = trace_sink {
            trace_sink(ExecEvent::run(
                run.workspace_id.clone(),
                run.conversation_id.clone(),
                run_id.to_string(),
                RuntimeEventKind::RunStarted,
                serde_json::json!({
                    "conversation_id": conversation_id,
                    "goal": &run.goal,
                    "route": &run.route,
                }),
            ));
        }
    }
    Ok(())
}

/// 已准入 finite turn 的只读输入；不进入持久化，也不替代 `FrozenInvocation`。
pub(super) struct PreparedInvocationInput {
    pub(super) message: Message,
    pub(super) turns: Arc<TurnPromptContextRegistry>,
    pub(super) registration: TurnPromptContextRegistration,
    pub(super) domain_state: Option<RunStateSnapshot>,
    pub(super) domain_binding: Option<crate::domain_plugin::DomainBinding>,
    pub(super) allowed_tools: Option<HashSet<String>>,
    pub(super) delegation_policy: NestedDelegationPolicy,
}

/// 从原始 `PreparedUserTurn` 构造消息与 prompt 上下文，保留 04c 的
/// `domain_state`/`DomainBinding`/delegation policy 同源读取；不安装新工具。
pub(super) async fn prepare_invocation_input(
    turn: &crate::prepared_turn::PreparedUserTurn,
    resources: &crate::chat_resources::ChatResources,
    turn_id: &str,
    origin: RunTurnOrigin,
    bound_run_id: Option<&str>,
) -> Result<PreparedInvocationInput, ChatTurnError> {
    // The turn preserves user-authored text (or a long-text artifact reference).
    let mut msg: Message = turn.to_message().map_err(|e| {
        tracing::error!(error = %e, "failed to build user message from prepared turn");
        format!("failed to build user message: {e}")
    })?;
    // Capture the context binding before starting the model producer. Minimal
    // embeddings without a product host retain their explicit legacy registry.
    let turns = if resources.store.is_some() {
        Arc::new(TurnPromptContextRegistry::new())
    } else {
        crate::turn_context::turn_prompt_context_registry()
    };
    let registration = turns.register(turn_id.to_string(), origin, turn.authorship);
    let subagent_depth_binding = if let Some(run_id) = bound_run_id {
        let store = resources.store.as_ref().ok_or_else(|| {
            "A bound TaskRun requires its original runtime policy owner".to_string()
        })?;
        store
            .get_run_state(run_id)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| format!("TaskRun '{run_id}' policy snapshot is missing"))?
            .execution_profile
            .subagent_depth_limit
    } else {
        Some(resources.new_execution_subagent_depth().await)
    };
    let delegation_policy =
        crate::subagent_policy::primary_policy_for_binding(subagent_depth_binding);
    let domain_state = match (resources.store.as_ref(), bound_run_id) {
        (Some(store), Some(run_id)) => store
            .get_run_state(run_id)
            .map_err(|error| error.to_string())?,
        _ => None,
    };
    let domain_binding = domain_state
        .as_ref()
        .and_then(|state| state.domain_binding.as_ref())
        .cloned();
    // 自定义提示词由 TaskRun 的绑定投影注入，保持用户原文和历史记录不变。
    if let Some(pool) = &resources.pool {
        let profile = match domain_binding
            .as_ref()
            .and_then(|binding| binding.snapshot.task_mode.as_ref())
        {
            Some(mode) => mode
                .builtin
                .unwrap_or(crate::conversation_input::BuiltinTaskMode::General),
            None => pool.default_task_mode().await,
        };
        registration.install_profile(profile)?;
    }
    if let Some(binding) = domain_binding
        .as_ref()
        .filter(|binding| binding.snapshot.task_mode.is_none())
    {
        let instructions = binding.prompt_instructions();
        match &mut msg.content {
            echo_agent::llm::types::MessageContent::Text(text) => {
                text.push_str("\n\n");
                text.push_str(&instructions);
            }
            echo_agent::llm::types::MessageContent::Parts(parts) => {
                parts.push(echo_agent::llm::types::ContentPart::Text { text: instructions })
            }
            echo_agent::llm::types::MessageContent::Empty => {
                msg.content = echo_agent::llm::types::MessageContent::Text(instructions)
            }
        }
    }
    let allowed_tools = domain_binding
        .as_ref()
        .map(|binding| binding.effective_allowed_tools(&[]))
        .transpose()?
        .flatten();
    Ok(PreparedInvocationInput {
        message: msg,
        turns,
        registration,
        domain_state,
        domain_binding,
        allowed_tools,
        delegation_policy,
    })
}

/// 模型窗口身份：继续由原 conversation store / runtime checkpoint 持有，
/// 本结构只保存已选出的 runtime_state_id 与 transcript_generation_id。
pub(super) struct PreparedModelWindow {
    pub(super) runtime_state_id: Option<String>,
    pub(super) transcript_generation_id: Option<String>,
}

/// 在原 turn admission 内恢复已选窗口；无 store 的 legacy 路径保持原值。
pub(super) async fn prepare_model_window(
    agent: &AgentHandle,
    resources: &crate::chat_resources::ChatResources,
    conversation_id: Option<&str>,
) -> Result<PreparedModelWindow, ChatTurnError> {
    let base_runtime_state_id = agent
        .read(|agent| agent.conversation_id().map(str::to_string))
        .await;
    let runtime_state_id = match (base_runtime_state_id.as_deref(), conversation_id) {
        (Some(base), Some(conversation)) if base == conversation => {
            match resources
                .store
                .as_ref()
                .and_then(|store| store.sqlite_database())
            {
                Some(database) => {
                    let database = match resources.workspace_io_receipt.as_ref() {
                        Some(receipt) => database.retaining(receipt.clone()),
                        None => database,
                    };
                    let conversations = crate::state::sqlite::conversation_store(database.clone())
                        .map_err(|error| ChatTurnError::from(error.to_string()))?;
                    let state = crate::state::sqlite::runtime_state_store(database)
                        .map_err(|error| ChatTurnError::from(error.to_string()))?;
                    // Keep import recovery's future out of the hot driver
                    // frame, which is nested inside several task locals.
                    Some(
                        Box::pin(
                            crate::managed_conversation::prepare_ordinary_runtime_for_execution(
                                conversations.as_ref(),
                                state.as_ref(),
                                agent,
                                base,
                            ),
                        )
                        .await
                        .map_err(|error| ChatTurnError::from(error.to_string()))?,
                    )
                }
                None => base_runtime_state_id,
            }
        }
        // Independent Task/long-Root producers retain their original ID.
        _ => base_runtime_state_id,
    };
    let transcript_generation_id = runtime_state_id
        .as_ref()
        .filter(|runtime_state_id| conversation_id != Some(runtime_state_id.as_str()))
        .cloned();
    Ok(PreparedModelWindow {
        runtime_state_id,
        transcript_generation_id,
    })
}

/// 首轮工具可见性；目录安装和预算仍是 06a/tool_exposure 的唯一规则。
pub(super) struct PreparedToolWindow {
    pub(super) disabled_tools: Option<HashSet<String>>,
    pub(super) visible_tools: Option<HashSet<String>>,
}

pub(super) fn prepare_tool_window(
    agent: &ReactAgent,
    active_run_id: Option<&str>,
    delegation_policy: NestedDelegationPolicy,
) -> PreparedToolWindow {
    let mut disabled = crate::tool_exposure::disabled_tools();
    if !delegation_policy.can_delegate() {
        disabled.insert("agent_tool".to_string());
    }
    let registered_tools = agent.tool_names();
    let visible_tools = if active_run_id.is_some() {
        crate::tool_exposure::initial_visible_tools_for_task_run(&registered_tools)
    } else {
        crate::tool_exposure::initial_visible_tools(&registered_tools)
    };
    crate::tool_exposure::record_schema_budget(&agent.tool_definitions(), &visible_tools);
    PreparedToolWindow {
        disabled_tools: Some(disabled),
        visible_tools: Some(visible_tools),
    }
}

/// 已核验原 lease/领域绑定后的运行资源；不包含第二次准备或持久化。
pub(super) struct PreparedExecutionResources {
    pub(super) pool_execution: Option<crate::agent_pool::AgentPoolExecutionLease>,
    pub(super) run_projection:
        Option<Arc<crate::tasks::task_runtime::compact_context::TaskRuntimeProjectionRegistration>>,
    pub(super) invocation_resources: Vec<InvocationResourceGuard>,
    pub(super) context_initialization: Option<Arc<std::sync::atomic::AtomicBool>>,
}

/// 从已 claim 的 TaskRun 读回领域绑定并取得原执行资源；错误交调用方走
/// `reject_before_driver_start`，本函数不写 terminal，也不释放任何 owner。
pub(super) async fn acquire_execution_resources(
    prepared: &mut PreparedChatExecution,
    agent: &AgentHandle,
    pool_execution: Option<crate::agent_pool::AgentPoolExecutionLease>,
) -> Result<PreparedExecutionResources, String> {
    let mut pool_execution = pool_execution.or_else(|| prepared.domain_admission.take());
    let mut domain_binding = None;
    if let Some(store) = prepared.store.as_ref() {
        let snapshot = store
            .get_run_state(&prepared.formal_run_id)
            .map_err(|error| error.to_string())?;
        if let Some(snapshot) = snapshot {
            if let Some(binding) = snapshot.domain_binding.as_ref() {
                domain_binding = Some(binding.clone());
                let check = async {
                    let pool = prepared.resources.pool.as_ref().ok_or_else(|| {
                        "domain execution requires its original AgentPool".to_string()
                    })?;
                    if pool_execution.is_none() && prepared.domain_projection.is_none() {
                        prepared.domain_projection = super::foreground_pool_projection()?;
                    }
                    if pool_execution.is_none() && prepared.domain_projection.is_none() {
                        let key = prepared.resources.conv_id.as_deref().ok_or_else(|| {
                            "domain execution lost its conversation identity".to_string()
                        })?;
                        pool_execution = pool
                            .lease_existing(key)
                            .await
                            .map_err(|error| error.to_string())?;
                    }
                    let lease = pool_execution
                        .as_ref()
                        .or_else(|| {
                            prepared
                                .domain_projection
                                .as_ref()
                                .map(|projection| projection.execution())
                        })
                        .ok_or_else(|| {
                            "domain execution has no original live pool lease".to_string()
                        })?;
                    if !std::sync::Arc::ptr_eq(agent.inner(), lease.agent().inner()) {
                        return Err(
                            "domain invocation Agent does not match its original execution lease"
                                .to_string(),
                        );
                    }
                    pool.verify_domain_binding(lease, binding).await?;
                    if let Some(mode) = binding.snapshot.task_mode.as_ref() {
                        apply_task_mode(agent, mode).await?;
                    }
                    Ok::<(), String>(())
                }
                .await;
                check?;
            } else if snapshot.run.domain_profile
                != crate::tasks::task_runtime::DomainProfile::General
            {
                return Err("historical professional TaskRun has no trusted plugin binding; create a new domain-bound task".to_string());
            }
        }
    }
    let run_projection = match (domain_binding.as_ref(), prepared.store.as_ref()) {
        (Some(_), Some(store)) => Some(Arc::new(
            crate::tasks::task_runtime::compact_context::task_runtime_projection_registry()
                .retain_for_invocation(&prepared.formal_run_id, store.clone())?,
        )),
        _ => None,
    };
    let original_execution = pool_execution.as_ref().or_else(|| {
        prepared
            .domain_projection
            .as_ref()
            .map(|projection| projection.execution())
    });
    let context_initialization = match original_execution {
        Some(execution) => execution.context_initialization_for(agent),
        None => super::foreground_pool_projection()?
            .and_then(|projection| projection.execution().context_initialization_for(agent)),
    };
    let invocation_resources = match (domain_binding.as_ref(), original_execution) {
        (Some(binding), Some(execution)) => vec![execution.domain_resource_guard(
            &prepared.formal_run_id,
            binding,
            run_projection.clone(),
        )?],
        (Some(_), None) => return Err("domain invocation lost its physical pool receipt".into()),
        _ => Vec::new(),
    };
    Ok(PreparedExecutionResources {
        pool_execution,
        run_projection,
        invocation_resources,
        context_initialization,
    })
}
