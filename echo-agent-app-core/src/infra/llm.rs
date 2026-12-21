use std::time::Instant;

use futures::StreamExt;
use futures::stream::BoxStream;

use echo_agent::error::{AgentError, ReactError};
use echo_agent::llm::{ChatChunk, ChatRequest, ChatResponse};

/// Build an [`LlmConfig`] from the EkoConfig's model section.
///
/// Maps the provider string to the appropriate factory method and optionally
/// overrides the base URL. This enables auth_token / base_url from
/// `eko.yaml` to flow through to the agent's LLM client without
/// requiring `echo-agent-models.yaml` or provider-specific env vars.
pub fn build_llm_config(
    provider: &str,
    auth_token: &str,
    model: &str,
    base_url: &str,
    api_protocol: LlmApiProtocol,
    input_modalities: Vec<echo_agent::llm::ModelInputModality>,
) -> Result<LlmConfig, String> {
    LlmConfig::for_provider(provider, base_url, auth_token, model, api_protocol)
        .map(|config| config.with_input_modalities(input_modalities))
        .map_err(|error| error.to_string())
}

/// Convert one fully resolved EKO model into the framework wire configuration.
/// Empty API keys remain valid for local endpoints; required-key policy is
/// enforced separately before this adapter is called.
pub fn build_runtime_llm_config(
    runtime: &model_config::ModelRuntimeConfig,
) -> Result<LlmConfig, String> {
    model_config::validate_runtime_model_endpoint(runtime)?;
    let base_url = runtime
        .base_url
        .as_deref()
        .ok_or_else(|| format!("Provider '{}' requires a base_url", runtime.provider))?;
    build_llm_config(
        &runtime.provider,
        runtime.auth_token.as_deref().unwrap_or_default(),
        &runtime.model,
        base_url,
        runtime.api_protocol,
        runtime.input_modalities.clone(),
    )
}

/// One fully validated EKO runtime model and the client built from it.
///
/// The application uses this as a pre-commit value: invalid headers, tokens,
/// endpoints, and provider/client combinations fail before config persistence
/// or live-agent mutation begins.
#[derive(Clone)]
pub struct PreparedRuntimeLlm {
    pub config: LlmConfig,
    pub client: Arc<dyn LlmClient>,
    pub thinking: Option<echo_agent::llm::ThinkingConfig>,
}

/// Process-wide admission wrapper for every configured model client.
///
/// The wrapper acquires once for each physical provider request. A streaming
/// permit is retained in the returned stream state until the provider reaches
/// EOF or the stream is dropped, so cancellation and observer loss cannot
/// report a false zero while the original request remains live.
struct GovernedLlmClient {
    inner: Arc<dyn LlmClient>,
    governor: Arc<crate::tasks::task_runtime::executor::ProcessExecutionGovernor>,
}

impl GovernedLlmClient {
    fn new(
        inner: Arc<dyn LlmClient>,
        governor: Arc<crate::tasks::task_runtime::executor::ProcessExecutionGovernor>,
    ) -> Self {
        Self { inner, governor }
    }

    fn cancel_for(request: &ChatRequest) -> echo_agent::agent::CancellationToken {
        request.cancel_token.clone().unwrap_or_default()
    }

    fn deadline_for(request: &ChatRequest) -> Option<Instant> {
        request
            .timeouts
            .and_then(|timeouts| timeouts.request_timeout())
            .and_then(|timeout| Instant::now().checked_add(timeout))
    }

    async fn acquire(
        &self,
        request: &ChatRequest,
    ) -> echo_agent::error::Result<echo_agent::tools::InvocationResourceGuard> {
        let cancel = Self::cancel_for(request);
        self.governor
            .acquire_llm(&cancel, Self::deadline_for(request))
            .await
            .map_err(|error| match error {
                echo_agent::tools::NativeExecutionAdmissionError::Cancelled => {
                    ReactError::Agent(Box::new(AgentError::Cancelled(
                        "model request admission cancelled".into(),
                    )))
                }
                echo_agent::tools::NativeExecutionAdmissionError::Deadline => {
                    ReactError::Agent(Box::new(AgentError::Timeout(
                        "model request admission deadline elapsed".into(),
                    )))
                }
                echo_agent::tools::NativeExecutionAdmissionError::Closed => {
                    ReactError::Other("model request admission is closed".into())
                }
            })
    }
}

impl LlmClient for GovernedLlmClient {
    fn chat(&self, request: ChatRequest) -> BoxFuture<'_, echo_agent::error::Result<ChatResponse>> {
        Box::pin(async move {
            let _permit = self.acquire(&request).await?;
            self.inner.chat(request).await
        })
    }

    fn chat_stream(
        &self,
        request: ChatRequest,
    ) -> BoxFuture<
        '_,
        echo_agent::error::Result<BoxStream<'static, echo_agent::error::Result<ChatChunk>>>,
    > {
        Box::pin(async move {
            let permit = self.acquire(&request).await?;
            let stream = self.inner.chat_stream(request).await?;
            let retained = futures::stream::unfold(
                (stream, Some(permit)),
                |(mut stream, permit)| async move {
                    let item = stream.next().await;
                    item.map(|item| (item, (stream, permit)))
                },
            );
            Ok(Box::pin(retained) as BoxStream<'static, _>)
        })
    }

    fn model_name(&self) -> &str {
        self.inner.model_name()
    }

    fn provider_name(&self) -> Option<&str> {
        self.inner.provider_name()
    }

    fn reported_usage(
        &self,
        observation: &echo_agent::llm::types::ProviderResponseMetadata,
        previous: Option<&echo_agent::llm::types::Usage>,
    ) -> echo_agent::error::Result<Option<echo_agent::llm::types::Usage>> {
        self.inner.reported_usage(observation, previous)
    }

    fn protocol_capabilities(&self) -> ProviderCapabilityOverride {
        self.inner.protocol_capabilities()
    }

    fn model_profile_resolution(&self) -> ModelProfileResolution {
        self.inner.model_profile_resolution()
    }

    fn capabilities(&self) -> ProviderCapabilities {
        self.inner.capabilities()
    }
}

fn governed_llm_client(inner: Arc<dyn LlmClient>) -> Arc<dyn LlmClient> {
    governed_llm_client_with_governor(
        inner,
        crate::tasks::task_runtime::executor::process_execution_governor(),
    )
}

fn governed_llm_client_with_governor(
    inner: Arc<dyn LlmClient>,
    governor: Arc<crate::tasks::task_runtime::executor::ProcessExecutionGovernor>,
) -> Arc<dyn LlmClient> {
    Arc::new(GovernedLlmClient::new(inner, governor))
}

/// Exact admission receipt for publishing one prepared model generation to a
/// live parent agent and its inherited subagent factories.
pub(crate) struct PreparedAgentModelPublication {
    generation: echo_agent::agent::PreparedAgentModelGeneration,
    inherited: Vec<PreparedInheritedSubagentPublication>,
    consumers: AgentModelConsumers,
    runtime: model_config::ModelRuntimeConfig,
    prepared: PreparedRuntimeLlm,
    token_limit: usize,
}

/// Exact admission receipt for removing the active model from a live parent
/// agent and all inherited subagent factories.
pub(crate) struct PreparedAgentModelDeactivation {
    generation: echo_agent::agent::PreparedAgentModelDeactivation,
    inherited: Vec<echo_agent::agent::PreparedAgentModelDeactivation>,
    consumers: AgentModelConsumers,
}

struct PreparedInheritedSubagentPublication {
    generation: echo_agent::agent::PreparedAgentModelGeneration,
}

impl PreparedInheritedSubagentPublication {
    fn commit(self) {
        self.generation.commit();
    }
}

impl PreparedAgentModelPublication {
    /// Publish only pre-owned values. All validation and context admission was
    /// completed by [`prepare_agent_model_publication`].
    pub(crate) async fn commit(self) {
        self.generation.commit();
        for inherited in self.inherited {
            inherited.commit();
        }
        self.consumers
            .publish_inherited_generation(&self.runtime, &self.prepared, self.token_limit)
            .await;
    }
}

impl PreparedAgentModelDeactivation {
    pub(crate) async fn commit(self) {
        self.generation.commit();
        for inherited in self.inherited {
            inherited.commit();
        }
        self.consumers.clear_inherited_generation().await;
    }
}

/// Resolve and construct the exact client used by every EKO model surface.
pub fn prepare_runtime_llm(
    runtime: &model_config::ModelRuntimeConfig,
) -> Result<PreparedRuntimeLlm, String> {
    model_config::validate_runtime_model_requirements(runtime)?;
    let config = build_runtime_llm_config(runtime)?;
    // 产品身份由应用统一注入：连接测试、主 Agent 和 Subagent 共用真实 Echo 标识。
    // 部分兼容网关会拒绝缺少 User-Agent 的请求；版本随应用包构建，不借用其它产品身份。
    let http_client = reqwest::Client::builder()
        .user_agent(concat!("Echo/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|error| format!("Failed to create Echo HTTP client: {error}"))?;
    // 自定义网关使用本机 ID。仅向当前模型传递菜单已解析的思考协议，
    // 不借用厂商的工具、结构化输出、凭据或历史消息身份。
    let mut source = echo_agent::llm::SourcedLlmConfig::new(config.clone());
    let protocol = runtime.thinking_profile.protocol;
    if config.thinking_protocol != protocol && runtime.thinking_profile.supports_manual_control() {
        use echo_agent::llm::{
            ModelFactConfidence, ModelFactMetadata, ModelFactSet, ModelFactSource,
            ModelProfileOverride,
        };
        source = source.with_exact_model_facts(ModelFactSet::new(
            ModelFactMetadata::new(
                ModelFactSource::ExactModel,
                "Echo configured model thinking profile",
                echo_agent::llm::BUILT_IN_MODEL_FACTS_VERSION,
                std::time::SystemTime::now(),
                None,
                ModelFactConfidence::VERIFIED,
            ),
            None,
            ModelProfileOverride {
                thinking_protocol: Some(protocol),
                ..Default::default()
            },
        ));
    }
    let client: Arc<dyn LlmClient> = source
        .build_client_with_http_client(Arc::new(http_client))
        .map(Arc::from)
        .map_err(|error| format!("Failed to create client: {error}"))?;
    let client = governed_llm_client(client);
    let mut config = config;
    config.thinking_protocol = client.model_profile_resolution().profile.thinking_protocol;
    Ok(PreparedRuntimeLlm {
        config,
        client,
        thinking: None,
    })
}

/// GUI 与应用运行时共用的模型连接测试结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeLlmConnectionTest {
    pub response: String,
    pub model: String,
}

/// Send one minimal request through the exact client configuration used by the
/// live agent. GUI只负责解析输入和展示结果；temperature不再是EKO产品配置或请求来源。
pub async fn test_runtime_llm_connection(
    runtime: &model_config::ModelRuntimeConfig,
) -> Result<RuntimeLlmConnectionTest, String> {
    let prepared = prepare_runtime_llm(runtime)?;
    let messages = vec![Message::user("Hi, respond with just 'OK'.".to_string())];
    let response = prepared
        .client
        .chat_simple_with_options(
            messages,
            echo_agent::llm::SimpleChatOptions {
                temperature: None,
                ..Default::default()
            },
        )
        .await
        .map_err(|error| format!("API call failed: {error}"))?;
    Ok(RuntimeLlmConnectionTest {
        response,
        model: prepared.client.model_name().to_string(),
    })
}

/// Prepare one live agent and every model-coupled runtime consumer without
/// changing any published state.
pub(crate) async fn prepare_agent_model_publication(
    handle: &AgentHandle,
    consumers: AgentModelConsumers,
    runtime: &model_config::ModelRuntimeConfig,
    prepared: &PreparedRuntimeLlm,
    token_limit: usize,
) -> Result<PreparedAgentModelPublication, String> {
    let generation = handle
        .prepare_model_generation(
            prepared.config.clone(),
            prepared.client.clone(),
            None,
            runtime.max_tokens.or(Some(DEFAULT_MAX_TOKENS)),
            prepared.thinking.clone(),
            token_limit,
            echo_agent::agent::PreparedCriticUpdate::Preserve,
        )
        .await
        .map_err(|error| format!("Failed to prepare agent model generation: {error}"))?;
    let mut inherited_publications = Vec::with_capacity(consumers.inherited_factories.len());
    for inherited in consumers.inherited_factories.iter() {
        let inherited_generation = inherited
            .handle
            .prepare_model_generation(
                prepared.config.clone(),
                prepared.client.clone(),
                None,
                runtime.max_tokens.or(Some(DEFAULT_MAX_TOKENS)),
                prepared.thinking.clone(),
                token_limit,
                echo_agent::agent::PreparedCriticUpdate::Preserve,
            )
            .await
            .map_err(|error| {
                format!(
                    "Failed to prepare inherited subagent '{}' model generation: {error}",
                    inherited.definition.name
                )
            })?;
        inherited_publications.push(PreparedInheritedSubagentPublication {
            generation: inherited_generation,
        });
    }
    Ok(PreparedAgentModelPublication {
        generation,
        inherited: inherited_publications,
        consumers,
        runtime: runtime.clone(),
        prepared: prepared.clone(),
        token_limit,
    })
}

#[cfg(test)]
mod governed_client_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct BlockingLlmClient {
        active: Arc<AtomicUsize>,
        max_active: Arc<AtomicUsize>,
        release: echo_agent::agent::CancellationToken,
    }

    impl LlmClient for BlockingLlmClient {
        fn chat(
            &self,
            _request: ChatRequest,
        ) -> BoxFuture<'_, echo_agent::error::Result<ChatResponse>> {
            let active = self.active.clone();
            let max_active = self.max_active.clone();
            let release = self.release.clone();
            Box::pin(async move {
                let current = active.fetch_add(1, Ordering::SeqCst) + 1;
                max_active.fetch_max(current, Ordering::SeqCst);
                release.cancelled().await;
                active.fetch_sub(1, Ordering::SeqCst);
                Err(echo_agent::error::ReactError::from(
                    echo_agent::error::LlmError::EmptyResponse,
                ))
            })
        }

        fn chat_stream(
            &self,
            request: ChatRequest,
        ) -> BoxFuture<
            '_,
            echo_agent::error::Result<BoxStream<'static, echo_agent::error::Result<ChatChunk>>>,
        > {
            Box::pin(async move {
                self.chat(request).await?;
                Ok(Box::pin(futures::stream::empty()) as BoxStream<'static, _>)
            })
        }

        fn model_name(&self) -> &str {
            "governed-test-model"
        }
    }

    #[tokio::test]
    async fn governed_production_client_saturates_five_requests_cancels_waiter_and_drains() {
        let governor =
            crate::tasks::task_runtime::executor::ProcessExecutionGovernor::isolated_for_test();
        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));
        let release = echo_agent::agent::CancellationToken::new();
        let client = Arc::new(BlockingLlmClient {
            active: active.clone(),
            max_active: max_active.clone(),
            release: release.clone(),
        });
        let governed = governed_llm_client_with_governor(client, governor.clone());

        let mut calls = Vec::new();
        for _ in 0..4 {
            let client = governed.clone();
            calls.push(tokio::spawn(async move {
                client.chat(ChatRequest::default()).await
            }));
        }
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while active.load(Ordering::SeqCst) < 4 {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("four provider calls reached the physical client");
        assert_eq!(max_active.load(Ordering::SeqCst), 4);
        assert_eq!(governor.snapshot_for_test().llm_active, 4);

        let cancel = echo_agent::agent::CancellationToken::new();
        let fifth_cancel = cancel.clone();
        let fifth = {
            let client = governed.clone();
            tokio::spawn(async move {
                client
                    .chat(ChatRequest {
                        cancel_token: Some(fifth_cancel),
                        ..Default::default()
                    })
                    .await
            })
        };
        tokio::task::yield_now().await;
        cancel.cancel();
        let fifth_result = fifth.await.expect("fifth model request task joined");
        assert!(matches!(
            fifth_result,
            Err(ReactError::Agent(error))
                if matches!(error.as_ref(), AgentError::Cancelled(_))
        ));
        assert_eq!(governor.snapshot_for_test().llm_active, 4);

        release.cancel();
        for call in calls {
            let _ = call.await;
        }
        assert_eq!(active.load(Ordering::SeqCst), 0);
        assert_eq!(governor.snapshot_for_test().llm_active, 0);
    }
}

/// Lock every model consumer so deleting the final configured model can be
/// committed without leaving a stale client available to later turns.
pub(crate) async fn prepare_agent_model_deactivation(
    handle: &AgentHandle,
    consumers: AgentModelConsumers,
) -> PreparedAgentModelDeactivation {
    let generation = handle.prepare_model_deactivation(None).await;
    let mut inherited = Vec::with_capacity(consumers.inherited_factories.len());
    for factory in consumers.inherited_factories.iter() {
        inherited.push(factory.handle.prepare_model_deactivation(None).await);
    }
    PreparedAgentModelDeactivation {
        generation,
        inherited,
        consumers,
    }
}
