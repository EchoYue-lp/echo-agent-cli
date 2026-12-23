// 原Run观察/内容接纳与操作监督owner；应用不再包含DAG adapter。
#[derive(Clone)]
struct EkoAgentTurnContext {
    workspace_id: String,
    conversation_id: String,
    run_id: String,
    execution_id: Option<String>,
    agent_role: Option<String>,
}

impl EkoAgentTurnContext {
    fn run(run: &TaskRun) -> Self {
        Self {
            workspace_id: run.workspace_id.clone(),
            conversation_id: run.conversation_id.clone(),
            run_id: run.run_id.clone(),
            execution_id: None,
            agent_role: None,
        }
    }

    fn event(&self, kind: RuntimeEventKind, payload: serde_json::Value) -> ExecEvent {
        let mut event = ExecEvent::run(
            self.workspace_id.clone(),
            self.conversation_id.clone(),
            self.run_id.clone(),
            kind,
            payload,
        );
        event.execution_id = self.execution_id.clone();
        if let Some(role) = self.agent_role.as_ref() {
            event.with_agent(role.clone())
        } else {
            event
        }
    }
}

#[derive(Clone)]
struct RunTurnPersistence {
    blocking: TaskRuntimeOperation,
    turn_id: String,
    workspace_id: String,
    session: Option<crate::chat_event_log::ChatJournalSession>,
}

impl RunTurnPersistence {
    fn bind_session(
        blocking: TaskRuntimeOperation,
        log: Arc<crate::chat_event_log::ChatEventLog>,
        workspace: String,
        conversation: String,
        turn: String,
        captured: (
            NativeAgentSource,
            Vec<echo_agent::tools::InvocationResourceGuard>,
            CancellationToken,
        ),
    ) -> crate::chat_event_log::ChatJournalSession {
        let (native_source, guards, cancel) = captured;
        // The same Echo database already retains the primary's original chat
        // publication. TaskRuntime still owns final results and child facts.
        let chat_owns_primary_fragments =
            matches!(&native_source, NativeAgentSource::Primary { .. })
                && log.sqlite_database().ok().is_some_and(|chat_database| {
                    chat_database
                        .uses_application_schema(&crate::state::transcript::TRANSCRIPT_FORMAT)
                        && blocking
                            .store
                            .sqlite_database()
                            .is_some_and(|database| database.same_owner(&chat_database))
                });
        let admission = blocking
            .reserve_settlement("owned native batch session")
            .map(Arc::new)
            .map_err(|error| error.to_string());
        let observer: crate::chat_event_log::ChatJournalBatchObserver = Arc::new(move |events| {
            let blocking = blocking.clone();
            let native_source = native_source.clone();
            let admission = admission.clone();
            Box::pin(async move {
                let admission = admission.map_err(echo_agent::error::ReactError::Other)?;
                let run_id = blocking.store.clone();
                let mut records = Vec::new();
                for event in events {
                    let crate::chat_driver::ChatDriverEvent::Agent(envelope) = event else {
                        continue;
                    };
                    if chat_owns_primary_fragments
                        && envelope.execution_id.is_some()
                        && matches!(&envelope.payload, AgentEvent::AssistantMessage { block } if !block.complete)
                    {
                        continue;
                    }
                    if !matches!(
                        &envelope.payload,
                        AgentEvent::AssistantMessage { .. }
                            | AgentEvent::ExecutionStatus(_)
                            | AgentEvent::FinalAnswer(_)
                            | AgentEvent::Cancelled
                            | AgentEvent::Error { .. }
                            | AgentEvent::TranscriptProjectionSettlement(_)
                    ) {
                        continue;
                    }
                    let run = envelope
                        .run_id
                        .as_ref()
                        .ok_or_else(|| {
                            echo_agent::error::ReactError::Other(
                                "native original run is missing".into(),
                            )
                        })?
                        .to_string();
                    let execution = envelope.execution_id.as_ref().map(ToString::to_string);
                    let timestamp = envelope.timestamp;
                    let payload = serde_json::json!({"kind":"native_agent_event","execution_id":execution,"agent":serde_json::Value::Null,"agent_envelope":envelope});
                    records.push(super::business_tables::records::RuntimeJournalEvent::new(
                        run,
                        execution,
                        RuntimeEventKind::Note,
                        payload,
                        timestamp,
                    ));
                }
                if let Some(first) = records.first() {
                    let run = first.run_id().to_string();
                    let supervisor = Arc::as_ptr(&blocking.supervisor) as usize;
                    if !Arc::ptr_eq(&admission.receipt.supervisor, &blocking.supervisor) {
                        return Err(echo_agent::error::ReactError::Other(
                            "native batch reservation belongs to another owner".into(),
                        ));
                    }
                    CURRENT_TASK_RUNTIME_OPERATION_SUPERVISOR
                        .scope(
                            supervisor,
                            blocking.run("commit original native Agent fact batch", move |_| {
                                run_id.record_native_agent_batch_for(&run, &native_source, records)
                            }),
                        )
                        .await?;
                }
                Ok(())
            })
        });
        crate::chat_event_log::bind_owned_run_chat_session_with_observer(
            log,
            workspace,
            conversation,
            turn,
            guards,
            cancel,
            observer,
        )
    }

    async fn publish(
        &self,
        event: crate::chat_driver::ChatDriverEvent,
    ) -> echo_agent::error::Result<()> {
        // 最小 embedding 可明确没有产品 publication owner；真实 App 从原绑定取得同一 Arc。
        let Some(session) = self.session.as_ref() else {
            return Ok(());
        };
        session.on_event(event).await.map(|_| ())
    }

    async fn flush(&self) -> echo_agent::error::Result<()> {
        if let Some(session) = self.session.as_ref() {
            session.flush().await?;
        }
        Ok(())
    }

    async fn close(&self) -> echo_agent::error::Result<()> {
        if let Some(session) = self.session.as_ref() {
            session.close().await?;
        }
        Ok(())
    }

    async fn publish_terminal(&self, receipt: &TurnReceipt) -> echo_agent::error::Result<()> {
        if receipt.turn_id.as_str() != self.turn_id {
            return Err(echo_agent::error::ReactError::Other(
                "owned RunTurn publication receipt changed turn".into(),
            ));
        }
        // 仅在调用者已持久化本原 RunTurn terminal 后发布产品状态；不创建 Frame 状态。
        let status = match &receipt.outcome {
            TurnOutcome::Completed => "completed",
            TurnOutcome::Cancelled => "cancelled",
            TurnOutcome::Failed(_) => "failed",
        };
        self.publish(crate::chat_driver::ChatDriverEvent::TurnStatus {
            status: status.to_string(),
        })
        .await
    }
}

#[derive(Default)]
struct EkoAgentTurnState {
    closed: bool,
    output: String,
    // 同一原事件索引也去重用量，但用量不能解锁native正文/终态发布门槛。
    native_event_ids: HashMap<String, (String, bool)>,
    pending_verification: HashMap<String, String>,
    pending_file_access: HashMap<String, (String, serde_json::Value)>,
    observed_evidence: Vec<echo_agent::subagent::SubagentEvidence>,
    observed_artifacts: Vec<echo_agent::subagent::SubagentArtifact>,
    mutating_tool_observed: bool,
}

pub(crate) struct EkoAgentTurnObservation {
    output: String,
    observed_evidence: Vec<echo_agent::subagent::SubagentEvidence>,
    observed_artifacts: Vec<echo_agent::subagent::SubagentArtifact>,
    mutating_tool_observed: bool,
}

/// The sole EKO integration below [`AgentTurnDriver`] for TaskRuntime-owned
/// turns.
///
/// Framework code owns stream startup, envelope sequencing, exact terminal
/// detection, typed failures, cancellation, and provider-reported receipt
/// accounting. This sink owns only EKO product projection and persistence:
/// `ExecEvent`, exact event-id usage, tool boundaries, evidence, and artifacts.
pub(crate) struct EkoAgentTurnSink {
    context: EkoAgentTurnContext,
    trace_sink: Option<ExecSink>,
    run_turn: Option<RunTurnPersistence>,
    tool_projection: Option<Arc<crate::tool_execution_projection::ToolExecutionProjector>>,
    _tool_projection_owner: Option<crate::tool_execution_projection::ToolProjectionOwner>,
    native_source: NativeAgentSource,
    native_identity: echo_agent::agent::EventIdentity,
    mutating_tools: HashSet<String>,
    state: std::sync::Mutex<EkoAgentTurnState>,
}

impl EkoAgentTurnSink {
    /// Reuse the real evidence collector without a second persistence path.
    /// The foreground sink alone keeps usage, trace and terminal authority.
    pub(crate) fn observe_chat(
        run: &TaskRun,
        mutating_tools: HashSet<String>,
        store: Arc<TaskRuntimeStore>,
        identity: &echo_agent::agent::EventIdentity,
    ) -> Result<Self, StoreError> {
        let native_source = store.bind_native_primary_source(&run.run_id, identity)?;
        Ok(Self {
            context: EkoAgentTurnContext::run(run),
            trace_sink: None,
            run_turn: None,
            tool_projection: None,
            _tool_projection_owner: None,
            native_source,
            native_identity: identity.clone(),
            mutating_tools,
            state: std::sync::Mutex::new(EkoAgentTurnState::default()),
        })
    }

    #[cfg(test)]
    fn for_run(
        run: &TaskRun,
        identity: &echo_agent::agent::EventIdentity,
        blocking: TaskRuntimeOperation,
        mutating_tools: HashSet<String>,
        trace_sink: Option<ExecSink>,
    ) -> Result<Self, StoreError> {
        let native_source = blocking
            .store
            .bind_native_primary_source(&run.run_id, identity)?;
        Ok(Self::for_run_scoped(
            run,
            identity.turn_id.as_str(),
            blocking,
            mutating_tools,
            trace_sink,
            (None, None, CancellationToken::new(), Vec::new()),
            (native_source, identity.clone()),
        ))
    }

    fn for_run_scoped(
        run: &TaskRun,
        turn_id: &str,
        blocking: TaskRuntimeOperation,
        mutating_tools: HashSet<String>,
        trace_sink: Option<ExecSink>,
        captured: (
            Option<Arc<crate::state::ScopedChatRuntime>>,
            Option<crate::tool_execution_projection::ToolProjectionOwner>,
            CancellationToken,
            Vec<echo_agent::tools::InvocationResourceGuard>,
        ),
        native: (NativeAgentSource, echo_agent::agent::EventIdentity),
    ) -> Self {
        let (original, projection_owner, cancel, mut guards) = captured;
        let (native_source, native_identity) = native;
        let tool_projection = projection_owner.as_ref().map(|owner| {
            Arc::new(
                crate::tool_execution_projection::ToolExecutionProjector::new(
                    owner.repository.clone(),
                    owner.task_runtime.clone(),
                ),
            )
        });
        let log = projection_owner
            .as_ref()
            .map(|owner| owner.chat_events.clone())
            .or_else(|| original.as_ref().map(|runtime| runtime.chat_events()))
            .or_else(|| blocking.store.original_chat_event_log());
        if let Some(original) = original {
            guards.push(echo_agent::tools::InvocationResourceGuard::new(original));
        }
        guards.push(echo_agent::tools::InvocationResourceGuard::new(
            blocking.store.clone(),
        ));
        let session = log.map(|log| {
            RunTurnPersistence::bind_session(
                blocking.clone(),
                log,
                run.workspace_id.clone(),
                run.conversation_id.clone(),
                turn_id.to_string(),
                (native_source.clone(), guards, cancel),
            )
        });
        let mut context = EkoAgentTurnContext::run(run);
        // 原driver将此RunTurn身份同时作为Frame execution_id传入。
        context.execution_id = match &native_source {
            NativeAgentSource::Primary {
                driver_execution_id,
                ..
            } => driver_execution_id.clone(),
            NativeAgentSource::Invocation { execution_id, .. } => Some(execution_id.clone()),
        };
        Self {
            context,
            trace_sink,
            run_turn: Some(RunTurnPersistence {
                session,
                blocking: blocking.clone(),
                turn_id: turn_id.to_string(),
                workspace_id: run.workspace_id.clone(),
            }),
            tool_projection,
            _tool_projection_owner: projection_owner,
            native_source,
            native_identity,
            mutating_tools,
            state: std::sync::Mutex::new(EkoAgentTurnState::default()),
        }
    }

    fn emit(&self, kind: RuntimeEventKind, payload: serde_json::Value) {
        emit_exec(self.trace_sink.as_ref(), self.context.event(kind, payload));
    }

    pub(crate) fn finish(&self, final_answer: Option<&str>) -> EkoAgentTurnObservation {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.closed = true;
        if let Some(final_answer) = final_answer.filter(|answer| !answer.is_empty()) {
            state.output = final_answer.to_string();
        }
        EkoAgentTurnObservation {
            output: std::mem::take(&mut state.output),
            observed_evidence: std::mem::take(&mut state.observed_evidence),
            observed_artifacts: std::mem::take(&mut state.observed_artifacts),
            mutating_tool_observed: state.mutating_tool_observed,
        }
    }

    fn persistence_error(
        operation: &str,
        error: impl std::fmt::Display,
    ) -> echo_agent::error::ReactError {
        echo_agent::error::ReactError::Other(format!("{operation}: {error}"))
    }
}

#[async_trait::async_trait]
impl EventSink for EkoAgentTurnSink {
    async fn on_event(
        &self,
        envelope: echo_agent::agent::EventEnvelope,
    ) -> echo_agent::error::Result<SinkControl> {
        // 原stream可以因reader重建而改变；owner坐标只认接纳时捕获的值。
        if envelope.run_id != self.native_identity.run_id
            || envelope.conversation_id != self.native_identity.conversation_id
            || envelope.turn_id != self.native_identity.turn_id
            || envelope.message_id != self.native_identity.message_id
            || envelope.execution_id != self.native_identity.execution_id
        {
            return Err(echo_agent::error::ReactError::Other(
                "Agent envelope differs from its captured original producer identity".into(),
            ));
        }
        if self
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .closed
        {
            return Err(echo_agent::error::ReactError::Other(
                "owned EKO event sink is already closed".into(),
            ));
        }
        if let Some(failure) = self
            .run_turn
            .as_ref()
            .and_then(|owner| owner.session.as_ref())
            .and_then(|session| session.failure())
        {
            return Err(echo_agent::error::ReactError::Other(failure.message));
        }
        let source_event_id = envelope.event_id.to_string();
        let native_started = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .native_event_ids
            .values()
            .any(|(_, publication)| *publication);
        let usage_event = matches!(&envelope.payload, AgentEvent::LlmUsage { .. });
        let mut confirmed_usage_hash = None;
        let usage_source = serde_json::json!({
            "workspace_id": self.context.workspace_id,
            "conversation_id": envelope.conversation_id.as_ref().map(ToString::to_string),
            "root_turn_id": self.run_turn.as_ref().map(|owner| owner.turn_id.as_str()),
            "turn_id": envelope.turn_id.as_str(),
            "execution_id": envelope.execution_id.as_ref().map(ToString::to_string),
            "message_id": envelope.message_id.as_ref().map(ToString::to_string),
            "event_id": source_event_id,
        });
        let native_publication = matches!(
            &envelope.payload,
            AgentEvent::AssistantMessage { .. } | AgentEvent::ExecutionStatus(_)
        ) || (native_started
            && matches!(
                &envelope.payload,
                AgentEvent::FinalAnswer(_)
                    | AgentEvent::Cancelled
                    | AgentEvent::Error { .. }
                    // 保存事实沿同一个owner的journal发布；不能用它补造执行头。
                    | AgentEvent::TranscriptProjectionSettlement(_)
            ));
        if native_publication || usage_event {
            if envelope
                .run_id
                .as_ref()
                .is_none_or(|id| id.as_str() != self.context.run_id)
                || envelope
                    .conversation_id
                    .as_ref()
                    .is_none_or(|id| id.as_str() != self.context.conversation_id)
                || self.context.execution_id.as_ref().is_some_and(|expected| {
                    envelope
                        .execution_id
                        .as_ref()
                        .is_none_or(|id| id.as_str() != expected)
                })
                || self
                    .run_turn
                    .as_ref()
                    .is_some_and(|owner| envelope.turn_id.as_str() != owner.turn_id)
            {
                return Err(echo_agent::error::ReactError::Other(
                    "native task envelope does not match its original execution owner".into(),
                ));
            }
            let source_hash = format!(
                "{:x}",
                <sha2::Sha256 as sha2::Digest>::digest(serde_json::to_vec(&envelope).map_err(
                    |error| Self::persistence_error("canonical envelope encoding failed", error)
                )?)
            );
            if let Some(previous) = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .native_event_ids
                .get(&source_event_id)
            {
                if previous.0 == source_hash {
                    return Ok(SinkControl::Continue);
                }
                return Err(echo_agent::error::ReactError::Other(
                    "native event identity has conflicting canonical content".into(),
                ));
            }
            // 原 Frame envelope 是 source 身份权威；Run 级 context 不伪造 execution。
            let source_execution_id = envelope.execution_id.as_ref().map(ToString::to_string);
            let payload = serde_json::json!({
                "kind": "native_agent_event", "execution_id": source_execution_id,
                "agent": self.context.agent_role, "agent_envelope": envelope,
            });
            // Persist in the existing TaskRuntime journal before the original
            // live observer. This is an observation, never a task transition.
            let persistence = self.run_turn.as_ref().map(|owner| &owner.blocking);
            if native_publication
                && self
                    .run_turn
                    .as_ref()
                    .is_none_or(|owner| owner.session.is_none())
                && let Some(blocking) = persistence
            {
                let run_id = self.context.run_id.clone();
                let source = self.native_source.clone();
                let persisted = payload.clone();
                blocking
                    .run("persist native Agent envelope observation", move |store| {
                        store.record_native_agent_event_for(&run_id, &source, persisted)
                    })
                    .await
                    .map_err(|error| {
                        Self::persistence_error("native Agent envelope persistence failed", error)
                    })?;
            }
            let mut journal_confirmed = true;
            if let Some(owner) = self.run_turn.as_ref() {
                // 用量只是观察，可以保留缺execution的未知；不能借它补造执行头。
                if source_execution_id.is_some() || usage_event {
                    let result = owner
                        .publish(crate::chat_driver::ChatDriverEvent::Agent(Box::new(
                            envelope.clone(),
                        )))
                        .await;
                    if usage_event {
                        // 观测写入失败只留下覆盖缺口，不能替换原provider错误或改变运行结果。
                        if result.is_err() {
                            tracing::warn!(event_id=%source_event_id,"Owned Run用量原日志尚未确认，原执行路径保持");
                            journal_confirmed = false;
                        }
                    } else {
                        result?;
                    }
                }
            }
            if native_publication {
                self.emit(RuntimeEventKind::Note, payload);
            }
            if journal_confirmed {
                if usage_event {
                    // 原费用Store还可能失败；整个处理成功前不能让同event重试早退。
                    confirmed_usage_hash = Some(source_hash);
                } else {
                    self.state
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .native_event_ids
                        .insert(source_event_id.clone(), (source_hash, native_publication));
                }
            }
        }
        if let Some(owner) = self.run_turn.as_ref()
            && matches!(
                &envelope.payload,
                AgentEvent::ToolCall { .. }
                    | AgentEvent::ToolResult { .. }
                    | AgentEvent::ToolStream { .. }
            )
        {
            // The original ToolCall is a session barrier before the tool
            // can run or invoke its synchronous execution trace callback.
            owner
                .publish(crate::chat_driver::ChatDriverEvent::Agent(Box::new(
                    envelope.clone(),
                )))
                .await?;
            if let Some(projector) = self.tool_projection.clone() {
                let source = envelope.clone();
                let workspace = owner.workspace_id.clone();
                if let Err(error) = owner
                    .blocking
                    .run_owned("observe original primary run tool detail", move || {
                        projector
                            .project_agent_envelope(&workspace, &source)
                            .map(|_| ())
                            .map_err(|error| StoreError::InvalidPlan(error.to_string()))
                    })
                    .await
                {
                    // 工具明细是已保存工具结果的次要观察。投影读失败只记生命周期
                    // 债务，不把已发布的工具事件变成 Turn 的失败原因（原执行结果
                    // 和 save_terminal_result 的写失败分别由自己的 owner 结算）。
                    tracing::warn!(%error, "primary run tool detail observation failed");
                    owner
                        .blocking
                        .record_lifecycle_debt("observe original primary run tool detail", &error);
                }
            }
            owner.flush().await?;
        }
        match envelope.payload {
            AgentEvent::LlmUsage {
                model,
                prompt_tokens,
                completion_tokens,
                total_tokens,
                cached_prompt_tokens,
                cache_creation_prompt_tokens,
                usage_reported,
                observation,
            } => {
                if usage_reported && let Some(run_turn) = self.run_turn.as_ref() {
                    let run_id = self.context.run_id.clone();
                    let turn_id = run_turn.turn_id.clone();
                    let input_tokens = u64::try_from(prompt_tokens).unwrap_or(u64::MAX);
                    let output_tokens = u64::try_from(completion_tokens).unwrap_or(u64::MAX);
                    let usage_event_id = source_event_id.clone();
                    run_turn
                        .blocking
                        .run("persist primary RunTurn usage", move |store| {
                            store
                                .account_run_turn_usage(
                                    &run_id,
                                    &turn_id,
                                    &usage_event_id,
                                    input_tokens,
                                    output_tokens,
                                )
                                .map(|_| ())
                        })
                        .await
                        .map_err(|error| {
                            Self::persistence_error(
                                "failed to persist primary RunTurn usage",
                                error,
                            )
                        })?;
                }
                self.emit(
                    RuntimeEventKind::Usage,
                    serde_json::json!({
                        "model": model,
                        "prompt_tokens": prompt_tokens,
                        "completion_tokens": completion_tokens,
                        "total_tokens": total_tokens,
                        "cached_prompt_tokens": cached_prompt_tokens,
                        "cache_creation_prompt_tokens": cache_creation_prompt_tokens,
                        "usage_reported": usage_reported,
                        "observation": observation,
                        "usage_event_id": source_event_id,
                        "usage_source": usage_source,
                    }),
                );
                if let Some(source_hash) = confirmed_usage_hash {
                    self.state
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .native_event_ids
                        .insert(source_event_id.clone(), (source_hash, false));
                }
            }
            AgentEvent::ToolCall {
                call_id,
                invocation,
            } => {
                // physical GoalStart 由原 before_effect 同事务准入写入；
                // 流事件只观察，入队或缓存返回不能创造新的物理执行来源。
                let name = invocation.name.clone();
                let args = invocation.args.clone();
                {
                    let mut state = self
                        .state
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    state.mutating_tool_observed |= self.mutating_tools.contains(&name);
                    if let Some(check) = verification_check_from_agent_tool(&name, &args) {
                        state.pending_verification.insert(call_id.clone(), check);
                    }
                    if file_access_from_agent_tool(&name, &args).is_some() {
                        state
                            .pending_file_access
                            .insert(call_id.clone(), (name.clone(), args.clone()));
                    }
                }
                self.emit(
                    RuntimeEventKind::ToolStarted,
                    serde_json::json!({
                        "call_id": call_id,
                        "invocation": invocation,
                    }),
                );
            }
            AgentEvent::ToolResult {
                call_id,
                name,
                result,
            } => {
                let result_text = if result.success {
                    result.output.clone()
                } else {
                    result
                        .error
                        .clone()
                        .unwrap_or_else(|| result.output.clone())
                };
                {
                    let mut state = self
                        .state
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if let Some(check) = state.pending_verification.remove(&call_id) {
                        state
                            .observed_evidence
                            .push(echo_agent::subagent::SubagentEvidence {
                                kind: "verification".to_string(),
                                subject: check,
                                outcome: Some(if result.success {
                                    "passed".to_string()
                                } else {
                                    "failed".to_string()
                                }),
                                details: result_text.chars().take(500).collect(),
                                source: echo_agent::subagent::SubagentEvidenceSource::Observed,
                                attributes: serde_json::Value::Null,
                            });
                    }
                    if result.success
                        && let Some((tool_name, args)) = state.pending_file_access.remove(&call_id)
                    {
                        state
                            .observed_evidence
                            .push(echo_agent::subagent::SubagentEvidence {
                                kind: "tool_result".to_string(),
                                subject: tool_name,
                                outcome: Some("succeeded".to_string()),
                                details: String::new(),
                                source: echo_agent::subagent::SubagentEvidenceSource::Observed,
                                attributes: serde_json::json!({ "args": args }),
                            });
                    } else {
                        state.pending_file_access.remove(&call_id);
                    }
                    if let Some(artifact) = result.artifact.as_ref() {
                        state
                            .observed_artifacts
                            .push(echo_agent::subagent::SubagentArtifact {
                                path: artifact.path.to_string_lossy().to_string(),
                                kind: "tool_log".to_string(),
                                bytes: Some(artifact.artifact_bytes),
                                sha256: Some(artifact.sha256.clone()),
                                producer_execution_id: self.context.execution_id.clone(),
                                available: true,
                            });
                    }
                }
                self.emit(
                    RuntimeEventKind::ToolCompleted,
                    serde_json::json!({
                        "call_id": call_id,
                        "name": name,
                        "result": result,
                    }),
                );
            }
            AgentEvent::ToolStream {
                call_id,
                name,
                event,
            } => {
                let payload = match event {
                    echo_agent::tools::ToolStreamEvent::Progress { message, percent } => {
                        serde_json::json!({
                            "call_id": call_id,
                            "name": name,
                            "message": message,
                            "percent": percent,
                        })
                    }
                    echo_agent::tools::ToolStreamEvent::Output { channel, chunk } => {
                        serde_json::json!({
                            "call_id": call_id,
                            "name": name,
                            "channel": match channel {
                                echo_agent::tools::ToolOutputChannel::Stdout => "stdout",
                                echo_agent::tools::ToolOutputChannel::Stderr => "stderr",
                                echo_agent::tools::ToolOutputChannel::Log => "log",
                            },
                            "chunk": chunk,
                        })
                    }
                    echo_agent::tools::ToolStreamEvent::Complete(_) => {
                        return Ok(SinkControl::Continue);
                    }
                };
                self.emit(RuntimeEventKind::ToolOutput, payload);
            }
            AgentEvent::FinalAnswer(answer) => {
                if !answer.is_empty() {
                    self.state
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .output = answer;
                }
            }
            AgentEvent::Cancelled | AgentEvent::Error { .. } => {}
            _ => {}
        }
        Ok(SinkControl::Continue)
    }
}

#[derive(Clone)]
pub struct TaskRuntimeOperation {
    store: Arc<TaskRuntimeStore>,
    supervisor: Arc<TaskRuntimeOperationSupervisor>,
}

const PROCESS_TASK_RUNTIME_FILE_IO_LIMIT: usize = 8;
static PROCESS_TASK_RUNTIME_FILE_IO: std::sync::LazyLock<Arc<Semaphore>> =
    std::sync::LazyLock::new(|| Arc::new(Semaphore::new(PROCESS_TASK_RUNTIME_FILE_IO_LIMIT)));
tokio::task_local! {
    static CURRENT_TASK_RUNTIME_OPERATION_SUPERVISOR: usize;
}

#[derive(Default)]
struct TaskRuntimeOperationState {
    accepting: bool,
    active: usize,
    orphan_failures: Vec<String>,
}

/// Store-owned authority for every accepted async or blocking TaskRuntime
/// operation. Callers only await receipts; dropping a caller never owns or
/// aborts the operation itself.
pub(crate) struct TaskRuntimeOperationSupervisor {
    state: std::sync::Mutex<TaskRuntimeOperationState>,
    idle: tokio::sync::Notify,
}

struct TaskRuntimeOperationReceipt {
    supervisor: Arc<TaskRuntimeOperationSupervisor>,
}

pub(crate) struct TaskRuntimeSettlementReservation {
    receipt: TaskRuntimeOperationReceipt,
}

impl Drop for TaskRuntimeOperationReceipt {
    fn drop(&mut self) {
        if let Ok(mut state) = self.supervisor.state.lock() {
            state.active = state.active.saturating_sub(1);
            if state.active == 0 {
                self.supervisor.idle.notify_waiters();
            }
        }
    }
}

impl TaskRuntimeOperationSupervisor {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            state: std::sync::Mutex::new(TaskRuntimeOperationState {
                accepting: true,
                ..TaskRuntimeOperationState::default()
            }),
            idle: tokio::sync::Notify::new(),
        })
    }

    fn is_nested_operation(self: &Arc<Self>) -> bool {
        let identity = Arc::as_ptr(self) as usize;
        CURRENT_TASK_RUNTIME_OPERATION_SUPERVISOR
            .try_with(|id| *id == identity)
            .unwrap_or(false)
    }

    fn register(
        self: &Arc<Self>,
        operation: &'static str,
    ) -> Result<TaskRuntimeOperationReceipt, StoreError> {
        let nested = self.is_nested_operation();
        let mut state = self.state.lock().map_err(|_| StoreError::LockPoisoned)?;
        if !state.accepting && !nested {
            return Err(StoreError::InvalidPlan(format!(
                "TaskRuntime operation admission is closed during {operation}"
            )));
        }
        state.active = state.active.checked_add(1).ok_or_else(|| {
            StoreError::InvalidPlan("TaskRuntime operation capacity exhausted".to_string())
        })?;
        drop(state);
        Ok(TaskRuntimeOperationReceipt {
            supervisor: Arc::clone(self),
        })
    }

    pub(crate) fn begin_shutdown(&self) -> Result<(), String> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| "TaskRuntime operation supervisor lock is poisoned".to_string())?;
        state.accepting = false;
        Ok(())
    }

    pub(crate) fn active_count(&self) -> usize {
        self.state
            .lock()
            .map(|state| state.active)
            .unwrap_or(usize::MAX)
    }

    pub(crate) async fn join(&self) -> Result<(), String> {
        loop {
            let notified = self.idle.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let failures = {
                let mut state = self
                    .state
                    .lock()
                    .map_err(|_| "TaskRuntime operation supervisor lock is poisoned".to_string())?;
                if state.active == 0 {
                    Some(std::mem::take(&mut state.orphan_failures))
                } else {
                    None
                }
            };
            if let Some(failures) = failures {
                return if failures.is_empty() {
                    Ok(())
                } else {
                    Err(failures.join("; "))
                };
            }
            notified.await;
        }
    }

    fn record_orphan_failure(&self, operation: &'static str, error: &StoreError) {
        if let Ok(mut state) = self.state.lock() {
            state.orphan_failures.push(format!("{operation}: {error}"));
        }
    }
}

impl TaskRuntimeOperation {
    fn project_working_dir(&self) -> Option<std::path::PathBuf> {
        self.store.project_working_dir()
    }

    fn project_environment(&self) -> Option<super::store::ProjectExecutionEnvironment> {
        self.store.project_environment()
    }
    pub fn new(store: Arc<TaskRuntimeStore>) -> Self {
        let supervisor = store.operation_supervisor();
        Self { store, supervisor }
    }

    pub async fn run<T, F>(
        &self,
        operation: &'static str,
        function: F,
    ) -> echo_agent::error::Result<T>
    where
        T: Send + 'static,
        F: FnOnce(Arc<TaskRuntimeStore>) -> Result<T, StoreError> + Send + 'static,
    {
        self.run_store(operation, function).await.map_err(|error| {
            echo_agent::error::ReactError::Other(format!(
                "TaskRuntime blocking operation {operation} failed: {error}"
            ))
        })
    }

    pub async fn run_store<T, F>(
        &self,
        operation: &'static str,
        function: F,
    ) -> Result<T, StoreError>
    where
        T: Send + 'static,
        F: FnOnce(Arc<TaskRuntimeStore>) -> Result<T, StoreError> + Send + 'static,
    {
        let store = self.store.clone();
        self.run_owned(operation, move || function(store)).await
    }

    pub async fn run_owned<T, F>(
        &self,
        operation: &'static str,
        function: F,
    ) -> Result<T, StoreError>
    where
        T: Send + 'static,
        F: FnOnce() -> Result<T, StoreError> + Send + 'static,
    {
        let permit = PROCESS_TASK_RUNTIME_FILE_IO
            .clone()
            .acquire_owned()
            .await
            .map_err(|error| {
                StoreError::InvalidPlan(format!(
                    "TaskRuntime operation closed during {operation}: {error}"
                ))
            })?;
        let receipt = self.supervisor.register(operation)?;
        let supervisor = Arc::clone(&self.supervisor);
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let execution = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            function()
        });
        tokio::spawn(async move {
            let _receipt = receipt;
            let result = match execution.await {
                Ok(result) => result,
                Err(error) => Err(StoreError::InvalidPlan(format!(
                    "TaskRuntime blocking operation {operation} failed to join: {error}"
                ))),
            };
            if let Err(orphaned) = sender.send(result)
                && let Err(error) = orphaned
            {
                supervisor.record_orphan_failure(operation, &error);
            }
        });
        receiver.await.map_err(|_| {
            StoreError::InvalidPlan(format!(
                "TaskRuntime blocking operation {operation} ended without a receipt"
            ))
        })?
    }

    /// Run a multi-stage async command under store ownership. Nested blocking
    /// settlements retain admission after phase-one shutdown so an accepted
    /// command can always publish its terminal fact.
    pub async fn run_async_owned<T, F>(
        &self,
        operation: &'static str,
        future: F,
    ) -> Result<T, StoreError>
    where
        T: Send + 'static,
        F: std::future::Future<Output = Result<T, StoreError>> + Send + 'static,
    {
        let receipt = self.supervisor.register(operation)?;
        let receiver = self.spawn_async_with_receipt(operation, receipt, future);
        receiver.await.map_err(|_| {
            StoreError::InvalidPlan(format!(
                "TaskRuntime async operation {operation} ended without a receipt"
            ))
        })?
    }

    pub(crate) fn reserve_settlement(
        &self,
        operation: &'static str,
    ) -> Result<TaskRuntimeSettlementReservation, StoreError> {
        self.supervisor
            .register(operation)
            .map(|receipt| TaskRuntimeSettlementReservation { receipt })
    }

    pub(crate) fn record_lifecycle_debt(&self, operation: &'static str, error: &StoreError) {
        self.supervisor.record_orphan_failure(operation, error);
    }

    pub(crate) fn spawn_reserved_settlement<T, F>(
        &self,
        operation: &'static str,
        reservation: TaskRuntimeSettlementReservation,
        future: F,
    ) -> tokio::sync::oneshot::Receiver<Result<T, StoreError>>
    where
        T: Send + 'static,
        F: std::future::Future<Output = Result<T, StoreError>> + Send + 'static,
    {
        self.spawn_async_with_receipt(operation, reservation.receipt, future)
    }

    fn spawn_async_with_receipt<T, F>(
        &self,
        operation: &'static str,
        receipt: TaskRuntimeOperationReceipt,
        future: F,
    ) -> tokio::sync::oneshot::Receiver<Result<T, StoreError>>
    where
        T: Send + 'static,
        F: std::future::Future<Output = Result<T, StoreError>> + Send + 'static,
    {
        let supervisor = Arc::clone(&self.supervisor);
        let supervisor_id = Arc::as_ptr(&self.supervisor) as usize;
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let execution =
            tokio::spawn(CURRENT_TASK_RUNTIME_OPERATION_SUPERVISOR.scope(supervisor_id, future));
        tokio::spawn(async move {
            let _receipt = receipt;
            let result = match execution.await {
                Ok(result) => result,
                Err(error) => Err(StoreError::InvalidPlan(format!(
                    "TaskRuntime async operation {operation} failed to join: {error}"
                ))),
            };
            if let Err(orphaned) = sender.send(result)
                && let Err(error) = orphaned
            {
                supervisor.record_orphan_failure(operation, &error);
            }
        });
        receiver
    }
}

pub(crate) fn tool_call_may_mutate_workspace(
    agent: &echo_agent::agent::ReactAgent,
    tool_name: &str,
) -> bool {
    agent
        .tool_manager()
        .get_tool(tool_name)
        .is_some_and(|tool| {
            tool.permissions().iter().any(|permission| {
                matches!(
                    permission,
                    echo_agent::prelude::ToolPermission::Write
                        | echo_agent::prelude::ToolPermission::Execute
                )
            })
        })
}

fn verification_check_from_agent_tool(name: &str, args: &serde_json::Value) -> Option<String> {
    let normalized = name.to_ascii_lowercase().replace('-', "_");
    if !matches!(
        normalized.as_str(),
        "shell" | "bash" | "terminal" | "run_code" | "execute_command"
    ) {
        return None;
    }
    ["command", "cmd", "code", "script"]
        .iter()
        .find_map(|key| args.get(*key).and_then(serde_json::Value::as_str))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn file_access_from_agent_tool(name: &str, args: &serde_json::Value) -> Option<(bool, String)> {
    let normalized = name.to_ascii_lowercase().replace('-', "_");
    let write = normalized.contains("write")
        || normalized.contains("edit")
        || normalized.contains("delete")
        || normalized.contains("patch");
    let read = normalized.contains("read")
        || normalized.contains("search")
        || normalized.contains("glob")
        || normalized.contains("grep");
    if !write && !read {
        return None;
    }
    ["path", "file_path", "target", "directory"]
        .iter()
        .find_map(|key| args.get(*key).and_then(serde_json::Value::as_str))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|path| (write, path.to_string()))
}

async fn prepare_project_agent(
    agent: &crate::agent_handle::AgentHandle,
    environment: Option<super::store::ProjectExecutionEnvironment>,
    working_dir: Option<std::path::PathBuf>,
    resource_guards: Vec<echo_agent::tools::InvocationResourceGuard>,
    captured_resources: Option<&crate::chat_resources::ChatResources>,
) -> Result<Option<crate::infra::PreparedProjectContext>, String> {
    if environment.is_none() {
        let Some(resources) = captured_resources else {
            // Independent embeddings without an application host retain their
            // existing context contract; no provider or product owner is guessed.
            return Ok(None);
        };
        let (files, executor, token_limit) = agent
            .read(|agent| {
                (
                    agent.file_system(),
                    agent.sandbox_manager().cloned(),
                    agent.config().get_token_limit(),
                )
            })
            .await;
        let files = files.ok_or_else(|| {
            "captured project invocation file provider is unavailable".to_string()
        })?;
        let executor = executor
            .ok_or_else(|| "captured project invocation executor is unavailable".to_string())?;
        let local_state_dir = resources.workspace_io_receipt.as_ref().map(|receipt| {
            crate::workspace::layout::WorkspaceLayout::state_dir(receipt.data_root())
        });
        // Read once through this invocation's original provider/namespace, then
        // let the existing Turn projector republish the immutable facts after
        // Execute reset. Product-data identity comes only from its own receipt.
        return crate::infra::prepare_dynamic_project_context(
            Some(resources.execution_scope.root()),
            local_state_dir.as_deref(),
            files,
            executor,
            resource_guards,
            token_limit,
        )
        .await
        .map(Some);
    }
    let Some(environment) = environment else {
        return Ok(None);
    };
    // Read facts before the model driver, then bind the immutable result to
    // its actual turn. Mutating current messages alone would be undone by
    // Execute/checkpoint restore; no shared Agent preparation lock is needed.
    let token_limit = agent.read(|agent| agent.config().get_token_limit()).await;
    crate::infra::prepare_dynamic_project_context(
        working_dir.as_deref(),
        Some(&environment.state_dir),
        environment.files,
        environment.executor,
        resource_guards,
        token_limit,
    )
    .await
    .map(Some)
}
