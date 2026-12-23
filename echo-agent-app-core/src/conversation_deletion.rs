//! Application-owned aggregate deletion for one conversation.
//!
//! Each participant keeps its existing storage authority. This service only
//! coordinates idempotent cleanup and persists the final visibility boundary.

use crate::chat_event_log::ChatEventLog;
use crate::foreground_turn::{
    ForegroundTurnControl, ForegroundTurnError, ForegroundTurnLease, ForegroundTurnSurface,
};
use crate::tasks::task_runtime::TaskRuntimeStore;
use crate::tool_execution::{ToolExecutionRepository, ToolExecutionStatus, ToolExecutionSummary};
use dashmap::DashMap;
use dashmap::mapref::entry::Entry;
use echo_agent::memory::{Conversation, ConversationStore, NewConversation};
use echo_agent::sqlite::SqliteDatabase;
use echo_agent::sqlite::rusqlite::{self, Connection, OptionalExtension, params};
use echo_agent::state::RuntimeStateStore;
use echo_agent::tools::artifact::ToolOutputArtifactConfig;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
#[cfg(test)]
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use thiserror::Error;
use tokio::sync::Mutex;

const TOMBSTONE_SCHEMA_VERSION: u32 = 2;

/// Cleanup progress outlives deletion of the conversation row. It deliberately
/// has no conversation foreign key: cascading it would lose unfinished cleanup.
pub(crate) const CONVERSATION_DELETE_OPERATION_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS echo_product_conversation_delete_operation (
    scope_id TEXT NOT NULL,
    conversation_id TEXT NOT NULL,
    record_key TEXT NOT NULL,
    schema_version INTEGER NOT NULL,
    created_at BLOB NOT NULL CHECK (typeof(created_at) = 'blob' AND length(created_at) = 8),
    completed_steps_json TEXT NOT NULL,
    managed_delete_json TEXT,
    PRIMARY KEY (scope_id, conversation_id),
    UNIQUE (scope_id, record_key)
);
"#;

pub(crate) fn ensure_conversation_deletion_schema(database: &SqliteDatabase) -> anyhow::Result<()> {
    database.transaction_blocking(None, |transaction| {
        transaction
            .execute_batch(CONVERSATION_DELETE_OPERATION_DDL)
            .map_err(|error| {
                echo_agent::error::ReactError::Other(format!(
                    "create conversation deletion schema: {error}"
                ))
            })
    })?;
    Ok(())
}

#[derive(Debug, Error)]
pub enum ConversationDeletionError {
    #[error("conversation id must not be empty")]
    EmptyConversationId,
    #[error("conversation store is unavailable")]
    StoreUnavailable,
    #[error("conversation not found: {0}")]
    NotFound(String),
    #[error("conversation already exists: {0}")]
    AlreadyExists(String),
    #[error("conversation {0} is blocked by a pending aggregate deletion")]
    DeletionPending(String),
    #[error("conversation {0} is blocked by a pending workspace handoff")]
    HandoffPending(String),
    #[error("conversation {0} reappeared after its aggregate deletion was committed")]
    CommittedIdentityReappeared(String),
    #[error(
        "conversation {0} is visible after its authority deletion began; its generation is ambiguous"
    )]
    AmbiguousAuthorityCommit(String),
    #[error("foreground admission could not be suspended: {0}")]
    Foreground(#[from] ForegroundTurnError),
    #[error("conversation store operation failed: {0}")]
    ConversationStore(String),
    #[error("conversation agent cleanup failed: {0}")]
    AgentPool(String),
    #[error("conversation Agent inbox cleanup failed: {0}")]
    AgentRouter(String),
    #[error("task-runtime cleanup failed: {0}")]
    TaskRuntime(String),
    #[error("tool-execution cleanup failed: {0}")]
    ToolExecution(String),
    #[error("ordinary-chat journal cleanup failed: {0}")]
    ChatEvents(String),
    #[error("agent runtime-state cleanup failed: {0}")]
    RuntimeState(String),
    #[error("conversation artifact cleanup failed: {0}")]
    Artifacts(String),
    #[error("conversation deletion tombstone is corrupt at {path}: {message}")]
    CorruptTombstone { path: PathBuf, message: String },
    #[error("conversation deletion root is unsafe at {path}: {message}")]
    UnsafeTombstoneRoot { path: PathBuf, message: String },
    #[error("conversation deletion I/O failed at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("conversation deletion product-data I/O failed: {0}")]
    ProductDataIo(String),
    #[error("conversation deletion database failed: {0}")]
    Database(String),
}

impl ConversationDeletionError {
    fn is_durable_settlement_debt(&self) -> bool {
        !matches!(
            self,
            Self::EmptyConversationId
                | Self::StoreUnavailable
                | Self::NotFound(_)
                | Self::DeletionPending(_)
                | Self::Foreground(_)
        )
    }
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ConversationDeletionReceipt {
    pub conversation_id: String,
    pub resumed: bool,
    pub cleanup_pending: bool,
}

#[derive(Clone)]
pub(crate) struct ConversationDeletionRecoveryContext {
    pub workspace_id: String,
    pub conversation_store: Arc<dyn ConversationStore>,
    pub runtime_state: Option<Arc<dyn RuntimeStateStore>>,
    pub agent_pool: Option<Arc<crate::agent_pool::AgentPool>>,
    pub task_runtime: Option<Arc<TaskRuntimeStore>>,
    pub tool_executions: Arc<ToolExecutionRepository>,
    pub chat_events: Arc<ChatEventLog>,
    pub foreground_turns: ForegroundTurnControl,
    pub artifact_config: Option<ToolOutputArtifactConfig>,
    pub workspace_io_receipt: crate::state::ScopedWorkspaceIoReceipt,
    pub agent_router: Arc<crate::agent_router::AgentRouter>,
    pub agent_deliveries: Arc<crate::agent_router::AgentDeliverySupervisor>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
enum DeletionStep {
    AgentRouter,
    WorkTodos,
    TaskRuntime,
    ToolExecutions,
    ChatEvents,
    RuntimeState,
    Artifacts,
    ConversationCommitStarted,
    Conversation,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DeletionTombstone {
    schema_version: u32,
    conversation_id: String,
    created_at_ms: u64,
    completed: BTreeSet<DeletionStep>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    managed_delete: Option<echo_agent::memory::ManagedConversationDelete>,
}

impl DeletionTombstone {
    fn new(conversation_id: &str) -> Self {
        Self {
            schema_version: TOMBSTONE_SCHEMA_VERSION,
            conversation_id: conversation_id.to_string(),
            created_at_ms: echo_agent::utils::time::now_millis(),
            completed: BTreeSet::new(),
            managed_delete: None,
        }
    }
}

async fn prepare_managed_delete(
    store: &dyn ConversationStore,
    conversation_id: &str,
) -> Result<echo_agent::memory::ManagedConversationDelete, ConversationDeletionError> {
    let authority = match store
        .get_projection_authority(conversation_id)
        .await
        .map_err(|error| ConversationDeletionError::ConversationStore(error.to_string()))?
    {
        Some(authority) => authority,
        None => {
            let conversation = store
                .get_conversation(conversation_id)
                .await
                .map_err(|error| ConversationDeletionError::ConversationStore(error.to_string()))?
                .ok_or_else(|| ConversationDeletionError::NotFound(conversation_id.to_string()))?;
            store
                .ensure_projection_epoch(echo_agent::memory::EnsureConversationProjectionRequest {
                    conversation: NewConversation {
                        conversation_id: conversation.conversation_id,
                        user_id: conversation.user_id,
                        agent_type: conversation.agent_type,
                        title: conversation.title,
                    },
                    expected_tombstone_epoch: None,
                })
                .await
                .map_err(|error| ConversationDeletionError::ConversationStore(error.to_string()))?
                .authority
        }
    };
    if authority.lifecycle != echo_agent::memory::ConversationProjectionLifecycle::Live {
        return Err(ConversationDeletionError::AmbiguousAuthorityCommit(
            conversation_id.to_string(),
        ));
    }
    echo_agent::memory::ManagedConversationDelete::prepare(conversation_id, authority.epoch)
        .map_err(|error| ConversationDeletionError::ConversationStore(error.to_string()))
}

async fn delete_runtime_transcripts(
    store: &dyn ConversationStore,
    root_conversation_id: &str,
    runtime_state_ids: &[String],
) -> Result<(), ConversationDeletionError> {
    for runtime_id in runtime_state_ids {
        if runtime_id == root_conversation_id
            || crate::managed_runtime_identity::is_ordinary_runtime_generation(
                runtime_id,
                root_conversation_id,
            )
        {
            continue;
        }
        let authority = store
            .get_projection_authority(runtime_id)
            .await
            .map_err(|error| ConversationDeletionError::ConversationStore(error.to_string()))?;
        if let Some(authority) = authority {
            let delete =
                echo_agent::memory::ManagedConversationDelete::prepare(runtime_id, authority.epoch)
                    .map_err(|error| {
                        ConversationDeletionError::ConversationStore(error.to_string())
                    })?;
            let operation_id = delete.operation_id.clone();
            let receipt = store
                .delete_managed_conversation(delete)
                .await
                .map_err(|error| ConversationDeletionError::ConversationStore(error.to_string()))?;
            if receipt.operation_id != operation_id
                || !matches!(
                    receipt.status,
                    echo_agent::memory::ManagedConversationDeleteStatus::Deleted
                        | echo_agent::memory::ManagedConversationDeleteStatus::AlreadyDeleted
                )
            {
                return Err(ConversationDeletionError::ConversationStore(format!(
                    "managed runtime transcript deletion did not settle: {:?}",
                    receipt.status
                )));
            }
        } else {
            store
                .delete_conversation(runtime_id)
                .await
                .map_err(|error| ConversationDeletionError::ConversationStore(error.to_string()))?;
        }
    }
    Ok(())
}

fn require_managed_retirement_complete(
    deleted: &echo_agent::state::PersistedConversationDeleteReceipt,
) -> Result<(), ConversationDeletionError> {
    if let Some(retirement) = deleted.retirement.as_ref()
        && !matches!(
            retirement.status,
            echo_agent::state::ScopeRetirementStatus::Completed
                | echo_agent::state::ScopeRetirementStatus::AlreadyCompleted
        )
    {
        return Err(ConversationDeletionError::RuntimeState(format!(
            "managed conversation retirement did not settle: {:?}",
            retirement.status
        )));
    }
    Ok(())
}

fn authority_commit_started(tombstone: &DeletionTombstone) -> bool {
    tombstone.completed.contains(&DeletionStep::Conversation)
        || tombstone
            .completed
            .contains(&DeletionStep::ConversationCommitStarted)
}

/// Sole EKO owner for deleting the aggregate rooted at a conversation.
#[derive(Clone)]
pub struct ConversationDeletionService {
    root: Arc<PathBuf>,
    database: Result<SqliteDatabase, String>,
    scope_id: String,
    locks: Arc<DashMap<String, Arc<Mutex<()>>>>,
    product_data_io: crate::product_data_io::ProductDataIoService,
    #[cfg(test)]
    before_lineage_barrier: Arc<std::sync::Mutex<Option<DeletionTestBarrier>>>,
    #[cfg(test)]
    io_fault: Arc<std::sync::Mutex<Option<DeletionIoFault>>>,
}

#[cfg(test)]
struct DeletionTestBarrier {
    entered: tokio::sync::oneshot::Sender<()>,
    release: tokio::sync::oneshot::Receiver<()>,
}

#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum DeletionIoFault {
    CreateRootBarrier,
    InitialTombstone,
    RemoveFileBarrier,
}

struct ConversationLockRegistration<'a> {
    locks: &'a DashMap<String, Arc<Mutex<()>>>,
    key: String,
    lock: Arc<Mutex<()>>,
}

#[must_use]
pub(crate) struct ConversationIdentityGuard {
    locks: Arc<DashMap<String, Arc<Mutex<()>>>>,
    conversation_id: String,
    lock: Arc<Mutex<()>>,
    _guard: tokio::sync::OwnedMutexGuard<()>,
}

#[derive(Clone, Copy)]
enum DeletionIo<'a> {
    Service(&'a crate::product_data_io::ProductDataIoService),
    Flow(&'a crate::product_data_io::ProductDataIoFlow),
}

struct ConversationAgentRetirementGuards {
    _delivery: crate::agent_router::AgentDeliveryRetirementGuard,
    _router: crate::agent_router::AgentRouterRetirementGuard,
}

impl Drop for ConversationLockRegistration<'_> {
    fn drop(&mut self) {
        let Entry::Occupied(entry) = self.locks.entry(self.key.clone()) else {
            return;
        };
        if Arc::ptr_eq(entry.get(), &self.lock) && Arc::strong_count(&self.lock) == 2 {
            entry.remove();
        }
    }
}

impl Drop for ConversationIdentityGuard {
    fn drop(&mut self) {
        let Entry::Occupied(entry) = self.locks.entry(self.conversation_id.clone()) else {
            return;
        };
        // The map, this struct and OwnedMutexGuard each retain one Arc. Any
        // waiter adds another strong reference and keeps the registration live.
        if Arc::ptr_eq(entry.get(), &self.lock) && Arc::strong_count(&self.lock) == 3 {
            entry.remove();
        }
    }
}

impl ConversationDeletionService {
    #[cfg(test)]
    pub fn at_default_root() -> Self {
        Self::new(crate::data_root::user_data_path("conversation-deletions"))
    }

    #[cfg(test)]
    pub fn at_default_root_with_product_data_io(
        product_data_io: crate::product_data_io::ProductDataIoService,
    ) -> Self {
        Self::new_with_product_data_io(
            crate::data_root::user_data_path("conversation-deletions"),
            product_data_io,
        )
    }

    #[cfg(test)]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self::new_with_product_data_io(root, crate::product_data_io::ProductDataIoService::new())
    }

    #[cfg(test)]
    pub fn new_with_product_data_io(
        root: impl Into<PathBuf>,
        product_data_io: crate::product_data_io::ProductDataIoService,
    ) -> Self {
        let root = root.into();
        let database = SqliteDatabase::open_user_core(root.join("state.sqlite"), "deletion-test")
            .map_err(|error| error.to_string())
            .and_then(|database| {
                ensure_conversation_deletion_schema(&database)
                    .map_err(|error| error.to_string())?;
                Ok(database)
            });
        Self::with_database_result(root, database, "user".to_string(), product_data_io)
    }

    /// Inject the same business owner used by the conversation/runtime stores.
    /// No file coordinator is opened and no old deletion marker is read.
    pub fn from_database(
        database: SqliteDatabase,
        product_data_io: crate::product_data_io::ProductDataIoService,
    ) -> Result<Self, ConversationDeletionError> {
        ensure_conversation_deletion_schema(&database)
            .map_err(|error| ConversationDeletionError::Database(error.to_string()))?;
        let scope_id = crate::state::business_schema::business_scope_id(&database);
        let diagnostic_root = database.path().join("conversation-delete-operation");
        Ok(Self::with_database_result(
            diagnostic_root,
            Ok(database),
            scope_id,
            product_data_io,
        ))
    }

    fn with_database_result(
        root: PathBuf,
        database: Result<SqliteDatabase, String>,
        scope_id: String,
        product_data_io: crate::product_data_io::ProductDataIoService,
    ) -> Self {
        Self {
            root: Arc::new(root),
            database,
            scope_id,
            locks: Arc::new(DashMap::new()),
            product_data_io,
            #[cfg(test)]
            before_lineage_barrier: Arc::new(std::sync::Mutex::new(None)),
            #[cfg(test)]
            io_fault: Arc::new(std::sync::Mutex::new(None)),
        }
    }

    #[cfg(test)]
    pub(crate) fn install_before_lineage_barrier(
        &self,
        entered: tokio::sync::oneshot::Sender<()>,
        release: tokio::sync::oneshot::Receiver<()>,
    ) {
        *self
            .before_lineage_barrier
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) =
            Some(DeletionTestBarrier { entered, release });
    }

    #[cfg(test)]
    async fn wait_before_lineage_barrier(&self) {
        let barrier = self
            .before_lineage_barrier
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(barrier) = barrier {
            let _entered = barrier.entered.send(());
            let _released = barrier.release.await;
        }
    }

    #[cfg(test)]
    fn fail_next_io(&self, fault: DeletionIoFault) {
        *self
            .io_fault
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(fault);
    }

    #[cfg(test)]
    pub(crate) fn fail_next_tombstone_retirement_for_test(&self) {
        self.fail_next_io(DeletionIoFault::RemoveFileBarrier);
    }

    #[cfg(test)]
    pub(crate) fn fail_next_initial_tombstone_for_test(&self) {
        self.fail_next_io(DeletionIoFault::InitialTombstone);
    }

    #[cfg(test)]
    fn take_io_fault(&self, expected: DeletionIoFault) -> bool {
        let mut fault = self
            .io_fault
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let matches = fault.as_ref() == Some(&expected);
        if matches {
            fault.take();
            true
        } else {
            false
        }
    }

    async fn run_io<T, F>(
        &self,
        io: DeletionIo<'_>,
        workspace: Option<crate::state::ScopedWorkspaceIoReceipt>,
        operation: &'static str,
        function: F,
    ) -> Result<T, ConversationDeletionError>
    where
        T: Send + 'static,
        F: FnOnce(Self) -> Result<T, ConversationDeletionError> + Send + 'static,
    {
        let service = self.clone();
        let function = move || {
            let _workspace = workspace;
            function(service)
        };
        match io {
            DeletionIo::Service(io) => io.run(operation, function).await,
            DeletionIo::Flow(io) => io.run(operation, function).await,
        }
        .map_err(|error| ConversationDeletionError::ProductDataIo(error.to_string()))?
    }

    async fn cleanup_session_work_todos(
        &self,
        io: DeletionIo<'_>,
        workspace_io_receipt: Option<crate::state::ScopedWorkspaceIoReceipt>,
        tombstone_path: &Path,
        tombstone: &mut DeletionTombstone,
        conversation_id: &str,
        task_runtime: Option<Arc<TaskRuntimeStore>>,
    ) -> Result<(), ConversationDeletionError> {
        if tombstone.completed.contains(&DeletionStep::WorkTodos) {
            return Ok(());
        }
        let conversation = conversation_id.to_string();
        self.run_io(
            io,
            workspace_io_receipt.clone(),
            "remove conversation Todo current rows",
            move |_service| match task_runtime {
                Some(runtime) => runtime
                    .remove_conversation_work_todos(&conversation)
                    .map(|_| ())
                    .map_err(|error| ConversationDeletionError::TaskRuntime(error.to_string())),
                None => Ok(()),
            },
        )
        .await?;
        self.complete_step_io(
            io,
            workspace_io_receipt,
            tombstone_path,
            tombstone,
            DeletionStep::WorkTodos,
        )
        .await
    }

    pub async fn ensure_admission_allowed(
        &self,
        conversation_id: &str,
        workspace: Option<crate::state::ScopedWorkspaceIoReceipt>,
    ) -> Result<(), ConversationDeletionError> {
        let conversation_id = validated_id(conversation_id)?.to_string();
        let path = self.tombstone_path(&conversation_id);
        let load_id = conversation_id.clone();
        if self
            .run_io(
                DeletionIo::Service(&self.product_data_io),
                workspace,
                "inspect conversation deletion admission",
                move |service| service.load_tombstone(&path, &load_id),
            )
            .await?
            .is_some()
        {
            return Err(ConversationDeletionError::DeletionPending(conversation_id));
        }
        Ok(())
    }

    pub(crate) async fn acquire_identity(
        &self,
        conversation_id: &str,
    ) -> Result<ConversationIdentityGuard, ConversationDeletionError> {
        let conversation_id = validated_id(conversation_id)?.to_string();
        let lock = self
            .locks
            .entry(conversation_id.clone())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone();
        let guard = Arc::clone(&lock).lock_owned().await;
        Ok(ConversationIdentityGuard {
            locks: Arc::clone(&self.locks),
            conversation_id,
            lock,
            _guard: guard,
        })
    }

    pub async fn create_conversation(
        &self,
        store: &dyn ConversationStore,
        conversation: NewConversation,
        workspace: Option<crate::state::ScopedWorkspaceIoReceipt>,
    ) -> Result<Conversation, ConversationDeletionError> {
        self.write_conversation(store, conversation, false, workspace, |_| {
            Box::pin(std::future::ready(Ok(())))
        })
        .await
    }

    pub(crate) async fn create_conversation_guarded(
        &self,
        store: &dyn ConversationStore,
        conversation: NewConversation,
        workspace: Option<crate::state::ScopedWorkspaceIoReceipt>,
        guard: impl FnOnce(
            String,
        )
            -> futures::future::BoxFuture<'static, Result<(), ConversationDeletionError>>
        + Send,
    ) -> Result<Conversation, ConversationDeletionError> {
        self.write_conversation(store, conversation, false, workspace, guard)
            .await
    }

    pub async fn ensure_conversation(
        &self,
        store: &dyn ConversationStore,
        conversation: NewConversation,
        workspace: Option<crate::state::ScopedWorkspaceIoReceipt>,
    ) -> Result<Conversation, ConversationDeletionError> {
        self.write_conversation(store, conversation, true, workspace, |_| {
            Box::pin(std::future::ready(Ok(())))
        })
        .await
    }

    pub(crate) async fn ensure_conversation_guarded(
        &self,
        store: &dyn ConversationStore,
        conversation: NewConversation,
        workspace: Option<crate::state::ScopedWorkspaceIoReceipt>,
        guard: impl FnOnce(
            String,
        )
            -> futures::future::BoxFuture<'static, Result<(), ConversationDeletionError>>
        + Send,
    ) -> Result<Conversation, ConversationDeletionError> {
        self.write_conversation(store, conversation, true, workspace, guard)
            .await
    }

    pub async fn begin_foreground_turn(
        &self,
        foreground_turns: &ForegroundTurnControl,
        surface: ForegroundTurnSurface,
        conversation_id: &str,
        turn_id: impl Into<String>,
    ) -> Result<ForegroundTurnLease, ConversationDeletionError> {
        self.begin_foreground_turn_scoped(
            foreground_turns,
            "global",
            surface,
            conversation_id,
            turn_id,
            None,
        )
        .await
    }

    pub async fn begin_foreground_turn_scoped(
        &self,
        foreground_turns: &ForegroundTurnControl,
        workspace_id: &str,
        surface: ForegroundTurnSurface,
        conversation_id: &str,
        turn_id: impl Into<String>,
        workspace: Option<crate::state::ScopedWorkspaceIoReceipt>,
    ) -> Result<ForegroundTurnLease, ConversationDeletionError> {
        self.begin_foreground_turn_scoped_guarded(
            foreground_turns,
            workspace_id,
            surface,
            conversation_id,
            turn_id,
            workspace,
            |_| Box::pin(std::future::ready(Ok(()))),
        )
        .await
    }

    // The product guard must run under the same identity lock as foreground registration.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn begin_foreground_turn_scoped_guarded(
        &self,
        foreground_turns: &ForegroundTurnControl,
        workspace_id: &str,
        surface: ForegroundTurnSurface,
        conversation_id: &str,
        turn_id: impl Into<String>,
        workspace: Option<crate::state::ScopedWorkspaceIoReceipt>,
        guard: impl FnOnce(
            String,
        )
            -> futures::future::BoxFuture<'static, Result<(), ConversationDeletionError>>
        + Send,
    ) -> Result<ForegroundTurnLease, ConversationDeletionError> {
        let conversation_id = validated_id(conversation_id)?.to_string();
        let registration = self.lock_registration(&conversation_id);
        let _identity_lock = registration.lock.lock().await;
        self.ensure_admission_allowed(&conversation_id, workspace)
            .await?;
        guard(conversation_id.clone()).await?;
        foreground_turns
            .begin_scoped(workspace_id, surface, conversation_id, turn_id)
            .map_err(ConversationDeletionError::Foreground)
    }

    pub(crate) async fn recover_committed_deletions(
        &self,
        context: ConversationDeletionRecoveryContext,
    ) -> Result<Vec<ConversationDeletionReceipt>, ConversationDeletionError> {
        let flow = self
            .product_data_io
            .begin_owned_flow("recover committed conversation deletions")
            .map_err(|error| ConversationDeletionError::ProductDataIo(error.to_string()))?;
        let service = self.clone();
        let (result_tx, result_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let result = service
                .recover_committed_deletions_owned(&flow, context)
                .await;
            let durable_failure = result
                .as_ref()
                .err()
                .filter(|error| error.is_durable_settlement_debt())
                .map(ToString::to_string);
            match result_tx.send(result) {
                Ok(()) => flow.settle(durable_failure),
                Err(result) => {
                    let failure =
                        durable_failure.or_else(|| result.err().map(|error| error.to_string()));
                    flow.settle(failure);
                }
            }
        });
        result_rx.await.map_err(|_| {
            ConversationDeletionError::ProductDataIo(
                "conversation deletion recovery owner ended without a typed result".to_string(),
            )
        })?
    }

    async fn recover_committed_deletions_owned(
        &self,
        flow: &crate::product_data_io::ProductDataIoFlow,
        context: ConversationDeletionRecoveryContext,
    ) -> Result<Vec<ConversationDeletionReceipt>, ConversationDeletionError> {
        let discovered = self
            .run_io(
                DeletionIo::Flow(flow),
                Some(context.workspace_io_receipt.clone()),
                "discover conversation deletion tombstones",
                |service| service.discover_tombstones_sync(),
            )
            .await?;

        let mut recovered = Vec::new();
        let mut first_error = None;
        for (path, discovered) in discovered {
            if self.tombstone_path(&discovered.conversation_id) != path {
                if first_error.is_none() {
                    first_error = Some(ConversationDeletionError::CorruptTombstone {
                        path,
                        message: "deletion record key does not match its conversation identity"
                            .to_string(),
                    });
                }
                continue;
            }
            if !authority_commit_started(&discovered) {
                let conversation_id = discovered.conversation_id;
                let identity = match self.acquire_identity(&conversation_id).await {
                    Ok(identity) => identity,
                    Err(error) => {
                        if first_error.is_none() {
                            first_error = Some(error);
                        }
                        continue;
                    }
                };
                match self
                    .delete_owned(
                        flow,
                        context.workspace_id.clone(),
                        conversation_id,
                        Some(context.conversation_store.clone()),
                        context.agent_pool.clone(),
                        context.task_runtime.clone(),
                        context.tool_executions.clone(),
                        context.chat_events.clone(),
                        context.runtime_state.clone(),
                        context.foreground_turns.clone(),
                        context.agent_router.clone(),
                        context.agent_deliveries.clone(),
                        context.artifact_config.clone(),
                        context.workspace_io_receipt.clone(),
                        identity,
                        None,
                    )
                    .await
                {
                    Ok(receipt) => recovered.push(receipt),
                    Err(error) => {
                        if first_error.is_none() {
                            first_error = Some(error);
                        }
                    }
                }
                continue;
            }
            let conversation_id = discovered.conversation_id;
            let registration = self.lock_registration(&conversation_id);
            let _identity_lock = registration.lock.lock().await;
            let load_path = path.clone();
            let load_conversation_id = conversation_id.clone();
            let mut tombstone = match self
                .run_io(
                    DeletionIo::Flow(flow),
                    Some(context.workspace_io_receipt.clone()),
                    "load conversation deletion tombstone",
                    move |service| service.load_tombstone(&load_path, &load_conversation_id),
                )
                .await
            {
                Ok(Some(tombstone)) => tombstone,
                Ok(None) => continue,
                Err(error) => {
                    if first_error.is_none() {
                        first_error = Some(error);
                    }
                    continue;
                }
            };
            let _router_retirement = match retire_agent_inbox(
                &context.workspace_id,
                &conversation_id,
                &context.agent_router,
                &context.agent_deliveries,
            )
            .await
            {
                Ok(retirement) => retirement,
                Err(error) => {
                    if first_error.is_none() {
                        first_error = Some(error);
                    }
                    continue;
                }
            };
            if !tombstone.completed.contains(&DeletionStep::AgentRouter)
                && let Err(error) = self
                    .complete_step_io(
                        DeletionIo::Flow(flow),
                        Some(context.workspace_io_receipt.clone()),
                        &path,
                        &mut tombstone,
                        DeletionStep::AgentRouter,
                    )
                    .await
            {
                if first_error.is_none() {
                    first_error = Some(error);
                }
                continue;
            }
            let _retirement_receipts = match begin_runtime_lineage_retirements(
                context.agent_pool.as_ref(),
                context.runtime_state.as_ref(),
                &conversation_id,
            )
            .await
            {
                Ok(receipts) => receipts,
                Err(error) => {
                    if first_error.is_none() {
                        first_error = Some(error);
                    }
                    continue;
                }
            };
            match self
                .finish_committed_cleanup(
                    &path,
                    &conversation_id,
                    tombstone,
                    context.conversation_store.as_ref(),
                    context.runtime_state.as_deref(),
                    context.task_runtime.clone(),
                    DeletionIo::Flow(flow),
                    Some(context.workspace_io_receipt.clone()),
                )
                .await
            {
                Ok(receipt) => recovered.push(receipt),
                Err(error) => {
                    if first_error.is_none() {
                        first_error = Some(error);
                    }
                }
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(recovered),
        }
    }

    async fn write_conversation(
        &self,
        store: &dyn ConversationStore,
        conversation: NewConversation,
        ensure: bool,
        workspace: Option<crate::state::ScopedWorkspaceIoReceipt>,
        guard: impl FnOnce(
            String,
        )
            -> futures::future::BoxFuture<'static, Result<(), ConversationDeletionError>>
        + Send,
    ) -> Result<Conversation, ConversationDeletionError> {
        let conversation_id = validated_id(&conversation.conversation_id)?.to_string();
        let registration = self.lock_registration(&conversation_id);
        let _identity_lock = registration.lock.lock().await;
        self.ensure_admission_allowed(&conversation_id, workspace)
            .await?;
        guard(conversation_id.clone()).await?;
        if crate::managed_runtime_identity::is_reserved_ordinary_runtime_id(
            &conversation.conversation_id,
        ) && (!ensure
            || store
                .get_conversation(&conversation.conversation_id)
                .await
                .map_err(|error| ConversationDeletionError::ConversationStore(error.to_string()))?
                .is_none())
        {
            return Err(ConversationDeletionError::ConversationStore(
                crate::managed_runtime_identity::RESERVED_CONVERSATION_ID.into(),
            ));
        }
        if store.projection_capability()
            == echo_agent::memory::ConversationProjectionCapability::AtomicV1
        {
            if !ensure
                && store
                    .get_conversation(&conversation_id)
                    .await
                    .map_err(|error| {
                        ConversationDeletionError::ConversationStore(error.to_string())
                    })?
                    .is_some()
            {
                return Err(ConversationDeletionError::ConversationStore(format!(
                    "conversation '{conversation_id}' already exists"
                )));
            }
            // Ordinary ensure/late input never revives a deleted identity.
            // Only explicit create consumes the original Deleted epoch CAS.
            let expected_tombstone_epoch = if ensure {
                None
            } else {
                match store
                    .get_projection_authority(&conversation_id)
                    .await
                    .map_err(|error| {
                        ConversationDeletionError::ConversationStore(error.to_string())
                    })? {
                    Some(authority) if authority.conversation_id != conversation_id => {
                        return Err(ConversationDeletionError::ConversationStore(
                            "conversation projection authority belongs to another identity".into(),
                        ));
                    }
                    Some(authority)
                        if authority.lifecycle
                            == echo_agent::memory::ConversationProjectionLifecycle::Deleted =>
                    {
                        Some(authority.epoch)
                    }
                    _ => None,
                }
            };
            let receipt = store
                .ensure_projection_epoch(echo_agent::memory::EnsureConversationProjectionRequest {
                    conversation,
                    expected_tombstone_epoch,
                })
                .await
                .map_err(|error| ConversationDeletionError::ConversationStore(error.to_string()))?;
            let admitted =
                if ensure {
                    matches!(
                        receipt.status,
                        echo_agent::memory::ConversationProjectionEpochStatus::Created
                            | echo_agent::memory::ConversationProjectionEpochStatus::AdoptedLegacy
                            | echo_agent::memory::ConversationProjectionEpochStatus::Existing
                    )
                } else {
                    receipt.authority.conversation_id == conversation_id
                        && receipt.authority.lifecycle
                            == echo_agent::memory::ConversationProjectionLifecycle::Live
                        && match expected_tombstone_epoch {
                            None => receipt.status
                                == echo_agent::memory::ConversationProjectionEpochStatus::Created,
                            Some(previous_epoch) => receipt.status
                                == echo_agent::memory::ConversationProjectionEpochStatus::Recreated
                                && previous_epoch.checked_add(1) == Some(receipt.authority.epoch),
                        }
                };
            if !admitted {
                return Err(ConversationDeletionError::ConversationStore(format!(
                    "conversation projection epoch did not settle: {:?}",
                    receipt.status
                )));
            }
            return store
                .get_conversation(&conversation_id)
                .await
                .map_err(|error| ConversationDeletionError::ConversationStore(error.to_string()))?
                .ok_or_else(|| {
                    ConversationDeletionError::ConversationStore(format!(
                        "conversation '{conversation_id}' is absent after projection admission"
                    ))
                });
        }
        if ensure {
            store.ensure_conversation(conversation).await
        } else {
            store.create_conversation(conversation).await
        }
        .map_err(|error| ConversationDeletionError::ConversationStore(error.to_string()))
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn delete(
        &self,
        workspace_id: &str,
        conversation_id: &str,
        conversation_store: Option<Arc<dyn ConversationStore>>,
        agent_pool: Option<Arc<crate::agent_pool::AgentPool>>,
        task_runtime: Option<Arc<TaskRuntimeStore>>,
        tool_executions: Arc<ToolExecutionRepository>,
        chat_events: Arc<ChatEventLog>,
        runtime_state: Option<Arc<dyn RuntimeStateStore>>,
        foreground_turns: &ForegroundTurnControl,
        agent_router: Arc<crate::agent_router::AgentRouter>,
        agent_deliveries: Arc<crate::agent_router::AgentDeliverySupervisor>,
        artifact_config: Option<ToolOutputArtifactConfig>,
        workspace_io_receipt: crate::state::ScopedWorkspaceIoReceipt,
    ) -> Result<ConversationDeletionReceipt, ConversationDeletionError> {
        let identity = self.acquire_identity(conversation_id).await?;
        self.delete_with_identity(
            identity,
            None,
            workspace_id,
            conversation_id,
            conversation_store,
            agent_pool,
            task_runtime,
            tool_executions,
            chat_events,
            runtime_state,
            foreground_turns,
            agent_router,
            agent_deliveries,
            artifact_config,
            workspace_io_receipt,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn delete_with_identity(
        &self,
        identity: ConversationIdentityGuard,
        suspension: Option<crate::foreground_turn::ForegroundConversationSuspension>,
        workspace_id: &str,
        conversation_id: &str,
        conversation_store: Option<Arc<dyn ConversationStore>>,
        agent_pool: Option<Arc<crate::agent_pool::AgentPool>>,
        task_runtime: Option<Arc<TaskRuntimeStore>>,
        tool_executions: Arc<ToolExecutionRepository>,
        chat_events: Arc<ChatEventLog>,
        runtime_state: Option<Arc<dyn RuntimeStateStore>>,
        foreground_turns: &ForegroundTurnControl,
        agent_router: Arc<crate::agent_router::AgentRouter>,
        agent_deliveries: Arc<crate::agent_router::AgentDeliverySupervisor>,
        artifact_config: Option<ToolOutputArtifactConfig>,
        workspace_io_receipt: crate::state::ScopedWorkspaceIoReceipt,
    ) -> Result<ConversationDeletionReceipt, ConversationDeletionError> {
        let workspace_id = workspace_id.to_string();
        let conversation_id = validated_id(conversation_id)?.to_string();
        if identity.conversation_id != conversation_id {
            return Err(ConversationDeletionError::ConversationStore(
                "conversation identity guard does not match deletion target".to_string(),
            ));
        }
        let foreground_turns = foreground_turns.clone();
        let flow = self
            .product_data_io
            .begin_owned_flow("delete conversation aggregate")
            .map_err(|error| ConversationDeletionError::ProductDataIo(error.to_string()))?;
        let service = self.clone();
        let (result_tx, result_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let result = service
                .delete_owned(
                    &flow,
                    workspace_id,
                    conversation_id,
                    conversation_store,
                    agent_pool,
                    task_runtime,
                    tool_executions,
                    chat_events,
                    runtime_state,
                    foreground_turns,
                    agent_router,
                    agent_deliveries,
                    artifact_config,
                    workspace_io_receipt,
                    identity,
                    suspension,
                )
                .await;
            let durable_failure = result
                .as_ref()
                .err()
                .filter(|error| error.is_durable_settlement_debt())
                .map(ToString::to_string);
            match result_tx.send(result) {
                Ok(()) => flow.settle(durable_failure),
                Err(result) => {
                    let failure =
                        durable_failure.or_else(|| result.err().map(|error| error.to_string()));
                    flow.settle(failure);
                }
            }
        });
        result_rx.await.map_err(|_| {
            ConversationDeletionError::ProductDataIo(
                "conversation deletion owner ended without a typed result".to_string(),
            )
        })?
    }

    #[allow(clippy::too_many_arguments)]
    async fn delete_owned(
        &self,
        flow: &crate::product_data_io::ProductDataIoFlow,
        workspace_id: String,
        conversation_id: String,
        conversation_store: Option<Arc<dyn ConversationStore>>,
        agent_pool: Option<Arc<crate::agent_pool::AgentPool>>,
        task_runtime: Option<Arc<TaskRuntimeStore>>,
        tool_executions: Arc<ToolExecutionRepository>,
        chat_events: Arc<ChatEventLog>,
        runtime_state: Option<Arc<dyn RuntimeStateStore>>,
        foreground_turns: ForegroundTurnControl,
        agent_router: Arc<crate::agent_router::AgentRouter>,
        agent_deliveries: Arc<crate::agent_router::AgentDeliverySupervisor>,
        artifact_config: Option<ToolOutputArtifactConfig>,
        workspace_io_receipt: crate::state::ScopedWorkspaceIoReceipt,
        _identity: ConversationIdentityGuard,
        suspension: Option<crate::foreground_turn::ForegroundConversationSuspension>,
    ) -> Result<ConversationDeletionReceipt, ConversationDeletionError> {
        let _foreground_suspension = match suspension {
            Some(suspension) => suspension,
            None => foreground_turns
                .suspend_conversation_admission_if_idle_scoped(&workspace_id, &conversation_id)?,
        };
        let tombstone_path = self.tombstone_path(&conversation_id);
        let load_path = tombstone_path.clone();
        let load_id = conversation_id.clone();
        let loaded = self
            .run_io(
                DeletionIo::Flow(flow),
                Some(workspace_io_receipt.clone()),
                "load aggregate deletion tombstone",
                move |service| service.load_tombstone(&load_path, &load_id),
            )
            .await?;
        let (mut tombstone, resumed) = match loaded {
            Some(tombstone) => (tombstone, true),
            None => {
                let store = conversation_store
                    .as_ref()
                    .ok_or(ConversationDeletionError::StoreUnavailable)?;
                if store
                    .get_conversation(&conversation_id)
                    .await
                    .map_err(|error| {
                        ConversationDeletionError::ConversationStore(error.to_string())
                    })?
                    .is_none()
                {
                    return Err(ConversationDeletionError::NotFound(conversation_id));
                }
                let tombstone = DeletionTombstone::new(&conversation_id);
                let persist_path = tombstone_path.clone();
                let persist_tombstone = tombstone.clone();
                self.run_io(
                    DeletionIo::Flow(flow),
                    Some(workspace_io_receipt.clone()),
                    "persist aggregate deletion tombstone",
                    move |service| service.persist_tombstone(&persist_path, &persist_tombstone),
                )
                .await?;
                (tombstone, false)
            }
        };

        let _router_retirement = retire_agent_inbox(
            &workspace_id,
            &conversation_id,
            &agent_router,
            &agent_deliveries,
        )
        .await?;
        if !tombstone.completed.contains(&DeletionStep::AgentRouter) {
            self.complete_step_io(
                DeletionIo::Flow(flow),
                Some(workspace_io_receipt.clone()),
                &tombstone_path,
                &mut tombstone,
                DeletionStep::AgentRouter,
            )
            .await?;
        }

        if authority_commit_started(&tombstone) {
            let store = conversation_store
                .as_ref()
                .ok_or(ConversationDeletionError::StoreUnavailable)?;
            let _retirement_receipts = begin_runtime_lineage_retirements(
                agent_pool.as_ref(),
                runtime_state.as_ref(),
                &conversation_id,
            )
            .await?;
            return self
                .finish_committed_cleanup(
                    &tombstone_path,
                    &conversation_id,
                    tombstone,
                    store.as_ref(),
                    runtime_state.as_deref(),
                    task_runtime.clone(),
                    DeletionIo::Flow(flow),
                    Some(workspace_io_receipt.clone()),
                )
                .await;
        }

        if let Some(store) = task_runtime.clone() {
            quiesce_task_runs(&store, &conversation_id).await?;
            let remove_id = conversation_id.clone();
            crate::tasks::task_runtime::TaskRuntimeOperation::new(store)
                .run_store("remove conversation TaskRuns", move |store| {
                    store.remove_conversation(&remove_id)
                })
                .await
                .map_err(|error| ConversationDeletionError::TaskRuntime(error.to_string()))?;
        }
        self.complete_step_io(
            DeletionIo::Flow(flow),
            Some(workspace_io_receipt.clone()),
            &tombstone_path,
            &mut tombstone,
            DeletionStep::TaskRuntime,
        )
        .await?;

        let tool_workspace_id = workspace_id.to_string();
        let tool_conversation_id = conversation_id.clone();
        self.run_io(
            DeletionIo::Flow(flow),
            Some(workspace_io_receipt.clone()),
            "remove conversation tool executions",
            move |_service| {
                terminate_active_tools(
                    &tool_executions,
                    &tool_workspace_id,
                    &tool_conversation_id,
                )?;
                tool_executions
                    .remove_conversation(&tool_workspace_id, &tool_conversation_id)
                    .map_err(|error| ConversationDeletionError::ToolExecution(error.to_string()))
            },
        )
        .await?;
        self.complete_step_io(
            DeletionIo::Flow(flow),
            Some(workspace_io_receipt.clone()),
            &tombstone_path,
            &mut tombstone,
            DeletionStep::ToolExecutions,
        )
        .await?;

        let event_workspace_id = workspace_id.to_string();
        let event_conversation_id = conversation_id.clone();
        self.run_io(
            DeletionIo::Flow(flow),
            Some(workspace_io_receipt.clone()),
            "remove conversation chat events",
            move |_service| {
                chat_events
                    .remove_conversation(&event_workspace_id, &event_conversation_id)
                    .map_err(|error| ConversationDeletionError::ChatEvents(error.to_string()))
            },
        )
        .await?;
        self.complete_step_io(
            DeletionIo::Flow(flow),
            Some(workspace_io_receipt.clone()),
            &tombstone_path,
            &mut tombstone,
            DeletionStep::ChatEvents,
        )
        .await?;

        if let Some(config) = artifact_config {
            let id = conversation_id.clone();
            self.run_io(
                DeletionIo::Flow(flow),
                Some(workspace_io_receipt.clone()),
                "remove conversation artifacts",
                move |_service| cleanup_artifacts(&config, &id),
            )
            .await?;
        }
        self.complete_step_io(
            DeletionIo::Flow(flow),
            Some(workspace_io_receipt.clone()),
            &tombstone_path,
            &mut tombstone,
            DeletionStep::Artifacts,
        )
        .await?;

        // Foreground admission has been suspended since entry and every
        // TaskRun/tool owner is now quiescent. Enumerate the authoritative
        // lineage only at this cut, then retain each closed pool key through
        // the framework aggregate delete commit.
        #[cfg(test)]
        self.wait_before_lineage_barrier().await;
        let _retirement_receipts = begin_runtime_lineage_retirements(
            agent_pool.as_ref(),
            runtime_state.as_ref(),
            &conversation_id,
        )
        .await?;
        let store = conversation_store
            .as_ref()
            .ok_or(ConversationDeletionError::StoreUnavailable)?;
        if runtime_state.is_some() && tombstone.managed_delete.is_none() {
            tombstone.managed_delete =
                Some(prepare_managed_delete(store.as_ref(), &conversation_id).await?);
            let prepared = tombstone.clone();
            let prepared_path = tombstone_path.clone();
            self.run_io(
                DeletionIo::Flow(flow),
                Some(workspace_io_receipt.clone()),
                "persist managed conversation delete identity",
                move |service| service.persist_tombstone(&prepared_path, &prepared),
            )
            .await?;
        }
        self.complete_step_io(
            DeletionIo::Flow(flow),
            Some(workspace_io_receipt.clone()),
            &tombstone_path,
            &mut tombstone,
            DeletionStep::ConversationCommitStarted,
        )
        .await?;
        match runtime_state.as_deref() {
            Some(runtime_state) => {
                let delete = tombstone.managed_delete.clone().ok_or_else(|| {
                    ConversationDeletionError::AmbiguousAuthorityCommit(conversation_id.clone())
                })?;
                let deleted = echo_agent::state::delete_persisted_conversation_managed(
                    store.as_ref(),
                    runtime_state,
                    delete,
                )
                .await
                .map_err(|error| ConversationDeletionError::RuntimeState(error.to_string()))?;
                require_managed_retirement_complete(&deleted)?;
                delete_runtime_transcripts(
                    store.as_ref(),
                    &conversation_id,
                    &deleted.runtime_state_ids,
                )
                .await?;
            }
            None => {
                store
                    .delete_conversation(&conversation_id)
                    .await
                    .map_err(|error| {
                        ConversationDeletionError::ConversationStore(error.to_string())
                    })?;
            }
        }
        self.cleanup_session_work_todos(
            DeletionIo::Flow(flow),
            Some(workspace_io_receipt.clone()),
            &tombstone_path,
            &mut tombstone,
            &conversation_id,
            task_runtime.clone(),
        )
        .await?;
        self.complete_step_io(
            DeletionIo::Flow(flow),
            Some(workspace_io_receipt.clone()),
            &tombstone_path,
            &mut tombstone,
            DeletionStep::RuntimeState,
        )
        .await?;

        tombstone.completed.insert(DeletionStep::Conversation);
        let persist_path = tombstone_path.clone();
        let persisted_tombstone = tombstone.clone();
        let persisted = self
            .run_io(
                DeletionIo::Flow(flow),
                Some(workspace_io_receipt.clone()),
                "persist aggregate deletion completion",
                move |service| service.persist_tombstone(&persist_path, &persisted_tombstone),
            )
            .await;
        let cleanup_pending = if let Err(error) = persisted {
            tracing::warn!(conversation_id, %error, "conversation deletion committed but its marker could not record completion");
            true
        } else {
            let retire_path = tombstone_path.clone();
            let retire_id = conversation_id.clone();
            self.run_io(
                DeletionIo::Flow(flow),
                Some(workspace_io_receipt),
                "retire aggregate deletion tombstone",
                move |service| {
                    service.remove_tombstone(&retire_path)?;
                    tracing::debug!(conversation_id = %retire_id, "conversation deletion tombstone retired");
                    Ok(())
                },
            )
            .await
            .is_err()
        };
        Ok(ConversationDeletionReceipt {
            conversation_id,
            resumed,
            cleanup_pending,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn finish_committed_cleanup(
        &self,
        path: &Path,
        conversation_id: &str,
        mut tombstone: DeletionTombstone,
        store: &dyn ConversationStore,
        runtime_state: Option<&dyn RuntimeStateStore>,
        task_runtime: Option<Arc<TaskRuntimeStore>>,
        io: DeletionIo<'_>,
        workspace_io_receipt: Option<crate::state::ScopedWorkspaceIoReceipt>,
    ) -> Result<ConversationDeletionReceipt, ConversationDeletionError> {
        let conversation_visible = store
            .get_conversation(conversation_id)
            .await
            .map_err(|error| ConversationDeletionError::ConversationStore(error.to_string()))?
            .is_some();
        if conversation_visible && tombstone.completed.contains(&DeletionStep::Conversation) {
            return Err(ConversationDeletionError::CommittedIdentityReappeared(
                conversation_id.to_string(),
            ));
        }
        match runtime_state {
            Some(runtime_state) => {
                // 已跨越 commit 的恢复只能复用原请求，不能从当前同名会话猜 epoch。
                let delete = tombstone.managed_delete.clone().ok_or_else(|| {
                    ConversationDeletionError::AmbiguousAuthorityCommit(conversation_id.to_string())
                })?;
                let deleted = echo_agent::state::delete_persisted_conversation_managed(
                    store,
                    runtime_state,
                    delete,
                )
                .await
                .map_err(|error| ConversationDeletionError::RuntimeState(error.to_string()))?;
                require_managed_retirement_complete(&deleted)?;
                delete_runtime_transcripts(store, conversation_id, &deleted.runtime_state_ids)
                    .await?;
            }
            None if conversation_visible => {
                return Err(ConversationDeletionError::AmbiguousAuthorityCommit(
                    conversation_id.to_string(),
                ));
            }
            None => {}
        }
        self.cleanup_session_work_todos(
            io,
            workspace_io_receipt.clone(),
            path,
            &mut tombstone,
            conversation_id,
            task_runtime,
        )
        .await?;
        if !tombstone.completed.contains(&DeletionStep::RuntimeState) {
            self.complete_step_io(
                io,
                workspace_io_receipt.clone(),
                path,
                &mut tombstone,
                DeletionStep::RuntimeState,
            )
            .await?;
        }

        if store
            .get_conversation(conversation_id)
            .await
            .map_err(|error| ConversationDeletionError::ConversationStore(error.to_string()))?
            .is_some()
        {
            return if tombstone.completed.contains(&DeletionStep::Conversation) {
                Err(ConversationDeletionError::CommittedIdentityReappeared(
                    conversation_id.to_string(),
                ))
            } else {
                Err(ConversationDeletionError::AmbiguousAuthorityCommit(
                    conversation_id.to_string(),
                ))
            };
        }

        if !tombstone.completed.contains(&DeletionStep::Conversation) {
            tombstone.completed.insert(DeletionStep::Conversation);
        }
        let persist_path = path.to_path_buf();
        let persist_tombstone = tombstone.clone();
        let persisted = self
            .run_io(
                io,
                workspace_io_receipt.clone(),
                "persist recovered conversation deletion",
                move |service| service.persist_tombstone(&persist_path, &persist_tombstone),
            )
            .await;
        let cleanup_pending = if let Err(error) = persisted {
            tracing::warn!(conversation_id, %error, "recovered deletion could not record completion");
            true
        } else {
            let retire_path = path.to_path_buf();
            self.run_io(
                io,
                workspace_io_receipt,
                "retire recovered conversation deletion tombstone",
                move |service| service.remove_tombstone(&retire_path),
            )
            .await
            .is_err()
        };
        Ok(ConversationDeletionReceipt {
            conversation_id: conversation_id.to_string(),
            resumed: true,
            cleanup_pending,
        })
    }

    fn lock_registration(&self, conversation_id: &str) -> ConversationLockRegistration<'_> {
        let lock = self
            .locks
            .entry(conversation_id.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone();
        ConversationLockRegistration {
            locks: &self.locks,
            key: conversation_id.to_string(),
            lock,
        }
    }

    // This is a diagnostic identity, never a filesystem destination.
    fn tombstone_path(&self, conversation_id: &str) -> PathBuf {
        self.root
            .join(hex::encode(Sha256::digest(conversation_id.as_bytes())))
    }

    fn database(&self) -> Result<&SqliteDatabase, ConversationDeletionError> {
        self.database
            .as_ref()
            .map_err(|error| ConversationDeletionError::Database(error.clone()))
    }

    fn record_key<'a>(&self, path: &'a Path) -> Result<&'a str, ConversationDeletionError> {
        path.file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| ConversationDeletionError::CorruptTombstone {
                path: path.to_path_buf(),
                message: "invalid deletion operation identity".to_string(),
            })
    }

    fn load_tombstone(
        &self,
        path: &Path,
        expected_conversation_id: &str,
    ) -> Result<Option<DeletionTombstone>, ConversationDeletionError> {
        let key = self.record_key(path)?;
        let stored = self
            .database()?
            .read_blocking(None, |connection| {
                select_deletion_operation(connection, &self.scope_id, key).map_err(|error| {
                    echo_agent::error::ReactError::Other(format!(
                        "read conversation deletion operation: {error}"
                    ))
                })
            })
            .map_err(|error| ConversationDeletionError::Database(error.to_string()))?;
        if let Some(tombstone) = &stored
            && tombstone.conversation_id != expected_conversation_id
        {
            return Err(ConversationDeletionError::CorruptTombstone {
                path: path.to_path_buf(),
                message: "conversation identity does not match".to_string(),
            });
        }
        Ok(stored)
    }

    fn discover_tombstones_sync(
        &self,
    ) -> Result<Vec<(PathBuf, DeletionTombstone)>, ConversationDeletionError> {
        self.database()?.read_blocking(None, |connection| {
            let mut statement = connection.prepare(
                "SELECT record_key, conversation_id, schema_version, created_at, completed_steps_json, managed_delete_json
                 FROM echo_product_conversation_delete_operation WHERE scope_id = ?1 ORDER BY record_key"
            ).map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
            let rows = statement.query_map([&self.scope_id], decode_deletion_operation)
                .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
            rows.map(|row| row.map(|(key, operation)| (self.root.join(key), operation))
                .map_err(|error| echo_agent::error::ReactError::Other(error.to_string())))
                .collect()
        }).map_err(|error| ConversationDeletionError::Database(error.to_string()))
    }

    async fn complete_step_io(
        &self,
        io: DeletionIo<'_>,
        workspace: Option<crate::state::ScopedWorkspaceIoReceipt>,
        path: &Path,
        tombstone: &mut DeletionTombstone,
        step: DeletionStep,
    ) -> Result<(), ConversationDeletionError> {
        let mut next = tombstone.clone();
        next.completed.insert(step);
        let persist_path = path.to_path_buf();
        let persist_next = next.clone();
        self.run_io(
            io,
            workspace,
            "persist conversation deletion step",
            move |service| service.persist_tombstone(&persist_path, &persist_next),
        )
        .await?;
        *tombstone = next;
        Ok(())
    }

    fn persist_tombstone(
        &self,
        path: &Path,
        tombstone: &DeletionTombstone,
    ) -> Result<(), ConversationDeletionError> {
        if let Some(request) = &tombstone.managed_delete {
            request
                .validate()
                .map_err(|error| ConversationDeletionError::CorruptTombstone {
                    path: path.to_path_buf(),
                    message: error.to_string(),
                })?;
            if request.conversation_id != tombstone.conversation_id {
                return Err(ConversationDeletionError::CorruptTombstone {
                    path: path.to_path_buf(),
                    message: "managed delete request belongs to another conversation".to_string(),
                });
            }
        }
        #[cfg(test)]
        if self.take_io_fault(DeletionIoFault::CreateRootBarrier)
            || (tombstone.completed.is_empty()
                && self.take_io_fault(DeletionIoFault::InitialTombstone))
        {
            return Err(ConversationDeletionError::Database(
                "injected deletion transaction admission failure".to_string(),
            ));
        }
        if self.tombstone_path(&tombstone.conversation_id) != path {
            return Err(ConversationDeletionError::CorruptTombstone {
                path: path.to_path_buf(),
                message: "deletion operation key does not match conversation identity".to_string(),
            });
        }
        let key = self.record_key(path)?;
        self.database()?.transaction_blocking(None, |transaction| {
            let mut next = tombstone.clone();
            if let Some(existing) = select_deletion_operation(transaction, &self.scope_id, key)
                .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?
            {
                if existing.conversation_id != next.conversation_id || existing.created_at_ms != next.created_at_ms {
                    return Err(echo_agent::error::ReactError::Other("deletion operation generation changed".to_string()));
                }
                // Repeated cleanup may only advance progress. A late update must
                // not erase an already committed step or replace its delete id.
                next.completed.extend(existing.completed);
                match (&existing.managed_delete, &next.managed_delete) {
                    (Some(previous), Some(current)) if previous.operation_id != current.operation_id
                        || previous.payload_digest != current.payload_digest => {
                        return Err(echo_agent::error::ReactError::Other("managed deletion identity changed".to_string()));
                    }
                    (Some(previous), None) => next.managed_delete = Some(previous.clone()),
                    _ => {}
                }
            }
            let steps = serde_json::to_string(&next.completed).map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
            let managed = next.managed_delete.as_ref().map(serde_json::to_string).transpose()
                .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
            transaction.execute(
                "INSERT INTO echo_product_conversation_delete_operation
                    (scope_id, conversation_id, record_key, schema_version, created_at, completed_steps_json, managed_delete_json)
                 VALUES (?1,?2,?3,?4,?5,?6,?7)
                 ON CONFLICT(scope_id,conversation_id) DO UPDATE SET completed_steps_json=excluded.completed_steps_json,
                    managed_delete_json=excluded.managed_delete_json",
                params![self.scope_id, next.conversation_id, key, next.schema_version,
                    next.created_at_ms.to_be_bytes().as_slice(), steps, managed]
            ).map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
            Ok(())
        }).map_err(|error| ConversationDeletionError::Database(error.to_string()))
    }

    fn remove_tombstone(&self, path: &Path) -> Result<(), ConversationDeletionError> {
        #[cfg(test)]
        if self.take_io_fault(DeletionIoFault::RemoveFileBarrier) {
            return Err(ConversationDeletionError::Database(
                "injected deletion operation retirement failure".to_string(),
            ));
        }
        let key = self.record_key(path)?;
        self.database()?.transaction_blocking(None, |transaction| {
            transaction.execute(
                "DELETE FROM echo_product_conversation_delete_operation WHERE scope_id=?1 AND record_key=?2",
                params![self.scope_id, key]
            ).map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
            Ok(())
        }).map_err(|error| ConversationDeletionError::Database(error.to_string()))
    }
}

fn decode_deletion_operation(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<(String, DeletionTombstone)> {
    fn invalid(
        index: usize,
        error: impl std::error::Error + Send + Sync + 'static,
    ) -> rusqlite::Error {
        rusqlite::Error::FromSqlConversionFailure(
            index,
            rusqlite::types::Type::Text,
            Box::new(error),
        )
    }
    let key: String = row.get(0)?;
    let conversation_id: String = row.get(1)?;
    let schema_version: u32 = row.get(2)?;
    if schema_version != TOMBSTONE_SCHEMA_VERSION {
        return Err(invalid(
            2,
            std::io::Error::other("deletion operation schema version does not match"),
        ));
    }
    let created_at: Vec<u8> = row.get(3)?;
    let bytes: [u8; 8] = created_at.try_into().map_err(|_| {
        invalid(
            3,
            std::io::Error::other("invalid deletion creation sequence"),
        )
    })?;
    let steps: String = row.get(4)?;
    let managed: Option<String> = row.get(5)?;
    let managed_delete: Option<echo_agent::memory::ManagedConversationDelete> = managed
        .map(|text| serde_json::from_str(&text))
        .transpose()
        .map_err(|error| invalid(5, error))?;
    if let Some(request) = &managed_delete {
        request
            .validate()
            .map_err(|error| invalid(5, std::io::Error::other(error.to_string())))?;
        if request.conversation_id != conversation_id {
            return Err(invalid(
                5,
                std::io::Error::other("managed delete request belongs to another conversation"),
            ));
        }
    }
    Ok((
        key,
        DeletionTombstone {
            schema_version,
            conversation_id,
            created_at_ms: u64::from_be_bytes(bytes),
            completed: serde_json::from_str(&steps).map_err(|error| invalid(4, error))?,
            managed_delete,
        },
    ))
}

fn select_deletion_operation(
    connection: &Connection,
    scope_id: &str,
    record_key: &str,
) -> rusqlite::Result<Option<DeletionTombstone>> {
    connection.query_row(
        "SELECT record_key, conversation_id, schema_version, created_at, completed_steps_json, managed_delete_json
         FROM echo_product_conversation_delete_operation WHERE scope_id=?1 AND record_key=?2",
        params![scope_id, record_key], decode_deletion_operation,
    ).optional().map(|record| record.map(|(_, operation)| operation))
}

fn validated_id(conversation_id: &str) -> Result<&str, ConversationDeletionError> {
    let conversation_id = conversation_id.trim();
    if conversation_id.is_empty() {
        Err(ConversationDeletionError::EmptyConversationId)
    } else {
        Ok(conversation_id)
    }
}

async fn retire_agent_inbox(
    workspace_id: &str,
    conversation_id: &str,
    router: &Arc<crate::agent_router::AgentRouter>,
    deliveries: &Arc<crate::agent_router::AgentDeliverySupervisor>,
) -> Result<ConversationAgentRetirementGuards, ConversationDeletionError> {
    let target = crate::agent_router::AgentAddress::new(
        crate::workspace::WorkspaceId::from_raw(workspace_id.to_string()),
        conversation_id.to_string(),
    );
    let router = router
        .begin_target_retirement(target.clone())
        .map_err(|error| ConversationDeletionError::AgentRouter(error.to_string()))?;
    let delivery = deliveries
        .retire_target(target.clone())
        .await
        .map_err(|error| ConversationDeletionError::AgentRouter(error.to_string()))?;
    router
        .purge()
        .await
        .map_err(|error| ConversationDeletionError::AgentRouter(error.to_string()))?;
    Ok(ConversationAgentRetirementGuards {
        _delivery: delivery,
        _router: router,
    })
}

async fn begin_runtime_lineage_retirements(
    pool: Option<&Arc<crate::agent_pool::AgentPool>>,
    runtime_state: Option<&Arc<dyn RuntimeStateStore>>,
    conversation_id: &str,
) -> Result<Vec<crate::agent_pool::AgentPoolConversationRetirement>, ConversationDeletionError> {
    let Some(pool) = pool else {
        return Ok(Vec::new());
    };
    let mut keys = BTreeSet::from([conversation_id.to_string()]);
    if let Some(runtime_state) = runtime_state {
        keys.extend(
            runtime_state
                .runtime_state_ids(conversation_id)
                .await
                .map_err(|error| ConversationDeletionError::RuntimeState(error.to_string()))?
                .into_iter()
                .filter(|runtime_id| {
                    !crate::managed_runtime_identity::is_ordinary_runtime_generation(
                        runtime_id,
                        conversation_id,
                    )
                }),
        );
    }
    let mut receipts = Vec::with_capacity(keys.len());
    for key in keys {
        let receipt = pool
            .begin_conversation_retirement(&key)
            .map_err(|error| ConversationDeletionError::AgentPool(error.to_string()))?;
        receipts.push(receipt);
    }
    for receipt in &receipts {
        pool.drain_conversation_retirement(receipt)
            .await
            .map_err(|error| ConversationDeletionError::AgentPool(error.to_string()))?;
    }
    Ok(receipts)
}

async fn quiesce_task_runs(
    store: &Arc<TaskRuntimeStore>,
    conversation_id: &str,
) -> Result<(), ConversationDeletionError> {
    let conversation_id = conversation_id.to_string();
    let runs = crate::tasks::task_runtime::TaskRuntimeOperation::new(store.clone())
        .run_store("cancel conversation TaskRuns", move |store| {
            // 首次取消前核对全部归属。实际删除会在排空后重新读取，不沿用本次快照。
            let runs = store.runs_for_conversation_deletion(&conversation_id)?;
            for run in &runs {
                store.request_cancel(&run.run_id)?;
            }
            Ok(runs)
        })
        .await
        .map_err(|error| ConversationDeletionError::TaskRuntime(error.to_string()))?;
    for run in &runs {
        store.wait_for_run_driver_idle(&run.run_id).await;
    }
    Ok(())
}

fn terminate_active_tools(
    repository: &ToolExecutionRepository,
    workspace_id: &str,
    conversation_id: &str,
) -> Result<(), ConversationDeletionError> {
    let active = repository
        .checked_summaries_for_conversation(workspace_id, conversation_id)
        .map_err(|error| ConversationDeletionError::ToolExecution(error.to_string()))?
        .into_iter()
        .filter(|summary| summary.status == ToolExecutionStatus::Running)
        .collect::<Vec<ToolExecutionSummary>>();
    for execution in active {
        repository
            .terminate_orphan(
                workspace_id,
                &execution.owner,
                &execution.call_id,
                ToolExecutionStatus::Interrupted,
            )
            .map_err(|error| ConversationDeletionError::ToolExecution(error.to_string()))?;
    }
    Ok(())
}

fn cleanup_artifacts(
    config: &ToolOutputArtifactConfig,
    conversation_id: &str,
) -> Result<(), ConversationDeletionError> {
    echo_agent::tools::artifact::cleanup_tool_output_scope(config, conversation_id, None)
        .map_err(|error| ConversationDeletionError::Artifacts(error.to_string()))?;
    crate::prepared_turn::cleanup_user_input_scope(
        &config.root_dir.join("user-input"),
        conversation_id,
    )
    .map_err(|error| ConversationDeletionError::Artifacts(error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_handle::AgentHandle;
    use crate::chat_event_log::ChatEventRetention;
    use crate::tasks::task_runtime::{AttendedMode, DomainProfile};
    use crate::tool_execution::ToolExecutionOwner;
    use echo_agent::agent::ReactAgentBuilder;
    use echo_agent::agent::ToolInvocation;
    use echo_agent::memory::FileConversationStore;
    use echo_agent::state::{AgentCheckpoint, FileRuntimeStateStore};
    use echo_agent::testing::MockLlmClient;
    use echo_agent::tools::artifact::{ToolOutputArtifactIdentity, persist_tool_output};
    use std::error::Error;

    fn conversation(id: &str) -> NewConversation {
        NewConversation {
            conversation_id: id.to_string(),
            user_id: "default".to_string(),
            agent_type: None,
            title: Some("Deletion fixture".to_string()),
        }
    }

    fn file_store(root: &Path) -> Result<Arc<dyn ConversationStore>, Box<dyn Error>> {
        Ok(Arc::new(FileConversationStore::new(root)?))
    }

    #[tokio::test]
    async fn foreign_managed_delete_request_is_rejected_before_any_cleanup()
    -> Result<(), Box<dyn Error>> {
        let temp = tempfile::tempdir()?;
        let store = file_store(&temp.path().join("conversations"))?;
        let service = ConversationDeletionService::new(temp.path().join("deletions"));
        for id in ["conversation-a", "conversation-b"] {
            service
                .ensure_conversation(store.as_ref(), conversation(id), None)
                .await?;
        }
        let request_a = prepare_managed_delete(store.as_ref(), "conversation-a").await?;
        let request_b = prepare_managed_delete(store.as_ref(), "conversation-b").await?;
        let key = service.tombstone_path("conversation-a");
        let mut operation = DeletionTombstone::new("conversation-a");
        operation
            .completed
            .insert(DeletionStep::ConversationCommitStarted);
        operation.managed_delete = Some(request_b.clone());
        assert!(service.persist_tombstone(&key, &operation).is_err());
        assert!(service.load_tombstone(&key, "conversation-a")?.is_none());
        let mut bad_digest = request_a.clone();
        bad_digest.payload_digest = "tampered".to_string();
        operation.managed_delete = Some(bad_digest);
        assert!(service.persist_tombstone(&key, &operation).is_err());
        assert!(service.load_tombstone(&key, "conversation-a")?.is_none());

        operation.managed_delete = Some(request_a.clone());
        service.persist_tombstone(&key, &operation)?;
        let foreign_payload = serde_json::to_string(&request_b)?;
        service.database()?.transaction_blocking(None, |transaction| {
            transaction.execute(
                "UPDATE echo_product_conversation_delete_operation SET managed_delete_json=?1 WHERE conversation_id='conversation-a'",
                [&foreign_payload],
            ).map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
            Ok(())
        })?;
        assert!(
            service
                .ensure_admission_allowed("conversation-a", None)
                .await
                .is_err()
        );
        let (router, deliveries) = router_context(temp.path());
        assert!(
            service
                .recover_committed_deletions(recovery_context(
                    temp.path(),
                    store.clone(),
                    None,
                    router,
                    deliveries,
                )?)
                .await
                .is_err()
        );
        for request in [request_a, request_b] {
            assert!(
                store
                    .get_conversation(&request.conversation_id)
                    .await?
                    .is_some()
            );
            let authority = store
                .get_projection_authority(&request.conversation_id)
                .await?
                .ok_or("conversation authority disappeared")?;
            assert_eq!(authority.epoch, request.expected_epoch);
            assert_eq!(
                authority.lifecycle,
                echo_agent::memory::ConversationProjectionLifecycle::Live
            );
        }
        Ok(())
    }

    #[test]
    fn deletion_operation_is_sql_current_state_and_reopens_without_files()
    -> Result<(), Box<dyn Error>> {
        let temp = tempfile::tempdir()?;
        let database =
            SqliteDatabase::open_user_core(temp.path().join("state.sqlite"), "delete-probe")?;
        let service = ConversationDeletionService::from_database(
            database.clone(),
            crate::product_data_io::ProductDataIoService::new(),
        )?;
        let id = "delete-probe";
        let mut operation = DeletionTombstone::new(id);
        operation.completed.insert(DeletionStep::AgentRouter);
        let key = service.tombstone_path(id);
        service.persist_tombstone(&key, &operation)?;
        // The old API carries diagnostic PathBuf values, but never creates a
        // physical marker or a directory named after the conversation.
        assert!(!key.exists());
        assert!(!temp.path().join("conversation-deletions").exists());
        drop(service);
        let reopened = ConversationDeletionService::from_database(
            database,
            crate::product_data_io::ProductDataIoService::new(),
        )?;
        let retained = reopened
            .load_tombstone(&reopened.tombstone_path(id), id)?
            .ok_or("deletion operation disappeared")?;
        assert_eq!(retained.completed, operation.completed);
        assert_eq!(reopened.discover_tombstones_sync()?.len(), 1);
        reopened.remove_tombstone(&reopened.tombstone_path(id))?;
        assert!(reopened.discover_tombstones_sync()?.is_empty());
        Ok(())
    }

    #[test]
    fn failed_sql_commit_does_not_publish_deletion_progress() -> Result<(), Box<dyn Error>> {
        let temp = tempfile::tempdir()?;
        let service = ConversationDeletionService::new(temp.path().join("deletions"));
        let database = service.database()?;
        database.transaction_blocking(None, |transaction| {
            transaction.execute_batch(
                "CREATE TABLE echo_agent_delete_commit_parent(id INTEGER PRIMARY KEY);
                 CREATE TABLE echo_agent_delete_commit_child(id INTEGER REFERENCES echo_agent_delete_commit_parent(id) DEFERRABLE INITIALLY DEFERRED);
                 CREATE TRIGGER echo_agent_delete_commit_fault AFTER INSERT ON echo_product_conversation_delete_operation
                    BEGIN INSERT INTO echo_agent_delete_commit_child VALUES(1); END;"
            ).map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))
        })?;
        let id = "commit-failure";
        let key = service.tombstone_path(id);
        let operation = DeletionTombstone::new(id);
        // INSERT itself succeeds; the deferred foreign key fails only at COMMIT.
        assert!(service.persist_tombstone(&key, &operation).is_err());
        assert!(service.load_tombstone(&key, id)?.is_none());
        database.transaction_blocking(None, |transaction| {
            transaction
                .execute_batch("DROP TRIGGER echo_agent_delete_commit_fault")
                .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))
        })?;
        service.persist_tombstone(&key, &operation)?;
        assert!(service.load_tombstone(&key, id)?.is_some());
        Ok(())
    }

    #[tokio::test]
    async fn corrupt_sql_progress_fails_admission_without_reading_old_marker()
    -> Result<(), Box<dyn Error>> {
        let temp = tempfile::tempdir()?;
        let service = ConversationDeletionService::new(temp.path().join("deletions"));
        let id = "corrupt-progress";
        let key = service.tombstone_path(id);
        let operation = DeletionTombstone::new(id);
        service.persist_tombstone(&key, &operation)?;
        service.database()?.transaction_blocking(None, |transaction| {
            transaction.execute("UPDATE echo_product_conversation_delete_operation SET completed_steps_json='{' WHERE conversation_id=?1", [id])
                .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
            Ok(())
        })?;
        assert!(matches!(
            service.ensure_admission_allowed(id, None).await,
            Err(ConversationDeletionError::Database(_))
        ));
        let retained: String = service.database()?.read_blocking(None, |connection| {
            connection.query_row("SELECT completed_steps_json FROM echo_product_conversation_delete_operation WHERE conversation_id=?1", [id], |row| row.get(0))
                .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))
        })?;
        assert_eq!(retained, "{");
        Ok(())
    }

    #[tokio::test]
    async fn managed_conversation_ensure_is_repeatable_after_epoch_admission()
    -> Result<(), Box<dyn Error>> {
        let temp = tempfile::tempdir()?;
        let store = file_store(&temp.path().join("conversations"))?;
        let service = ConversationDeletionService::new(temp.path().join("deletions"));
        let first = service
            .ensure_conversation(store.as_ref(), conversation("repeated"), None)
            .await?;
        let before = store
            .get_projection_authority("repeated")
            .await?
            .ok_or_else(|| {
                std::io::Error::other("managed projection missing after first ensure")
            })?;
        let second = service
            .ensure_conversation(store.as_ref(), conversation("repeated"), None)
            .await?;
        let after = store
            .get_projection_authority("repeated")
            .await?
            .ok_or_else(|| {
                std::io::Error::other("managed projection missing after second ensure")
            })?;
        assert_eq!(first.conversation_id, second.conversation_id);
        assert_eq!(before.epoch, after.epoch);
        assert!(
            service
                .create_conversation(store.as_ref(), conversation("repeated"), None)
                .await
                .is_err()
        );
        Ok(())
    }

    fn sqlite_create_fixture(
        root: &Path,
    ) -> Result<
        (
            ConversationDeletionService,
            echo_agent::memory::SqliteConversationStore,
        ),
        Box<dyn Error>,
    > {
        let database = SqliteDatabase::open_workspace_core(
            root.join("state.sqlite"),
            "explicit-create-generation",
            "explicit-create-workspace",
        )?;
        let store = echo_agent::memory::SqliteConversationStore::from_database(database.clone())?;
        let service = ConversationDeletionService::from_database(
            database,
            crate::product_data_io::ProductDataIoService::new(),
        )?;
        Ok((service, store))
    }

    #[tokio::test]
    async fn explicit_sqlite_create_reuses_deleted_epoch_without_reviving_ensure()
    -> Result<(), Box<dyn Error>> {
        let temp = tempfile::tempdir()?;
        let (service, store) = sqlite_create_fixture(temp.path())?;
        let id = "explicit-recreation";
        service
            .create_conversation(&store, conversation(id), None)
            .await?;
        let first = store
            .get_projection_authority(id)
            .await?
            .ok_or("initial SQL conversation authority missing")?;
        assert_eq!(
            first.lifecycle,
            echo_agent::memory::ConversationProjectionLifecycle::Live
        );
        assert!(
            service
                .create_conversation(&store, conversation(id), None)
                .await
                .is_err()
        );
        assert_eq!(
            store.get_projection_authority(id).await?,
            Some(first.clone())
        );

        // This is a SQL create/CAS mechanism control; the separate registered
        // workspace regression owns complete aggregate deletion/physical EOF.
        let delete = echo_agent::memory::ManagedConversationDelete::prepare(id, first.epoch)?;
        let deleted = store.delete_managed_conversation(delete.clone()).await?;
        assert_eq!(
            deleted.status,
            echo_agent::memory::ManagedConversationDeleteStatus::Deleted
        );
        let tombstoned = store
            .get_projection_authority(id)
            .await?
            .ok_or("deleted SQL authority missing")?;
        assert_eq!(
            tombstoned.lifecycle,
            echo_agent::memory::ConversationProjectionLifecycle::Deleted
        );
        assert_eq!(tombstoned.epoch, first.epoch);
        assert!(store.get_conversation(id).await?.is_none());
        assert!(
            service
                .ensure_conversation(&store, conversation(id), None)
                .await
                .is_err()
        );
        assert_eq!(
            store.get_projection_authority(id).await?,
            Some(tombstoned.clone())
        );

        // The original Store continues to reject an inexact tombstone CAS.
        let wrong_expected = first
            .epoch
            .checked_add(1)
            .ok_or("fixture epoch exhausted")?;
        let conflict = store
            .ensure_projection_epoch(echo_agent::memory::EnsureConversationProjectionRequest {
                conversation: conversation(id),
                expected_tombstone_epoch: Some(wrong_expected),
            })
            .await?;
        assert_eq!(
            conflict.status,
            echo_agent::memory::ConversationProjectionEpochStatus::EpochConflict
        );
        assert_eq!(conflict.authority, tombstoned);

        let mut replacement = conversation(id);
        replacement.user_id = "new-explicit-owner".into();
        let recreated = service
            .create_conversation(&store, replacement, None)
            .await?;
        assert_eq!(recreated.conversation_id, id);
        assert_eq!(recreated.user_id, "new-explicit-owner");
        let current = store
            .get_projection_authority(id)
            .await?
            .ok_or("recreated SQL authority missing")?;
        assert_eq!(
            current.lifecycle,
            echo_agent::memory::ConversationProjectionLifecycle::Live
        );
        assert_eq!(current.epoch, wrong_expected);
        assert!(store.get_messages(id).await?.is_empty());
        assert!(
            service
                .create_conversation(&store, conversation(id), None)
                .await
                .is_err()
        );
        service
            .ensure_conversation(&store, conversation(id), None)
            .await?;
        assert_eq!(
            store.get_projection_authority(id).await?,
            Some(current.clone())
        );
        let late_delete = store.delete_managed_conversation(delete).await?;
        assert_eq!(
            late_delete.status,
            echo_agent::memory::ManagedConversationDeleteStatus::AlreadyDeleted
        );
        assert_eq!(store.get_projection_authority(id).await?, Some(current));
        Ok(())
    }

    #[tokio::test]
    async fn explicit_sqlite_recreate_preserves_aggregate_and_guard_admission()
    -> Result<(), Box<dyn Error>> {
        let temp = tempfile::tempdir()?;
        let (service, store) = sqlite_create_fixture(temp.path())?;
        let id = "blocked-explicit-recreation";
        service
            .create_conversation(&store, conversation(id), None)
            .await?;
        let original = store
            .get_projection_authority(id)
            .await?
            .ok_or("SQL authority missing")?;
        store
            .delete_managed_conversation(echo_agent::memory::ManagedConversationDelete::prepare(
                id,
                original.epoch,
            )?)
            .await?;
        let deleted = store
            .get_projection_authority(id)
            .await?
            .ok_or("Deleted authority missing")?;
        let marker_path = service.tombstone_path(id);
        service.persist_tombstone(&marker_path, &DeletionTombstone::new(id))?;
        let guard_called = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let observed = guard_called.clone();
        let error = service
            .create_conversation_guarded(&store, conversation(id), None, move |_| {
                Box::pin(async move {
                    observed.store(true, std::sync::atomic::Ordering::SeqCst);
                    Ok(())
                })
            })
            .await
            .err()
            .ok_or("pending aggregate marker allowed explicit recreation")?;
        assert!(
            matches!(error, ConversationDeletionError::DeletionPending(ref value) if value == id)
        );
        assert!(!guard_called.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(
            store.get_projection_authority(id).await?,
            Some(deleted.clone())
        );
        assert!(store.get_conversation(id).await?.is_none());

        // Removing this test's marker opens admission, but the real handoff
        // guard must still run before the original Store may perform its CAS.
        service.remove_tombstone(&marker_path)?;
        let observed = guard_called.clone();
        let error = service
            .create_conversation_guarded(&store, conversation(id), None, move |value| {
                Box::pin(async move {
                    observed.store(true, std::sync::atomic::Ordering::SeqCst);
                    Err(ConversationDeletionError::HandoffPending(value))
                })
            })
            .await
            .err()
            .ok_or("handoff guard allowed explicit recreation")?;
        assert!(
            matches!(error, ConversationDeletionError::HandoffPending(ref value) if value == id)
        );
        assert!(guard_called.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(
            store.get_projection_authority(id).await?,
            Some(deleted.clone())
        );
        assert!(store.get_conversation(id).await?.is_none());

        service
            .create_conversation_guarded(&store, conversation(id), None, |_| {
                Box::pin(std::future::ready(Ok(())))
            })
            .await?;
        let recreated = store
            .get_projection_authority(id)
            .await?
            .ok_or("new authority missing")?;
        assert_eq!(Some(recreated.epoch), deleted.epoch.checked_add(1));
        assert_eq!(
            recreated.lifecycle,
            echo_agent::memory::ConversationProjectionLifecycle::Live
        );
        Ok(())
    }

    fn router_context(
        root: &Path,
    ) -> (
        Arc<crate::agent_router::AgentRouter>,
        Arc<crate::agent_router::AgentDeliverySupervisor>,
    ) {
        (
            Arc::new(crate::agent_router::AgentRouter::new(
                root.join("agent-router"),
            )),
            Arc::new(crate::agent_router::AgentDeliverySupervisor::default()),
        )
    }

    fn recovery_context(
        root: &Path,
        conversation_store: Arc<dyn ConversationStore>,
        runtime_state: Option<Arc<dyn RuntimeStateStore>>,
        agent_router: Arc<crate::agent_router::AgentRouter>,
        agent_deliveries: Arc<crate::agent_router::AgentDeliverySupervisor>,
    ) -> Result<ConversationDeletionRecoveryContext, Box<dyn Error>> {
        Ok(ConversationDeletionRecoveryContext {
            workspace_id: "global".to_string(),
            conversation_store,
            runtime_state,
            agent_pool: None,
            task_runtime: None,
            tool_executions: Arc::new(ToolExecutionRepository::open(root.join("tools"))?),
            chat_events: Arc::new(ChatEventLog::open(
                root.join("chat-events"),
                ChatEventRetention::default(),
            )?),
            foreground_turns: ForegroundTurnControl::default(),
            artifact_config: None,
            workspace_io_receipt: crate::state::ScopedWorkspaceIoReceipt::global_for_test(root),
            agent_router,
            agent_deliveries,
        })
    }

    #[test]
    fn tombstone_durability_barrier_failures_are_retryable() -> Result<(), Box<dyn Error>> {
        let temp = tempfile::tempdir()?;
        let service = ConversationDeletionService::new(temp.path().join("deletions"));
        let id = "durability-barrier";
        let path = service.tombstone_path(id);
        let tombstone = DeletionTombstone::new(id);

        service.fail_next_io(DeletionIoFault::CreateRootBarrier);
        let create_error = service.persist_tombstone(&path, &tombstone).err();
        assert!(create_error.is_some());
        assert!(service.load_tombstone(&path, id)?.is_none());
        service.persist_tombstone(&path, &tombstone)?;
        assert!(service.load_tombstone(&path, id)?.is_some());

        service.fail_next_io(DeletionIoFault::RemoveFileBarrier);
        let remove_error = service.remove_tombstone(&path).err();
        assert!(remove_error.is_some());
        assert!(service.load_tombstone(&path, id)?.is_some());
        service.remove_tombstone(&path)?;
        assert!(service.load_tombstone(&path, id)?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn workspace_scoped_markers_do_not_block_the_same_id_in_another_workspace()
    -> Result<(), Box<dyn Error>> {
        let temp = tempfile::tempdir()?;
        let workspace_a = ConversationDeletionService::new(temp.path().join("a/deletions"));
        let workspace_b = ConversationDeletionService::new(temp.path().join("b/deletions"));
        let id = "shared-conversation-id";
        let tombstone = DeletionTombstone::new(id);
        workspace_a.persist_tombstone(&workspace_a.tombstone_path(id), &tombstone)?;

        assert!(matches!(
            workspace_a.ensure_admission_allowed(id, None).await,
            Err(ConversationDeletionError::DeletionPending(_))
        ));
        workspace_b.ensure_admission_allowed(id, None).await?;
        Ok(())
    }

    #[tokio::test]
    async fn precommit_tombstone_resumes_instead_of_permanently_blocking_admission()
    -> Result<(), Box<dyn Error>> {
        let temp = tempfile::tempdir()?;
        let store = file_store(&temp.path().join("state"))?;
        let service = ConversationDeletionService::new(temp.path().join("deletions"));
        let id = "precommit-resume";
        store.create_conversation(conversation(id)).await?;
        let path = service.tombstone_path(id);
        let mut tombstone = DeletionTombstone::new(id);
        tombstone.completed.insert(DeletionStep::AgentRouter);
        service.persist_tombstone(&path, &tombstone)?;
        let (router, deliveries) = router_context(temp.path());
        let target = crate::agent_router::AgentAddress::new(
            crate::workspace::WorkspaceId::from_raw("global".to_string()),
            id,
        );
        router
            .enqueue(crate::agent_router::AgentMessage::user_text(
                None,
                target.clone(),
                "partial deletion",
            ))
            .await?;
        drop(router.retire_target(target.clone()).await?);

        let receipts = service
            .recover_committed_deletions(recovery_context(
                temp.path(),
                store.clone(),
                None,
                router.clone(),
                deliveries,
            )?)
            .await?;
        assert_eq!(receipts.len(), 1);
        assert!(receipts.first().is_some_and(|receipt| receipt.resumed));
        assert!(store.get_conversation(id).await?.is_none());
        assert!(service.load_tombstone(&path, id)?.is_none());
        assert!(router.records(&target).await?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn commit_started_with_missing_authority_recovers_cleanup_only()
    -> Result<(), Box<dyn Error>> {
        let temp = tempfile::tempdir()?;
        let store = file_store(&temp.path().join("state"))?;
        let service = ConversationDeletionService::new(temp.path().join("deletions"));
        let id = "committed-missing";
        let path = service.tombstone_path(id);
        let mut tombstone = DeletionTombstone::new(id);
        tombstone
            .completed
            .insert(DeletionStep::ConversationCommitStarted);
        service.persist_tombstone(&path, &tombstone)?;
        let (router, deliveries) = router_context(temp.path());

        let receipts = service
            .recover_committed_deletions(recovery_context(
                temp.path(),
                store.clone(),
                None,
                router,
                deliveries,
            )?)
            .await?;
        let receipt = receipts.first().ok_or_else(|| {
            std::io::Error::other("committed deletion did not produce a recovery receipt")
        })?;
        assert_eq!(receipt.conversation_id, id);
        assert!(receipt.resumed);
        assert!(!receipt.cleanup_pending);
        assert!(service.load_tombstone(&path, id)?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn commit_started_with_visible_authority_is_ambiguous_and_never_deleted()
    -> Result<(), Box<dyn Error>> {
        let temp = tempfile::tempdir()?;
        let store = file_store(&temp.path().join("state"))?;
        let service = ConversationDeletionService::new(temp.path().join("deletions"));
        let id = "ambiguous-visible";
        store.create_conversation(conversation(id)).await?;
        let path = service.tombstone_path(id);
        let mut tombstone = DeletionTombstone::new(id);
        tombstone
            .completed
            .insert(DeletionStep::ConversationCommitStarted);
        service.persist_tombstone(&path, &tombstone)?;
        let (router, deliveries) = router_context(temp.path());

        let error = service
            .recover_committed_deletions(recovery_context(
                temp.path(),
                store.clone(),
                None,
                router,
                deliveries,
            )?)
            .await
            .err()
            .ok_or_else(|| std::io::Error::other("ambiguous authority was accepted"))?;
        assert!(matches!(
            error,
            ConversationDeletionError::AmbiguousAuthorityCommit(ref found) if found == id
        ));
        assert!(store.get_conversation(id).await?.is_some());
        assert!(service.load_tombstone(&path, id)?.is_some());
        Ok(())
    }

    #[tokio::test]
    async fn commit_started_without_managed_identity_preserves_live_generation()
    -> Result<(), Box<dyn Error>> {
        let temp = tempfile::tempdir()?;
        let store = file_store(&temp.path().join("state"))?;
        let runtime_state: Arc<dyn RuntimeStateStore> = Arc::new(FileRuntimeStateStore::new(
            temp.path().join("runtime-state"),
        )?);
        let service = ConversationDeletionService::new(temp.path().join("deletions"));
        let id = "missing-managed-delete-identity";
        store.create_conversation(conversation(id)).await?;
        let original = prepare_managed_delete(store.as_ref(), id).await?;
        let mut checkpoint = AgentCheckpoint::new(id);
        checkpoint.payload = AgentCheckpoint::prepare_payload(Vec::new(), None)?;
        runtime_state
            .save_checkpoint_for_scope(id, &checkpoint)
            .await?;
        let path = service.tombstone_path(id);
        let mut tombstone = DeletionTombstone::new(id);
        tombstone
            .completed
            .insert(DeletionStep::ConversationCommitStarted);
        service.persist_tombstone(&path, &tombstone)?;
        let (router, deliveries) = router_context(temp.path());

        let error = service
            .recover_committed_deletions(recovery_context(
                temp.path(),
                store.clone(),
                Some(runtime_state.clone()),
                router,
                deliveries,
            )?)
            .await
            .err()
            .ok_or_else(|| std::io::Error::other("missing delete identity was accepted"))?;
        assert!(matches!(
            error,
            ConversationDeletionError::AmbiguousAuthorityCommit(ref found) if found == id
        ));
        assert!(store.get_conversation(id).await?.is_some());
        assert!(runtime_state.get_checkpoint(id).await?.is_some());
        assert_eq!(
            serde_json::to_value(prepare_managed_delete(store.as_ref(), id).await?)?,
            serde_json::to_value(original)?
        );
        assert!(service.load_tombstone(&path, id)?.is_some());
        Ok(())
    }

    #[tokio::test]
    async fn commit_started_recovery_retries_runtime_lineage_and_transcript_delete()
    -> Result<(), Box<dyn Error>> {
        let temp = tempfile::tempdir()?;
        let store = file_store(&temp.path().join("state"))?;
        let runtime_state: Arc<dyn RuntimeStateStore> = Arc::new(FileRuntimeStateStore::new(
            temp.path().join("runtime-state"),
        )?);
        let service = ConversationDeletionService::new(temp.path().join("deletions"));
        let id = "recover-runtime-lineage";
        let runtime_id = "recover-runtime-lineage:incarnation-a";
        store.create_conversation(conversation(id)).await?;
        store.create_conversation(conversation(runtime_id)).await?;
        let mut checkpoint = AgentCheckpoint::new(runtime_id);
        checkpoint.payload = AgentCheckpoint::prepare_payload(Vec::new(), None)?;
        runtime_state
            .save_checkpoint_for_scope(id, &checkpoint)
            .await?;
        let path = service.tombstone_path(id);
        let mut tombstone = DeletionTombstone::new(id);
        tombstone.managed_delete = Some(prepare_managed_delete(store.as_ref(), id).await?);
        tombstone
            .completed
            .insert(DeletionStep::ConversationCommitStarted);
        service.persist_tombstone(&path, &tombstone)?;
        let (router, deliveries) = router_context(temp.path());

        let receipts = service
            .recover_committed_deletions(recovery_context(
                temp.path(),
                store.clone(),
                Some(runtime_state.clone()),
                router,
                deliveries,
            )?)
            .await?;
        assert_eq!(receipts.len(), 1);
        assert!(store.get_conversation(id).await?.is_none());
        assert!(store.get_conversation(runtime_id).await?.is_none());
        assert!(runtime_state.get_checkpoint(runtime_id).await?.is_none());
        assert_eq!(
            runtime_state.runtime_state_ids(id).await?,
            vec![runtime_id.to_string()]
        );
        assert!(matches!(
            runtime_state
                .load_scope_authority(id)
                .await?
                .map(|scope| scope.lifecycle),
            Some(echo_agent::state::RuntimeScopeLifecycle::Tombstoned)
        ));
        assert!(service.load_tombstone(&path, id)?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn active_foreground_turn_keeps_transcript_authority_visible()
    -> Result<(), Box<dyn Error>> {
        let temp = tempfile::tempdir()?;
        let store = file_store(&temp.path().join("state"))?;
        let service = ConversationDeletionService::new(temp.path().join("deletions"));
        let tools = Arc::new(ToolExecutionRepository::open(temp.path().join("tools"))?);
        let events = Arc::new(ChatEventLog::open(
            temp.path().join("chat-events"),
            ChatEventRetention::default(),
        )?);
        let turns = ForegroundTurnControl::default();
        let id = "active-conversation";
        store.create_conversation(conversation(id)).await?;
        let lease = turns.begin(ForegroundTurnSurface::Gui, id, "active-turn")?;
        let (router, deliveries) = router_context(temp.path());

        let error = service
            .delete(
                "global",
                id,
                Some(store.clone()),
                None,
                None,
                tools,
                events,
                None,
                &turns,
                router,
                deliveries,
                None,
                crate::state::ScopedWorkspaceIoReceipt::global_for_test(temp.path()),
            )
            .await
            .err()
            .ok_or_else(|| std::io::Error::other("active conversation was deleted"))?;
        assert!(matches!(
            error,
            ConversationDeletionError::Foreground(
                ForegroundTurnError::ActiveConversationTurns { .. }
            )
        ));
        assert!(store.get_conversation(id).await?.is_some());
        lease.settle(crate::chat_driver::TurnOutcome::Completed);
        Ok(())
    }

    #[tokio::test]
    async fn aggregate_delete_retires_transcript_authority_and_its_marker()
    -> Result<(), Box<dyn Error>> {
        let temp = tempfile::tempdir()?;
        let store = file_store(&temp.path().join("state"))?;
        let service = ConversationDeletionService::new(temp.path().join("deletions"));
        let tools = Arc::new(ToolExecutionRepository::open(temp.path().join("tools"))?);
        let events = Arc::new(ChatEventLog::open(
            temp.path().join("chat-events"),
            ChatEventRetention::default(),
        )?);
        let turns = ForegroundTurnControl::default();
        let id = "delete-complete";
        store.create_conversation(conversation(id)).await?;
        let (router, deliveries) = router_context(temp.path());

        let receipt = service
            .delete(
                "global",
                id,
                Some(store.clone()),
                None,
                None,
                tools,
                events,
                None,
                &turns,
                router,
                deliveries,
                None,
                crate::state::ScopedWorkspaceIoReceipt::global_for_test(temp.path()),
            )
            .await?;
        assert_eq!(receipt.conversation_id, id);
        assert!(!receipt.resumed);
        assert!(!receipt.cleanup_pending);
        assert!(store.get_conversation(id).await?.is_none());
        assert!(
            service
                .load_tombstone(&service.tombstone_path(id), id)?
                .is_none()
        );
        Ok(())
    }

    #[tokio::test]
    async fn reopened_owner_retries_committed_cleanup_after_unlink_debt()
    -> Result<(), Box<dyn Error>> {
        let temp = tempfile::tempdir()?;
        let store = file_store(&temp.path().join("state"))?;
        let first_io = crate::product_data_io::ProductDataIoService::new();
        let first = ConversationDeletionService::new_with_product_data_io(
            temp.path().join("deletions"),
            first_io.clone(),
        );
        let tools = Arc::new(ToolExecutionRepository::open(temp.path().join("tools"))?);
        let events = Arc::new(ChatEventLog::open(
            temp.path().join("chat-events"),
            ChatEventRetention::default(),
        )?);
        let turns = ForegroundTurnControl::default();
        let id = "delete-reopen-retry";
        store.create_conversation(conversation(id)).await?;
        first.fail_next_io(DeletionIoFault::RemoveFileBarrier);
        let (router, deliveries) = router_context(temp.path());
        let first_receipt = first
            .delete(
                "global",
                id,
                Some(store.clone()),
                None,
                None,
                tools.clone(),
                events.clone(),
                None,
                &turns,
                router,
                deliveries,
                None,
                crate::state::ScopedWorkspaceIoReceipt::global_for_test(temp.path()),
            )
            .await?;
        assert!(first_receipt.cleanup_pending);
        assert!(
            first
                .load_tombstone(&first.tombstone_path(id), id)?
                .is_some()
        );
        first_io
            .join_shutdown()
            .await
            .map_err(std::io::Error::other)?;

        let reopened = ConversationDeletionService::new_with_product_data_io(
            temp.path().join("deletions"),
            crate::product_data_io::ProductDataIoService::new(),
        );
        let (router, deliveries) = router_context(temp.path());
        let reopened_receipt = reopened
            .delete(
                "global",
                id,
                Some(store.clone()),
                None,
                None,
                tools,
                events,
                None,
                &turns,
                router,
                deliveries,
                None,
                crate::state::ScopedWorkspaceIoReceipt::global_for_test(temp.path()),
            )
            .await?;
        assert!(reopened_receipt.resumed);
        assert!(!reopened_receipt.cleanup_pending);
        assert!(
            reopened
                .load_tombstone(&reopened.tombstone_path(id), id)?
                .is_none()
        );
        Ok(())
    }

    #[tokio::test]
    async fn caller_drop_and_shutdown_join_preserve_the_final_lineage_cut()
    -> Result<(), Box<dyn Error>> {
        let temp = tempfile::tempdir()?;
        let store = file_store(&temp.path().join("state"))?;
        let service = ConversationDeletionService::new(temp.path().join("deletions"));
        let runtime_state: Arc<dyn RuntimeStateStore> = Arc::new(FileRuntimeStateStore::new(
            temp.path().join("runtime-state"),
        )?);
        let tools = Arc::new(ToolExecutionRepository::open(temp.path().join("tools"))?);
        let events = Arc::new(ChatEventLog::open(
            temp.path().join("chat-events"),
            ChatEventRetention::default(),
        )?);
        let primary = ReactAgentBuilder::new()
            .model("conversation-delete-aba-test")
            .llm_client(Arc::new(MockLlmClient::new()))
            .build()?;
        let pool = Arc::new(
            crate::agent_pool::AgentPool::new_for_test(
                AgentHandle::new(primary),
                None,
                None,
                8,
                false,
            )
            .await,
        );
        let turns = Arc::new(ForegroundTurnControl::default());
        let product_id = "delete-final-lineage";
        let initial_runtime_id = "delete-final-lineage:initial";
        let late_runtime_id = "delete-final-lineage:late";
        store.create_conversation(conversation(product_id)).await?;
        store
            .create_conversation(conversation(initial_runtime_id))
            .await?;
        let mut initial_checkpoint = AgentCheckpoint::new(initial_runtime_id);
        initial_checkpoint.payload = AgentCheckpoint::prepare_payload(Vec::new(), None)?;
        runtime_state
            .save_checkpoint_for_scope(product_id, &initial_checkpoint)
            .await?;
        let initial_execution = pool.acquire(initial_runtime_id).await?;
        drop(initial_execution);

        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        service.install_before_lineage_barrier(entered_tx, release_rx);
        let delete_service = service.clone();
        let delete_store = store.clone();
        let delete_pool = pool.clone();
        let delete_runtime_state = runtime_state.clone();
        let delete_tools = tools.clone();
        let delete_events = events.clone();
        let delete_turns = turns.clone();
        let (delete_router, delete_deliveries) = router_context(temp.path());
        let workspace_receipt =
            crate::state::ScopedWorkspaceIoReceipt::global_for_test(temp.path());
        let deletion = tokio::spawn(async move {
            delete_service
                .delete(
                    "global",
                    product_id,
                    Some(delete_store),
                    Some(delete_pool),
                    None,
                    delete_tools,
                    delete_events,
                    Some(delete_runtime_state),
                    delete_turns.as_ref(),
                    delete_router,
                    delete_deliveries,
                    None,
                    workspace_receipt,
                )
                .await
        });
        entered_rx.await?;
        deletion.abort();
        let _cancelled_waiter = deletion.await;

        store
            .create_conversation(conversation(late_runtime_id))
            .await?;
        let mut late_checkpoint = AgentCheckpoint::new(late_runtime_id);
        late_checkpoint.payload = AgentCheckpoint::prepare_payload(Vec::new(), None)?;
        runtime_state
            .save_checkpoint_for_scope(product_id, &late_checkpoint)
            .await?;
        let late_execution = pool.acquire(late_runtime_id).await?;
        drop(late_execution);
        let shutdown_service = service.product_data_io.clone();
        let shutdown = tokio::spawn(async move { shutdown_service.join_shutdown().await });
        tokio::task::yield_now().await;
        assert!(!shutdown.is_finished());
        release_tx
            .send(())
            .map_err(|_| std::io::Error::other("deletion barrier receiver closed"))?;
        shutdown.await?.map_err(std::io::Error::other)?;

        assert!(store.get_conversation(product_id).await?.is_none());
        for runtime_id in [initial_runtime_id, late_runtime_id] {
            assert!(runtime_state.get_checkpoint(runtime_id).await?.is_none());
            assert!(store.get_conversation(runtime_id).await?.is_none());
            assert!(pool.lease_existing(runtime_id).await?.is_none());
        }
        Ok(())
    }

    #[tokio::test]
    async fn misplaced_run_blocks_quiescence_before_cancelling_its_sibling() -> anyhow::Result<()> {
        use crate::tasks::task_runtime::TaskRunStatus;

        let store = Arc::new(TaskRuntimeStore::new_in_memory()?);
        let scope = store.active_workspace_id();
        for run in ["visible", "misplaced"] {
            store.create_run(
                run,
                &scope,
                "original",
                run,
                DomainProfile::General,
                "keep original ownership",
                "chat",
                AttendedMode::Attended,
            )?;
        }
        let db = store
            .sqlite_database()
            .ok_or_else(|| anyhow::anyhow!("missing task database"))?;
        let set_header = |conversation: &str| -> anyhow::Result<()> {
            db.transaction_blocking(None, |tx| {
                let changed = tx.execute(
                    "UPDATE echo_product_task_run SET conversation_id=?1 WHERE run_id='misplaced'",
                    [conversation],
                ).map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
                assert_eq!(changed, 1);
                Ok(())
            })?;
            Ok(())
        };
        set_header("wrong")?;
        assert!(matches!(
            quiesce_task_runs(&store, "original").await,
            Err(ConversationDeletionError::TaskRuntime(_))
        ));
        assert_eq!(
            store.get_run("visible")?.map(|r| r.status),
            Some(TaskRunStatus::Pending)
        );

        set_header("original")?;
        quiesce_task_runs(&store, "original").await?;
        for run in ["visible", "misplaced"] {
            assert_eq!(
                store.get_run(run)?.map(|r| r.status),
                Some(TaskRunStatus::Cancelled)
            );
        }
        // 排空完成后、真正删除前再损坏，旧预检结果不能作为删除凭据。
        set_header("wrong")?;
        assert!(store.remove_conversation("original").is_err());
        assert!(store.get_run("visible")?.is_some());
        set_header("original")?;
        store.remove_conversation("original")?;
        assert!(store.get_run("visible")?.is_none());
        assert!(store.get_run("misplaced")?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn aggregate_delete_cascades_through_every_real_conversation_authority()
    -> Result<(), Box<dyn Error>> {
        let temp = tempfile::tempdir()?;
        let store = file_store(&temp.path().join("state"))?;
        let service = ConversationDeletionService::new(temp.path().join("deletions"));
        let task_database = SqliteDatabase::open_in_memory_core(
            echo_agent::sqlite::DatabaseKind::Workspace,
            "workspace-delete-all",
            Some("workspace-delete-all"),
        )?;
        let task_runtime = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
            task_database,
            "workspace-delete-all",
        )?);
        let tools = Arc::new(ToolExecutionRepository::open(temp.path().join("tools"))?);
        let events = Arc::new(ChatEventLog::open(
            temp.path().join("chat-events"),
            ChatEventRetention::default(),
        )?);
        let runtime_state: Arc<dyn RuntimeStateStore> = Arc::new(FileRuntimeStateStore::new(
            temp.path().join("runtime-state"),
        )?);
        let turns = ForegroundTurnControl::default();
        let id = "delete-all-authorities";
        let run_id = "run-delete-all";
        let turn_id = "turn-delete-all";
        store.create_conversation(conversation(id)).await?;

        task_runtime.create_run(
            run_id,
            "workspace-delete-all",
            id,
            turn_id,
            DomainProfile::General,
            "Delete every conversation-owned resource",
            "test",
            AttendedMode::Attended,
        )?;
        let task_database = task_runtime
            .sqlite_database()
            .ok_or_else(|| anyhow::anyhow!("TaskRuntime fixture database missing"))?;
        let session_todos = crate::tasks::task_runtime::WorkArrangementStore::bind(
            task_runtime.clone(),
            run_id,
            task_database.product_data_generation(),
        )?;
        session_todos.update(
            crate::tasks::task_runtime::work_arrangement::WorkTodoInput {
                todo_id: "delete-with-session".into(),
                content: "conversation deletion removes this session Todo".into(),
                status: crate::tasks::task_runtime::work_arrangement::WorkTodoStatus::Pending,
            },
            0,
        )?;
        let persisted_task_database = task_database.clone();

        let owner = ToolExecutionOwner::Chat {
            message_id: turn_id.to_string(),
        };
        tools.project_start(
            "global",
            owner,
            Some(id),
            Some(run_id),
            "call-delete-all",
            &ToolInvocation {
                requested_name: "read_file".to_string(),
                requested_args: serde_json::json!({"path": "fixture.txt"}),
                name: "read_file".to_string(),
                args: serde_json::json!({"path": "fixture.txt"}),
                rewrites: Vec::new(),
            },
        )?;

        events.append(
            "global",
            Some(id),
            turn_id,
            crate::chat_driver::ChatDriverEvent::TurnStatus {
                status: "running".to_string(),
            },
        )?;

        let runtime_ids = [
            "delete-all-authorities:incarnation-a",
            "delete-all-authorities:incarnation-b",
        ];
        let primary = ReactAgentBuilder::new()
            .model("conversation-delete-test")
            .llm_client(Arc::new(MockLlmClient::new()))
            .build()?;
        let pool = Arc::new(
            crate::agent_pool::AgentPool::new_for_test(
                AgentHandle::new(primary),
                None,
                None,
                8,
                false,
            )
            .await,
        );
        for runtime_id in runtime_ids {
            store.create_conversation(conversation(runtime_id)).await?;
            let mut checkpoint = AgentCheckpoint::new(runtime_id);
            checkpoint.payload = AgentCheckpoint::prepare_payload(Vec::new(), None)?;
            runtime_state
                .save_checkpoint_for_scope(id, &checkpoint)
                .await?;
            let execution = pool.acquire(runtime_id).await?;
            drop(execution);
        }

        let artifact_config =
            ToolOutputArtifactConfig::new(temp.path().join("artifacts"), "conversation_or_30d")
                .threshold_bytes(1);
        let tool_artifact = persist_tool_output(
            artifact_config.clone(),
            ToolOutputArtifactIdentity {
                conversation_id: Some(id.to_string()),
                run_id: Some(run_id.to_string()),
                call_id: "call-delete-all".to_string(),
                tool_name: "read_file".to_string(),
            },
            "durable tool output",
        )?
        .ok_or_else(|| std::io::Error::other("tool artifact was not persisted"))?;
        let user_input = artifact_config
            .root_dir
            .join("user-input")
            .join(id)
            .join(turn_id)
            .join("input.txt");
        let user_input_parent = user_input
            .parent()
            .ok_or_else(|| std::io::Error::other("user-input fixture has no parent"))?;
        fs::create_dir_all(user_input_parent)?;
        fs::write(&user_input, b"durable user input")?;
        let (router, deliveries) = router_context(temp.path());
        let inbox_target = crate::agent_router::AgentAddress::new(
            crate::workspace::WorkspaceId::from_raw("global".to_string()),
            id,
        );
        router
            .enqueue(crate::agent_router::AgentMessage::user_text(
                None,
                inbox_target.clone(),
                "delete this inbox",
            ))
            .await?;

        let receipt = service
            .delete(
                "global",
                id,
                Some(store.clone()),
                Some(pool.clone()),
                Some(task_runtime.clone()),
                tools.clone(),
                events.clone(),
                Some(runtime_state.clone()),
                &turns,
                router.clone(),
                deliveries,
                Some(artifact_config),
                crate::state::ScopedWorkspaceIoReceipt::global_for_test(temp.path()),
            )
            .await?;

        assert!(!receipt.resumed);
        assert!(!receipt.cleanup_pending);
        assert!(store.get_conversation(id).await?.is_none());
        assert!(task_runtime.list_runs_for_conversation(id)?.is_empty());
        let remaining_session_todos: i64 =
            persisted_task_database.read_blocking(None, |connection| {
                connection
                    .query_row(
                        "SELECT count(*) FROM echo_product_task_todo WHERE conversation_id=?1",
                        [id],
                        |row| row.get(0),
                    )
                    .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))
            })?;
        assert_eq!(remaining_session_todos, 0);
        assert!(tools.summaries_for_conversation("global", id).is_empty());
        assert!(
            events
                .replay("global", Some(id), turn_id, 0)?
                .events
                .is_empty()
        );
        for runtime_id in runtime_ids {
            assert!(runtime_state.get_checkpoint(runtime_id).await?.is_none());
            assert!(store.get_conversation(runtime_id).await?.is_none());
            assert!(pool.lease_existing(runtime_id).await?.is_none());
        }
        assert_eq!(
            runtime_state.runtime_state_ids(id).await?,
            runtime_ids
                .iter()
                .map(|id| (*id).to_string())
                .collect::<Vec<_>>()
        );
        assert!(matches!(
            runtime_state
                .load_scope_authority(id)
                .await?
                .map(|scope| scope.lifecycle),
            Some(echo_agent::state::RuntimeScopeLifecycle::Tombstoned)
        ));
        assert!(router.records(&inbox_target).await?.is_empty());
        assert!(!tool_artifact.path.exists());
        assert!(!user_input.exists());
        assert!(
            service
                .load_tombstone(&service.tombstone_path(id), id)?
                .is_none()
        );
        Ok(())
    }
}
