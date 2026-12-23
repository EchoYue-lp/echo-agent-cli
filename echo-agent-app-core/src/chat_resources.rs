//! Per-turn chat resources scoped into a tokio task-local for app-owned work
//! on the current async task. Framework-spawned tool execution instead uses
//! value-carried `ToolContext`; Tokio task-locals do not cross that boundary.
//!
//! `drive_chat` scopes an `Arc<ChatResources>` per turn; tools read it via
//! [`current_chat_resources`]. `pool`/`store` are `Option` because some
//! contexts (tests or a surface without a pool) may lack them. A tool checks
//! its required captured owner before effects.
use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use echo_agent::agent::CancellationToken;
use echo_agent::human_loop::HumanLoopProvider;

use crate::agent_pool::AgentPool;
use crate::attachments::AttachmentRef;
use crate::chat_driver::ChatSink;
use crate::chat_driver::settlement::FrozenInvocation;
use crate::tasks::task_runtime::store::TaskRuntimeStore;

pub use crate::scheduler::notifications::ChannelNotificationSource;

/// Everything an agent may need during one chat turn. Built by the caller
/// (TUI `handle_enter`, channel `handle_stream`, GUI) and scoped by
/// `drive_chat` via [`with_chat_resources`].
pub struct ChatResources {
    /// Immutable identity/root for every foreground, pooled, and continuation
    /// operation spawned by this turn.
    pub execution_scope: crate::workspace::WorkspaceExecutionScope,
    /// Exact workspace lifetime and immutable EKO data root retained by every
    /// Agent/tool spawn belonging to this turn. Minimal test fixtures may use
    /// `None`; product surfaces must always provide a receipt.
    pub workspace_io_receipt: Option<crate::state::ScopedWorkspaceIoReceipt>,
    /// Pool for acquiring an isolated agent per background run. `None` in
    /// contexts without a pool (tests); owner-dependent tools reject before effects.
    pub pool: Option<Arc<AgentPool>>,
    /// TaskRuntimeStore for create_run / cancel_run. `None` when unavailable.
    pub store: Option<Arc<TaskRuntimeStore>>,
    pub sink: Arc<dyn ChatSink>,
    /// Shared product webhook emitter. Event delivery is observed in
    /// `drive_chat`, so GUI/TUI/CLI/channel use identical lifecycle semantics.
    pub webhook_emitter: Option<Arc<crate::webhook::WebhookEmitter>>,
    pub conv_id: Option<String>,
    pub root_message_id: String,
    pub attachments: Vec<AttachmentRef>,
    /// The chat turn's cancel token. Foreground runs may share it; background
    /// runs MUST use an independent token (spec §5.5) — never this one.
    pub cancel: CancellationToken,
    /// Canonical source for workspace-bound memory admission. Product
    /// surfaces pass this Arc through unchanged; `drive_chat` acquires the
    /// generation only after foreground admission succeeds.
    pub review_integration: Option<Arc<crate::evolution::ReviewIntegration>>,
    /// Pins every memory/evidence write initiated by this turn to one shared
    /// generation-bound manager and projection source.
    pub memory_generation: Option<crate::evolution::ReviewGenerationLease>,
    /// Surface-owned approval/input transport. Long-horizon continuation
    /// replays this onto its run-scoped pooled agent for every finite turn.
    pub human_loop_provider: Option<Arc<dyn HumanLoopProvider>>,
    /// Original channel conversation, when this turn came from an IM surface.
    pub notification_source: Option<ChannelNotificationSource>,
}

impl ChatResources {
    /// Called once when admitting a new lightweight execution. A real bound
    /// TaskRun must instead read its original execution profile.
    pub(crate) async fn new_execution_subagent_depth(
        &self,
    ) -> crate::subagent_policy::SubagentDepthLimit {
        if let Some(store) = self.store.as_ref() {
            return store.new_execution_subagent_depth();
        }
        if let Some(pool) = self.pool.as_ref() {
            return pool.configured_subagent_depth().await;
        }
        // Minimal embedding/test resources have no application config owner.
        // This is a new execution default, never recovery of historical work.
        crate::subagent_policy::SubagentDepthLimit::default()
    }
}

/// Invocation-local bridge for application task tools executed by a spawned
/// Framework producer. It exposes no resources through the Framework API.
pub(crate) struct ChatToolExecutionScope {
    resources: Arc<ChatResources>,
    identity: echo_agent::agent::EventIdentity,
    database: Option<echo_agent::sqlite::SqliteDatabase>,
    repository: Option<Arc<crate::tool_execution::ToolExecutionRepository>>,
    verified_application_files:
        Option<Arc<dyn crate::application_backup::VerifiedApplicationFileResolver>>,
    stream_capture_incomplete: Mutex<HashSet<String>>,
    database_generation: Option<String>,
    cell_access_scope: Mutex<Option<String>>,
    is_child: bool,
    lineage: Option<echo_agent::tools::SubagentLineage>,
    session_id: Option<String>,
    parent_conversation_id: Option<String>,
    parent_turn_id: Option<String>,
    parent_message_id: Option<String>,
    session_resume: bool,
    /// 接纳时冻结的授权/TaskMode 合同（04c）。`None` 保留旧构造器与 legacy 行为。
    frozen: Option<Arc<FrozenInvocation>>,
}

impl ChatToolExecutionScope {
    #[cfg(test)]
    pub(crate) fn capture(
        resources: Arc<ChatResources>,
        identity: echo_agent::agent::EventIdentity,
    ) -> Result<Arc<dyn echo_agent::tools::ToolExecutionScope>, String> {
        Self::capture_root(resources, identity)
    }

    #[cfg(test)]
    pub(crate) fn capture_root(
        resources: Arc<ChatResources>,
        identity: echo_agent::agent::EventIdentity,
    ) -> Result<Arc<dyn echo_agent::tools::ToolExecutionScope>, String> {
        Self::capture_binding(resources, identity, None, None)
    }

    /// 04c：带冻结调用合同的 root scope。旧 `capture_root` 保留给既有调用方。
    pub(crate) fn capture_root_with_contract(
        resources: Arc<ChatResources>,
        identity: echo_agent::agent::EventIdentity,
        frozen: Arc<FrozenInvocation>,
    ) -> Result<Arc<dyn echo_agent::tools::ToolExecutionScope>, String> {
        Self::capture_binding(resources, identity, None, Some(frozen))
    }

    pub(crate) fn capture_child(
        resources: Arc<ChatResources>,
        identity: echo_agent::agent::EventIdentity,
        child: &echo_agent::tools::ExternalRunContext,
    ) -> Result<Arc<dyn echo_agent::tools::ToolExecutionScope>, String> {
        Self::capture_binding(resources, identity, Some(child), None)
    }

    /// 04c：带冻结调用合同的 child scope（`AppDelegationScope::admit` 使用）。
    pub(crate) fn capture_child_with_contract(
        resources: Arc<ChatResources>,
        identity: echo_agent::agent::EventIdentity,
        child: &echo_agent::tools::ExternalRunContext,
        frozen: Arc<FrozenInvocation>,
    ) -> Result<Arc<dyn echo_agent::tools::ToolExecutionScope>, String> {
        Self::capture_binding(resources, identity, Some(child), Some(frozen))
    }

    fn capture_binding(
        resources: Arc<ChatResources>,
        identity: echo_agent::agent::EventIdentity,
        child: Option<&echo_agent::tools::ExternalRunContext>,
        frozen: Option<Arc<FrozenInvocation>>,
    ) -> Result<Arc<dyn echo_agent::tools::ToolExecutionScope>, String> {
        identity.validate().map_err(|error| error.to_string())?;
        if identity
            .conversation_id
            .as_ref()
            .map(|value| value.as_str())
            != resources.conv_id.as_deref()
            || identity.message_id.as_ref().map(|value| value.as_str())
                != (!resources.root_message_id.is_empty())
                    .then_some(resources.root_message_id.as_str())
        {
            return Err("task-tool scope does not match its original chat identity".into());
        }
        let store = resources
            .store
            .as_ref()
            .ok_or("task-tool runtime owner is unavailable")?;
        // Explicit minimal embeddings may supply another backend. Never open a
        // replacement or infer a database; production supplies the SQL owner.
        let database = store.sqlite_database();
        let repository = database
            .clone()
            .map(crate::tool_execution::ToolExecutionRepository::from_database)
            .transpose()
            .map_err(|error| error.to_string())?
            .map(Arc::new);
        let verified_application_files = resources
            .workspace_io_receipt
            .as_ref()
            .map(|receipt| receipt.verified_application_file_resolver())
            .transpose()
            .map_err(|error| error.to_string())?
            .flatten();
        match identity.run_id.as_ref() {
            Some(run_id) => {
                let run = store
                    .get_run(run_id.as_str())
                    .map_err(|error| error.to_string())?
                    .ok_or_else(|| "tool scope original Run is absent".to_string())?;
                if run.workspace_id != resources.execution_scope.workspace_id()
                    || (child.is_none()
                        && identity.conversation_id.as_ref().map(|id| id.as_str())
                            != Some(run.conversation_id.as_str()))
                {
                    return Err("tool scope does not own its captured Run".into());
                }
            }
            None if child.is_some() => {
                return Err("child tool scope requires its original Run".into());
            }
            None => {}
        }
        Ok(Arc::new(Self {
            database_generation: database
                .as_ref()
                .map(|owner| owner.product_data_generation().to_owned()),
            resources,
            identity,
            database,
            repository,
            verified_application_files,
            stream_capture_incomplete: Mutex::new(HashSet::new()),
            cell_access_scope: Mutex::new(None),
            is_child: child.is_some(),
            lineage: child.and_then(|child| child.subagent_lineage.clone()),
            session_id: child.and_then(|child| child.agent_session_id.clone()),
            parent_conversation_id: child.and_then(|child| child.parent_conversation_id.clone()),
            parent_turn_id: child.and_then(|child| child.parent_turn_id.clone()),
            parent_message_id: child.and_then(|child| child.parent_message_id.clone()),
            session_resume: child.is_some_and(|child| child.agent_session_resume),
            frozen,
        }))
    }

    fn validate(&self, context: &echo_agent::tools::ToolContext) -> Result<(), String> {
        let original = &self.identity;
        if context.agent_session_id != self.session_id
            || context.parent_conversation_id != self.parent_conversation_id
            || context.parent_turn_id != self.parent_turn_id
            || context.parent_message_id != self.parent_message_id
            || context.agent_session_resume != self.session_resume
            || context.subagent_lineage != self.lineage
            || context.conversation_id.as_deref()
                != original
                    .conversation_id
                    .as_ref()
                    .map(|value| value.as_str())
            || context.turn_id.as_deref() != Some(original.turn_id.as_str())
            || context.message_id.as_deref()
                != original.message_id.as_ref().map(|value| value.as_str())
            || context.execution_id.as_deref()
                != original.execution_id.as_ref().map(|value| value.as_str())
            || context.run_id.as_deref() != original.run_id.as_ref().map(|value| value.as_str())
        {
            return Err("task tool received another invocation identity".into());
        }
        let store = self
            .resources
            .store
            .as_ref()
            .ok_or("task-tool runtime owner was lost")?;
        let same_database = match (store.sqlite_database(), self.database.as_ref()) {
            (Some(current), Some(original)) => {
                current.same_owner(original)
                    && Some(current.product_data_generation())
                        == self.database_generation.as_deref()
                    && current.workspace_id() == Some(self.resources.execution_scope.workspace_id())
            }
            (None, None) => true,
            _ => false,
        };
        if !same_database
            || store.active_workspace_id() != self.resources.execution_scope.workspace_id()
        {
            return Err("task-tool runtime generation changed after admission".into());
        }
        if let Some(receipt) = self.resources.workspace_io_receipt.as_ref() {
            // Opaque guards are compared only through their original typed
            // identity contract; their retained values are never read.
            if !receipt.matches_tool_context(context) {
                return Err(
                    "task-tool workspace I/O identity does not match its original owner".into(),
                );
            }
        }
        if let Some(frozen) = self.frozen.as_ref() {
            // 04c：接纳时冻结的授权上界（只读不升级 / allowed_tools 超集拒绝 /
            // delegation policy 一致）在 effect 前复核；不读库、不重选角色。
            frozen.verify_tool_context(context)?;
        }
        Ok(())
    }
}

/// Encode only an already captured permission owner and its producer epoch.
/// Callers do not acquire or refresh any authority here.
pub(crate) fn permission_owner_scope_id(
    database: &echo_agent::sqlite::SqliteDatabase,
    workspace_id: &str,
    is_child: bool,
    conversation_id: &str,
    child_session_id: Option<&str>,
    authority: &echo_agent::memory::ConversationProjectionAuthority,
) -> echo_agent::error::Result<String> {
    if conversation_id.trim().is_empty()
        || authority.conversation_id != conversation_id
        || authority.lifecycle != echo_agent::memory::ConversationProjectionLifecycle::Live
        || authority.epoch == 0
        || i64::try_from(authority.epoch).is_err()
    {
        return Err(echo_agent::error::ReactError::Other(
            "permission scope differs from its original live conversation epoch".into(),
        ));
    }
    if database.workspace_id() != Some(workspace_id)
        || database.database_id().trim().is_empty()
        || database.product_data_generation().trim().is_empty()
    {
        return Err(echo_agent::error::ReactError::Other(
            "permission scope differs from its original database owner".into(),
        ));
    }
    let session = if is_child {
        Some(
            child_session_id
                .filter(|identity| !identity.trim().is_empty())
                .ok_or_else(|| {
                    echo_agent::error::ReactError::Other(
                        "child permission scope has no captured session identity".into(),
                    )
                })?,
        )
    } else if child_session_id.is_some() {
        return Err(echo_agent::error::ReactError::Other(
            "Root permission scope cannot carry a child session identity".into(),
        ));
    } else {
        None
    };
    // This normalized path belongs to the already captured database. Encode
    // its native bytes without I/O or lossy display conversion; independent
    // restored copies may retain equal logical IDs and generations.
    serde_json::to_string(&(
        "echo-permission-scope",
        1_u8,
        workspace_id,
        database.database_id(),
        database.product_data_generation(),
        database.path().as_os_str().as_encoded_bytes(),
        if is_child { "child" } else { "root" },
        conversation_id,
        session,
        authority.epoch,
    ))
    .map_err(echo_agent::error::ReactError::from)
}

fn requires_process_write_permit(capabilities: &echo_agent::tools::ToolCapabilities) -> bool {
    capabilities.access != echo_agent::tools::ToolAccess::ReadOnly
        && capabilities
            .permissions
            .contains(&echo_agent::tools::permission::ToolPermission::Write)
}

impl echo_agent::tools::ToolExecutionScope for ChatToolExecutionScope {
    fn model_execution_scope(&self) -> Option<echo_agent::execution::ExecutionScope> {
        let database = self.database.as_ref()?;
        // 保持本次调用的原始根租约直至实际 SQLite 写入结束。
        let kernel = echo_agent::sqlite::SqliteExecutionStore::new(
            database.retaining(self.resources.store.clone()),
        );
        Some(echo_agent::execution::ExecutionScope::new(
            kernel.scope_id().to_owned(),
            Arc::new(kernel),
        ))
    }

    fn acquire_effect<'a>(
        &'a self,
        context: &'a echo_agent::tools::ToolContext,
        _invocation: &'a echo_agent::agent::ToolInvocation,
        _attempt: usize,
        capabilities: echo_agent::tools::ToolCapabilities,
    ) -> futures::future::BoxFuture<
        'a,
        echo_agent::error::Result<Option<echo_agent::tools::InvocationResourceGuard>>,
    > {
        Box::pin(async move {
            self.validate(context)
                .map_err(echo_agent::error::ReactError::Other)?;
            if !requires_process_write_permit(&capabilities) {
                return Ok(None);
            }
            let cancel = context
                .cancel
                .clone()
                .unwrap_or_else(|| Arc::new(self.resources.cancel.clone()));
            let permit = crate::tasks::task_runtime::executor::process_execution_governor()
                .acquire_write(cancel.as_ref(), None)
                .await
                .map_err(|error| match error {
                    echo_agent::tools::NativeExecutionAdmissionError::Cancelled => {
                        echo_agent::error::ReactError::Agent(Box::new(
                            echo_agent::error::AgentError::Cancelled(
                                "write effect admission cancelled".into(),
                            ),
                        ))
                    }
                    echo_agent::tools::NativeExecutionAdmissionError::Deadline => {
                        echo_agent::error::ReactError::Agent(Box::new(
                            echo_agent::error::AgentError::Timeout(
                                "write effect admission deadline elapsed".into(),
                            ),
                        ))
                    }
                    echo_agent::tools::NativeExecutionAdmissionError::Closed => {
                        echo_agent::error::ReactError::Tool(Box::new(
                            echo_agent::error::ToolError::ExecutionFailed {
                                tool: "write_effect_admission".into(),
                                message: "write effect admission is closed".into(),
                            },
                        ))
                    }
                })?;
            Ok(Some(permit))
        })
    }

    fn pin_conversation_authority(
        &self,
        authority: &echo_agent::memory::ConversationProjectionAuthority,
    ) -> echo_agent::error::Result<()> {
        let Some(database) = self.database.as_ref() else {
            return Ok(());
        };
        let conversation = self.resources.conv_id.as_deref().ok_or_else(|| {
            echo_agent::error::ReactError::Other("command-cell owner has no conversation".into())
        })?;
        let owner = permission_owner_scope_id(
            database,
            self.resources.execution_scope.workspace_id(),
            self.is_child,
            conversation,
            self.session_id.as_deref(),
            authority,
        )?;
        let mut pinned = self.cell_access_scope.lock().map_err(|_| {
            echo_agent::error::ReactError::Other("command-cell owner lock is poisoned".into())
        })?;
        if pinned.as_ref().is_some_and(|value| value != &owner) {
            return Err(echo_agent::error::ReactError::Other(
                "command-cell conversation identity changed after admission".into(),
            ));
        }
        *pinned = Some(owner);
        Ok(())
    }

    fn permission_scope_id(
        &self,
        context: &echo_agent::tools::ToolContext,
        conversation: Option<&echo_agent::memory::ConversationProjectionAuthority>,
    ) -> echo_agent::error::Result<Option<String>> {
        self.validate(context)
            .map_err(echo_agent::error::ReactError::Other)?;
        let Some(database) = self.database.as_ref() else {
            // Explicit non-SQL embeddings keep their original behavior.
            return Ok(None);
        };
        let original_conversation = self
            .identity
            .conversation_id
            .as_ref()
            .map(|identity| identity.as_str())
            .ok_or_else(|| {
                echo_agent::error::ReactError::Other(
                    "permission scope has no captured conversation identity".into(),
                )
            })?;
        let authority = conversation.ok_or_else(|| {
            echo_agent::error::ReactError::Other(
                "permission scope has no original producer conversation authority".into(),
            )
        })?;
        permission_owner_scope_id(
            database,
            self.resources.execution_scope.workspace_id(),
            self.is_child,
            original_conversation,
            self.session_id.as_deref(),
            authority,
        )
        .map(Some)
    }

    fn resolve_artifact<'a>(
        &'a self,
        context: &'a echo_agent::tools::ToolContext,
        original_path: &'a std::path::Path,
        expected_sha256: Option<&'a str>,
    ) -> futures::future::BoxFuture<
        'a,
        echo_agent::error::Result<Option<echo_agent::tools::ArtifactReadResolution>>,
    > {
        Box::pin(async move {
            self.validate(context)
                .map_err(echo_agent::error::ReactError::Other)?;
            let Some(resolver) = self.verified_application_files.as_ref() else {
                return Ok(None);
            };
            let resolved = resolver
                .resolve_artifact_reference(original_path, expected_sha256)
                .map_err(|error| {
                    echo_agent::error::ReactError::Other(format!(
                        "verified application artifact resolution failed: {error}"
                    ))
                })?
                .ok_or_else(|| {
                    echo_agent::error::ReactError::Other(
                        "artifact is not present in the captured verified application package"
                            .into(),
                    )
                })?;
            if resolved.sha256.len() != 64
                || !resolved.sha256.chars().all(|ch| ch.is_ascii_hexdigit())
                || expected_sha256
                    .is_some_and(|expected| !expected.eq_ignore_ascii_case(&resolved.sha256))
            {
                return Err(echo_agent::error::ReactError::Other(
                    "verified artifact does not match its expected length or SHA-256".into(),
                ));
            }
            if !resolved.root.is_absolute() || !resolved.path.starts_with(&resolved.root) {
                return Err(echo_agent::error::ReactError::Other(
                    "verified artifact path escaped its managed root".into(),
                ));
            }
            let path = resolved
                .path
                .strip_prefix(&resolved.root)
                .map_err(|error| {
                    echo_agent::error::ReactError::Other(format!(
                        "verified artifact path is not relative to its managed root: {error}"
                    ))
                })?;
            if path.as_os_str().is_empty()
                || path.components().any(|component| {
                    matches!(
                        component,
                        std::path::Component::ParentDir
                            | std::path::Component::RootDir
                            | std::path::Component::Prefix(_)
                    )
                })
            {
                return Err(echo_agent::error::ReactError::Other(
                    "verified artifact has an invalid managed relative path".into(),
                ));
            }
            Ok(Some(echo_agent::tools::ArtifactReadResolution {
                path: path.to_path_buf(),
                root: resolved.root,
                byte_length: resolved.byte_length,
                sha256: resolved.sha256,
            }))
        })
    }

    fn stream_output<'a>(
        &'a self,
        context: &'a echo_agent::tools::ToolContext,
        channel: echo_agent::tools::ToolOutputChannel,
        chunk: &'a str,
    ) -> futures::future::BoxFuture<'a, echo_agent::error::Result<()>> {
        Box::pin(async move {
            let call = context
                .call_id
                .as_deref()
                .filter(|value| !value.trim().is_empty())
                .map(str::to_owned);
            // Once a batch fails, leave its uncommitted tail bounded and let
            // terminal_result discard it only after the real result commits.
            if call.as_ref().is_some_and(|call| {
                self.stream_capture_incomplete
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .contains(call)
            }) {
                return Ok(());
            }
            let result = async {
                self.validate(context)
                    .map_err(echo_agent::error::ReactError::Other)?;
                let store = self.resources.store.as_ref().ok_or_else(|| {
                    echo_agent::error::ReactError::Other(
                        "tool stream lost its original runtime owner".into(),
                    )
                })?;
                let _io = store
                    .workspace_io_from_tool_context(context)
                    .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
                let repository = self.repository.clone().ok_or_else(|| {
                    echo_agent::error::ReactError::Other(
                        "tool stream lost its captured repository owner".into(),
                    )
                })?;
                let call = call.clone().ok_or_else(|| {
                    echo_agent::error::ReactError::Other(
                        "tool stream has no original call identity".into(),
                    )
                })?;
                let scope = self.resources.execution_scope.workspace_id().to_owned();
                let owner = if self.session_id.is_some() {
                    crate::tool_execution::ToolExecutionOwner::Subagent {
                        subagent_run_id: self
                            .identity
                            .execution_id
                            .as_ref()
                            .ok_or_else(|| {
                                echo_agent::error::ReactError::Other(
                                    "child stream has no captured execution".into(),
                                )
                            })?
                            .to_string(),
                    }
                } else {
                    crate::tool_execution::ToolExecutionOwner::Chat {
                        message_id: self
                            .identity
                            .message_id
                            .as_ref()
                            .map(ToString::to_string)
                            .unwrap_or_else(|| self.identity.turn_id.to_string()),
                    }
                };
                let channel = match channel {
                    echo_agent::tools::ToolOutputChannel::Stdout => {
                        crate::tool_execution::ToolExecutionDetailChannel::Stdout
                    }
                    echo_agent::tools::ToolOutputChannel::Stderr => {
                        crate::tool_execution::ToolExecutionDetailChannel::Stderr
                    }
                    echo_agent::tools::ToolOutputChannel::Log => {
                        crate::tool_execution::ToolExecutionDetailChannel::Log
                    }
                };
                let chunk = chunk.to_owned();
                tokio::task::spawn_blocking(move || {
                    repository.project_stream(&scope, &owner, &call, channel, &chunk)
                })
                .await
                .map_err(|error| {
                    echo_agent::error::ReactError::Other(format!(
                        "original tool stream persistence task failed: {error}"
                    ))
                })?
                .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
                Ok(())
            }
            .await;
            if result.is_err()
                && let Some(call) = call
            {
                self.stream_capture_incomplete
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .insert(call);
            }
            result
        })
    }

    fn terminal_result<'a>(
        &'a self,
        context: &'a echo_agent::tools::ToolContext,
        result: &'a echo_agent::tools::ToolResult,
    ) -> futures::future::BoxFuture<'a, echo_agent::error::Result<()>> {
        Box::pin(async move {
            self.validate(context)
                .map_err(echo_agent::error::ReactError::Other)?;
            let database = self.database.clone().ok_or_else(|| {
                echo_agent::error::ReactError::Other(
                    "tool result lost its original SQL owner".into(),
                )
            })?;
            let repository = self.repository.clone().ok_or_else(|| {
                echo_agent::error::ReactError::Other(
                    "tool result lost its captured repository owner".into(),
                )
            })?;
            if !repository
                .shares_database_owner(&database)
                .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?
            {
                return Err(echo_agent::error::ReactError::Other(
                    "tool repository differs from its captured database owner".into(),
                ));
            }
            let store = self.resources.store.as_ref().ok_or_else(|| {
                echo_agent::error::ReactError::Other(
                    "tool result lost its original runtime owner".into(),
                )
            })?;
            let _io = store
                .workspace_io_from_tool_context(context)
                .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
            let invocation = context
                .canonical_invocation
                .as_deref()
                .ok_or_else(|| {
                    echo_agent::error::ReactError::Other(
                        "tool result has no final canonical invocation".into(),
                    )
                })?
                .clone();
            let call = context
                .call_id
                .as_deref()
                .filter(|call| !call.trim().is_empty())
                .ok_or_else(|| {
                    echo_agent::error::ReactError::Other(
                        "tool result has no original call identity".into(),
                    )
                })?
                .to_owned();
            let stream_capture_complete = !self
                .stream_capture_incomplete
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .contains(&call);
            let stream_call = call.clone();
            let identity = self.identity.clone();
            let scope = self.resources.execution_scope.workspace_id().to_owned();
            let owner = if self.session_id.is_some() {
                crate::tool_execution::ToolExecutionOwner::Subagent {
                    subagent_run_id: identity
                        .execution_id
                        .as_ref()
                        .ok_or_else(|| {
                            echo_agent::error::ReactError::Other(
                                "child tool result has no captured execution".into(),
                            )
                        })?
                        .to_string(),
                }
            } else {
                crate::tool_execution::ToolExecutionOwner::Chat {
                    message_id: identity
                        .message_id
                        .as_ref()
                        .map(ToString::to_string)
                        .unwrap_or_else(|| identity.turn_id.to_string()),
                }
            };
            let output_artifacts = context.output_artifacts.clone();
            let result = result.clone();
            tokio::task::spawn_blocking(move || {
                if let Some(config) = output_artifacts {
                    repository.register_artifact_config(config);
                }
                repository
                    .save_terminal_result(
                        &database,
                        crate::tool_execution::ToolExecutionStart {
                            workspace_id: &scope,
                            owner,
                            conversation_id: identity
                                .conversation_id
                                .as_ref()
                                .map(|id| id.as_str()),
                            run_id: identity.run_id.as_ref().map(|id| id.as_str()),
                            call_id: &call,
                            invocation: &invocation,
                        },
                        &result,
                        stream_capture_complete,
                    )
                    .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
                Ok::<(), echo_agent::error::ReactError>(())
            })
            .await
            .map_err(|error| {
                echo_agent::error::ReactError::Other(format!(
                    "original tool result task failed: {error}"
                ))
            })??;
            self.stream_capture_incomplete
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .remove(&stream_call);
            Ok(())
        })
    }

    fn before_effect<'a>(
        &'a self,
        context: &'a echo_agent::tools::ToolContext,
        invocation: &'a echo_agent::agent::ToolInvocation,
    ) -> futures::future::BoxFuture<'a, echo_agent::error::Result<()>> {
        Box::pin(async move {
            self.validate(context)
                .map_err(echo_agent::error::ReactError::Other)?;
            if self.resources.cancel.is_cancelled()
                || context
                    .cancel
                    .as_ref()
                    .is_some_and(|cancel| cancel.is_cancelled())
            {
                return Err(echo_agent::error::ReactError::Other(
                    "original tool invocation was cancelled before effects".into(),
                ));
            }
            if context.canonical_invocation.as_deref() != Some(invocation) {
                return Err(echo_agent::error::ReactError::Other(
                    "tool scope did not receive the final canonical invocation".into(),
                ));
            }
            let call = context
                .call_id
                .as_deref()
                .filter(|call| !call.trim().is_empty())
                .ok_or_else(|| {
                    echo_agent::error::ReactError::Other(
                        "tool effect has no original call identity".into(),
                    )
                })?
                .to_string();
            let database = self.database.clone().ok_or_else(|| {
                echo_agent::error::ReactError::Other(
                    "tool effect lost its original SQL owner".into(),
                )
            })?;
            let store = self.resources.store.clone().ok_or_else(|| {
                echo_agent::error::ReactError::Other("tool effect lost its original runtime".into())
            })?;
            let repository = self.repository.clone().ok_or_else(|| {
                echo_agent::error::ReactError::Other(
                    "tool effect lost its captured repository owner".into(),
                )
            })?;
            let _io = store
                .workspace_io_from_tool_context(context)
                .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
            let identity = self.identity.clone();
            let session = self.session_id.clone();
            let lineage = self.lineage.clone();
            let context = context.clone();
            let invocation = invocation.clone();
            let scope = self.resources.execution_scope.workspace_id().to_string();
            let original_cancel = self.resources.cancel.clone();
            let frozen = self.frozen.clone();
            tokio::task::spawn_blocking(move || {
                let fail=|error:crate::tasks::task_runtime::StoreError|match error {
                    crate::tasks::task_runtime::StoreError::React(error)=>error,
                    other=>echo_agent::error::ReactError::Other(other.to_string()),
                };
                let epoch=store.owner_process_epoch().map_err(fail)?;
                let owner=match session.as_ref() {
                    Some(_)=>crate::tool_execution::ToolExecutionOwner::Subagent {
                        subagent_run_id:identity.execution_id.as_ref().ok_or_else(||echo_agent::error::ReactError::Other("child tool has no captured execution".into()))?.to_string(),
                    },
                    None=>crate::tool_execution::ToolExecutionOwner::Chat {
                        message_id:identity.message_id.as_ref().map(ToString::to_string).unwrap_or_else(||identity.turn_id.to_string()),
                    },
                };
                let start=crate::tool_execution::ToolExecutionStart {
                    workspace_id:&scope,owner,
                    conversation_id:identity.conversation_id.as_ref().map(|id|id.as_str()),
                    run_id:identity.run_id.as_ref().map(|id|id.as_str()),call_id:&call,invocation:&invocation,
                };
                repository.admit_tool_start(&database,start,|connection| {
                    if original_cancel.is_cancelled() || context.cancel.as_ref().is_some_and(|cancel|cancel.is_cancelled()) {
                        return Err(echo_agent::error::ReactError::Other("tool invocation cancelled before original admission transaction".into()));
                    }
                    if let Some(run_id)=identity.run_id.as_ref() {
                        let state=crate::tasks::task_runtime::business_tables::load_run_state_in_connection(connection,&scope,run_id.as_str())
                            .map_err(|error|echo_agent::error::ReactError::Other(error.to_string()))?
                            .ok_or_else(||echo_agent::error::ReactError::Other("tool original Run current state is missing".into()))?;
                        if let Some(frozen)=frozen.as_ref() {
                            // 04c：同一事务里的 TaskMode 绑定必须仍是接纳时冻结的摘要；
                            // 变化时在 tool start 写入之前拒绝（零 effect）。
                            frozen.verify_mode_binding(state.domain_binding.as_ref())
                                .map_err(echo_agent::error::ReactError::Other)?;
                        }
                        let run_owner=crate::tasks::task_runtime::work_arrangement::WorkRecordIdentity {
                            database_id:database.database_id().into(),product_data_generation:database.product_data_generation().into(),
                            scope_id:scope.clone(),scope_generation:database.product_data_generation().into(),
                            owner_run_id:run_id.to_string(),owner_conversation_id:state.run.conversation_id.clone(),
                        };
                        let execution=identity.execution_id.as_ref().ok_or_else(||echo_agent::error::ReactError::Other("tool Run requires its captured execution identity".into()))?;
                        if let Some(session_id)=session.as_ref() {
                            use crate::tasks::task_runtime::agent_invocation_store::{AgentInvocationEffectSource,AgentInvocationStore};
                            AgentInvocationStore::validate_effect_source(connection,AgentInvocationEffectSource {
                                parent_owner:&run_owner,session_id,execution_id:execution.as_str(),
                                conversation_id:identity.conversation_id.as_ref().ok_or_else(||echo_agent::error::ReactError::Other("child original conversation missing".into()))?.as_str(),
                                turn_id:identity.turn_id.as_str(),role:lineage.as_ref().and_then(|lineage|lineage.agent_name.as_deref()),producer_epoch:epoch,
                            }).map_err(|error|echo_agent::error::ReactError::Other(error.to_string()))?;
                        } else {
                            if state.run.status!=crate::tasks::task_runtime::TaskRunStatus::Running
                                || state.continuation.as_ref().and_then(|continuation|continuation.active_turn.as_ref())
                                    .is_none_or(|turn|turn.turn_id!=identity.turn_id.as_str() || turn.status!=crate::tasks::task_runtime::RunTurnStatus::Running) {
                                return Err(echo_agent::error::ReactError::Other("primary tool no longer owns its active original RunTurn".into()));
                            }
                            store.validate_primary_tool_effect_in_connection(connection,&run_owner,&identity,epoch).map_err(fail)?;
                        }
                    }
                    Ok(())
                }).map_err(|error|echo_agent::error::ReactError::Other(error.to_string()))?;
                Ok(())
            }).await.map_err(|error|echo_agent::error::ReactError::Other(format!("original tool admission task failed: {error}")))?
        })
    }

    fn scope<'a>(
        &'a self,
        context: &'a echo_agent::tools::ToolContext,
        future: futures::future::BoxFuture<
            'a,
            echo_agent::error::Result<echo_agent::tools::ToolResult>,
        >,
    ) -> futures::future::BoxFuture<'a, echo_agent::error::Result<echo_agent::tools::ToolResult>>
    {
        Box::pin(async move {
            self.validate(context)
                .map_err(echo_agent::error::ReactError::Other)?;
            let store = self.resources.store.as_ref().ok_or_else(|| {
                echo_agent::error::ReactError::Other("task-tool runtime owner was lost".into())
            })?;
            let _generation = store
                .lease_foreground_generation()
                .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
            self.validate(context)
                .map_err(echo_agent::error::ReactError::Other)?;
            let owner = self
                .cell_access_scope
                .lock()
                .map_err(|_| {
                    echo_agent::error::ReactError::Other(
                        "command-cell owner lock is poisoned".into(),
                    )
                })?
                .clone();
            CURRENT_CELL_ACCESS_SCOPE
                .scope(owner, with_chat_resources(self.resources.clone(), future))
                .await
        })
    }
}

tokio::task_local! {
    /// The chat resources for the current turn, if any. `None` outside a
    /// `drive_chat` scope (e.g. cron, tests).
    static CURRENT_CHAT_RESOURCES: Arc<ChatResources>;
    static CURRENT_CELL_ACCESS_SCOPE: Option<String>;
}

pub(crate) fn current_cell_access_scope() -> Option<String> {
    CURRENT_CELL_ACCESS_SCOPE
        .try_with(Clone::clone)
        .ok()
        .flatten()
}

/// Run `f` with `res` scoped as the current chat resources. Async because the
/// scope spans `.await` points in `drive_chat`'s stream loop and any tool the
/// agent calls mid-ReAct.
pub async fn with_chat_resources<R>(
    res: Arc<ChatResources>,
    f: impl std::future::Future<Output = R>,
) -> R {
    CURRENT_CHAT_RESOURCES.scope(res, f).await
}

/// Read the current chat resources (set by `drive_chat`). `None` outside a
/// chat turn. Sync-callable so tools can read it without an async context.
pub fn current_chat_resources() -> Option<Arc<ChatResources>> {
    CURRENT_CHAT_RESOURCES.try_with(|r| r.clone()).ok()
}

#[cfg(test)]
mod tests;
