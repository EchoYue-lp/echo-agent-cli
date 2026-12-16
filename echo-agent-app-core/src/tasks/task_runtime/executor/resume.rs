// 原轻量Run恢复准入和监督，不调度应用任务图。
pub struct TaskRunResumeLaunch {
    pub run_id: String,
    completion: tokio::sync::oneshot::Receiver<Result<RunOutcome, super::store::RunDriverFailure>>,
}

impl TaskRunResumeLaunch {
    pub async fn wait(self) -> Result<RunOutcome, super::store::RunDriverFailure> {
        self.completion
            .await
            .map_err(|error| format!("TaskRun resume completion channel closed: {error}"))?
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn launch_task_run_resume(
    store: Arc<TaskRuntimeStore>,
    expected: TaskRunResumeIdentity,
    primary_agent: crate::agent_handle::AgentHandle,
    pool_execution: Option<crate::agent_pool::AgentPoolExecutionLease>,
    review_integration: Option<Arc<crate::evolution::ReviewIntegration>>,
    trace_sink: Option<ExecSink>,
    cancel: CancellationToken,
    workspace_io: Option<crate::state::WorkspaceIoInvocation>,
    host_binding: Option<super::task_delegation_scope::CapturedTaskHost>,
) -> Result<TaskRunResumeLaunch, StoreError> {
    launch_task_run_resume_input(
        store,
        expected,
        primary_agent,
        pool_execution,
        review_integration,
        trace_sink,
        cancel,
        workspace_io,
        host_binding,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn launch_task_run_resume_input(
    store: Arc<TaskRuntimeStore>,
    expected: TaskRunResumeIdentity,
    primary_agent: crate::agent_handle::AgentHandle,
    pool_execution: Option<crate::agent_pool::AgentPoolExecutionLease>,
    review_integration: Option<Arc<crate::evolution::ReviewIntegration>>,
    trace_sink: Option<ExecSink>,
    cancel: CancellationToken,
    workspace_io: Option<crate::state::WorkspaceIoInvocation>,
    host_binding: Option<super::task_delegation_scope::CapturedTaskHost>,
    input: Option<(String, super::types::RunInputSnapshot)>,
) -> Result<TaskRunResumeLaunch, StoreError> {
    let host_resources = host_binding.map(|binding| binding.resources());
    if store
        .get_run(&expected.run_id)?
        .is_some_and(|run| run.status == TaskRunStatus::Interrupted)
    {
        return Err(StoreError::InvalidPlan(
            "an Interrupted Run has no live owner to resume; continue in a new Run".into(),
        ));
    }
    if pool_execution.is_some() && host_resources.is_none() {
        return Err(StoreError::InvalidPlan(
            "pooled resume requires its original captured runtime owner".into(),
        ));
    }
    if let Some(resources) = host_resources.as_ref()
        && (!resources
            .store
            .as_ref()
            .is_some_and(|owner| Arc::ptr_eq(owner, &store))
            || resources.execution_scope.workspace_id() != expected.workspace_id
            || store.active_workspace_id() != expected.workspace_id)
    {
        return Err(StoreError::InvalidPlan(
            "resume host differs from the original runtime scope".into(),
        ));
    }
    let run_id = expected.run_id.clone();
    let admission = store.reserve_run_driver_admission(run_id.clone(), cancel.clone())?;
    let generation_lease = store.lease_active_workspace_generation()?;
    let registration =
        store.register_observed_run_driver::<RunOutcome>(admission, generation_lease)?;
    if let Some(snapshot) = store.get_run_state(&run_id)? {
        if let Some(binding) = snapshot.domain_binding.as_ref() {
            let verification = match pool_execution.as_ref() {
                Some(lease) if Arc::ptr_eq(primary_agent.inner(), lease.agent().inner()) => {
                    lease.verify_domain_binding(binding).await
                }
                _ => Err(
                    "domain resume requires its original target Agent and live pool lease"
                        .to_string(),
                ),
            };
            if let Err(error) = verification {
                registration.reject(error.clone());
                return Err(StoreError::InvalidPlan(error));
            }
        } else if snapshot.run.domain_profile != DomainProfile::General {
            let error =
                "historical professional run cannot resume without its original plugin binding"
                    .to_string();
            registration.reject(error.clone());
            return Err(StoreError::InvalidPlan(error));
        }
    }
    let invocation_resources = match (
        store
            .get_run_state(&run_id)?
            .and_then(|state| state.domain_binding),
        pool_execution.as_ref(),
    ) {
        (Some(binding), Some(execution)) => {
            let projection = super::compact_context::task_runtime_projection_registry()
                .retain_for_invocation(&run_id, store.clone())
                .map_err(StoreError::InvalidPlan)?;
            vec![
                execution
                    .domain_resource_guard(&run_id, &binding, Some(Arc::new(projection)))
                    .map_err(StoreError::InvalidPlan)?,
            ]
        }
        _ => Vec::new(),
    };
    TaskRuntimeOperation::new(store.clone())
        .run_owned("prepare exact TaskRun resume", move || {
            let mut registration = registration;
            let memory_generation = match review_integration
                .as_ref()
                .map(|integration| integration.lease_generation())
                .transpose()
            {
                Ok(generation) => generation,
                Err(error) => {
                    let error =
                        StoreError::InvalidPlan(format!("memory generation unavailable: {error}"));
                    registration.reject(error.to_string());
                    return Err(error);
                }
            };
            let snapshot = store
                .get_run_state(&run_id)?
                .ok_or_else(|| StoreError::RunNotFound(run_id.clone()))?;
            let run_goal = snapshot.run.goal;
            let resumed = match input.as_ref() {
                Some((turn_id, input)) => {
                    store.resume_task_run_expected_with_input(&expected, turn_id, input)
                }
                None => store.resume_task_run_expected(&expected),
            };
            if let Err(error) = resumed {
                let detail = error.to_string();
                if matches!(error, StoreError::ResumeOutcomeUnknown { .. }) {
                    registration.fail_preparation(detail);
                } else {
                    registration.reject(detail);
                }
                return Err(error);
            }
            registration.mark_preparation_started();
            let preparation_store = store.clone();
            let preparation_run_id = run_id.clone();
            let completion = registration.start(
                move |mut receipt_owner: super::store::RunDriverReceiptOwner| async move {
                    if let Some(generation) = memory_generation.as_ref() {
                        receipt_owner.retain(generation.clone())?;
                    }
                    if let Some(execution) = pool_execution {
                        receipt_owner.retain(execution)?;
                    }
                    drive_agent_run_with_resources(
                        preparation_store.clone(),
                        primary_agent,
                        &preparation_run_id,
                        "task_run_resume",
                        &preparation_run_id,
                        &run_goal,
                        cancel,
                        trace_sink,
                        workspace_io,
                        invocation_resources,
                        None,
                        host_resources,
                    )
                    .await
                    .map_err(super::store::RunDriverFailure::from)?;
                    let outcome_run_id = preparation_run_id.clone();
                    let run = TaskRuntimeOperation::new(preparation_store.clone())
                        .run("load resumed direct run outcome", move |store| {
                            store
                                .get_run(&outcome_run_id)?
                                .ok_or(StoreError::RunNotFound(outcome_run_id))
                        })
                        .await
                        .map_err(super::store::RunDriverFailure::from)?;
                    let outcome = match run.status {
                        TaskRunStatus::Completed => RunOutcome::Completed,
                        TaskRunStatus::Interrupted => RunOutcome::Interrupted,
                        TaskRunStatus::Cancelled => RunOutcome::Cancelled,
                        TaskRunStatus::Paused => RunOutcome::Paused {
                            error: "agent-driven run paused".to_string(),
                        },
                        TaskRunStatus::Failed => RunOutcome::Failed {
                            error: "agent-driven run failed".to_string(),
                        },
                        status => {
                            return Err(format!(
                                "resumed direct run {} ended in non-terminal status {}",
                                preparation_run_id,
                                status.as_str()
                            )
                            .into());
                        }
                    };
                    if matches!(outcome, RunOutcome::Completed | RunOutcome::Cancelled) {
                        let event = if matches!(outcome, RunOutcome::Completed) {
                            super::memory_bridge::MemoryEvent::RunCompleted {
                                run_id: preparation_run_id.clone(),
                                goal: run.goal,
                            }
                        } else {
                            super::memory_bridge::MemoryEvent::RunCancelledByUser {
                                run_id: preparation_run_id.clone(),
                                goal: run.goal,
                            }
                        };
                        super::memory_bridge::write_memory_candidate_dispatch(
                            super::memory_bridge::MemoryPolicy::BestEffortSettled,
                            memory_generation.as_ref(),
                            &preparation_store,
                            event,
                        )
                        .await;
                    }
                    Ok(outcome)
                },
            );
            Ok(TaskRunResumeLaunch { run_id, completion })
        })
        .await
}
