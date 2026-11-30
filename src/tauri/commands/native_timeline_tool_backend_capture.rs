// 被既有resource_chain_acceptance测试模块include；无产品入口或第二执行器。
#[derive(Clone, Debug)]
enum ToolCaptureGateState {
    Pending,
    Observed,
    ObservationFailed(String),
}

struct ToolCaptureResultGate {
    state: std::sync::Mutex<ToolCaptureGateState>,
    released: tokio_util::sync::CancellationToken,
    facts: std::sync::Mutex<Vec<serde_json::Value>>,
    inner_results: AtomicUsize,
}

impl ToolCaptureResultGate {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: std::sync::Mutex::new(ToolCaptureGateState::Pending),
            released: tokio_util::sync::CancellationToken::new(),
            facts: std::sync::Mutex::new(Vec::new()),
            inner_results: AtomicUsize::new(0),
        })
    }

    fn record(&self, fact: serde_json::Value) {
        self.facts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(fact);
    }

    fn release(&self, state: ToolCaptureGateState) {
        let mut current = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(*current, ToolCaptureGateState::Pending) {
            *current = state;
            self.released.cancel();
        }
    }

    async fn after_inner_result(
        &self,
        context: &echo_agent::tools::ToolContext,
        result: &echo_agent::error::Result<echo_agent::tools::ToolResult>,
    ) {
        self.inner_results.fetch_add(1, Ordering::SeqCst);
        self.record(match result {
            Ok(result) => serde_json::json!({"producer":"original_mock_tool", "result":result}),
            Err(error) => {
                serde_json::json!({"producer":"original_mock_tool", "error":format!("{error:?}")})
            }
        });
        // Only this deliberately observable tool fixture holds its already
        // obtained inner result. Host admission never waits for a consumer.
        if let Some(cancel) = context.cancel.as_ref() {
            tokio::select! {
                _ = self.released.cancelled() => {}
                _ = cancel.cancelled() => {
                    self.record(serde_json::json!({"observation":"cancelled_after_original_inner_result"}));
                }
            }
        } else {
            self.release(ToolCaptureGateState::ObservationFailed(
                "capture tool lost its original cancellation token".into(),
            ));
        }
        // Observation failure cannot replace a known tool result or cause
        // another execution. The caller returns the same original Result.
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let ToolCaptureGateState::ObservationFailed(reason) = state {
            self.record(serde_json::json!({"observation_failure":reason}));
        }
    }
}

// This owner stays on the helper's stack; neither Agent, tool nor scope owns
// it. Every early return/drop releases a pending result without an Arc cycle.
struct ToolCaptureGateOwner(Arc<ToolCaptureResultGate>);
impl Drop for ToolCaptureGateOwner {
    fn drop(&mut self) {
        self.0.release(ToolCaptureGateState::ObservationFailed(
            "capture producer scope dropped".into(),
        ));
    }
}

struct ToolCaptureMockTool {
    inner: echo_agent::testing::MockTool,
    gate: Arc<ToolCaptureResultGate>,
}

impl echo_agent::tools::Tool for ToolCaptureMockTool {
    fn name(&self) -> &str {
        self.inner.name()
    }
    fn description(&self) -> &str {
        self.inner.description()
    }
    fn parameters(&self) -> serde_json::Value {
        self.inner.parameters()
    }
    fn schema_revision(&self) -> u64 {
        self.inner.schema_revision()
    }
    fn required_input_modalities(&self) -> &'static [echo_agent::llm::ModelInputModality] {
        self.inner.required_input_modalities()
    }
    fn required_input_modalities_owned(&self) -> Vec<echo_agent::llm::ModelInputModality> {
        self.inner.required_input_modalities_owned()
    }
    fn resolve_file_tracking_path(
        &self,
        path: &str,
        parameters: &echo_agent::tools::ToolParameters,
        context: &echo_agent::tools::ToolContext,
    ) -> echo_agent::error::Result<(Arc<dyn echo_agent::tools::filesystem::FileSystem>, PathBuf)>
    {
        self.inner
            .resolve_file_tracking_path(path, parameters, context)
    }
    fn set_sandbox(&self, sandbox: Arc<dyn echo_agent::sandbox::SandboxExecutor>) -> bool {
        self.inner.set_sandbox(sandbox)
    }
    fn set_script_execution_profile_resolver(
        &self,
        resolver: Arc<dyn echo_agent::tools::ScriptExecutionProfileResolver>,
    ) -> bool {
        self.inner.set_script_execution_profile_resolver(resolver)
    }
    fn is_execution_supervisor(&self) -> bool {
        self.inner.is_execution_supervisor()
    }
    fn exempt_from_batch_timeout(&self) -> bool {
        self.inner.exempt_from_batch_timeout()
    }
    fn allows_parallel_batch_execution(&self) -> bool {
        self.inner.allows_parallel_batch_execution()
    }
    fn manages_own_timeout(&self) -> bool {
        self.inner.manages_own_timeout()
    }
    fn supports_streaming(&self) -> bool {
        self.inner.supports_streaming()
    }
    fn validate_parameters<'a>(
        &'a self,
        params: &'a echo_agent::tools::ToolParameters,
    ) -> BoxFuture<'a, echo_agent::error::Result<()>> {
        self.inner.validate_parameters(params)
    }
    fn permissions(&self) -> Vec<echo_agent::tools::permission::ToolPermission> {
        self.inner.permissions()
    }
    fn risk_level(&self) -> echo_agent::tools::ToolRiskLevel {
        self.inner.risk_level()
    }
    fn capabilities(&self) -> echo_agent::tools::ToolCapabilities {
        self.inner.capabilities()
    }
    fn capability_description(&self) -> &str {
        self.inner.capability_description()
    }
    fn execute_with_context<'a>(
        &'a self,
        params: echo_agent::tools::ToolParameters,
        context: &'a echo_agent::tools::ToolContext,
    ) -> BoxFuture<'a, echo_agent::error::Result<echo_agent::tools::ToolResult>> {
        Box::pin(async move {
            let result = self.inner.execute_with_context(params, context).await;
            self.gate.after_inner_result(context, &result).await;
            result
        })
    }
    fn execute_stream_with_context<'a>(
        &'a self,
        params: echo_agent::tools::ToolParameters,
        context: &echo_agent::tools::ToolContext,
    ) -> BoxFuture<
        'a,
        echo_agent::error::Result<
            std::pin::Pin<
                Box<dyn futures::Stream<Item = echo_agent::tools::ToolStreamEvent> + Send + 'a>,
            >,
        >,
    > {
        let context = context.clone();
        Box::pin(async move {
            let original = self
                .inner
                .execute_stream_with_context(params, &context)
                .await?;
            let stream = futures::stream::unfold(
                (original, self.gate.clone(), context),
                |(mut original, gate, context)| async move {
                    let event = futures::StreamExt::next(&mut original).await?;
                    if let echo_agent::tools::ToolStreamEvent::Complete(result) = &event {
                        gate.after_inner_result(&context, &Ok(result.clone())).await;
                    }
                    Some((event, (original, gate, context)))
                },
            );
            Ok(Box::pin(stream)
                as std::pin::Pin<
                    Box<dyn futures::Stream<Item = echo_agent::tools::ToolStreamEvent> + Send + 'a>,
                >)
        })
    }
}

#[derive(Clone, PartialEq, Eq, serde::Serialize)]
struct ToolCaptureOwnerIdentity {
    workspace_id: String,
    database_id: String,
    product_data_generation: String,
    host_generation: String,
    data_root: PathBuf,
}

struct ToolCaptureProducer {
    repository: Arc<core::tool_execution::ToolExecutionRepository>,
    database: echo_agent::sqlite::SqliteDatabase,
    identity: EventIdentity,
    owner: ToolCaptureOwnerIdentity,
    _io: core::state::ScopedWorkspaceIoReceipt,
    gate: Arc<ToolCaptureResultGate>,
    stream_incomplete: std::sync::atomic::AtomicBool,
    stream_callbacks: AtomicUsize,
}

fn tool_capture_error(error: impl std::fmt::Display) -> echo_agent::error::ReactError {
    echo_agent::error::ReactError::Other(error.to_string())
}

impl ToolCaptureProducer {
    fn capture(
        runtime: &core::state::ScopedChatRuntime,
        repository: Arc<core::tool_execution::ToolExecutionRepository>,
        identity: EventIdentity,
        gate: Arc<ToolCaptureResultGate>,
    ) -> anyhow::Result<Arc<Self>> {
        let database = runtime.sqlite_database().map_err(anyhow::Error::msg)?;
        let task = runtime
            .task_runtime()
            .context("capture original TaskRuntime missing")?;
        let task_database = task
            .sqlite_database()
            .context("capture original task SQL owner missing")?;
        let io = runtime.workspace_io_receipt();
        anyhow::ensure!(
            database.same_owner(&task_database)
                && repository.database_id()? == database.database_id()
                && database.workspace_id() == Some(runtime.execution_scope().workspace_id())
                && io.workspace_id() == runtime.execution_scope().workspace_id(),
            "capture stores do not share the original host database/scope"
        );
        let owner = ToolCaptureOwnerIdentity {
            workspace_id: io.workspace_id().to_owned(),
            database_id: database.database_id().to_owned(),
            product_data_generation: database.product_data_generation().to_owned(),
            host_generation: io.host_generation().to_owned(),
            data_root: io.data_root().to_path_buf(),
        };
        Ok(Arc::new(Self {
            repository,
            database,
            identity,
            owner,
            _io: io,
            gate,
            stream_incomplete: std::sync::atomic::AtomicBool::new(false),
            stream_callbacks: AtomicUsize::new(0),
        }))
    }

    fn identity_guard(&self) -> echo_agent::tools::InvocationResourceGuard {
        // A test-only immutable witness; original workspace I/O guards remain
        // unchanged and opaque, with no service extraction from a guard.
        echo_agent::tools::InvocationResourceGuard::new_identified((), self.owner.clone())
    }

    fn validate(&self, context: &echo_agent::tools::ToolContext) -> echo_agent::error::Result<()> {
        if context.conversation_id.as_deref()
            != self.identity.conversation_id.as_ref().map(|id| id.as_str())
            || context.run_id.as_deref() != self.identity.run_id.as_ref().map(|id| id.as_str())
            || context.turn_id.as_deref() != Some(self.identity.turn_id.as_str())
            || context.message_id.as_deref()
                != self.identity.message_id.as_ref().map(|id| id.as_str())
            || context.execution_id.as_deref()
                != self.identity.execution_id.as_ref().map(|id| id.as_str())
            || context.agent_session_id.is_some()
            || context.subagent_lineage.is_some()
            || context
                .resource_guards
                .iter()
                .filter(|guard| guard.matches_identity(&self.owner))
                .count()
                != 1
            || !context
                .resource_guards
                .iter()
                .any(|guard| guard.retains::<core::state::ScopedWorkspaceIoReceipt>())
            || self.repository.database_id().map_err(tool_capture_error)?
                != self.database.database_id()
        {
            return Err(tool_capture_error(
                "capture tool lost its original invocation/SQL/I/O owner",
            ));
        }
        Ok(())
    }

    fn chat_owner(&self) -> core::tool_execution::ToolExecutionOwner {
        core::tool_execution::ToolExecutionOwner::Chat {
            message_id: self
                .identity
                .message_id
                .as_ref()
                .expect("original chat message")
                .to_string(),
        }
    }

    fn record_invocation(
        &self,
        event: &echo_agent::agent::EventEnvelope,
    ) -> echo_agent::error::Result<()> {
        if event.conversation_id != self.identity.conversation_id
            || event.run_id != self.identity.run_id
            || event.turn_id != self.identity.turn_id
            || event.message_id != self.identity.message_id
            || event.execution_id != self.identity.execution_id
        {
            return Err(tool_capture_error(
                "capture publication changed its original owner",
            ));
        }
        if let echo_agent::agent::AgentEvent::ToolCall {
            call_id,
            invocation,
        } = &event.payload
        {
            // This is the actual producer notification, not a UI observer or
            // a fabricated effect/terminal. The repository owns all encoding.
            let saved = self
                .repository
                .project_start(
                    &self.owner.workspace_id,
                    self.chat_owner(),
                    self.identity.conversation_id.as_ref().map(|id| id.as_str()),
                    self.identity.run_id.as_ref().map(|id| id.as_str()),
                    call_id,
                    invocation,
                )
                .map_err(tool_capture_error)?;
            self.gate.record(serde_json::json!({"producer":"original_tool_call", "invocation":invocation, "saved":saved.summary}));
        }
        Ok(())
    }

    fn observed_call(&self) {
        self.gate.release(ToolCaptureGateState::Observed);
    }

    fn observation_failed(&self, reason: impl Into<String>) {
        let reason = reason.into();
        self.gate
            .record(serde_json::json!({"delivery_failure":reason}));
        self.gate
            .release(ToolCaptureGateState::ObservationFailed(reason));
    }

    fn write_diagnostics(
        &self,
        root: &Path,
        receipt: &echo_agent::error::Result<echo_agent::runtime::TurnReceipt>,
        sink: &dyn core::chat_driver::ChatSink,
    ) -> anyhow::Result<()> {
        let rows = self.repository.checked_summaries_for_conversation(
            &self.owner.workspace_id,
            self.identity
                .conversation_id
                .as_ref()
                .context("capture conversation missing")?
                .as_str(),
        );
        let value = serde_json::json!({
            "owner":self.owner, "identity":self.identity,
            "driver_receipt":format!("{receipt:?}"),
            "surface_rejection":format!("{:?}", sink.rejection_failure()),
            "repo_rows":match rows { Ok(rows) => serde_json::to_value(rows)?, Err(error) => serde_json::json!({"read_error":error.to_string()}) },
            "actual_producer_facts":self.gate.facts.lock().unwrap_or_else(|e| e.into_inner()).clone(),
            "inner_results":self.gate.inner_results.load(Ordering::SeqCst),
            "stream_capture_complete":!self.stream_incomplete.load(Ordering::SeqCst),
            "stream_callback_exercised":self.stream_callbacks.load(Ordering::SeqCst) > 0,
        });
        let path = root.join("tool-capture-driver-diagnostics.json");
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)?;
        std::io::Write::write_all(&mut file, &serde_json::to_vec_pretty(&value)?)?;
        eprintln!("EKO_NATIVE_TOOL_CAPTURE_DIAGNOSTICS:{}", path.display());
        Ok(())
    }
}

impl echo_agent::tools::ToolExecutionScope for ToolCaptureProducer {
    fn before_effect<'a>(
        &'a self,
        context: &'a echo_agent::tools::ToolContext,
        invocation: &'a echo_agent::agent::ToolInvocation,
    ) -> BoxFuture<'a, echo_agent::error::Result<()>> {
        Box::pin(async move {
            self.validate(context)?;
            if context.canonical_invocation.as_deref() != Some(invocation)
                || context.call_id.as_deref().is_none_or(str::is_empty)
                || context
                    .cancel
                    .as_ref()
                    .is_none_or(|cancel| cancel.is_cancelled())
            {
                return Err(tool_capture_error(
                    "capture invocation/cancellation changed before its original effect",
                ));
            }
            Ok(())
        })
    }
    fn stream_output<'a>(
        &'a self,
        context: &'a echo_agent::tools::ToolContext,
        channel: echo_agent::tools::ToolOutputChannel,
        chunk: &'a str,
    ) -> BoxFuture<'a, echo_agent::error::Result<()>> {
        Box::pin(async move {
            self.stream_callbacks.fetch_add(1, Ordering::SeqCst);
            let result = (|| {
                self.validate(context)?;
                let call = context
                    .call_id
                    .as_deref()
                    .context("capture stream call missing")
                    .map_err(tool_capture_error)?;
                let invocation = context
                    .canonical_invocation
                    .as_deref()
                    .context("capture stream invocation missing")
                    .map_err(tool_capture_error)?;
                self.repository
                    .project_start(
                        &self.owner.workspace_id,
                        self.chat_owner(),
                        self.identity.conversation_id.as_ref().map(|id| id.as_str()),
                        self.identity.run_id.as_ref().map(|id| id.as_str()),
                        call,
                        invocation,
                    )
                    .map_err(tool_capture_error)?;
                let channel = match channel {
                    echo_agent::tools::ToolOutputChannel::Stdout => {
                        core::tool_execution::ToolExecutionDetailChannel::Stdout
                    }
                    echo_agent::tools::ToolOutputChannel::Stderr => {
                        core::tool_execution::ToolExecutionDetailChannel::Stderr
                    }
                    echo_agent::tools::ToolOutputChannel::Log => {
                        core::tool_execution::ToolExecutionDetailChannel::Log
                    }
                };
                self.repository
                    .project_stream(
                        &self.owner.workspace_id,
                        &self.chat_owner(),
                        call,
                        channel,
                        chunk,
                    )
                    .map_err(tool_capture_error)
            })();
            if let Err(error) = &result {
                self.stream_incomplete.store(true, Ordering::SeqCst);
                self.gate
                    .record(serde_json::json!({"stream_observation_error":error.to_string()}));
            }
            result
        })
    }
    fn terminal_result<'a>(
        &'a self,
        context: &'a echo_agent::tools::ToolContext,
        result: &'a echo_agent::tools::ToolResult,
    ) -> BoxFuture<'a, echo_agent::error::Result<()>> {
        Box::pin(async move {
            self.validate(context)?;
            let invocation = context
                .canonical_invocation
                .as_deref()
                .context("capture final invocation missing")
                .map_err(tool_capture_error)?;
            let call = context
                .call_id
                .as_deref()
                .context("capture final call missing")
                .map_err(tool_capture_error)?;
            self.gate.record(serde_json::json!({"producer":"framework_terminal_result", "call_id":call, "invocation":invocation, "result":result}));
            if let Some(config) = context.output_artifacts.as_ref() {
                self.repository.register_artifact_config(config.clone());
            }
            self.repository
                .project_start(
                    &self.owner.workspace_id,
                    self.chat_owner(),
                    self.identity.conversation_id.as_ref().map(|id| id.as_str()),
                    self.identity.run_id.as_ref().map(|id| id.as_str()),
                    call,
                    invocation,
                )
                .map_err(tool_capture_error)?;
            let mut stored = result.clone();
            if self.stream_incomplete.load(Ordering::SeqCst) {
                stored
                    .metadata
                    .insert("stream_capture_complete".into(), "false".into());
            }
            let saved = self
                .repository
                .project_finish(&self.owner.workspace_id, &self.chat_owner(), call, &stored)
                .map_err(tool_capture_error)?;
            self.gate.record(serde_json::json!({"producer":"framework_terminal_result_saved", "saved":saved.summary}));
            Ok(())
        })
    }
    fn scope<'a>(
        &'a self,
        context: &'a echo_agent::tools::ToolContext,
        future: BoxFuture<'a, echo_agent::error::Result<echo_agent::tools::ToolResult>>,
    ) -> BoxFuture<'a, echo_agent::error::Result<echo_agent::tools::ToolResult>> {
        Box::pin(async move {
            self.validate(context)?;
            future.await
        })
    }
}

#[derive(Clone, serde::Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum ToolCaptureDelivery {
    Agent {
        // 只缩小测试enum布局，序列化仍是原完整envelope，不改变回调/原件顺序。
        envelope: Box<ChatEventEnvelope>,
    },
    Tool {
        event: String,
        summary: Box<core::tool_execution::ToolExecutionSummary>,
    },
}

#[derive(Default)]
struct ToolCaptureRenderer {
    deliveries: std::sync::Mutex<Vec<ToolCaptureDelivery>>,
}

impl ToolCaptureRenderer {
    fn push(&self, delivery: ToolCaptureDelivery) -> bool {
        match self.deliveries.lock() {
            Ok(mut entries) => {
                entries.push(delivery);
                true
            }
            Err(_) => false,
        }
    }

    fn snapshot(&self) -> anyhow::Result<Vec<ToolCaptureDelivery>> {
        self.deliveries
            .lock()
            .map(|entries| entries.clone())
            .map_err(|_| anyhow::anyhow!("捕获renderer锁已损坏，拒绝部分原件"))
    }
}

impl core::chat_driver::ChatSink for ToolCaptureRenderer {
    fn on_event(&self, _event: ChatDriverEvent) -> bool {
        // 只接受GUI原共享journal边界之后的回调，禁止旁路原持久化/投影。
        false
    }

    fn on_journaled_event(&self, envelope: ChatEventEnvelope) -> bool {
        self.push(ToolCaptureDelivery::Agent {
            envelope: Box::new(envelope),
        })
    }

    fn on_tool_execution_projection(
        &self,
        update: &core::tool_execution_projection::ToolExecutionProjectionUpdate,
    ) -> bool {
        let event = match update.kind {
            core::tool_execution_projection::ToolExecutionProjectionKind::Started => "started",
            core::tool_execution_projection::ToolExecutionProjectionKind::Finished => "finished",
        };
        self.push(ToolCaptureDelivery::Tool {
            event: event.into(),
            summary: Box::new(update.summary.clone()),
        })
    }
}

fn validate_tool_capture(
    publications: &[ChatEventEnvelope],
    deliveries: &[ToolCaptureDelivery],
) -> anyhow::Result<()> {
    let original = publications
        .iter()
        .filter(|envelope| matches!(envelope.payload, ChatDriverEvent::Agent(_)))
        .collect::<Vec<_>>();
    let observed = deliveries
        .iter()
        .filter_map(|delivery| match delivery {
            ToolCaptureDelivery::Agent { envelope } => Some(envelope),
            _ => None,
        })
        .collect::<Vec<_>>();
    anyhow::ensure!(
        serde_json::to_value(&original)? == serde_json::to_value(&observed)?,
        "GUI回调与冷journal原envelope逐字节/顺序不同"
    );
    let mut call = None;
    let mut result = None;
    let mut started = None;
    let mut finished = None;
    let mut assistant = false;
    let mut settled = 0_usize;
    let mut final_notice = 0_usize;
    for (position, delivery) in deliveries.iter().enumerate() {
        match delivery {
            ToolCaptureDelivery::Agent { envelope } => {
                let ChatDriverEvent::Agent(agent) = &envelope.payload else {
                    anyhow::bail!("捕获回调不得把非Agent来源改成Agent")
                };
                match &agent.payload {
                    echo_agent::agent::AgentEvent::AssistantMessage { .. } => assistant = true,
                    echo_agent::agent::AgentEvent::ToolCall {
                        call_id,
                        invocation,
                    } => {
                        anyhow::ensure!(call.is_none() && invocation.name == TOOL, "原调用不唯一");
                        call = Some((position, call_id, envelope));
                    }
                    echo_agent::agent::AgentEvent::ToolResult {
                        call_id,
                        name,
                        result: raw,
                    } => {
                        anyhow::ensure!(
                            result.is_none() && name == TOOL && raw.success,
                            "原结果缺失/失败/重复"
                        );
                        result = Some((position, call_id));
                    }
                    echo_agent::agent::AgentEvent::ExecutionStatus(status)
                        if status.status == echo_agent::agent::ExecutionStatusKind::Settled =>
                    {
                        settled = settled.saturating_add(1);
                    }
                    echo_agent::agent::AgentEvent::FinalAnswer(_) => {
                        final_notice = final_notice.saturating_add(1);
                    }
                    _ => {}
                }
            }
            ToolCaptureDelivery::Tool { event, summary } => {
                anyhow::ensure!(summary.name == TOOL, "工具摘要不是原工具");
                match event.as_str() {
                    "started" => {
                        anyhow::ensure!(
                            started.is_none()
                                && summary.status
                                    == core::tool_execution::ToolExecutionStatus::Running,
                            "原started摘要不同"
                        );
                        started = Some((position, summary));
                    }
                    "finished" => {
                        anyhow::ensure!(
                            finished.is_none()
                                && summary.status
                                    == core::tool_execution::ToolExecutionStatus::Succeeded,
                            "原finished摘要不同"
                        );
                        finished = Some((position, summary));
                    }
                    _ => anyhow::bail!("未知原工具摘要事件"),
                }
            }
        }
    }
    let (call_position, call_id, call_envelope) = call.context("缺真实tool_call")?;
    let (result_position, result_id) = result.context("缺真实tool_result")?;
    let (start_position, start) = started.context("缺真实started摘要")?;
    let (finish_position, finish) = finished.context("缺真实finished摘要")?;
    // 原shared sink先提交摘要再送对应envelope；不按想象的call→summary重排。
    anyhow::ensure!(
        start_position < call_position
            && call_position < finish_position
            && finish_position < result_position,
        "GUI共用sink原摘要/envelope时序改变"
    );
    anyhow::ensure!(
        call_id == result_id
            && start.call_id == *call_id
            && finish.call_id == *call_id
            && start.id == finish.id,
        "原call/result/summary身份不同"
    );
    let owner = core::tool_execution::ToolExecutionOwner::Chat {
        message_id: call_envelope.message_id.clone(),
    };
    for summary in [start, finish] {
        anyhow::ensure!(
            summary.owner == owner
                && summary.workspace_id == call_envelope.workspace_id
                && summary.conversation_id == call_envelope.conversation_id,
            "GUI摘要owner/address与原envelope不同"
        );
    }
    anyhow::ensure!(
        assistant && settled == 1 && final_notice == 1,
        "AssistantMessage/真实唯一Settled/最终通知缺失，不填造字段"
    );
    Ok(())
}

pub(super) async fn capture_tool_case(directory: &Path) -> anyhow::Result<serde_json::Value> {
    // Keep failures, cancelled futures and panics; clean only after the
    // complete original export has passed every assertion.
    struct SourceRoot {
        root: Option<tempfile::TempDir>,
        successful: bool,
    }
    impl Drop for SourceRoot {
        fn drop(&mut self) {
            if !self.successful
                && let Some(root) = self.root.take()
            {
                eprintln!(
                    "EKO_NATIVE_TOOL_CAPTURE_FAILED_ROOT:{}",
                    root.keep().display()
                );
            }
        }
    }
    let mut source = SourceRoot {
        root: Some(
            tempfile::Builder::new()
                .prefix("tool-capture-source-")
                .tempdir_in(directory)?,
        ),
        successful: false,
    };
    let root = source
        .root
        .as_ref()
        .context("capture source root missing")?;
    let result = capture_tool_case_in(directory, root.path()).await;
    if let Err(error) = &result {
        let path = root.path().join("tool-capture-failure.txt");
        let diagnostic = (|| -> std::io::Result<()> {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)?;
            std::io::Write::write_all(&mut file, format!("{error:#?}\n").as_bytes())
        })();
        if let Err(diagnostic) = diagnostic {
            eprintln!(
                "capture failure diagnostic write failed: {diagnostic}; original: {error:#?}"
            );
        }
    }
    source.successful = result.is_ok();
    result
}

async fn capture_tool_case_in(directory: &Path, root: &Path) -> anyhow::Result<serde_json::Value> {
    use super::native_timeline_actual_backend_capture::write_original;
    let registry =
        core::workspace::registry::WorkspaceRegistry::with_base_dir(root.join("registry"))?;
    let workspace = registry.create_at(
        "tool-capture-source",
        core::workspace::WorkspaceKind::General,
        root.join("workspace"),
    )?;
    let conversation = "native-tool-capture-conversation";
    let log_path = root.join("events");
    let renderer = Arc::new(ToolCaptureRenderer::default());
    let seed = seed_and_close_with_surface_capture(
        &workspace,
        &log_path,
        conversation,
        NativeFixtureMode::ProgressSigned,
        SourceRows::Untouched,
        true,
        Some(renderer.clone()),
    )
    .await?;
    let deliveries = renderer.snapshot()?;
    let first = deliveries
        .iter()
        .find_map(|delivery| match delivery {
            ToolCaptureDelivery::Agent { envelope } => Some(envelope),
            _ => None,
        })
        .context("缺原GUI Agent回调")?;
    let log = workspace_chat_log(&workspace, ChatEventRetention::default())?;
    let publications = log
        .replay(
            workspace.id.as_str(),
            Some(conversation),
            &first.root_turn_id,
            0,
        )?
        .events;
    validate_tool_capture(&publications, &deliveries)?;
    // 只变异内存副本验证缺项/错owner失败；原callbacks/journal不修改。
    let missing = deliveries.iter().filter(|entry| !matches!(entry, ToolCaptureDelivery::Tool { event, .. } if event == "finished")).cloned().collect::<Vec<_>>();
    anyhow::ensure!(
        validate_tool_capture(&publications, &missing).is_err(),
        "缺summary不得成功"
    );
    let mut wrong_owner = deliveries.clone();
    for entry in &mut wrong_owner {
        if let ToolCaptureDelivery::Tool { summary, .. } = entry {
            summary.conversation_id = Some("wrong-conversation-negative-control".into());
        }
    }
    anyhow::ensure!(
        validate_tool_capture(&publications, &wrong_owner).is_err(),
        "错owner不得成功"
    );
    let store = workspace_store(&workspace)?;
    let rows = store.get_messages(conversation).await?;
    anyhow::ensure!(
        rows == seed.producer_rows && sha(&serde_json::to_vec(&rows)?) == seed.producer_rows_sha256,
        "原producer rows在捕获中改变"
    );
    let final_row = rows
        .iter()
        .rev()
        .find(|row| row.role == "assistant")
        .context("缺原final行")?;
    let canonical = echo_agent::memory::restore_message(final_row)?;
    let view = project_stored_message_with_publications(
        final_row.clone(),
        Some(workspace.id.as_str()),
        Some(conversation),
        &publications,
    )?;
    anyhow::ensure!(
        view.final_answer_confirmed && view.final_answer_source.is_some(),
        "get未确认publication，不捕获伪成功"
    );
    let terminal = publications
        .iter()
        .find_map(|envelope| match &envelope.payload {
            ChatDriverEvent::Agent(agent) => match &agent.payload {
                echo_agent::agent::AgentEvent::ExecutionStatus(status)
                    if status.status == echo_agent::agent::ExecutionStatusKind::Settled =>
                {
                    Some(status)
                }
                _ => None,
            },
            _ => None,
        })
        .context("缺实际terminal")?;
    anyhow::ensure!(
        view.execution_status.as_ref() == Some(terminal),
        "get不是原Settled"
    );
    let source = view.final_answer_source.as_ref().context("缺最终来源")?;
    anyhow::ensure!(
        source.execution_id == terminal.execution_id
            && Some(source.request_id.as_str()) == terminal.request_id.as_deref()
            && source.sequence == terminal.sequence,
        "get来源坐标不同"
    );
    let case_dir = directory.join("tool-progress-signed");
    std::fs::create_dir(&case_dir)?;
    let tools = deliveries
        .iter()
        .filter(|delivery| matches!(delivery, ToolCaptureDelivery::Tool { .. }))
        .cloned()
        .collect::<Vec<_>>();
    let source_rows = write_original(&case_dir, "source-rows.json", &rows)?;
    let source_stored = write_original(&case_dir, "source-stored-message.json", final_row)?;
    let canonical_message = write_original(&case_dir, "source-canonical-message.json", &canonical)?;
    let envelopes = write_original(&case_dir, "source-envelopes.json", &publications)?;
    let source_get_message = write_original(&case_dir, "source-get-message.json", &view)?;
    let tool_events = write_original(&case_dir, "tool-events.json", &tools)?;
    let delivery_trace = write_original(&case_dir, "delivery-trace.json", &deliveries)?;
    let actual_terminal = write_original(&case_dir, "actual-terminal.json", terminal)?;
    Ok(serde_json::json!({
        "case_id":"tool-progress-signed", "workspace_id":workspace.id.as_str(),
        "conversation_id":conversation, "root_turn_id":first.root_turn_id,
        "message_id":first.message_id, "execution_id":terminal.execution_id,
        "source_message_sha256":sha(&serde_json::to_vec(&canonical)?),
        "source_rows":source_rows, "source_stored":source_stored, "canonical_message":canonical_message,
        "envelopes":envelopes, "source_get_message":source_get_message, "tool_events":tool_events,
        "delivery_trace":delivery_trace, "actual_terminal":actual_terminal,
        "projection_origin":"original bind_surface_chat_sink(Gui) callbacks; original ToolExecutionProjector and repository",
        "negative_controls":["missing_finished_summary_rejected", "wrong_summary_owner_rejected"]
    }))
}
