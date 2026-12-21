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
mod tests {
    use super::*;

    #[test]
    fn process_write_admission_uses_capabilities_and_does_not_trust_names_or_dry_run() {
        let write = echo_agent::tools::ToolCapabilities::mutating(
            echo_agent::tools::ToolRiskLevel::Standard,
            vec![echo_agent::tools::permission::ToolPermission::Write],
        );
        let read = echo_agent::tools::ToolCapabilities::read_only(Vec::new());
        assert!(requires_process_write_permit(&write));
        assert!(!requires_process_write_permit(&read));
        // A write-capable tool remains bounded even when its arguments contain
        // a caller-controlled dry_run field. The selected Tool metadata is the
        // authority for the resource class.
        assert!(requires_process_write_permit(&write));
    }

    #[tokio::test]
    async fn application_scope_write_admission_reaches_five_request_barrier_and_drains()
    -> anyhow::Result<()> {
        let (resources, identity) = scoped_fixture()?;
        let scope = ChatToolExecutionScope::capture_root(resources, identity.clone())
            .map_err(anyhow::Error::msg)?;
        let context = original_context(&identity);
        let capabilities = echo_agent::tools::ToolCapabilities::mutating(
            echo_agent::tools::ToolRiskLevel::Standard,
            vec![echo_agent::tools::permission::ToolPermission::Write],
        );
        let invocation = echo_agent::agent::ToolInvocation {
            requested_name: "application-write".into(),
            requested_args: serde_json::json!({"dry_run": true}),
            name: "application-write".into(),
            args: serde_json::json!({"dry_run": true}),
            rewrites: Vec::new(),
        };
        let governor = crate::tasks::task_runtime::executor::process_execution_governor();
        let before = governor.snapshot_for_test().write_active;
        let limit = governor.snapshot_for_test().write_limit;
        let available = limit.saturating_sub(before);
        let mut guards = Vec::new();
        for _ in 0..available {
            guards.push(
                scope
                    .acquire_effect(&context, &invocation, 0, capabilities.clone())
                    .await?
                    .ok_or_else(|| anyhow::anyhow!("write capability did not acquire"))?,
            );
        }
        assert_eq!(governor.snapshot_for_test().write_active, limit);

        let cancel = CancellationToken::new();
        let waiter_cancel = cancel.clone();
        let waiter_scope = scope.clone();
        let mut waiter_context = context.clone();
        waiter_context.cancel = Some(Arc::new(waiter_cancel.clone()));
        let waiter_invocation = invocation.clone();
        let waiter = tokio::spawn(async move {
            waiter_scope
                .acquire_effect(&waiter_context, &waiter_invocation, 1, capabilities)
                .await
        });
        tokio::task::yield_now().await;
        cancel.cancel();
        let outcome = waiter.await?;
        assert!(matches!(
            outcome,
            Err(echo_agent::error::ReactError::Agent(error))
                if matches!(error.as_ref(), echo_agent::error::AgentError::Cancelled(_))
        ));

        drop(guards);
        assert_eq!(governor.snapshot_for_test().write_active, before);
        Ok(())
    }

    struct NoopSink;
    impl ChatSink for NoopSink {
        fn on_event(&self, _: crate::chat_driver::ChatDriverEvent) -> bool {
            true
        }
    }

    struct PhysicalWriteProbe {
        calls: Arc<std::sync::atomic::AtomicUsize>,
        release: CancellationToken,
    }

    impl echo_agent::tools::Tool for PhysicalWriteProbe {
        fn name(&self) -> &str {
            "write_file"
        }

        fn description(&self) -> &str {
            "controlled write probe"
        }

        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "content": {"type": "string"}
                },
                "required": ["path", "content"]
            })
        }

        fn permissions(&self) -> Vec<echo_agent::tools::permission::ToolPermission> {
            vec![echo_agent::tools::permission::ToolPermission::Write]
        }

        fn execute_with_context<'a>(
            &'a self,
            _parameters: echo_agent::tools::ToolParameters,
            _context: &'a echo_agent::tools::ToolContext,
        ) -> futures::future::BoxFuture<'a, echo_agent::error::Result<echo_agent::tools::ToolResult>>
        {
            Box::pin(async move {
                self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                self.release.cancelled().await;
                Ok(echo_agent::tools::ToolResult::success(
                    "controlled write done",
                ))
            })
        }
    }

    #[tokio::test]
    async fn real_tool_manager_write_route_holds_process_permit_until_tool_returns()
    -> anyhow::Result<()> {
        let AdmittedEffectFixture {
            resources,
            scope,
            mut context,
            invocation,
        } = admitted_effect_fixture()?;
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let release = CancellationToken::new();
        let manager = echo_agent::tools::ToolManager::new();
        manager.register(Box::new(PhysicalWriteProbe {
            calls: calls.clone(),
            release: release.clone(),
        }));
        context.canonical_invocation = Some(Arc::new(invocation.clone()));
        context.tool_execution_scope = Some(scope);
        let parameters: echo_agent::tools::ToolParameters =
            serde_json::from_value(invocation.args.clone())?;
        let governor = crate::tasks::task_runtime::executor::process_execution_governor();
        let before = governor.snapshot_for_test().write_active;
        let manager_task = tokio::spawn(async move {
            manager
                .execute_tool_with_context("write_file", parameters, &context)
                .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while calls.load(std::sync::atomic::Ordering::SeqCst) == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("ToolManager reached the physical write probe");
        assert_eq!(
            governor.snapshot_for_test().write_active,
            before.saturating_add(1)
        );
        release.cancel();
        let result = manager_task.await??;
        assert!(result.success);
        assert_eq!(governor.snapshot_for_test().write_active, before);
        drop(resources);
        Ok(())
    }

    // 只观察第五路真实写许可的等待点。其余行为全部由原作用域执行。
    struct ObservedWriteScope {
        inner: Arc<dyn echo_agent::tools::ToolExecutionScope>,
        waiting: Arc<tokio::sync::Notify>,
    }

    impl echo_agent::tools::ToolExecutionScope for ObservedWriteScope {
        fn acquire_effect<'a>(
            &'a self,
            context: &'a echo_agent::tools::ToolContext,
            invocation: &'a echo_agent::agent::ToolInvocation,
            attempt: usize,
            capabilities: echo_agent::tools::ToolCapabilities,
        ) -> futures::future::BoxFuture<
            'a,
            echo_agent::error::Result<Option<echo_agent::tools::InvocationResourceGuard>>,
        > {
            let mut admission =
                self.inner
                    .acquire_effect(context, invocation, attempt, capabilities);
            Box::pin(std::future::poll_fn(move |cx| {
                let state = admission.as_mut().poll(cx);
                // 原 acquire_effect 只有 acquire_write 一个 await。
                if state.is_pending() {
                    self.waiting.notify_one();
                }
                state
            }))
        }

        fn pin_conversation_authority(
            &self,
            authority: &echo_agent::memory::ConversationProjectionAuthority,
        ) -> echo_agent::error::Result<()> {
            self.inner.pin_conversation_authority(authority)
        }

        fn permission_scope_id(
            &self,
            context: &echo_agent::tools::ToolContext,
            conversation: Option<&echo_agent::memory::ConversationProjectionAuthority>,
        ) -> echo_agent::error::Result<Option<String>> {
            self.inner.permission_scope_id(context, conversation)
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
            self.inner
                .resolve_artifact(context, original_path, expected_sha256)
        }

        fn stream_output<'a>(
            &'a self,
            context: &'a echo_agent::tools::ToolContext,
            channel: echo_agent::tools::ToolOutputChannel,
            chunk: &'a str,
        ) -> futures::future::BoxFuture<'a, echo_agent::error::Result<()>> {
            self.inner.stream_output(context, channel, chunk)
        }

        fn terminal_result<'a>(
            &'a self,
            context: &'a echo_agent::tools::ToolContext,
            result: &'a echo_agent::tools::ToolResult,
        ) -> futures::future::BoxFuture<'a, echo_agent::error::Result<()>> {
            self.inner.terminal_result(context, result)
        }

        fn before_effect<'a>(
            &'a self,
            context: &'a echo_agent::tools::ToolContext,
            invocation: &'a echo_agent::agent::ToolInvocation,
        ) -> futures::future::BoxFuture<'a, echo_agent::error::Result<()>> {
            self.inner.before_effect(context, invocation)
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
            self.inner.scope(context, future)
        }
    }

    struct BlockingPhysicalWriteTool {
        name: String,
        inner: echo_agent::tools::files::files::WriteFileTool,
        started: Arc<std::sync::atomic::AtomicUsize>,
        release: CancellationToken,
    }

    impl echo_agent::tools::Tool for BlockingPhysicalWriteTool {
        fn name(&self) -> &str {
            &self.name
        }

        fn description(&self) -> &str {
            "isolated physical write probe"
        }

        fn parameters(&self) -> serde_json::Value {
            self.inner.parameters()
        }

        fn permissions(&self) -> Vec<echo_agent::tools::permission::ToolPermission> {
            vec![echo_agent::tools::permission::ToolPermission::Write]
        }

        fn execute_with_context<'a>(
            &'a self,
            parameters: echo_agent::tools::ToolParameters,
            context: &'a echo_agent::tools::ToolContext,
        ) -> futures::future::BoxFuture<'a, echo_agent::error::Result<echo_agent::tools::ToolResult>>
        {
            Box::pin(async move {
                let result = self.inner.execute_with_context(parameters, context).await?;
                self.started
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                self.release.cancelled().await;
                Ok(result)
            })
        }
    }

    #[tokio::test]
    async fn five_real_writes_use_independent_identities_cancel_waiter_and_reenter()
    -> anyhow::Result<()> {
        let governor = crate::tasks::task_runtime::executor::process_execution_governor();
        assert_eq!(governor.snapshot_for_test().write_active, 0);
        assert_eq!(governor.snapshot_for_test().write_limit, 4);
        let started = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let release = CancellationToken::new();
        let manager = Arc::new(echo_agent::tools::ToolManager::new());
        let mut roots = Vec::new();
        let mut calls = Vec::new();
        for index in 0..4 {
            let root = tempfile::tempdir()?;
            let name = format!("write_file_{index}");
            let file = format!("physical-{index}.txt");
            manager.register(Box::new(BlockingPhysicalWriteTool {
                name: name.clone(),
                inner: echo_agent::tools::files::files::WriteFileTool::with_base_dir(
                    root.path().to_path_buf(),
                ),
                started: started.clone(),
                release: release.clone(),
            }));
            let (resources, identity) = physical_write_fixture(index, root.path())?;
            let cancel = resources.cancel.clone();
            let scope = ChatToolExecutionScope::capture_root(resources, identity.clone())
                .map_err(anyhow::Error::msg)?;
            let args = serde_json::json!({
                "path": file,
                "content": format!("physical-{index}")
            });
            let invocation = echo_agent::agent::ToolInvocation {
                requested_name: name.clone(),
                requested_args: args.clone(),
                name: name.clone(),
                args,
                rewrites: Vec::new(),
            };
            let mut context = original_context(&identity);
            context.call_id = Some(format!("physical-call-{index}"));
            context.canonical_invocation = Some(Arc::new(invocation.clone()));
            context.tool_execution_scope = Some(scope);
            context.cancel = Some(Arc::new(cancel));
            roots.push((root, file));
            calls.push((name, invocation, context));
        }

        let mut tasks = Vec::new();
        for (name, invocation, context) in calls {
            let manager = manager.clone();
            let parameters = serde_json::from_value(invocation.args)?;
            tasks.push(tokio::spawn(async move {
                manager
                    .execute_tool_with_context(&name, parameters, &context)
                    .await
            }));
        }
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while started.load(std::sync::atomic::Ordering::SeqCst) < 4 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .map_err(|_| anyhow::anyhow!("four writes did not enter the physical tool"))?;
        assert_eq!(started.load(std::sync::atomic::Ordering::SeqCst), 4);
        assert_eq!(governor.snapshot_for_test().write_active, 4);
        for (index, (root, file)) in roots.iter().enumerate() {
            assert_eq!(
                std::fs::read_to_string(root.path().join(file))?,
                format!("physical-{index}")
            );
        }

        let fifth_root = tempfile::tempdir()?;
        manager.register(Box::new(BlockingPhysicalWriteTool {
            name: "write_file_4".into(),
            inner: echo_agent::tools::files::files::WriteFileTool::with_base_dir(
                fifth_root.path().to_path_buf(),
            ),
            started: started.clone(),
            release: release.clone(),
        }));
        let (fifth_resources, fifth_identity) = physical_write_fixture(4, fifth_root.path())?;
        let fifth_cancel = fifth_resources.cancel.clone();
        let waiting = Arc::new(tokio::sync::Notify::new());
        let fifth_scope =
            ChatToolExecutionScope::capture_root(fifth_resources, fifth_identity.clone())
                .map_err(anyhow::Error::msg)?;
        let fifth_args = serde_json::json!({
            "path": "physical-4.txt",
            "content": "physical-4"
        });
        let fifth_invocation = echo_agent::agent::ToolInvocation {
            requested_name: "write_file_4".into(),
            requested_args: fifth_args.clone(),
            name: "write_file_4".into(),
            args: fifth_args,
            rewrites: Vec::new(),
        };
        let mut fifth_context = original_context(&fifth_identity);
        fifth_context.call_id = Some("physical-call-4".into());
        fifth_context.canonical_invocation = Some(Arc::new(fifth_invocation.clone()));
        fifth_context.tool_execution_scope = Some(Arc::new(ObservedWriteScope {
            inner: fifth_scope,
            waiting: waiting.clone(),
        }));
        fifth_context.cancel = Some(Arc::new(fifth_cancel.clone()));
        let mut fifth_future = Box::pin(manager.execute_tool_with_context(
            "write_file_4",
            serde_json::from_value(fifth_invocation.args.clone())?,
            &fifth_context,
        ));
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            tokio::select! {
                _ = waiting.notified() => Ok::<(), anyhow::Error>(()),
                _ = &mut fifth_future => anyhow::bail!("fifth write returned before waiting for a permit"),
            }
        }).await.map_err(|_| anyhow::anyhow!("fifth write never waited for admission"))??;
        assert_eq!(governor.snapshot_for_test().write_active, 4);
        assert_eq!(started.load(std::sync::atomic::Ordering::SeqCst), 4);
        assert!(!fifth_root.path().join("physical-4.txt").exists());
        fifth_cancel.cancel();
        let fifth_result = tokio::time::timeout(std::time::Duration::from_secs(2), fifth_future)
            .await
            .map_err(|_| anyhow::anyhow!("fifth cancellation timed out"))?;
        assert!(matches!(
            fifth_result,
            Err(echo_agent::error::ReactError::Agent(error))
                if matches!(error.as_ref(), echo_agent::error::AgentError::Cancelled(_))
        ));
        assert!(!fifth_root.path().join("physical-4.txt").exists());

        assert_eq!(started.load(std::sync::atomic::Ordering::SeqCst), 4);
        assert_eq!(governor.snapshot_for_test().write_active, 4);
        release.cancel();
        for task in tasks {
            let joined = tokio::time::timeout(std::time::Duration::from_secs(2), task)
                .await
                .map_err(|_| anyhow::anyhow!("physical write join timed out"))?;
            let result = joined??;
            assert!(result.success);
        }
        assert_eq!(governor.snapshot_for_test().write_active, 0);
        assert_eq!(started.load(std::sync::atomic::Ordering::SeqCst), 4);
        assert!(!fifth_root.path().join("physical-4.txt").exists());
        for (index, (root, file)) in roots.into_iter().enumerate() {
            assert_eq!(
                std::fs::read_to_string(root.path().join(file))?,
                format!("physical-{index}")
            );
        }

        let final_root = tempfile::tempdir()?;
        let reentered = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        manager.register(Box::new(BlockingPhysicalWriteTool {
            name: "write_file_released".into(),
            inner: echo_agent::tools::files::files::WriteFileTool::with_base_dir(
                final_root.path().to_path_buf(),
            ),
            started: reentered.clone(),
            release: release.clone(),
        }));
        let (final_resources, final_identity) = physical_write_fixture(6, final_root.path())?;
        let final_cancel = final_resources.cancel.clone();
        let final_scope =
            ChatToolExecutionScope::capture_root(final_resources, final_identity.clone())
                .map_err(anyhow::Error::msg)?;
        let final_args = serde_json::json!({"path":"released.txt","content":"released"});
        let final_invocation = echo_agent::agent::ToolInvocation {
            requested_name: "write_file_released".into(),
            requested_args: final_args.clone(),
            name: "write_file_released".into(),
            args: final_args,
            rewrites: Vec::new(),
        };
        let mut final_context = original_context(&final_identity);
        final_context.call_id = Some("physical-call-6".into());
        final_context.canonical_invocation = Some(Arc::new(final_invocation.clone()));
        final_context.tool_execution_scope = Some(final_scope);
        final_context.cancel = Some(Arc::new(final_cancel));
        let final_result = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            manager.execute_tool_with_context(
                "write_file_released",
                serde_json::from_value(final_invocation.args)?,
                &final_context,
            ),
        )
        .await
        .map_err(|_| anyhow::anyhow!("released write timed out"))??;
        assert!(final_result.success);
        assert_eq!(reentered.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(
            std::fs::read_to_string(final_root.path().join("released.txt"))?,
            "released"
        );
        assert_eq!(governor.snapshot_for_test().write_active, 0);
        Ok(())
    }

    fn scoped_fixture() -> anyhow::Result<(Arc<ChatResources>, echo_agent::agent::EventIdentity)> {
        let database = echo_agent::sqlite::SqliteDatabase::open_in_memory_core(
            echo_agent::sqlite::DatabaseKind::Workspace,
            "scope-generation",
            Some("scope-a"),
        )?;
        let store = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
            database, "scope-a",
        )?);
        let resources = Arc::new(ChatResources {
            notification_source: None,
            execution_scope: crate::workspace::WorkspaceExecutionScope::workspace(
                &crate::workspace::WorkspaceId::from_name("scope-a"),
                std::path::PathBuf::from("/scoped-fixture"),
            ),
            workspace_io_receipt: None,
            pool: None,
            store: Some(store),
            sink: Arc::new(NoopSink),
            webhook_emitter: None,
            conv_id: Some("original-conversation".into()),
            root_message_id: "original-message".into(),
            attachments: Vec::new(),
            cancel: CancellationToken::new(),
            review_integration: None,
            memory_generation: None,
            human_loop_provider: None,
        });
        let identity = echo_agent::agent::EventIdentity::for_chat(
            resources.conv_id.clone(),
            "original-turn",
            resources.root_message_id.clone(),
            None,
        )?
        .with_execution_id("original-execution")?;
        Ok((resources, identity))
    }

    fn physical_write_fixture(
        index: usize,
        root: &std::path::Path,
    ) -> anyhow::Result<(Arc<ChatResources>, echo_agent::agent::EventIdentity)> {
        use crate::tasks::task_runtime::{
            AttendedMode, DomainProfile, RunTurnOrigin, TaskRunStatus, TurnVisibility,
        };

        let (mut resources, _) = scoped_fixture()?;
        let chat = Arc::get_mut(&mut resources)
            .ok_or_else(|| anyhow::anyhow!("write fixture already shared"))?;
        let conversation = format!("physical-conversation-{index}");
        let message = format!("physical-message-{index}");
        let run = format!("physical-run-{index}");
        chat.conv_id = Some(conversation.clone());
        chat.root_message_id = message.clone();
        chat.execution_scope = crate::workspace::WorkspaceExecutionScope::workspace(
            &crate::workspace::WorkspaceId::from_name("scope-a"),
            root.to_path_buf(),
        );
        let store = chat
            .store
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("store missing"))?;
        let identity = echo_agent::agent::EventIdentity::for_chat(
            Some(conversation.clone()),
            format!("physical-turn-{index}"),
            message.clone(),
            None,
        )?
        .with_run_id(run.clone())?
        .with_execution_id(format!("physical-execution-{index}"))?;

        // 与 admitted_effect_fixture 相同，先由原库认领 RunTurn，再绑定真实主执行来源。
        store.create_run(
            &run,
            "scope-a",
            &conversation,
            &message,
            DomainProfile::General,
            "isolated physical write",
            "",
            AttendedMode::Attended,
        )?;
        store.configure_run_continuation(&run, true, false, None, None)?;
        store.transition_run(&run, TaskRunStatus::Running)?;
        store.claim_run_turn(
            &run,
            identity.turn_id.as_str(),
            RunTurnOrigin::User,
            TurnVisibility::Visible,
        )?;
        store.bind_native_primary_source(&run, &identity)?;
        Ok((resources, identity))
    }

    fn original_context(
        identity: &echo_agent::agent::EventIdentity,
    ) -> echo_agent::tools::ToolContext {
        echo_agent::tools::ToolContext {
            conversation_id: identity
                .conversation_id
                .as_ref()
                .map(|value| value.as_str().to_owned()),
            turn_id: Some(identity.turn_id.as_str().to_owned()),
            message_id: identity
                .message_id
                .as_ref()
                .map(|value| value.as_str().to_owned()),
            execution_id: identity
                .execution_id
                .as_ref()
                .map(|value| value.as_str().to_owned()),
            run_id: identity
                .run_id
                .as_ref()
                .map(|value| value.as_str().to_owned()),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn concurrent_child_results_keep_their_original_session_and_execution_owners()
    -> anyhow::Result<()> {
        use crate::tasks::task_runtime::{AttendedMode, DomainProfile};

        let (resources, _) = scoped_fixture()?;
        let store = resources
            .store
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("original runtime missing"))?;
        let mut child_scopes = Vec::new();
        let mut contexts = Vec::new();
        let mut invocations = Vec::new();
        for (suffix, conversation, message, session, execution) in [
            (
                "a",
                "child-conversation-a",
                "child-message-a",
                "session-a",
                "execution-a",
            ),
            (
                "b",
                "child-conversation-b",
                "child-message-b",
                "session-b",
                "execution-b",
            ),
        ] {
            let run_id = format!("child-run-{suffix}");
            store.create_run(
                &run_id,
                "scope-a",
                conversation,
                message,
                DomainProfile::General,
                "independent child result",
                "",
                AttendedMode::Attended,
            )?;
            let child_resources = ChatResources {
                notification_source: None,
                execution_scope: resources.execution_scope.clone(),
                workspace_io_receipt: resources.workspace_io_receipt.clone(),
                pool: resources.pool.clone(),
                store: resources.store.clone(),
                sink: resources.sink.clone(),
                webhook_emitter: resources.webhook_emitter.clone(),
                conv_id: Some(conversation.into()),
                root_message_id: message.into(),
                attachments: resources.attachments.clone(),
                cancel: resources.cancel.clone(),
                review_integration: resources.review_integration.clone(),
                memory_generation: resources.memory_generation.clone(),
                human_loop_provider: resources.human_loop_provider.clone(),
            };
            let identity = echo_agent::agent::EventIdentity::for_chat(
                Some(conversation.into()),
                format!("child-turn-{suffix}"),
                message,
                None,
            )?
            .with_run_id(run_id.clone())?
            .with_execution_id(execution)?;
            let child = echo_agent::tools::ExternalRunContext {
                agent_session_id: Some(session.into()),
                conversation_id: Some(conversation.into()),
                run_id: Some(run_id.clone()),
                turn_id: Some(identity.turn_id.as_str().into()),
                execution_id: Some(execution.into()),
                message_id: Some(message.into()),
                ..Default::default()
            };
            let scope = ChatToolExecutionScope::capture_child(
                Arc::new(child_resources),
                identity.clone(),
                &child,
            )
            .map_err(anyhow::Error::msg)?;
            let invocation = echo_agent::agent::ToolInvocation {
                requested_name: "read_file".into(),
                requested_args: serde_json::json!({"path":"same-name.md"}),
                name: "read_file".into(),
                args: serde_json::json!({"path":"same-name.md"}),
                rewrites: Vec::new(),
            };
            let context = echo_agent::tools::ToolContext {
                conversation_id: Some(conversation.into()),
                turn_id: Some(identity.turn_id.as_str().into()),
                message_id: Some(message.into()),
                run_id: Some(run_id),
                execution_id: Some(execution.into()),
                call_id: Some("same-call-id".into()),
                agent_session_id: Some(session.into()),
                canonical_invocation: Some(Arc::new(invocation.clone())),
                tool_execution_scope: Some(scope.clone()),
                ..Default::default()
            };
            child_scopes.push(scope);
            contexts.push(context);
            invocations.push(invocation);
        }
        let first = echo_agent::tools::ToolResult::success_json(serde_json::json!({
            "owner":"child-a", "opaque":"A🙂"
        }));
        let second = echo_agent::tools::ToolResult::failure(
            echo_agent::tools::ToolFailureCategory::Unavailable,
            "child B real failure",
        )
        .with_data(serde_json::json!({"owner":"child-b","exact":false}));
        let (left, right) = tokio::join!(
            child_scopes[0].terminal_result(&contexts[0], &first),
            child_scopes[1].terminal_result(&contexts[1], &second),
        );
        left?;
        right?;

        let database = store
            .sqlite_database()
            .ok_or_else(|| anyhow::anyhow!("database missing"))?;
        let repository = crate::tool_execution::ToolExecutionRepository::from_database(database)?;
        for (index, suffix, conversation, execution, expected) in [
            (0, "a", "child-conversation-a", "execution-a", first),
            (1, "b", "child-conversation-b", "execution-b", second),
        ] {
            let owner = crate::tool_execution::ToolExecutionOwner::Subagent {
                subagent_run_id: execution.into(),
            };
            let summary = repository
                .checked_summary_for("scope-a", &owner, "same-call-id")?
                .ok_or_else(|| anyhow::anyhow!("child {suffix} result missing"))?;
            assert_eq!(summary.conversation_id.as_deref(), Some(conversation));
            assert_eq!(summary.owner, owner);
            let detail = repository.detail_manifest("scope-a", &summary.detail_ref)?;
            assert_eq!(detail.invocation, invocations[index]);
            assert_eq!(
                serde_json::to_value(detail.result)?,
                serde_json::to_value(Some(expected))?
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn original_tool_scope_crosses_spawn_and_does_not_leak_outside_tool_poll()
    -> anyhow::Result<()> {
        let (resources, identity) = scoped_fixture()?;
        let weak = Arc::downgrade(&resources);
        let scope = ChatToolExecutionScope::capture(resources.clone(), identity.clone())
            .map_err(anyhow::Error::msg)?;
        drop(resources);
        assert!(current_chat_resources().is_none());
        tokio::spawn(async move {
            let context = original_context(&identity);
            scope
                .scope(
                    &context,
                    Box::pin(async move {
                        let original = current_chat_resources().ok_or_else(|| {
                            echo_agent::error::ReactError::Other(
                                "original tool scope absent".into(),
                            )
                        })?;
                        tokio::task::yield_now().await;
                        assert!(Arc::ptr_eq(&original, &current_chat_resources().unwrap()));
                        assert_eq!(original.execution_scope.workspace_id(), "scope-a");
                        assert_eq!(original.conv_id.as_deref(), Some("original-conversation"));
                        Ok(echo_agent::tools::ToolResult::success("original resources"))
                    }),
                )
                .await
        })
        .await??;
        assert!(current_chat_resources().is_none());
        assert!(
            weak.upgrade().is_none(),
            "finished tool retained the original resources"
        );
        Ok(())
    }

    #[tokio::test]
    async fn terminal_result_is_saved_by_the_captured_original_database_owner() -> anyhow::Result<()>
    {
        let (resources, identity) = scoped_fixture()?;
        let scope = ChatToolExecutionScope::capture_root(resources.clone(), identity.clone())
            .map_err(anyhow::Error::msg)?;
        let invocation = echo_agent::agent::ToolInvocation {
            requested_name: "read_file".into(),
            requested_args: serde_json::json!({"path":"original.md"}),
            name: "read_file".into(),
            args: serde_json::json!({"path":"original.md"}),
            rewrites: Vec::new(),
        };
        let context = echo_agent::tools::ToolContext {
            canonical_invocation: Some(Arc::new(invocation.clone())),
            call_id: Some("terminal-call".into()),
            tool_execution_scope: Some(scope.clone()),
            ..original_context(&identity)
        };
        let mut result = echo_agent::tools::ToolResult::success_json(serde_json::json!({
            "large": u64::MAX,
            "opaque": "signed original🙂",
        }));
        result.output = "approved terminal body".into();
        result.metadata.insert("source".into(), "read_cache".into());
        scope.terminal_result(&context, &result).await?;

        let database = resources
            .store
            .as_ref()
            .and_then(|store| store.sqlite_database())
            .ok_or_else(|| anyhow::anyhow!("captured database missing"))?;
        let repository = crate::tool_execution::ToolExecutionRepository::from_database(database)?;
        let owner = crate::tool_execution::ToolExecutionOwner::Chat {
            message_id: "original-message".into(),
        };
        let summary = repository
            .checked_summary_for("scope-a", &owner, "terminal-call")?
            .ok_or_else(|| anyhow::anyhow!("terminal result was not saved"))?;
        assert_eq!(
            summary.status,
            crate::tool_execution::ToolExecutionStatus::Succeeded
        );
        let saved = repository.detail_manifest("scope-a", &summary.detail_ref)?;
        assert_eq!(saved.invocation, invocation);
        assert_eq!(
            serde_json::to_value(saved.result)?,
            serde_json::to_value(Some(result))?
        );
        Ok(())
    }

    struct EmptyArtifactResolver(crate::application_backup::VerifiedManagedFile);
    impl crate::application_backup::VerifiedApplicationFileResolver for EmptyArtifactResolver {
        fn resolve(
            &self,
            _: crate::application_backup::ManagedFileKind,
            _: &std::path::Path,
            _: u64,
            _: &str,
        ) -> Result<
            Option<crate::application_backup::VerifiedManagedFile>,
            crate::application_backup::ApplicationBackupError,
        > {
            Ok(None)
        }
        fn resolve_declared(
            &self,
            _: crate::application_backup::ManagedFileKind,
            _: &std::path::Path,
        ) -> Result<
            Option<crate::application_backup::VerifiedManagedFile>,
            crate::application_backup::ApplicationBackupError,
        > {
            Ok(None)
        }
        fn resolve_artifact_reference(
            &self,
            _: &std::path::Path,
            _: Option<&str>,
        ) -> Result<
            Option<crate::application_backup::VerifiedManagedFile>,
            crate::application_backup::ApplicationBackupError,
        > {
            Ok(Some(self.0.clone()))
        }
    }

    #[tokio::test]
    async fn original_scope_preserves_verified_empty_artifact_length_and_validates_sha_and_owner()
    -> anyhow::Result<()> {
        use echo_agent::tools::ToolExecutionScope;
        let (resources, identity) = scoped_fixture()?;
        let database = resources
            .store
            .as_ref()
            .and_then(|store| store.sqlite_database())
            .ok_or_else(|| anyhow::anyhow!("original database missing"))?;
        let root = tempfile::tempdir()?;
        let trusted_root = root.path().canonicalize()?;
        let managed = crate::application_backup::VerifiedManagedFile {
            path: trusted_root.join("empty.log"),
            root: trusted_root.clone(),
            byte_length: 0,
            sha256: "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".into(),
        };
        std::fs::write(&managed.path, [])?;
        // Only the resolver's bytes are controlled here; identity/database
        // validation runs through the same private scope as production.
        let scope = ChatToolExecutionScope {
            resources,
            identity: identity.clone(),
            database_generation: Some(database.product_data_generation().into()),
            database: Some(database),
            repository: None,
            verified_application_files: Some(Arc::new(EmptyArtifactResolver(managed.clone()))),
            stream_capture_incomplete: Mutex::new(HashSet::new()),
            cell_access_scope: Mutex::new(None),
            is_child: false,
            lineage: None,
            session_id: None,
            parent_conversation_id: None,
            parent_turn_id: None,
            parent_message_id: None,
            session_resume: false,
            frozen: None,
        };
        let context = original_context(&identity);
        let original_path = trusted_root.join("source-missing/empty.log");
        let resolved = scope
            .resolve_artifact(&context, &original_path, Some(&managed.sha256))
            .await?
            .ok_or_else(|| anyhow::anyhow!("empty artifact was not resolved"))?;
        assert_eq!(resolved.byte_length, 0);
        assert_eq!(resolved.root, trusted_root);
        assert_eq!(resolved.path, std::path::PathBuf::from("empty.log"));
        assert_eq!(resolved.sha256, managed.sha256);
        assert!(!original_path.exists());
        assert!(
            scope
                .resolve_artifact(&context, &original_path, Some(&"0".repeat(64)))
                .await
                .is_err()
        );
        let foreign = echo_agent::tools::ToolContext {
            conversation_id: Some("foreign".into()),
            ..context
        };
        assert!(
            scope
                .resolve_artifact(&foreign, &original_path, None)
                .await
                .is_err()
        );
        Ok(())
    }

    struct StreamCaptureProbe {
        effects: Arc<std::sync::atomic::AtomicUsize>,
        eofs: Arc<std::sync::atomic::AtomicUsize>,
    }
    impl echo_agent::tools::Tool for StreamCaptureProbe {
        fn name(&self) -> &str {
            "capture_probe"
        }
        fn description(&self) -> &str {
            "produces three real output channels"
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type":"object"})
        }
        fn supports_streaming(&self) -> bool {
            true
        }
        fn execute_stream_with_context<'a>(
            &'a self,
            _: echo_agent::tools::ToolParameters,
            context: &echo_agent::tools::ToolContext,
        ) -> futures::future::BoxFuture<
            'a,
            echo_agent::error::Result<
                futures::stream::BoxStream<'a, echo_agent::tools::ToolStreamEvent>,
            >,
        > {
            let context = context.clone();
            Box::pin(async move {
                use std::sync::atomic::Ordering;
                self.effects.fetch_add(1, Ordering::SeqCst);
                let cancel = context.cancel.clone();
                let eofs = self.eofs.clone();
                Ok(Box::pin(futures::stream::unfold(0_u8, move |phase| {
                    let cancel = cancel.clone();
                    let eofs = eofs.clone();
                    async move {
                        use echo_agent::tools::{
                            ToolOutputChannel as Channel, ToolStreamEvent as Event,
                        };
                        assert!(!cancel.as_ref().is_some_and(|token| token.is_cancelled()));
                        let event = match phase {
                            0 => Event::Output {
                                channel: Channel::Stdout,
                                chunk: "SECRET stdout🙂".into(),
                            },
                            1 => Event::Output {
                                channel: Channel::Stderr,
                                chunk: "SECRET stderr🙂".into(),
                            },
                            2 => Event::Output {
                                channel: Channel::Log,
                                chunk: "SECRET log🙂".into(),
                            },
                            3 => Event::Complete(echo_agent::tools::ToolResult::success(
                                "SECRET terminal",
                            )),
                            _ => {
                                eofs.fetch_add(1, Ordering::SeqCst);
                                return None;
                            }
                        };
                        Some((event, phase + 1))
                    }
                }))
                    as futures::stream::BoxStream<
                        'a,
                        echo_agent::tools::ToolStreamEvent,
                    >)
            })
        }
    }
    struct ApproveCaptureOutput;
    impl echo_agent::guard::Guard for ApproveCaptureOutput {
        fn name(&self) -> &str {
            "approve_capture"
        }
        fn check<'a>(
            &'a self,
            _: &'a str,
            direction: echo_agent::guard::GuardDirection,
        ) -> futures::future::BoxFuture<'a, echo_agent::error::Result<echo_agent::guard::GuardResult>>
        {
            Box::pin(async move {
                Ok(
                    if direction == echo_agent::guard::GuardDirection::ToolOutput {
                        echo_agent::guard::GuardResult::Transform {
                            content: "approved terminal".into(),
                            reasons: vec!["test approval".into()],
                        }
                    } else {
                        echo_agent::guard::GuardResult::Pass
                    },
                )
            })
        }
    }

    #[tokio::test]
    async fn real_agent_stream_saves_original_channels_and_guarded_results_without_observer_writes()
    -> anyhow::Result<()> {
        use crate::tool_execution::{
            ToolExecutionDetailChannel as Channel, ToolExecutionOwner, ToolExecutionRepository,
        };
        use echo_agent::agent::{Agent, AgentEvent, AgentInvocationContext};
        use futures::StreamExt;
        use std::sync::atomic::{AtomicUsize, Ordering};
        for (guarded, fail_flush) in [(false, false), (false, true), (true, false)] {
            let (resources, identity) = scoped_fixture()?;
            let scope = ChatToolExecutionScope::capture_root(resources.clone(), identity.clone())
                .map_err(anyhow::Error::msg)?;
            let database = resources
                .store
                .as_ref()
                .and_then(|store| store.sqlite_database())
                .ok_or_else(|| anyhow::anyhow!("original database missing"))?;
            if fail_flush {
                database.transaction_blocking(None, |connection| {
                    connection.execute_batch("CREATE TRIGGER refuse_stream_capture BEFORE INSERT ON echo_agent_tool_output_chunk WHEN NEW.stream_kind='stream' BEGIN SELECT RAISE(ABORT, 'stream capture failed'); END;")
                        .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))
                })?;
            }
            let effects = Arc::new(AtomicUsize::new(0));
            let eofs = Arc::new(AtomicUsize::new(0));
            let mut builder = echo_agent::agent::ReactAgentBuilder::new()
                .model("test-model")
                .conversation_id("original-conversation")
                .conversation_store(Arc::new(
                    echo_agent::memory::SqliteConversationStore::from_database(database.clone())?,
                ))
                .state_store(Arc::new(
                    echo_agent::state::SqliteRuntimeStateStore::from_database(database.clone())?,
                ))
                .tool(Box::new(StreamCaptureProbe {
                    effects: effects.clone(),
                    eofs: eofs.clone(),
                }));
            if guarded {
                builder = builder.guard(Arc::new(ApproveCaptureOutput));
            }
            let mut agent = builder.build()?;
            agent.set_llm_client(Arc::new(
                echo_agent::testing::MockLlmClient::new()
                    .then_tool_call("capture-call", "capture_probe", "{}")
                    .with_response("done"),
            ));
            let mut stream = agent
                .execute_stream_with_invocation_context(
                    "capture the tool result",
                    CancellationToken::new(),
                    AgentInvocationContext {
                        tool_execution_scope: Some(scope),
                        runtime: Some(echo_agent::tools::ExternalRunContext {
                            conversation_id: Some("original-conversation".into()),
                            turn_id: Some(identity.turn_id.to_string()),
                            execution_id: Some("original-execution".into()),
                            message_id: Some("original-message".into()),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                )
                .await?;
            let mut events = Vec::new();
            while let Some(event) = stream.next().await {
                events.push(event?);
            }
            let actual_results = events
                .iter()
                .filter_map(|event| match event {
                    AgentEvent::ToolResult {
                        call_id, result, ..
                    } if call_id == "capture-call" => {
                        Some(serde_json::json!({"call_id":call_id,"result":result}))
                    }
                    _ => None,
                })
                .collect::<Vec<_>>();
            println!(
                "ECHO_STREAM_CAPTURE_ACTUAL_RESULT:{}",
                serde_json::json!({
                    "guarded":guarded,"fail_flush":fail_flush,
                    "effects":effects.load(Ordering::SeqCst),"physical_eofs":eofs.load(Ordering::SeqCst),
                    "tool_results":actual_results,
                })
            );
            assert_eq!(effects.load(Ordering::SeqCst), 1);
            assert_eq!(
                eofs.load(Ordering::SeqCst),
                1,
                "storage observation failure must not cancel or stop physical EOF"
            );
            let actual = events
                .iter()
                .find_map(|event| match event {
                    AgentEvent::ToolResult {
                        call_id, result, ..
                    } if call_id == "capture-call" => Some(result),
                    _ => None,
                })
                .ok_or_else(|| anyhow::anyhow!("real terminal notification missing"))?;
            assert!(actual.success);
            assert!(!actual.metadata.contains_key("stream_capture_complete"));
            let repository = ToolExecutionRepository::from_database(database.clone())?;
            let owner = ToolExecutionOwner::Chat {
                message_id: "original-message".into(),
            };
            let summary = repository
                .checked_summary_for("scope-a", &owner, "capture-call")?
                .ok_or_else(|| anyhow::anyhow!("original tool row missing"))?;
            let detail = repository.detail_manifest("scope-a", &summary.detail_ref)?;
            let mut saved = detail
                .result
                .ok_or_else(|| anyhow::anyhow!("saved real result missing"))?;
            assert_eq!(
                saved.metadata.remove("stream_capture_complete").as_deref(),
                fail_flush.then_some("false")
            );
            assert_eq!(serde_json::to_value(&saved)?, serde_json::to_value(actual)?);
            let page = repository.read_output("scope-a", &summary.detail_ref, None, 1024)?;
            assert!(page.complete);
            if guarded {
                assert_eq!(saved.output, "approved terminal");
                assert!(!serde_json::to_string(&events)?.contains("SECRET"));
                assert!(!serde_json::to_string(&page)?.contains("SECRET"));
                let chunks = database.read_blocking(None, |connection| {
                    connection.query_row("SELECT COUNT(*) FROM echo_agent_tool_output_chunk WHERE stream_kind='stream'", [], |row| row.get::<_, i64>(0))
                        .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))
                })?;
                assert_eq!(
                    chunks, 0,
                    "Guard raw bytes must not be in readable SQL stream rows"
                );
            } else if !fail_flush {
                assert_eq!(
                    page.chunks
                        .iter()
                        .map(|chunk| chunk.channel.clone())
                        .collect::<Vec<_>>(),
                    vec![Channel::Stdout, Channel::Stderr, Channel::Log]
                );
                assert_eq!(
                    page.chunks
                        .iter()
                        .map(|chunk| chunk.text.as_str())
                        .collect::<String>(),
                    "SECRET stdout🙂SECRET stderr🙂SECRET log🙂"
                );
            }
            repository.observe_result("scope-a", &owner, "capture-call", actual)?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn foreign_tool_identity_is_rejected_before_original_future_is_polled()
    -> anyhow::Result<()> {
        let (resources, identity) = scoped_fixture()?;
        let scope = ChatToolExecutionScope::capture(resources, identity.clone())
            .map_err(anyhow::Error::msg)?;
        for field in ["conversation", "turn", "message", "execution", "run"] {
            let mut context = original_context(&identity);
            match field {
                "conversation" => context.conversation_id = Some("foreign".into()),
                "turn" => context.turn_id = Some("foreign".into()),
                "message" => context.message_id = Some("foreign".into()),
                "execution" => context.execution_id = Some("foreign".into()),
                _ => context.run_id = Some("foreign".into()),
            }
            let polled = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let observed = polled.clone();
            let result = scope
                .scope(
                    &context,
                    Box::pin(async move {
                        observed.store(true, std::sync::atomic::Ordering::SeqCst);
                        Ok(echo_agent::tools::ToolResult::success("must not run"))
                    }),
                )
                .await;
            assert!(result.is_err(), "foreign {field} was accepted");
            assert!(!polled.load(std::sync::atomic::Ordering::SeqCst));
        }
        Ok(())
    }

    #[tokio::test]
    async fn current_chat_resources_is_none_outside_scope() {
        assert!(current_chat_resources().is_none());
    }

    struct AdmittedEffectFixture {
        resources: Arc<ChatResources>,
        scope: Arc<dyn echo_agent::tools::ToolExecutionScope>,
        context: echo_agent::tools::ToolContext,
        invocation: echo_agent::agent::ToolInvocation,
    }

    fn admitted_effect_fixture() -> anyhow::Result<AdmittedEffectFixture> {
        use crate::tasks::task_runtime::{
            AttendedMode, DomainProfile, RunTurnOrigin, TaskRunStatus, TurnVisibility,
        };
        let (resources, identity) = scoped_fixture()?;
        let store = resources
            .store
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("store missing"))?;
        let identity = identity
            .with_run_id("effect-run")?
            .with_execution_id("physical-effect-execution")?;
        store.create_run(
            "effect-run",
            "scope-a",
            "original-conversation",
            "original-message",
            DomainProfile::General,
            "preserve pre-effect authority",
            "",
            AttendedMode::Attended,
        )?;
        store.configure_run_continuation("effect-run", true, false, None, None)?;
        store.transition_run("effect-run", TaskRunStatus::Running)?;
        store.claim_run_turn(
            "effect-run",
            identity.turn_id.as_str(),
            RunTurnOrigin::User,
            TurnVisibility::Visible,
        )?;
        store.bind_native_primary_source("effect-run", &identity)?;
        let scope = ChatToolExecutionScope::capture_root(resources.clone(), identity.clone())
            .map_err(anyhow::Error::msg)?;
        let args = serde_json::json!({"path":"actual-target","content":"original bytes"});
        let invocation = echo_agent::agent::ToolInvocation {
            requested_name: "write_file".into(),
            requested_args: args.clone(),
            name: "write_file".into(),
            args,
            rewrites: Vec::new(),
        };
        let context = echo_agent::tools::ToolContext {
            conversation_id: Some("original-conversation".into()),
            turn_id: Some(identity.turn_id.to_string()),
            message_id: Some("original-message".into()),
            run_id: Some("effect-run".into()),
            execution_id: Some("physical-effect-execution".into()),
            call_id: Some("actual-effect-call".into()),
            canonical_invocation: Some(Arc::new(invocation.clone())),
            tool_execution_scope: Some(scope.clone()),
            cancel: Some(Arc::new(resources.cancel.clone())),
            ..Default::default()
        };
        Ok(AdmittedEffectFixture {
            resources,
            scope,
            context,
            invocation,
        })
    }

    #[tokio::test]
    async fn physical_admission_writes_original_start_without_waiting_for_event_consumer()
    -> anyhow::Result<()> {
        let AdmittedEffectFixture {
            resources,
            scope,
            context,
            invocation,
        } = admitted_effect_fixture()?;
        let store = resources
            .store
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("store missing"))?;
        let before = store.list_events("effect-run", 0)?;
        scope.before_effect(&context, &invocation).await?;
        let repository = crate::tool_execution::ToolExecutionRepository::from_database(
            store
                .sqlite_database()
                .ok_or_else(|| anyhow::anyhow!("database missing"))?,
        )?;
        let owner = crate::tool_execution::ToolExecutionOwner::Chat {
            message_id: "original-message".into(),
        };
        let first = repository
            .checked_summary_for("scope-a", &owner, "actual-effect-call")?
            .ok_or_else(|| anyhow::anyhow!("canonical start missing"))?;
        assert_eq!(
            first.status,
            crate::tool_execution::ToolExecutionStatus::Running
        );
        assert_eq!(
            repository
                .detail_manifest("scope-a", &first.detail_ref)?
                .invocation,
            invocation
        );
        assert_eq!(
            serde_json::to_value(store.list_events("effect-run", 0)?)?,
            serde_json::to_value(before)?,
            "admission must not invent a native envelope or journal sequence"
        );
        scope.before_effect(&context, &invocation).await?;
        assert_eq!(
            repository
                .checked_summary_for("scope-a", &owner, "actual-effect-call")?
                .map(|value| value.detail_ref),
            Some(first.detail_ref)
        );
        Ok(())
    }

    #[tokio::test]
    async fn cancelled_or_rewritten_foreign_call_is_rejected_before_any_admission()
    -> anyhow::Result<()> {
        let AdmittedEffectFixture {
            resources,
            scope,
            context,
            invocation,
        } = admitted_effect_fixture()?;
        let mut changed = invocation.clone();
        changed.requested_args = serde_json::json!({"content":"foreign original input"});
        assert!(scope.before_effect(&context, &changed).await.is_err());
        resources.cancel.cancel();
        assert!(scope.before_effect(&context, &invocation).await.is_err());
        let store = resources
            .store
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("store missing"))?;
        let repo = crate::tool_execution::ToolExecutionRepository::from_database(
            store
                .sqlite_database()
                .ok_or_else(|| anyhow::anyhow!("db missing"))?,
        )?;
        assert!(
            repo.checked_summary_for(
                "scope-a",
                &crate::tool_execution::ToolExecutionOwner::Chat {
                    message_id: "original-message".into()
                },
                "actual-effect-call"
            )?
            .is_none()
        );
        Ok(())
    }

    #[tokio::test]
    async fn failed_tool_start_is_rejected_before_effects() -> anyhow::Result<()> {
        let AdmittedEffectFixture {
            resources,
            scope,
            context,
            invocation,
        } = admitted_effect_fixture()?;
        let store = resources
            .store
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("store missing"))?;
        let database = store
            .sqlite_database()
            .ok_or_else(|| anyhow::anyhow!("db missing"))?;
        database.transaction_blocking(None,|connection|connection.execute_batch("CREATE TRIGGER refuse_tool_start BEFORE INSERT ON echo_agent_tool_execution BEGIN SELECT RAISE(ABORT,'original tool start refusal'); END;").map_err(|error|echo_agent::error::ReactError::Other(error.to_string())))?;
        assert!(scope.before_effect(&context, &invocation).await.is_err());
        let repo = crate::tool_execution::ToolExecutionRepository::from_database(database.clone())?;
        let owner = crate::tool_execution::ToolExecutionOwner::Chat {
            message_id: "original-message".into(),
        };
        assert!(
            repo.checked_summary_for("scope-a", &owner, "actual-effect-call")?
                .is_none()
        );
        database.transaction_blocking(None, |connection| {
            connection
                .execute_batch("DROP TRIGGER refuse_tool_start")
                .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))
        })?;
        scope.before_effect(&context, &invocation).await?;
        assert!(
            repo.checked_summary_for("scope-a", &owner, "actual-effect-call")?
                .is_some()
        );
        Ok(())
    }

    async fn original_permission_authority(
        store: &echo_agent::memory::SqliteConversationStore,
        conversation_id: &str,
    ) -> anyhow::Result<echo_agent::memory::ConversationProjectionAuthority> {
        use echo_agent::memory::{
            ConversationProjectionEpochStatus, ConversationStore,
            EnsureConversationProjectionRequest, NewConversation,
        };
        let receipt = store
            .ensure_projection_epoch(EnsureConversationProjectionRequest {
                conversation: NewConversation {
                    conversation_id: conversation_id.into(),
                    user_id: "permission-scope-mechanism-control".into(),
                    agent_type: None,
                    title: None,
                },
                expected_tombstone_epoch: None,
            })
            .await?;
        assert!(matches!(
            receipt.status,
            ConversationProjectionEpochStatus::Created
                | ConversationProjectionEpochStatus::Existing
        ));
        let authority = store
            .get_projection_authority(conversation_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("original SQL producer authority is absent"))?;
        assert_eq!(authority, receipt.authority);
        Ok(authority)
    }

    // These controls qualify only callback identity/error behavior. They do
    // not stand in for a shared PermissionService or default child consumer.
    #[tokio::test]
    async fn permission_callback_rejects_absent_foreign_and_deleted_authority() -> anyhow::Result<()>
    {
        use echo_agent::memory::{
            ConversationProjectionLifecycle, ConversationStore, ManagedConversationDelete,
            ManagedConversationDeleteStatus, SqliteConversationStore,
        };
        let (resources, identity) = scoped_fixture()?;
        let database = resources
            .store
            .as_ref()
            .and_then(|store| store.sqlite_database())
            .ok_or_else(|| anyhow::anyhow!("original SQL owner missing"))?;
        let conversations = SqliteConversationStore::from_database(database)?;
        let scope = ChatToolExecutionScope::capture_root(resources, identity.clone())
            .map_err(anyhow::Error::msg)?;
        let context = original_context(&identity);
        assert!(scope.permission_scope_id(&context, None).is_err());
        assert!(
            conversations
                .get_projection_authority("original-conversation")
                .await?
                .is_none()
        );
        let live = original_permission_authority(&conversations, "original-conversation").await?;
        assert!(scope.permission_scope_id(&context, Some(&live))?.is_some());
        let foreign = original_permission_authority(&conversations, "foreign-conversation").await?;
        assert!(scope.permission_scope_id(&context, Some(&foreign)).is_err());
        for changed in [
            "conversation",
            "turn",
            "message",
            "execution",
            "run",
            "session",
        ] {
            let mut foreign_context = context.clone();
            match changed {
                "conversation" => {
                    foreign_context.conversation_id = Some("foreign-conversation".into())
                }
                "turn" => foreign_context.turn_id = Some("foreign-turn".into()),
                "message" => foreign_context.message_id = Some("foreign-message".into()),
                "execution" => foreign_context.execution_id = Some("foreign-execution".into()),
                "run" => foreign_context.run_id = Some("foreign-run".into()),
                "session" => foreign_context.agent_session_id = Some("foreign-session".into()),
                _ => {}
            }
            assert!(
                scope
                    .permission_scope_id(&foreign_context, Some(&live))
                    .is_err(),
                "foreign {changed} must fail the original captured context check"
            );
        }
        let deleted = conversations
            .delete_managed_conversation(ManagedConversationDelete::prepare(
                &live.conversation_id,
                live.epoch,
            )?)
            .await?;
        assert_eq!(deleted.status, ManagedConversationDeleteStatus::Deleted);
        let authority = conversations
            .get_projection_authority(&live.conversation_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("original deleted authority missing"))?;
        assert_eq!(
            authority.lifecycle,
            ConversationProjectionLifecycle::Deleted
        );
        assert!(
            scope
                .permission_scope_id(&context, Some(&authority))
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn permission_callback_preserves_epoch_across_revision_and_new_turn() -> anyhow::Result<()>
    {
        use echo_agent::memory::{
            ConversationStore, ManagedConversationMetadataUpdate,
            ManagedConversationMetadataUpdateStatus, SqliteConversationStore,
        };
        let (resources, identity) = scoped_fixture()?;
        let database = resources
            .store
            .as_ref()
            .and_then(|store| store.sqlite_database())
            .ok_or_else(|| anyhow::anyhow!("original SQL owner missing"))?;
        let conversations = SqliteConversationStore::from_database(database)?;
        let original =
            original_permission_authority(&conversations, "original-conversation").await?;
        let first = ChatToolExecutionScope::capture_root(resources.clone(), identity.clone())
            .map_err(anyhow::Error::msg)?;
        let original_key = first
            .permission_scope_id(&original_context(&identity), Some(&original))?
            .ok_or_else(|| anyhow::anyhow!("original SQL scope key absent"))?;
        let updated = conversations
            .update_managed_conversation(ManagedConversationMetadataUpdate::prepare(
                &original.conversation_id,
                original.epoch,
                original.revision,
                Some("revision changes independently of session identity".into()),
                None,
                None,
            )?)
            .await?;
        assert_eq!(
            updated.status,
            ManagedConversationMetadataUpdateStatus::Updated
        );
        assert!(updated.authority.revision > original.revision);
        assert_eq!(updated.authority.epoch, original.epoch);
        assert_eq!(
            first.permission_scope_id(&original_context(&identity), Some(&updated.authority))?,
            Some(original_key.clone())
        );
        let next_resources = ChatResources {
            notification_source: None,
            execution_scope: resources.execution_scope.clone(),
            workspace_io_receipt: resources.workspace_io_receipt.clone(),
            pool: resources.pool.clone(),
            store: resources.store.clone(),
            sink: resources.sink.clone(),
            webhook_emitter: resources.webhook_emitter.clone(),
            conv_id: resources.conv_id.clone(),
            root_message_id: "next-original-message".into(),
            attachments: resources.attachments.clone(),
            cancel: resources.cancel.clone(),
            review_integration: resources.review_integration.clone(),
            memory_generation: resources.memory_generation.clone(),
            human_loop_provider: resources.human_loop_provider.clone(),
        };
        let next_identity = echo_agent::agent::EventIdentity::for_chat(
            next_resources.conv_id.clone(),
            "next-original-turn",
            next_resources.root_message_id.clone(),
            None,
        )?
        .with_execution_id("next-original-execution")?;
        // The same original SQL owner is retained; no new Run or fake epoch is
        // needed for this callback-only coordinate-stability mechanism control.
        let next =
            ChatToolExecutionScope::capture_root(Arc::new(next_resources), next_identity.clone())
                .map_err(anyhow::Error::msg)?;
        assert_eq!(
            next.permission_scope_id(&original_context(&next_identity), Some(&updated.authority))?,
            Some(original_key)
        );
        Ok(())
    }

    #[tokio::test]
    async fn permission_callback_distinguishes_captured_child_and_rejects_missing_own_session()
    -> anyhow::Result<()> {
        use crate::tasks::task_runtime::{AttendedMode, DomainProfile};
        let (resources, identity) = scoped_fixture()?;
        let store = resources
            .store
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("original store missing"))?;
        store.create_run(
            "permission-child-owner",
            "scope-a",
            "original-conversation",
            "original-message",
            DomainProfile::General,
            "callback owner-key mechanism control",
            "",
            AttendedMode::Attended,
        )?;
        let identity = identity.with_run_id("permission-child-owner")?;
        let database = store
            .sqlite_database()
            .ok_or_else(|| anyhow::anyhow!("original database missing"))?;
        let conversations = echo_agent::memory::SqliteConversationStore::from_database(database)?;
        let authority =
            original_permission_authority(&conversations, "original-conversation").await?;
        let mut child = echo_agent::tools::ExternalRunContext {
            conversation_id: Some("original-conversation".into()),
            run_id: Some("permission-child-owner".into()),
            turn_id: Some(identity.turn_id.as_str().into()),
            message_id: Some("original-message".into()),
            execution_id: Some("original-execution".into()),
            ..Default::default()
        };
        let missing =
            ChatToolExecutionScope::capture_child(resources.clone(), identity.clone(), &child)
                .map_err(anyhow::Error::msg)?;
        let missing_context = original_context(&identity);
        assert!(
            missing
                .permission_scope_id(&missing_context, Some(&authority))
                .is_err()
        );
        child.agent_session_id = Some("original-conversation".into());
        let child_scope =
            ChatToolExecutionScope::capture_child(resources.clone(), identity.clone(), &child)
                .map_err(anyhow::Error::msg)?;
        let mut child_context = original_context(&identity);
        child_context.agent_session_id = child.agent_session_id.clone();
        let child_key = child_scope
            .permission_scope_id(&child_context, Some(&authority))?
            .ok_or_else(|| anyhow::anyhow!("child key missing"))?;
        let root_scope = ChatToolExecutionScope::capture_root(resources, identity.clone())
            .map_err(anyhow::Error::msg)?;
        let root_key = root_scope
            .permission_scope_id(&original_context(&identity), Some(&authority))?
            .ok_or_else(|| anyhow::anyhow!("Root key missing"))?;
        assert_ne!(
            root_key, child_key,
            "captured Root/child kind is part of the scope identity"
        );
        assert!(
            child_scope
                .permission_scope_id(&missing_context, Some(&authority))
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn permission_owner_key_mechanism_distinguishes_consistent_database_copy()
    -> anyhow::Result<()> {
        use echo_agent::memory::{ConversationStore, SqliteConversationStore};
        let directory = tempfile::tempdir()?;
        let original = echo_agent::sqlite::SqliteDatabase::open_workspace_core(
            directory.path().join("original.sqlite"),
            "copy-generation",
            "scope-a",
        )?;
        let conversations = SqliteConversationStore::from_database(original.clone())?;
        let authority = original_permission_authority(&conversations, "copy-conversation").await?;
        let snapshot_path = directory.path().join("consistent-snapshot.sqlite");
        original.backup_to(&snapshot_path)?;
        let snapshot_before = std::fs::read(&snapshot_path)?;
        let copied_path = directory.path().join("independent-copy.sqlite");
        let mut destination = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&copied_path)?;
        std::io::Write::write_all(&mut destination, &snapshot_before)?;
        destination.sync_all()?;
        drop(destination);
        let independent = echo_agent::sqlite::SqliteDatabase::open_workspace_core(
            &copied_path,
            "copy-generation",
            "scope-a",
        )?;
        assert!(!original.same_owner(&independent));
        assert_eq!(original.database_id(), independent.database_id());
        assert_eq!(
            original.product_data_generation(),
            independent.product_data_generation()
        );
        assert_ne!(original.path(), independent.path());
        let copied_conversations = SqliteConversationStore::from_database(independent.clone())?;
        let copied_authority = copied_conversations
            .get_projection_authority("copy-conversation")
            .await?
            .ok_or_else(|| anyhow::anyhow!("consistent copied authority absent"))?;
        assert_eq!(authority, copied_authority);
        assert_ne!(
            permission_owner_scope_id(
                &original,
                "scope-a",
                false,
                "copy-conversation",
                None,
                &authority
            )?,
            permission_owner_scope_id(
                &independent,
                "scope-a",
                false,
                "copy-conversation",
                None,
                &copied_authority
            )?,
            "mechanism control only: actual separate DB paths distinguish equal persisted IDs/generations",
        );
        assert_eq!(
            std::fs::read(&snapshot_path)?,
            snapshot_before,
            "the immutable consistent snapshot is not opened as the live copy"
        );
        Ok(())
    }

    #[tokio::test]
    async fn frozen_authority_rejects_tool_access_and_visibility_widening_before_effect()
    -> anyhow::Result<()> {
        use crate::chat_driver::settlement::{
            FrozenAuthority, FrozenInvocation, FrozenInvocationIdentity, FrozenInvocationScope,
        };
        use echo_agent::tools::{ToolCapabilities, ToolVisibilityState};

        let (resources, identity) = scoped_fixture()?;
        let frozen = FrozenInvocation {
            scope: FrozenInvocationScope {
                workspace_id: "scope-a".into(),
                database_id: None,
                product_data_generation: None,
            },
            identity: FrozenInvocationIdentity {
                conversation_id: Some("original-conversation".into()),
                run_id: None,
                turn_id: "original-turn".into(),
                message_id: Some("original-message".into()),
                execution_id: Some("original-execution".into()),
                session_id: None,
                session_resume: false,
            },
            authority: FrozenAuthority {
                tool_access: None,
                allowed_tools: Some(Arc::new(HashSet::from(["read_file".to_string()]))),
                delegation_policy: None,
            },
            mode: None,
            cancel: resources.cancel.clone(),
        };
        let scope = ChatToolExecutionScope::capture_root_with_contract(
            resources.clone(),
            identity.clone(),
            Arc::new(frozen.clone()),
        )
        .map_err(anyhow::Error::msg)?;
        let invocation = echo_agent::agent::ToolInvocation {
            requested_name: "read_file".into(),
            requested_args: serde_json::json!({}),
            name: "read_file".into(),
            args: serde_json::json!({}),
            rewrites: Vec::new(),
        };
        let capabilities = ToolCapabilities::read_only(Vec::new());
        let mut context = original_context(&identity);
        context.tool_visibility = Some(Arc::new(ToolVisibilityState::new(
            HashSet::from(["read_file".to_string()]),
            HashSet::new(),
        )));
        assert!(
            scope
                .acquire_effect(&context, &invocation, 0, capabilities.clone())
                .await
                .is_ok()
        );

        // 超出接纳时 allowed_tools 的可用集在 effect 前拒绝。
        let mut widened = context.clone();
        widened.tool_visibility = Some(Arc::new(ToolVisibilityState::new(
            HashSet::from(["read_file".to_string(), "shell".to_string()]),
            HashSet::new(),
        )));
        assert!(
            scope
                .acquire_effect(&widened, &invocation, 0, capabilities.clone())
                .await
                .is_err(),
            "a tool outside the frozen allowed_tools bound was accepted"
        );

        // 冻结为 ReadOnly 时不得收到更宽的 tool_access。
        let mut readonly = frozen;
        readonly.authority.tool_access = Some(echo_agent::tools::ToolAccess::ReadOnly);
        let readonly_scope = ChatToolExecutionScope::capture_root_with_contract(
            resources,
            identity,
            Arc::new(readonly),
        )
        .map_err(anyhow::Error::msg)?;
        context.tool_access = Some(echo_agent::tools::ToolAccess::Mutating);
        assert!(
            readonly_scope
                .acquire_effect(&context, &invocation, 0, capabilities)
                .await
                .is_err(),
            "a read-only frozen authority accepted a mutating tool context"
        );
        Ok(())
    }

    #[tokio::test]
    async fn original_scope_saves_failed_terminal_and_error_chunk_without_faking_success()
    -> anyhow::Result<()> {
        use echo_agent::tools::{ToolFailure, ToolFailureCategory, ToolSideEffect};

        let (resources, identity) = scoped_fixture()?;
        let scope = ChatToolExecutionScope::capture_root(resources.clone(), identity.clone())
            .map_err(anyhow::Error::msg)?;
        let invocation = echo_agent::agent::ToolInvocation {
            requested_name: "shell".into(),
            requested_args: serde_json::json!({"command": "exit 7"}),
            name: "shell".into(),
            args: serde_json::json!({"command": "exit 7"}),
            rewrites: Vec::new(),
        };
        let context = echo_agent::tools::ToolContext {
            canonical_invocation: Some(Arc::new(invocation)),
            call_id: Some("failed-terminal-call".into()),
            tool_execution_scope: Some(scope.clone()),
            ..original_context(&identity)
        };
        let mut failed = echo_agent::tools::ToolResult::failure(
            ToolFailureCategory::Permanent,
            "Command execution failed, exit code: 7",
        )
        .with_failure(
            ToolFailure::new(ToolFailureCategory::Permanent)
                .with_side_effect(ToolSideEffect::Possible),
        );
        failed.metadata.insert("exit_code".into(), "7".into());
        scope.terminal_result(&context, &failed).await?;

        let database = resources
            .store
            .as_ref()
            .and_then(|store| store.sqlite_database())
            .ok_or_else(|| anyhow::anyhow!("captured database missing"))?;
        let repository = crate::tool_execution::ToolExecutionRepository::from_database(database)?;
        let owner = crate::tool_execution::ToolExecutionOwner::Chat {
            message_id: "original-message".into(),
        };
        let summary = repository
            .checked_summary_for("scope-a", &owner, "failed-terminal-call")?
            .ok_or_else(|| anyhow::anyhow!("failed terminal result was not saved"))?;
        assert_eq!(
            summary.status,
            crate::tool_execution::ToolExecutionStatus::Failed
        );
        let detail = repository.detail_manifest("scope-a", &summary.detail_ref)?;
        assert_eq!(
            serde_json::to_value(detail.result)?,
            serde_json::to_value(Some(failed.clone()))?
        );
        let display = repository.display_manifest("scope-a", &summary.detail_ref)?;
        let shown = display
            .result
            .ok_or_else(|| anyhow::anyhow!("failed display descriptor missing"))?;
        assert!(!shown.success);
        assert_eq!(
            shown.failure.as_ref().map(|failure| failure.side_effect),
            Some(ToolSideEffect::Possible)
        );
        assert_eq!(
            shown
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.get("exit_code"))
                .map(String::as_str),
            Some("7")
        );
        // output 为空：error 正文走 error 分块可回查，不能把失败变成功。
        let page = repository.read_output(
            "scope-a",
            &summary.detail_ref,
            None,
            crate::tool_execution::DEFAULT_DETAIL_PAGE_BYTES,
        )?;
        assert!(page.complete);
        assert_eq!(
            page.chunks
                .iter()
                .map(|chunk| chunk.text.as_str())
                .collect::<String>(),
            "Command execution failed, exit code: 7"
        );
        assert_eq!(
            page.chunks.first().map(|chunk| chunk.channel.clone()),
            Some(crate::tool_execution::ToolExecutionDetailChannel::Result)
        );
        Ok(())
    }
}
