// 原共享RunTurn驱动：主Agent自行执行或普通委派，无图前置。
#[allow(clippy::too_many_arguments)] // run identity + Agent + cancellation + write policy form the driver boundary
#[cfg(test)]
async fn launch_unattended_run(
    store: Arc<TaskRuntimeStore>,
    primary_agent: crate::agent_handle::AgentHandle,
    source_kind: &str,
    source_id: &str,
    fire_id: &str,
    prompt: &str,
    parent_cancel: CancellationToken,
) -> Result<String, ExecError> {
    let run_id = uuid::Uuid::new_v4().to_string();
    create_unattended_run(&store, &run_id, source_kind, source_id, fire_id, prompt)?;

    drive_unattended_run(
        store.clone(),
        primary_agent,
        &run_id,
        source_id,
        fire_id,
        prompt,
        parent_cancel,
        None,
    )
    .await
}

pub(crate) fn create_unattended_run(
    store: &TaskRuntimeStore,
    run_id: &str,
    source_kind: &str,
    source_id: &str,
    fire_id: &str,
    prompt: &str,
) -> Result<(), ExecError> {
    let conversation_id = format!("{source_kind}:{source_id}:{fire_id}");

    // 1. Create the run in Pending, attended_mode = Unattended.
    store.create_run_for_active_workspace_with_profile(
        run_id,
        &conversation_id,
        "", // root_message_id — no chat message for unattended run
        DomainProfile::General,
        prompt,
        "parallel_readonly_delegation",
        AttendedMode::Unattended,
        TaskRunExecutionProfile::long_running(),
    )?;
    store.configure_run_continuation(run_id, true, true, None, None)?;

    // 2. Transition Pending → Running.
    store.transition_run(run_id, TaskRunStatus::Running)?;
    Ok(())
}

#[allow(clippy::too_many_arguments)] // retained compatibility wrapper around drive_agent_run
pub(crate) async fn drive_unattended_run(
    store: Arc<TaskRuntimeStore>,
    primary_agent: crate::agent_handle::AgentHandle,
    run_id: &str,
    source_id: &str,
    fire_id: &str,
    prompt: &str,
    parent_cancel: CancellationToken,
    workspace_io: Option<crate::state::WorkspaceIoInvocation>,
) -> Result<String, ExecError> {
    drive_agent_run(
        store,
        primary_agent,
        run_id,
        source_id,
        fire_id,
        prompt,
        parent_cancel,
        None,
        workspace_io,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn drive_owned_agent_turn(
    blocking: TaskRuntimeOperation,
    primary_agent: &crate::agent_handle::AgentHandle,
    run: &TaskRun,
    turn_id: &str,
    prompt: &str,
    cancel: CancellationToken,
    disabled_tools: HashSet<String>,
    trace_sink: Option<ExecSink>,
    workspace_io: Option<crate::state::WorkspaceIoInvocation>,
    invocation_resources: Vec<echo_agent::tools::InvocationResourceGuard>,
    original: Option<Arc<crate::state::ScopedChatRuntime>>,
    host_resources: Option<Arc<crate::chat_resources::ChatResources>>,
) -> Result<
    (
        TurnReceipt,
        EkoAgentTurnObservation,
        Option<RunTurnPersistence>,
    ),
    ExecError,
> {
    let trace_sink = trace_sink.or_else(|| {
        original.as_ref().map(|runtime| {
            let runtime = runtime.clone();
            let workspace = run.workspace_id.clone();
            let conversation = run.conversation_id.clone();
            let root = turn_id.to_string();
            let blocking = blocking.clone();
            Arc::new(move |event: ExecEvent| {
                let log = runtime.chat_events();
                let result = log
                    .append(
                        &workspace,
                        Some(&conversation),
                        &root,
                        crate::chat_driver::ChatDriverEvent::Execution(Box::new(event)),
                    )
                    .map_err(|error| error.to_string());
                match result {
                    Ok(envelope) => {
                        if !log.deliver_projected_event(&envelope, &[]) {
                            tracing::warn!(
                                "owned Task execution publication live delivery refused"
                            );
                        }
                    }
                    Err(error) => blocking.record_lifecycle_debt(
                        "owned synchronous Task execution projection",
                        &StoreError::InvalidPlan(error),
                    ),
                }
            }) as ExecSink
        })
    });
    let run_id = run.run_id.clone();
    let conversation_id = run.conversation_id.clone();
    let turn_id = turn_id.to_string();
    // 当前原 RunTurn 的消息坐标与其独立日志根一致；Run 的原 goal/root 字段保持原值。
    let message_id = Some(turn_id.clone());
    let mut prompt = prompt.to_string();
    let core_trace_sink = exec_trace_sink_to_core(trace_sink.clone());
    let trace_sink_for_scope = trace_sink.clone();
    let policy_run_id = run_id.clone();
    let binding = blocking
        .run("read bound primary run delegation policy", move |store| {
            Ok(store
                .get_run_state(&policy_run_id)?
                .ok_or(StoreError::RunNotFound(policy_run_id))?
                .execution_profile
                .subagent_depth_limit)
        })
        .await
        .map_err(|error| ExecError::Other(error.to_string()))?;
    let delegation_policy = crate::subagent_policy::primary_policy_for_binding(binding);
    let tool_resources = super::task_delegation_scope::task_chat_resources_for_turn(
        blocking.store.clone(),
        run,
        &turn_id,
        cancel.clone(),
        original.as_deref(),
        host_resources.as_ref(),
    )
    .map_err(|error| ExecError::Other(error.to_string()))?;
    // Each finite turn captures its own binding only when the original host
    // exists. Explicit minimal embeddings keep their original registry contract.
    let turns = if tool_resources.is_some() {
        Arc::new(crate::turn_context::TurnPromptContextRegistry::new())
    } else {
        crate::turn_context::turn_prompt_context_registry()
    };
    let domain_run_id = run.run_id.clone();
    let domain_binding = blocking
        .run("read original primary domain rules", move |store| {
            Ok(store
                .get_run_state(&domain_run_id)?
                .and_then(|state| state.domain_binding))
        })
        .await
        .map_err(|error| ExecError::Other(error.to_string()))?;
    if let Some(binding) = domain_binding.as_ref() {
        prompt.push_str("\n\n");
        prompt.push_str(&binding.prompt_instructions());
    }
    let allowed_tools = domain_binding
        .as_ref()
        .map(|binding| binding.effective_allowed_tools(&[]))
        .transpose()
        .map_err(ExecError::Other)?
        .flatten();
    let working_dir = blocking.project_working_dir();
    let mut resource_guards = workspace_io
        .as_ref()
        .map(crate::state::WorkspaceIoInvocation::resource_guards)
        .unwrap_or_default();
    resource_guards.extend(invocation_resources);
    let prepared_project = prepare_project_agent(
        primary_agent,
        blocking.project_environment(),
        working_dir.clone(),
        resource_guards.clone(),
        tool_resources.as_deref(),
    )
    .await
    .map_err(ExecError::Other)?;
    let _project_projection =
        prepared_project.map(|prepared| turns.register_project_context(turn_id.clone(), prepared));
    super::task_tools::with_run_context(
        run_id.clone(),
        cancel.clone(),
        trace_sink_for_scope,
        async {
            let agent_inner = primary_agent.inner().clone();
            let agent = agent_inner.read().await;
            let visible_tools =
                crate::tool_exposure::initial_visible_tools_for_task_run(&agent.tool_names());
            crate::tool_exposure::record_schema_budget(&agent.tool_definitions(), &visible_tools);
            let mutating_tools: HashSet<String> = agent
                .tool_names()
                .into_iter()
                .filter(|name| tool_call_may_mutate_workspace(&agent, name))
                .collect();
            // Capture the original finite turn's tool projection resources
            // before any model or tool work. This is the same SQLite owner,
            // not another database or a lookup through a transport registry.
            let projection_owner = match (original.as_ref(), tool_resources.as_ref()) {
                (Some(runtime), _) => Some(
                    crate::tool_execution_projection::ToolProjectionOwner::capture(runtime)
                        .map_err(|error| ExecError::Other(error.to_string()))?,
                ),
                (None, Some(resources)) => {
                    let database = blocking.store.sqlite_database().ok_or_else(|| {
                        ExecError::Other("captured run lost its original tool database".into())
                    })?;
                    let repository = Arc::new(
                        crate::tool_execution::ToolExecutionRepository::from_database(
                            database.clone(),
                        )
                        .map_err(|error| ExecError::Other(error.to_string()))?,
                    );
                    if let Some(config) = agent.tool_output_artifacts() {
                        repository.register_artifact_config(config);
                    }
                    let log = Arc::new(
                        crate::chat_event_log::ChatEventLog::from_database(database)
                            .map_err(|error| ExecError::Other(error.to_string()))?,
                    );
                    Some(
                        crate::tool_execution_projection::ToolProjectionOwner::retained(
                            repository,
                            Some(blocking.store.clone()),
                            log,
                            resources.workspace_io_receipt.clone(),
                        ),
                    )
                }
                // A deliberate minimal embedding has no product projection.
                (None, None) => None,
            };
            // 主Agent直接工作；实际工具仍受原权限、只读角色和HITL约束。
            let runtime_state_id = agent.conversation_id().map(str::to_string);
            let transcript_generation_id = runtime_state_id
                .as_ref()
                .filter(|runtime_state_id| Some(*runtime_state_id) != Some(&conversation_id))
                .cloned();
            let journal_guards = resource_guards.clone();
            let mut invocation = echo_agent::agent::AgentInvocationContext {
                tool_execution_scope: None,
                allowed_tools: allowed_tools.clone(),
                tool_access: None,
                history: None,
                runtime_state_id,
                transcript_generation_id,
                input_lifecycle: None,
                runtime: Some(echo_agent::tools::ExternalRunContext {
                    delegation_scope: None,
                    agent_session_resume: false,
                    agent_session_id: None,
                    parent_conversation_id: None,
                    parent_turn_id: None,
                    parent_message_id: None,
                    conversation_id: Some(conversation_id),
                    run_id: Some(run_id.clone()),
                    turn_id: Some(turn_id.clone()),
                    execution_id: Some(turn_id.clone()),
                    isolation_id: None,
                    message_id,
                    cancel: Some(Arc::new(cancel.clone())),
                    trace_sink: core_trace_sink,
                    delegation_policy: Some(delegation_policy),
                    resource_guards: Vec::new(),
                    subagent_lineage: None,
                    uplink: None,
                }),
                working_dir,
                cancel: None,
                disabled_tools: Some(disabled_tools),
                visible_tools: Some(visible_tools),
                run_budget: None,
                resource_guards,
            };
            let event_identity = echo_agent::agent::EventIdentity::from_invocation(&invocation)
                .map_err(|error| {
                    ExecError::Other(format!("invalid run agent event identity: {error}"))
                })?;
            if let Some(resources) = tool_resources.as_ref() {
                // 04c：后台 primary 也在接纳时一次冻结授权/TaskMode，注入原 scope。
                let frozen = std::sync::Arc::new(
                    crate::chat_driver::settlement::FrozenInvocation::capture_primary(
                        resources.as_ref(),
                        &event_identity,
                        domain_binding.as_ref(),
                        allowed_tools.as_ref(),
                        delegation_policy,
                        &cancel,
                    )
                    .map_err(ExecError::Other)?,
                );
                let scope =
                    crate::delegation_scope::AppDelegationScope::capture_for_turn_with_contract(
                        resources.clone(),
                        turns.clone(),
                        event_identity.clone(),
                        Some(agent.subagent_executor().clone()),
                        frozen.clone(),
                    )
                    .map_err(ExecError::from)?;
                invocation
                    .runtime
                    .as_mut()
                    .ok_or_else(|| {
                        ExecError::Other("Root invocation lost its original runtime context".into())
                    })?
                    .delegation_scope = Some(scope);
                invocation.tool_execution_scope = Some(
                    crate::chat_resources::ChatToolExecutionScope::capture_root_with_contract(
                        resources.clone(),
                        event_identity.clone(),
                        frozen,
                    )
                    .map_err(ExecError::Other)?,
                );
            }
            let native_source = blocking
                .store
                .bind_native_primary_source(&run_id, &event_identity)?;
            let sink = EkoAgentTurnSink::for_run_scoped(
                run,
                &turn_id,
                blocking,
                mutating_tools,
                trace_sink.clone(),
                (
                    original.clone(),
                    projection_owner,
                    cancel.clone(),
                    journal_guards,
                ),
                (native_source, event_identity.clone()),
            );
            let request = TurnRequest::new(event_identity, prompt)
                .mode(TurnMode::Execute)
                .cancel(cancel)
                .invocation(invocation);
            let driven = AgentTurnDriver.drive(&*agent, request, &sink).await;
            let publication = sink.run_turn.clone();
            let mut receipt = match driven {
                Ok(receipt) => receipt,
                Err(error) => {
                    if let Some(owner) = publication.as_ref() {
                        let _ = owner.close().await;
                    }
                    return Err(ExecError::from(error));
                }
            };
            if let Some(owner) = publication.as_ref()
                && let Err(error) = owner.flush().await
                && matches!(receipt.outcome, TurnOutcome::Completed)
            {
                receipt.outcome = TurnOutcome::Failed(
                    owner
                        .session
                        .as_ref()
                        .and_then(|session| session.failure())
                        .unwrap_or_else(|| {
                            echo_agent::error::AgentFailure::message(
                                "owned_run_flush",
                                error.to_string(),
                            )
                        }),
                );
                receipt.final_answer = None;
                receipt.final_message_id = None;
            }
            let observation = sink.finish(receipt.final_answer.as_deref());
            Ok((receipt, observation, publication))
        },
    )
    .await
}

/// 复用原主 Agent 的 ReAct 驱动已接纳 Run。主模型直接工作或普通委派，
/// 原工具权限、只读角色和 HITL 继续生效；只有角色显式隔离才建立 worktree。
#[allow(clippy::too_many_arguments)]
pub async fn drive_agent_run(
    store: Arc<TaskRuntimeStore>,
    primary_agent: crate::agent_handle::AgentHandle,
    run_id: &str,
    source_id: &str,
    fire_id: &str,
    prompt: &str,
    parent_cancel: CancellationToken,
    trace_sink: Option<ExecSink>,
    workspace_io: Option<crate::state::WorkspaceIoInvocation>,
) -> Result<String, ExecError> {
    drive_agent_run_with_resources(
        store,
        primary_agent,
        run_id,
        source_id,
        fire_id,
        prompt,
        parent_cancel,
        trace_sink,
        workspace_io,
        Vec::new(),
        None,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn drive_agent_run_with_resources(
    store: Arc<TaskRuntimeStore>,
    primary_agent: crate::agent_handle::AgentHandle,
    run_id: &str,
    source_id: &str,
    fire_id: &str,
    prompt: &str,
    parent_cancel: CancellationToken,
    trace_sink: Option<ExecSink>,
    workspace_io: Option<crate::state::WorkspaceIoInvocation>,
    invocation_resources: Vec<echo_agent::tools::InvocationResourceGuard>,
    original: Option<Arc<crate::state::ScopedChatRuntime>>,
    host_resources: Option<Arc<crate::chat_resources::ChatResources>>,
) -> Result<String, ExecError> {
    let child_cancel = parent_cancel.child_token();
    let blocking = TaskRuntimeOperation::new(store.clone());
    let admission_run_id = run_id.to_string();
    let admission_cancel = child_cancel.clone();
    let (_cancel_registration, run_for_scope) = blocking
        .run("register agent-driven run", move |store| {
            store.validate_run_project_binding(&admission_run_id)?;
            let registration = store
                .register_run_cancellation(&admission_run_id, admission_cancel)
                .map_err(|error| StoreError::InvalidPlan(error.to_string()))?;
            let run = store
                .get_run(&admission_run_id)?
                .ok_or(StoreError::RunNotFound(admission_run_id))?;
            Ok((registration, run))
        })
        .await
        .map_err(|error| ExecError::Other(format!("register run cancellation: {error}")))?;
    // Ordinary General execution keeps its original projection ownership;
    // only a bound domain needs this additional cross-spawn lifetime reference.
    let _run_projection = if run_for_scope.domain_binding.is_some() {
        Some(
            super::compact_context::task_runtime_projection_registry()
                .retain_for_invocation(run_id, store.clone())
                .map_err(ExecError::Other)?,
        )
    } else {
        None
    };
    // 自动工具仍经过原ToolPermission、只读角色及本入口HITL策略。
    // 已退役图的Worktree模式不再成为普通工作的执行前置。
    let prompt = prompt.to_owned();
    let disabled_tools = crate::tool_exposure::disabled_tools();
    let continuation_configured = blocking
        .run("validate agent-driven continuation", {
            let run_id = run_id.to_string();
            move |store| {
                store.get_run_state(&run_id).map(|snapshot| {
                    snapshot
                        .and_then(|state| state.continuation)
                        .is_some_and(|continuation| continuation.enabled)
                })
            }
        })
        .await
        .map_err(|error| ExecError::Other(error.to_string()))?;
    if !continuation_configured {
        return Err(ExecError::Other(format!(
            "run {run_id} must configure continuation in its creation transaction"
        )));
    }

    let mut origin = RunTurnOrigin::User;
    loop {
        let turn_id = uuid::Uuid::new_v4().to_string();
        let claim_run_id = run_id.to_string();
        let claim_turn_id = turn_id.clone();
        let claim = blocking
            .run("claim owned agent RunTurn", move |store| {
                store.claim_run_turn(
                    &claim_run_id,
                    &claim_turn_id,
                    origin,
                    TurnVisibility::Internal,
                )
            })
            .await
            .map_err(|error| ExecError::Other(error.to_string()))?;
        match claim {
            super::store::RunTurnClaimOutcome::Started(_) => {}
            super::store::RunTurnClaimOutcome::NotSubmitted(reason) => {
                return Err(ExecError::Other(format!(
                    "owned RunTurn was not submitted for {run_id}: {reason:?}"
                )));
            }
        }
        let driven = drive_owned_agent_turn(
            blocking.clone(),
            &primary_agent,
            &run_for_scope,
            &turn_id,
            &prompt,
            child_cancel.clone(),
            disabled_tools.clone(),
            trace_sink.clone(),
            workspace_io.clone(),
            invocation_resources.clone(),
            original.clone(),
            host_resources.clone(),
        )
        .await;
        let (mut turn_receipt, turn_observation, publication, driver_error) = match driven {
            Ok((receipt, observation, publication)) => {
                (receipt, Some(observation), publication, None)
            }
            Err(error) => {
                if matches!(
                    &error,
                    ExecError::Framework(echo_agent::error::ReactError::ExecutionNotSettled { .. })
                ) {
                    return Err(error);
                }
                // A claimed RunTurn must still settle through the one lifecycle:
                // carry the original error out, but first persist a typed failed
                // receipt instead of letting the outer caller guess Failed/Cancelled.
                let detail = error.to_string();
                let receipt = TurnReceipt::failed(
                    turn_id.as_str(),
                    echo_agent::error::AgentFailure::message("turn_driver", detail),
                )
                .map_err(|failure| ExecError::Other(failure.to_string()))?;
                (receipt, None, None, Some(error))
            }
        };
        let settlement = async {
            if let Some(turn_observation) = turn_observation {
                finalize_direct_agent_observation(
                    &store,
                    run_id,
                    &mut turn_receipt,
                    turn_observation,
                    &child_cancel,
                )
                .await?;
            }
            let terminal = turn_receipt.outcome;
            if let TurnOutcome::Failed(failure) = &terminal {
                tracing::warn!(
                    source_id,
                    run_id,
                    failure_category = ?failure.category,
                    terminal_kind = ?failure.terminal_kind,
                    failure_code = %failure.code,
                    retryable = failure.retryable,
                    http_status = ?failure.http_status,
                    "Run agent emitted typed terminal failure"
                );
            }
            turn_receipt.outcome = terminal;
            let settled = super::turn_lifecycle::settle_driver_result(
                &blocking,
                &store,
                run_id,
                &turn_id,
                Ok(turn_receipt.clone()),
                trace_sink.as_ref(),
            )
            .await
            .map_err(ExecError::Other)?;
            let decision = match settled {
                super::turn_lifecycle::TurnSettlementOutcome::Settled { receipt, decision } => {
                    turn_receipt = *receipt;
                    decision
                }
                super::turn_lifecycle::TurnSettlementOutcome::Observation(error) => {
                    return Err(ExecError::from(error.into_react_error()));
                }
            };
            if let Some(publication) = publication.as_ref() {
                publication
                    .publish_terminal(&turn_receipt)
                    .await
                    .map_err(ExecError::from)?;
            }
            Ok::<_, ExecError>(decision)
        }
        .await;
        let closed = match publication.as_ref() {
            Some(owner) => owner.close().await,
            None => Ok(()),
        };
        let decision = settlement?;
        closed.map_err(ExecError::from)?;
        if let Some(error) = driver_error {
            return Err(error);
        }
        if decision == super::turn_lifecycle::RunTurnDecision::Stop {
            break;
        }
        match super::continuation::await_owned_continue(&store, run_id, &child_cancel).await {
            super::continuation::OwnedContinueOutcome::Ready => {
                origin = RunTurnOrigin::Continuation;
            }
            super::continuation::OwnedContinueOutcome::Stop => break,
            super::continuation::OwnedContinueOutcome::Cancelled => {
                let cancelled_run_id = run_id.to_string();
                blocking
                    .run("cancel owned agent continuation", move |store| {
                        store.transition_run(&cancelled_run_id, TaskRunStatus::Cancelled)?;
                        store.stop_owned_command_cells(&cancelled_run_id)
                    })
                    .await
                    .map_err(|error| ExecError::Other(error.to_string()))?;
                break;
            }
            super::continuation::OwnedContinueOutcome::Shutdown => {
                let paused_run_id = run_id.to_string();
                blocking
                    .run(
                        "pause owned agent continuation for shutdown",
                        move |store| {
                            store
                                .request_pause_with_reason(
                                    &paused_run_id,
                                    RunPauseReason::BootRecovery,
                                    Some("application shutdown interrupted an owned continuation"),
                                )
                                .map(|_| ())
                        },
                    )
                    .await
                    .map_err(|error| ExecError::Other(error.to_string()))?;
                break;
            }
        }
    }

    // 原RunTurn生命周期拥有结算；driver核已经提交的真实结果。
    let final_run_id = run_id.to_string();
    let final_status = blocking
        .run("load agent-driven run outcome", move |store| {
            store
                .get_run(&final_run_id)?
                .map(|run| run.status)
                .ok_or(StoreError::RunNotFound(final_run_id))
        })
        .await
        .map_err(|error| ExecError::Other(error.to_string()))?;

    match final_status {
        TaskRunStatus::Completed => {
            tracing::info!(
                source_id = %source_id,
                fire_id = %fire_id,
                run_id = %run_id,
                "Agent-driven run completed"
            );
            // 后台结果沿原投递/当前结果边界呈现；此处不额外写回召回记忆。
        }
        TaskRunStatus::Interrupted => {
            tracing::warn!(
                source_id = %source_id,
                fire_id = %fire_id,
                run_id = %run_id,
                "Agent-driven run was interrupted with its original owner process"
            );
        }
        TaskRunStatus::Failed => {
            tracing::warn!(
                source_id = %source_id,
                fire_id = %fire_id,
                run_id = %run_id,
                "Agent-driven run failed"
            );
        }
        TaskRunStatus::Cancelled => {
            tracing::info!(
                source_id = %source_id,
                fire_id = %fire_id,
                run_id = %run_id,
                "Agent-driven run cancelled"
            );
        }
        TaskRunStatus::Paused => {
            tracing::info!(
                source_id = %source_id,
                run_id = %run_id,
                "Agent-driven run paused and remains resumable"
            );
        }
        status => {
            return Err(ExecError::Other(format!(
                "run {run_id} did not settle after its owned continuation; read back {}",
                status.as_str()
            )));
        }
    }

    let settled_run_id = run_id.to_string();
    let settled = blocking
        .run("verify agent-driven run settlement", move |store| {
            store
                .get_run(&settled_run_id)?
                .ok_or(StoreError::RunNotFound(settled_run_id))
        })
        .await
        .map_err(|error| ExecError::Other(error.to_string()))?;
    if !matches!(
        settled.status,
        TaskRunStatus::Completed
            | TaskRunStatus::Failed
            | TaskRunStatus::Cancelled
            | TaskRunStatus::Interrupted
            | TaskRunStatus::Paused
    ) {
        return Err(ExecError::Other(format!(
            "run {run_id} did not reach a durable terminal or paused state; read back {}",
            settled.status.as_str()
        )));
    }

    Ok(run_id.to_string())
}

/// Direct observation preserves the typed outcome. The common
/// RunTurn terminal transaction stores the actual result without a Plan.
pub(crate) async fn finalize_direct_agent_observation(
    store: &Arc<TaskRuntimeStore>,
    run_id: &str,
    receipt: &mut TurnReceipt,
    observation: EkoAgentTurnObservation,
    _cancel: &CancellationToken,
) -> Result<(), ExecError> {
    let run = store
        .get_run(run_id)?
        .ok_or_else(|| ExecError::RunNotFound(run_id.to_owned()))?;
    if run.workspace_id != store.active_workspace_id() {
        return Err(ExecError::Other(
            "Run observation belongs to another original scope".into(),
        ));
    }
    // 观察不能改写原typed outcome。实际工具结果由原ToolRepo路径直接保存，
    // 原RunTurn事务随后保存真实结果；展示投影不授予完成资格。
    tracing::debug!(run_id, original_turn=%receipt.turn_id.as_str(), observed_chars=observation.output.chars().count(),
        observed_checks=observation.observed_evidence.len(),observed_artifacts=observation.observed_artifacts.len(),
        mutating_tool_observed=observation.mutating_tool_observed,"captured original Run observation");
    Ok(())
}

pub(crate) async fn drive_existing_cron_run(
    store: Arc<TaskRuntimeStore>,
    primary_agent: crate::agent_handle::AgentHandle,
    run_id: String,
    cron_task_id: &str,
    fire_id: &str,
    prompt: &str,
    parent_cancel: CancellationToken,
) -> Result<String, ExecError> {
    drive_unattended_run(
        store.clone(),
        primary_agent,
        &run_id,
        cron_task_id,
        fire_id,
        prompt,
        parent_cancel,
        None,
    )
    .await?;
    let status_run_id = run_id.clone();
    let status = TaskRuntimeOperation::new(store.clone())
        .run("load cron run outcome", move |store| {
            store
                .get_run(&status_run_id)?
                .map(|run| run.status)
                .ok_or(StoreError::RunNotFound(status_run_id))
        })
        .await
        .map_err(|error| ExecError::Other(error.to_string()))?;
    match status {
        TaskRunStatus::Completed => Ok(run_id),
        TaskRunStatus::Interrupted => Err(ExecError::Other(format!(
            "cron run {run_id} was interrupted with its original owner; keep the occurrence and continue in a new Run"
        ))),
        TaskRunStatus::Failed => Err(ExecError::Other(format!(
            "cron run {run_id} finished with failed status"
        ))),
        TaskRunStatus::Cancelled => {
            Err(ExecError::Other(format!("cron run {run_id} was cancelled")))
        }
        TaskRunStatus::Paused => Err(ExecError::Other(format!(
            "cron run {run_id} paused and requires attention"
        ))),
        other => Err(ExecError::Other(format!(
            "cron run {run_id} ended in non-terminal status {}",
            other.as_str()
        ))),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "the existing cron handoff binds admission, execution policy and captured host"
)]
pub(crate) async fn drive_existing_cron_run_with_runtime(
    store: Arc<TaskRuntimeStore>,
    primary_agent: crate::agent_handle::AgentHandle,
    run_id: String,
    cron_task_id: &str,
    fire_id: &str,
    prompt: &str,
    parent_cancel: CancellationToken,
    original: Arc<crate::state::ScopedChatRuntime>,
) -> Result<String, ExecError> {
    let bound = original
        .task_runtime()
        .ok_or_else(|| ExecError::Other("cron runtime has no original TaskStore".into()))?;
    let actual = store
        .sqlite_database()
        .ok_or_else(|| ExecError::Other("cron TaskStore has no physical database owner".into()))?;
    let runtime_database = original.business_database();
    if !bound
        .sqlite_database()
        .is_some_and(|database| actual.same_owner(&database))
        || !actual.same_owner(&runtime_database)
        || store.active_workspace_id() != original.execution_scope().workspace_id()
    {
        return Err(ExecError::Other(
            "cron TaskStore differs from its captured runtime owner".into(),
        ));
    }
    let trace = original.trace_store();
    let artifacts = original.artifact_config();
    original
        .tool_executions()
        .register_artifact_config(artifacts.clone());
    primary_agent
        .write(move |agent| {
            agent.set_run_store(trace);
            agent.set_tool_output_artifacts(Some(artifacts));
        })
        .await;
    drive_agent_run_with_resources(
        store.clone(),
        primary_agent,
        &run_id,
        cron_task_id,
        fire_id,
        prompt,
        parent_cancel,
        None,
        Some(original.workspace_io_invocation()),
        vec![echo_agent::tools::InvocationResourceGuard::new(
            original.clone(),
        )],
        Some(original),
        None,
    )
    .await?;
    let original_run = run_id.clone();
    let status = TaskRuntimeOperation::new(store)
        .run("read owned cron terminal", move |store| {
            store
                .get_run(&original_run)?
                .map(|run| run.status)
                .ok_or(StoreError::RunNotFound(original_run))
        })
        .await
        .map_err(ExecError::from)?;
    if status != TaskRunStatus::Completed {
        return Err(ExecError::Other(format!(
            "cron run {run_id} ended in {}",
            status.as_str()
        )));
    }
    Ok(run_id)
}

// 原主 Agent 工具 trace 边界；子调用继续走原 SubagentEventBus。
fn exec_trace_sink_to_core(trace_sink: Option<ExecSink>) -> Option<echo_agent::tools::TraceSinkFn> {
    trace_sink.map(|sink| {
        Arc::new(move |value: serde_json::Value| {
            if let Ok(event) = serde_json::from_value::<ExecEvent>(value) {
                sink(event);
            }
        }) as echo_agent::tools::TraceSinkFn
    })
}
