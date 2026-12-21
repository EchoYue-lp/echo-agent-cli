/// 某一次已捕获原journal前缀的派生读取入口，不拥有任何输入或Goal状态。
const OBJECTIVE_ARTIFACT_SPILL_CHARS: usize = 8_000;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawInputHistoryReference {
    pub(crate) run_id: String,
    pub(crate) journal_identity: String,
    pub(crate) observed_through_sequence: u64,
    pub(crate) last_source_sequence: u64,
    pub(crate) source_records: u64,
    pub(crate) inline_initial_text: Option<String>,
    pub(crate) artifact: Option<crate::prepared_turn::InputResourceRef>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CanonicalGoalReference {
    pub(crate) run_id: String,
    pub(crate) journal_identity: String,
    pub(crate) goal_revision: u64,
    pub(crate) goal_sha256: String,
    pub(crate) artifact: crate::prepared_turn::InputResourceRef,
}

#[cfg(test)]
pub(crate) type PhysicalCompletionFaultForTest =
    std::sync::Arc<std::sync::Mutex<Option<Result<RuntimeTaskEvent, String>>>>;

use std::sync::Arc;

use echo_agent::state::journal::ApplyReceipt;

use super::file_shadow::ShadowError;
use super::history_projection::RawInputHistorySnapshot;

pub(crate) fn validate_restore_native_source(
    connection: &echo_agent::sqlite::rusqlite::Connection,
    owner: &super::work_arrangement::WorkRecordIdentity,
    event: &RuntimeTaskEvent,
) -> anyhow::Result<()> {
    super::work_arrangement::validate_restore_identity(connection, owner)?;
    let envelope = super::terminal_records::native_envelope(event)?;
    anyhow::ensure!(
        event.run_id == owner.owner_run_id
            && envelope.run_id.as_ref().map(|id| id.as_str()) == Some(owner.owner_run_id.as_str()),
        "restored native event changed its original Run"
    );
    let primary = super::work_arrangement::read_record::<NativePrimaryBinding>(
        connection,
        owner,
        "native_primary_source",
        &native_primary_binding_id(envelope.turn_id.as_str()),
    )?;
    let is_primary = primary.is_some_and(|record| {
        let binding = record.value;
        binding.turn_id == envelope.turn_id.as_str()
            && binding.conversation_id == owner.owner_conversation_id
            && envelope.conversation_id.as_ref().map(|id| id.as_str())
                == Some(binding.conversation_id.as_str())
            && envelope.execution_id.as_ref().map(|id| id.as_str())
                == binding.execution_id.as_deref()
            && envelope.message_id.as_ref().map(|id| id.as_str()) == binding.message_id.as_deref()
    });
    let call = match envelope.execution_id.as_ref() {
        Some(execution) => super::agent_invocation_store::read_execution_in_connection(
            connection,
            owner,
            execution.as_str(),
        )?,
        None => None,
    };
    let is_child = call.is_some_and(|call| {
        call.invocation.parent_run_id == owner.owner_run_id
            && call.invocation.execution_id
                == envelope
                    .execution_id
                    .as_ref()
                    .map(|id| id.as_str())
                    .unwrap_or("")
            && envelope.conversation_id.as_ref().map(|id| id.as_str())
                == Some(call.invocation.conversation_id.as_str())
            && envelope.turn_id.as_str() == call.invocation.turn_id
            && event
                .payload
                .get("agent")
                .and_then(serde_json::Value::as_str)
                .is_none_or(|agent| agent == call.invocation.agent_role)
    });
    anyhow::ensure!(
        is_primary != is_child,
        "restored native event has no unique original admitted primary/call source"
    );
    Ok(())
}

/// 恢复只读核验：`native_primary_source` 的原坐标与 `native_fact` 的原来源。
/// 逐条沿用 `validate_restore_native_source`，不取得 producer、不结算、不写回。
pub(crate) fn validate_restore_native_source_records(
    connection: &echo_agent::sqlite::rusqlite::Connection,
    database_id: &str,
    generation: &str,
) -> anyhow::Result<u64> {
    use std::collections::BTreeMap;

    let mut owners: BTreeMap<String, super::work_arrangement::WorkRecordIdentity> = BTreeMap::new();
    let mut validated = 0_u64;

    // 1) native_primary_source: original turn hash, conversation and epoch witness.
    let mut binding_statement = connection.prepare(
        "SELECT run_id,record_id FROM echo_agent_task_record \
         WHERE record_kind='native_primary_source' ORDER BY run_id,record_id",
    )?;
    let bindings = binding_statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    for (run_id, record_id) in bindings {
        let owner = match owners.entry(run_id.clone()) {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(super::business_tables::validate_restore_run(
                    connection,
                    database_id,
                    generation,
                    &run_id,
                )?)
            }
        };
        let record = super::work_arrangement::read_record::<NativePrimaryBinding>(
            connection,
            owner,
            "native_primary_source",
            &record_id,
        )?
        .ok_or_else(|| {
            anyhow::anyhow!("restored native primary source disappeared inside its read")
        })?;
        anyhow::ensure!(
            record.value.id.as_str() == record_id.as_str()
                && record.value.id.as_str()
                    == native_primary_binding_id(record.value.turn_id.as_str()).as_str()
                && record.value.conversation_id.as_str() == owner.owner_conversation_id.as_str(),
            "restored native primary source changed its original turn/conversation identity"
        );
        validated = validated
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("restored native source count overflow"))?;
    }

    // 2) native_fact: original event identity/status and its unique primary/child source.
    let mut fact_statement = connection.prepare(
        "SELECT run_id,record_id,status,position,payload_content_id FROM echo_agent_task_record \
         WHERE record_kind='native_fact' ORDER BY run_id,record_id",
    )?;
    let facts = fact_statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Vec<u8>>(3)?,
                row.get::<_, String>(4)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    for (run_id, record_id, status, position, content_id) in facts {
        let owner = match owners.entry(run_id.clone()) {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(super::business_tables::validate_restore_run(
                    connection,
                    database_id,
                    generation,
                    &run_id,
                )?)
            }
        };
        let event: RuntimeTaskEvent =
            super::work_arrangement::decode_value(connection, &content_id)?;
        anyhow::ensure!(
            event.run_id == run_id
                && u64::try_from(event.seq).ok()
                    == Some(echo_agent::sqlite::decode_sequence(&position)?),
            "restored native fact row disagrees with its original event identity/position"
        );
        let envelope = super::terminal_records::native_envelope(&event)?;
        anyhow::ensure!(
            envelope.event_id.as_str() == record_id.as_str(),
            "restored native fact changed its original event identity"
        );
        let expected_status = match &envelope.payload {
            echo_agent::agent::AgentEvent::FinalAnswer(answer) => {
                Some(super::terminal_records::native_final_status(
                    envelope.turn_id.as_str(),
                    envelope.message_id.as_ref().map(|id| id.as_str()),
                    answer,
                )?)
            }
            _ => None,
        };
        anyhow::ensure!(
            status.as_deref() == expected_status.as_deref(),
            "restored native fact status disagrees with its original source"
        );
        validate_restore_native_source(connection, owner, &event)?;
        validated = validated
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("restored native source count overflow"))?;
    }
    Ok(validated)
}
use super::run_authority::RunBatchAppendReceipt;

/// The persistence port behind [`TaskRuntimeStore`].
///
/// The store owns one boxed shadow and never names a storage backend, so the
/// same product runtime runs over either implementation:
///
/// - [`FileTaskShadow`] — the retired-but-still-tested file journal authority
///   (`events.jsonl` + derived projections);
/// - [`super::business_tables::shadow::SqliteTaskShadow`] — the current
///   production authority: the six `echo_agent_task_*` business tables.
///
/// The port carries the production methods the store really calls on its shadow.
/// Test-only hooks (`fail_next_*`, `pause_next_*`, `*_for_test`) deliberately
/// stay on the concrete file implementation: they inject file-authority faults
/// that have no meaning for a transactional row store.
///
/// The trailing read block is the read model the store's projections already
/// expose (`FileTaskStore` reads through it). A backend answers those from its
/// own authority: the file one from its journal/checkpoint projections, the
/// SQLite one from the same current rows — never from a second authority.
pub(crate) trait TaskRuntimeShadow: Send + Sync {
    /// Root the derived (non-authoritative) views are written under.
    ///
    /// For the SQLite authority this is a read-only diagnostic path: the rows,
    /// not this directory, are the state.
    fn root(&self) -> PathBuf;

    /// Actual database identity, absent for an explicit non-SQL backend.
    fn sqlite_database_id(&self) -> Option<&str> {
        None
    }

    fn sqlite_database(&self) -> Option<echo_agent::sqlite::SqliteDatabase> {
        None
    }

    /// Epoch stamped into physical-owner intents produced by this owner.
    fn owner_process_epoch(&self) -> Result<&'static str, ShadowError>;

    /// Current frozen notification admission; SQL backends must not recover it
    /// from the removable event history family.
    fn frozen_weixin_admission(
        &self,
        run_id: &str,
    ) -> Result<Option<super::weixin_delivery::FrozenWeixinAdmission>, ShadowError>;

    /// SQL can inventory only completed runs with current, unsettled frozen
    /// notification admissions. Other explicit backends retain their own query.
    #[cfg(any(feature = "channels", test))]
    fn unsettled_weixin_notification_runs(&self) -> Result<Option<Vec<TaskRun>>, ShadowError> {
        Ok(None)
    }

    /// 05e: 某 Run 的终态通知义务资格（`result_notice_v1`）。SQL 后端提供；
    /// 其他显式后端没有该资格概念，默认 `None`（无资格 → 不补发失败通知）。
    #[cfg(any(feature = "channels", test))]
    fn result_notice_obligation(
        &self,
        _run_id: &str,
    ) -> Result<Option<super::business_tables::result_notice::ResultNoticeObligationV1>, ShadowError>
    {
        Ok(None)
    }

    fn current_progress(&self, _run_id: &str) -> Result<Option<(String, bool)>, ShadowError> {
        Ok(None)
    }

    fn current_native_fact(
        &self,
        run_id: &str,
        event_id: &str,
    ) -> Result<Option<RuntimeTaskEvent>, ShadowError>;
    fn current_native_final(
        &self,
        run_id: &str,
        turn_id: &str,
        message_id: Option<&str>,
        answer: &str,
    ) -> Result<Option<RuntimeTaskEvent>, ShadowError>;
    fn current_direct_result(
        &self,
        run_id: &str,
        turn_id: &str,
    ) -> Result<Option<RuntimeTaskEvent>, ShadowError>;

    /// Install the process-wide task/subagent event hook (first call wins).
    #[cfg(test)]
    fn try_attach_event_hook(&self, hook: Arc<dyn Fn(&RuntimeTaskEvent) + Send + Sync>) -> bool;

    /// Publish the complete first generation of a run in one atomic step.
    #[cfg(test)]
    fn publish_initial_event_batch(
        &self,
        run_id: &str,
        events: Vec<RuntimeJournalEvent>,
    ) -> Result<(), ShadowError>;

    /// Append one ordered event batch for a run.
    fn append_event_batch(
        &self,
        run_id: &str,
        events: Vec<RuntimeJournalEvent>,
    ) -> Result<RunBatchAppendReceipt, ShadowError>;

    /// Append one event and return its committed receipt.
    fn append_event_line_with_receipt(
        &self,
        run_id: &str,
        step_id: Option<&str>,
        event_type: RuntimeEventKind,
        payload: serde_json::Value,
    ) -> Result<
        (
            Arc<RuntimeTaskEvent>,
            ApplyReceipt,
            HistoryProjectionApplyStatus,
        ),
        ShadowError,
    >;

    /// Settle the durability and history obligations of this run's head.
    fn settle_event_state(
        &self,
        run_id: &str,
    ) -> Result<(JournalDurabilityStatus, HistoryProjectionApplyStatus), ShadowError>;

    /// Make sure the derived read projections are current for this run.
    fn ensure_projections_current(&self, run_id: &str) -> Result<(), ShadowError>;

    fn read_run_state(&self, run_id: &str) -> Result<Option<RunStateSnapshot>, ShadowError>;

    /// Qualified original-input history through one journal cut.
    fn raw_input_history_snapshot(
        &self,
        run_id: &str,
        requested_cut: Option<u64>,
    ) -> Result<RawInputHistorySnapshot, ShadowError>;

    /// Remove these runs' authoritative state.
    fn remove_runs(&self, run_ids: &[String]) -> Result<(), ShadowError>;

    /// Spill an oversized Goal next to the run's derived views.
    fn write_objective_artifact(
        &self,
        run_id: &str,
        goal_revision: u64,
        goal_sha256: &str,
        goal: &str,
    ) -> Result<PathBuf, ShadowError>;

    /// Path of the spilled objective artifact, when one exists and matches.
    fn objective_artifact_path(
        &self,
        run_id: &str,
        goal_revision: u64,
        goal_sha256: &str,
    ) -> Option<PathBuf>;

    // ── Read model ──────────────────────────────────────────────────────────

    /// Live run ids, in the order the backend lists them.
    fn list_run_ids(&self) -> Result<Vec<String>, ShadowError>;

    /// Strict variant used for the task inventory; damage must not hide runs.
    fn list_task_query_run_ids(&self) -> Result<Vec<String>, ShadowError>;

    fn read_artifacts_projection(&self, run_id: &str) -> Result<Vec<Artifact>, ShadowError>;

    fn read_events_after(
        &self,
        run_id: &str,
        after_sequence: u64,
    ) -> Result<Vec<RuntimeTaskEvent>, ShadowError>;

    fn read_events_after_bounded(
        &self,
        run_id: &str,
        after_sequence: u64,
        limit: usize,
    ) -> Result<Vec<RuntimeTaskEvent>, ShadowError>;

    /// Optional header query of a current-state backend. The file fixture
    /// adapter retains its explicit scan; production SQL implements the query.
    fn query_run_headers(
        &self,
        _query: &super::file_store::RunHeaderQuery<'_>,
    ) -> Result<Option<Vec<TaskRun>>, ShadowError> {
        Ok(None)
    }

    /// Project the same validated current-header rows to the four-field summary.
    /// The default keeps adapters without a summary query on the full read path.
    fn query_run_summaries(
        &self,
        _query: &super::file_store::RunHeaderQuery<'_>,
    ) -> Result<Option<Vec<RunSummary>>, ShadowError> {
        Ok(None)
    }
}

/// Minimal projection of a fully validated current Run row. Callers that choose
/// a run or status still read the complete state under the original lock.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RunSummary {
    pub(crate) run_id: String,
    pub(crate) workspace_id: String,
    pub(crate) conversation_id: String,
    pub(crate) status: TaskRunStatus,
}

impl From<TaskRun> for RunSummary {
    fn from(run: TaskRun) -> Self {
        Self {
            run_id: run.run_id,
            workspace_id: run.workspace_id,
            conversation_id: run.conversation_id,
            status: run.status,
        }
    }
}

impl TaskRuntimeStore {
    /// Identity of this store's existing SQLite connection. A non-SQL backend
    /// returns None; callers must not infer its identity from another runtime.
    pub fn sqlite_database_id(&self) -> Option<&str> {
        self.shadow.sqlite_database_id()
    }

    /// Clone this already bound physical owner; never reopen by path or focus.
    pub fn sqlite_database(&self) -> Option<echo_agent::sqlite::SqliteDatabase> {
        self.shadow.sqlite_database()
    }

    pub(crate) fn owner_process_epoch(&self) -> Result<&'static str, StoreError> {
        self.shadow.owner_process_epoch().map_err(Into::into)
    }

    /// Phase-one process shutdown: close driver admission and broadcast every
    /// accepted driver cancellation without awaiting settlement.
    pub fn begin_run_driver_shutdown(&self) -> Result<(), String> {
        let mut supervisor = self
            .run_driver_supervisor
            .lock()
            .map_err(|_| "TaskRun driver supervisor lock is poisoned".to_string())?;
        supervisor.accepting = false;
        for cancel in supervisor.driver_cancels.values() {
            cancel.cancel();
        }
        super::continuation::shutdown(self);
        Ok(())
    }

    /// Whether the process runtime still accepts new finite TaskRun drivers.
    /// Long-horizon coordinators use this to stop cleanly during application
    /// shutdown and leave durable recovery to the next process.
    pub fn is_run_driver_admission_open(&self) -> bool {
        self.run_driver_supervisor
            .lock()
            .map(|supervisor| supervisor.accepting)
            .unwrap_or(false)
    }

    /// Open one workspace-owned runtime store on its SQLite business tables.
    ///
    /// The run, plan, dependency, Subagent attempt, record and operation-receipt
    /// rows of `echo_agent_task_*` are the authority: appends fold through the
    /// original domain reducer and commit the current rows plus the original
    /// operation receipt in one transaction. Every other store field keeps its
    /// production default, so this is a drop-in replacement for
    /// [`Self::open_for_workspace`].
    ///
    /// `workspace_id` is the business scope (`crate::state::business_schema::
    /// business_scope_id` for a workspace database) and becomes the store's
    /// active workspace identity.
    pub fn open_for_workspace_sqlite(
        database: echo_agent::sqlite::SqliteDatabase,
        workspace_id: impl Into<String>,
    ) -> anyhow::Result<Self> {
        let workspace_id = workspace_id.into();
        // Acquire before any runtime authority or recovery is opened. The
        // shadow retains this same process-canonical scope owner.
        let _runtime_authority =
            crate::state::business_authority::BusinessRuntimeAuthority::acquire(
                &database,
                &workspace_id,
            )?;
        // Idempotent: production already registers this through
        // `state::business_schema`, while test/memory compositions open a bare
        // database. Creating only the current format keeps one owner.
        super::business_tables::ensure_task_runtime_schema(&database)?;
        let shadow = std::sync::Arc::new(super::business_tables::shadow::SqliteTaskShadow::open(
            database.clone(),
            workspace_id.clone(),
        )?);
        let mut store = Self::with_shadow(shadow, workspace_id.clone());
        // IM notification delivery is a business authority of this same
        // database, so the production path needs no extra wiring: the inboxes
        // are ready as soon as the workspace store is.
        store.weixin_delivery_inboxes = std::sync::RwLock::new(Some(std::sync::Arc::new(
            super::weixin_delivery::SqliteWeixinDeliveryInboxes::new(database, workspace_id)
                .map_err(anyhow::Error::new)?,
        )));
        Ok(store)
    }

    /// Inject the IM notification inbox provider.
    ///
    /// Used by file-authority tests and embedding hosts that keep delivery on
    /// their own store; the SQLite workspace authority already installs its own.
    pub fn with_weixin_delivery_inboxes(
        mut self,
        inboxes: std::sync::Arc<dyn super::weixin_delivery::WeixinDeliveryInboxes>,
    ) -> Self {
        self.weixin_delivery_inboxes = std::sync::RwLock::new(Some(inboxes));
        self
    }

    fn with_shadow(
        shadow: std::sync::Arc<dyn TaskRuntimeShadow>,
        workspace_id: impl Into<String>,
    ) -> Self {
        Self {
            project_environment: std::sync::OnceLock::new(),
            workspace_io_identity: std::sync::OnceLock::new(),
            subagent_depth_defaults: std::sync::Arc::new(
                crate::subagent_policy::SubagentDepthDefaults::default(),
            ),
            run_cancel_tokens: std::sync::Mutex::new(std::collections::HashMap::new()),
            next_run_cancel_registration: std::sync::atomic::AtomicU64::new(0),
            run_driver_supervisor: std::sync::Mutex::new(RunDriverSupervisor::default()),
            lifecycle_retention: std::sync::RwLock::new(std::sync::Weak::new()),
            run_driver_admission_idle: tokio::sync::Notify::new(),
            run_driver_idle: tokio::sync::Notify::new(),
            continuation_runtime: std::sync::OnceLock::new(),
            boot_reconciler: std::sync::OnceLock::new(),
            command_cell_runtime: std::sync::RwLock::new(None),
            command_cell_owner_id: uuid::Uuid::new_v4(),
            #[cfg(test)]
            run_driver_shutdown_started: tokio::sync::Notify::new(),
            #[cfg(test)]
            abort_next_run_driver_shutdown_reporter: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            run_driver_admission_test_barrier: std::sync::Mutex::new(None),
            #[cfg(test)]
            run_driver_registration_test_barrier: std::sync::Mutex::new(None),
            #[cfg(any(test, feature = "test-utils"))]
            fail_next_run_driver_registration: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            fail_next_recovery_commit: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            fail_next_input_acceptance_commit: std::sync::Mutex::new(
                std::collections::HashSet::new(),
            ),
            #[cfg(test)]
            fail_next_recovery_projection: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            fail_next_cell_started: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            fail_next_cell_started_projection: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            fail_next_runtime_mutation_projection: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            fail_cell_terminal_remaining: std::sync::atomic::AtomicUsize::new(0),
            shadow,
            shadow_generation: std::sync::Mutex::new(ShadowGeneration {
                active_operations: 0,
                workspace_id: workspace_id.into(),
                transitioning: false,
            }),
            weixin_delivery_inboxes: std::sync::RwLock::new(None),
            plan_locks: dashmap::DashMap::new(),
            operation_supervisor: super::executor::TaskRuntimeOperationSupervisor::new(),
        }
    }

    pub(crate) fn operation_supervisor(
        &self,
    ) -> std::sync::Arc<super::executor::TaskRuntimeOperationSupervisor> {
        std::sync::Arc::clone(&self.operation_supervisor)
    }

    pub(crate) fn with_subagent_depth_defaults(
        mut self,
        defaults: std::sync::Arc<crate::subagent_policy::SubagentDepthDefaults>,
    ) -> Self {
        self.subagent_depth_defaults = defaults;
        self
    }

    pub fn new_execution_subagent_depth(&self) -> crate::subagent_policy::SubagentDepthLimit {
        self.subagent_depth_defaults.snapshot()
    }

    pub fn active_operation_count(&self) -> usize {
        self.operation_supervisor.active_count()
    }

    pub fn begin_operation_shutdown(&self) -> Result<(), String> {
        self.operation_supervisor.begin_shutdown()
    }

    pub async fn shutdown_operations(&self) -> Result<(), String> {
        self.begin_operation_shutdown()?;
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            self.operation_supervisor.join(),
        )
        .await
        .map_err(|_| "TaskRuntime operation shutdown timed out after 30 seconds".to_string())?
    }

    /// Open the global current-state owner. No legacy file authority is read.
    pub fn new() -> anyhow::Result<Self> {
        let database =
            crate::state::sqlite::open_global_database_in(crate::data_root::user_data_dir())?;
        let scope = crate::state::business_schema::business_scope_id(&database);
        Self::open_for_workspace_sqlite(database, scope)
    }

    /// Open an explicitly owned new-format task database. Existing legacy
    /// journals below this path are neither read nor converted.
    pub fn open_for_workspace(
        root: impl Into<PathBuf>,
        workspace_id: impl Into<String>,
    ) -> anyhow::Result<Self> {
        let root = root.into();
        let workspace_id = workspace_id.into();
        let database = echo_agent::sqlite::SqliteDatabase::open_workspace_core(
            root.join("state.sqlite"),
            &workspace_id,
            &workspace_id,
        )?;
        Self::open_for_workspace_sqlite(database, workspace_id)
    }

    /// Construct a genuinely in-memory SQL authority.
    pub fn new_in_memory() -> anyhow::Result<Self> {
        let scope = format!("test-{}", uuid::Uuid::new_v4());
        let database = echo_agent::sqlite::SqliteDatabase::open_in_memory_core(
            echo_agent::sqlite::DatabaseKind::Workspace,
            &scope,
            Some(&scope),
        )?;
        Self::open_for_workspace_sqlite(database, scope)
    }

    /// Open an isolated SQL owner at a caller-provided test root. The explicit
    /// root persists across restarts; no JSONL/projection files are created.
    pub fn new_in_memory_with_shadow_root(root: impl Into<PathBuf>) -> anyhow::Result<Self> {
        Self::open_for_workspace(root, "test")
    }

    /// Stop accepting TaskRun drivers, cancel every accepted driver, and await
    /// their owned settlement before the store's hook consumer is torn down.
    pub async fn shutdown_run_drivers(
        self: &std::sync::Arc<Self>,
    ) -> Result<(), TaskRunDriverShutdownError> {
        self.begin_run_driver_shutdown()
            .map_err(|error| TaskRunDriverShutdownError {
                driver_errors: vec![error],
                abandoned_settlements: Vec::new(),
            })?;
        let (mut shutdown_result, shutdown_sender, shutdown_reporter) = {
            let mut supervisor =
                self.run_driver_supervisor
                    .lock()
                    .map_err(|_| TaskRunDriverShutdownError {
                        driver_errors: vec![
                            "TaskRun driver supervisor lock is poisoned".to_string(),
                        ],
                        abandoned_settlements: Vec::new(),
                    })?;
            if let (Some(sender), Some(result), Some(reporter)) = (
                supervisor.shutdown_result_sender.as_ref(),
                supervisor.shutdown_result.as_ref(),
                supervisor.shutdown_reporter.as_ref(),
            ) {
                (result.clone(), sender.clone(), reporter.clone())
            } else {
                supervisor.accepting = false;
                #[cfg(test)]
                self.run_driver_shutdown_started.notify_one();
                for cancel in supervisor.driver_cancels.values() {
                    cancel.cancel();
                }
                let (result_sender, result_receiver) = tokio::sync::watch::channel(None);
                supervisor.shutdown_result_sender = Some(result_sender.clone());
                supervisor.shutdown_result = Some(result_receiver.clone());
                let settlement_store = std::sync::Arc::clone(self);
                let owner = std::sync::Arc::new(tokio::sync::Mutex::new(
                    RunDriverShutdownOwner::Running(tokio::spawn(async move {
                        settlement_store.settle_run_driver_shutdown().await
                    })),
                ));
                supervisor.shutdown_owner = Some(owner.clone());
                let reporter = std::sync::Arc::new(tokio::sync::Mutex::new(
                    RunDriverShutdownReporter::Running(
                        self.spawn_run_driver_shutdown_reporter(owner, result_sender.clone()),
                    ),
                ));
                supervisor.shutdown_reporter = Some(reporter.clone());
                (result_receiver, result_sender, reporter)
            }
        };
        super::continuation::shutdown(self);

        loop {
            let observed_result = shutdown_result.borrow().clone();
            if let Some(result) = observed_result {
                return result;
            }
            tokio::select! {
                changed = shutdown_result.changed() => {
                    if changed.is_err() {
                        self.restart_run_driver_shutdown_reporter(
                            &shutdown_reporter,
                            &shutdown_sender,
                            "TaskRun driver shutdown result channel closed before publication"
                                .to_string(),
                        )
                        .await;
                    }
                }
                () = self.observe_run_driver_shutdown_reporter(
                    &shutdown_reporter,
                    &shutdown_sender,
                ) => {}
            }
        }
    }

    fn spawn_run_driver_shutdown_reporter(
        self: &std::sync::Arc<Self>,
        owner: std::sync::Arc<tokio::sync::Mutex<RunDriverShutdownOwner>>,
        result_sender: tokio::sync::watch::Sender<Option<Result<(), TaskRunDriverShutdownError>>>,
    ) -> tokio::task::JoinHandle<()> {
        let reporter_store = std::sync::Arc::clone(self);
        #[cfg(test)]
        let abort_reporter = self
            .abort_next_run_driver_shutdown_reporter
            .swap(false, std::sync::atomic::Ordering::SeqCst);
        #[cfg(not(test))]
        let abort_reporter = false;
        let reporter = tokio::spawn(async move {
            if abort_reporter {
                futures::future::pending::<()>().await;
            }
            let mut result = {
                let mut owner_state = owner.lock().await;
                match &mut *owner_state {
                    RunDriverShutdownOwner::Completed(result) => result.clone(),
                    RunDriverShutdownOwner::Running(owner_handle) => {
                        let result = match owner_handle.await {
                            Ok(result) => result,
                            Err(error) => Err(TaskRunDriverShutdownError {
                                driver_errors: vec![format!(
                                    "TaskRun driver shutdown settlement owner failed: {error}"
                                )],
                                abandoned_settlements: Vec::new(),
                            }),
                        };
                        *owner_state = RunDriverShutdownOwner::Completed(result.clone());
                        result
                    }
                }
            };
            let reporter_errors = {
                let mut supervisor = reporter_store
                    .run_driver_supervisor
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                std::mem::take(&mut supervisor.shutdown_reporter_errors)
            };
            for error in reporter_errors {
                add_shutdown_driver_error(&mut result, error);
            }
            result_sender.send_replace(Some(result));
        });
        if abort_reporter {
            reporter.abort();
        }
        reporter
    }

    async fn observe_run_driver_shutdown_reporter(
        self: &std::sync::Arc<Self>,
        reporter: &std::sync::Arc<tokio::sync::Mutex<RunDriverShutdownReporter>>,
        result_sender: &tokio::sync::watch::Sender<Option<Result<(), TaskRunDriverShutdownError>>>,
    ) {
        let mut reporter_state = reporter.lock().await;
        let RunDriverShutdownReporter::Running(reporter_handle) = &mut *reporter_state else {
            return;
        };
        match reporter_handle.await {
            Ok(()) => {
                *reporter_state = RunDriverShutdownReporter::Completed;
            }
            Err(error) => {
                let reporter_error = format!("TaskRun driver shutdown reporter failed: {error}");
                self.run_driver_supervisor
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .shutdown_reporter_errors
                    .push(reporter_error);
                let owner = self
                    .run_driver_supervisor
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .shutdown_owner
                    .clone();
                let Some(owner) = owner else {
                    return;
                };
                *reporter_state = RunDriverShutdownReporter::Running(
                    self.spawn_run_driver_shutdown_reporter(owner, result_sender.clone()),
                );
            }
        }
    }

    async fn restart_run_driver_shutdown_reporter(
        self: &std::sync::Arc<Self>,
        reporter: &std::sync::Arc<tokio::sync::Mutex<RunDriverShutdownReporter>>,
        result_sender: &tokio::sync::watch::Sender<Option<Result<(), TaskRunDriverShutdownError>>>,
        error: String,
    ) {
        let mut reporter_state = reporter.lock().await;
        self.run_driver_supervisor
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .shutdown_reporter_errors
            .push(error);
        let owner = self
            .run_driver_supervisor
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .shutdown_owner
            .clone();
        let Some(owner) = owner else {
            return;
        };
        *reporter_state = RunDriverShutdownReporter::Running(
            self.spawn_run_driver_shutdown_reporter(owner, result_sender.clone()),
        );
    }

    async fn settle_run_driver_shutdown(&self) -> Result<(), TaskRunDriverShutdownError> {
        let mut driver_settlements = loop {
            let admission_released = self.run_driver_admission_idle.notified();
            let settlements = {
                let mut supervisor = self
                    .run_driver_supervisor
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                for cancel in supervisor.driver_cancels.values() {
                    cancel.cancel();
                }
                if supervisor.pending_admissions == 0 {
                    Some(std::mem::take(&mut supervisor.driver_settlements))
                } else {
                    None
                }
            };
            if let Some(settlements) = settlements {
                break settlements;
            }
            admission_released.await;
        };
        let mut driver_errors = Vec::new();
        while let Some(driver) = driver_settlements.join_next().await {
            match driver {
                Ok((_, Ok(()))) => {}
                Ok((_, Err(error))) => driver_errors.push(error),
                Err(error) => driver_errors.push(error.to_string()),
            }
        }
        let retry_error = self.retry_run_settlement_debts().await.err();
        let abandoned_settlements = if retry_error.is_some() {
            self.abandon_run_settlement_debts().await
        } else {
            Vec::new()
        };
        if let Some(error) = retry_error
            && abandoned_settlements.is_empty()
        {
            driver_errors.push(error.to_string());
        }
        let remaining_receipts = {
            let mut supervisor = self
                .run_driver_supervisor
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            for pending in supervisor.tool_receipts.values() {
                driver_errors.push(format!(
                    "run {} tool owner {} has no released physical receipt",
                    pending.intent.run_id, pending.intent.owner_id
                ));
            }
            let retained = supervisor
                .uncertain_drivers
                .keys()
                .copied()
                .chain(
                    supervisor
                        .settlement_debts
                        .iter()
                        .filter_map(|debt| debt.driver_token),
                )
                .collect::<std::collections::BTreeSet<_>>();
            for pending in supervisor.uncertain_drivers.values() {
                driver_errors.push(format!(
                    "run {} owner {} remains unknown: {}",
                    pending.intent.run_id, pending.intent.owner_id, pending.observation
                ));
            }
            supervisor
                .driver_cancels
                .retain(|token, _| retained.contains(token));
            supervisor
                .execution_receipts
                .keys()
                .filter(|token| !retained.contains(token))
                .copied()
                .collect::<Vec<_>>()
        };
        for driver_token in remaining_receipts {
            self.release_run_driver_receipts(driver_token).await;
        }
        if driver_errors.is_empty() && abandoned_settlements.is_empty() {
            Ok(())
        } else {
            Err(TaskRunDriverShutdownError {
                driver_errors,
                abandoned_settlements,
            })
        }
    }

    /// Healthy process-owned drivers are a read projection of the existing
    /// supervisor. Retained uncertainty and terminal debt are never healthy.
    pub(crate) fn healthy_owned_run_ids(
        &self,
    ) -> Result<std::collections::HashSet<String>, StoreError> {
        let mut supervisor = self
            .run_driver_supervisor
            .lock()
            .map_err(|_| StoreError::LockPoisoned)?;
        supervisor.reap_completed_drivers();
        Ok(supervisor
            .driver_contexts
            .values()
            .filter_map(|context| {
                let token = context.driver_token;
                if !supervisor.driver_cancels.contains_key(&token)
                    || supervisor
                        .uncertain_drivers
                        .values()
                        .any(|pending| pending.intent.run_id == context.run_id)
                    || supervisor
                        .settlement_debts
                        .iter()
                        .any(|debt| debt.run_id == context.run_id)
                    || supervisor
                        .tool_receipts
                        .values()
                        .any(|receipt| receipt.intent.run_id == context.run_id)
                {
                    return None;
                }
                let resources = supervisor.execution_receipts.get(&token)?.upgrade()?;
                let state = resources.state.lock().ok()?;
                (!state.released && state.observation.is_none()).then(|| context.run_id.clone())
            })
            .collect())
    }

    pub(crate) fn active_run_driver_count(&self) -> Result<usize, String> {
        self.run_driver_supervisor
            .lock()
            .map(|supervisor| {
                supervisor
                    .driver_cancels
                    .len()
                    .saturating_add(supervisor.pending_admissions)
                    .saturating_add(supervisor.settlement_debts.len())
            })
            .map_err(|_| "TaskRuntime run driver supervisor is unavailable".to_string())
    }

    #[cfg(test)]
    pub(crate) async fn wait_run_driver_shutdown_started(&self) {
        self.run_driver_shutdown_started.notified().await;
    }

    #[cfg(test)]
    pub(crate) fn abort_next_run_driver_shutdown_reporter_for_test(&self) {
        self.abort_next_run_driver_shutdown_reporter
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    #[cfg(test)]
    pub(crate) fn park_next_run_driver_admission_for_test(
        &self,
    ) -> Result<
        (
            std::sync::mpsc::Receiver<()>,
            std::sync::mpsc::SyncSender<()>,
        ),
        String,
    > {
        let (reserved_tx, reserved_rx) = std::sync::mpsc::sync_channel(1);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
        let mut barrier = self
            .run_driver_admission_test_barrier
            .lock()
            .map_err(|_| "TaskRuntime admission test barrier lock is poisoned".to_string())?;
        if barrier.is_some() {
            return Err("TaskRuntime admission test barrier is already installed".to_string());
        }
        *barrier = Some(RunDriverAdmissionTestBarrier {
            reserved: reserved_tx,
            release: release_rx,
        });
        Ok((reserved_rx, release_tx))
    }

    #[doc(hidden)]
    #[cfg(any(test, feature = "test-utils"))]
    pub fn fail_next_run_driver_registration_for_test(&self) {
        self.fail_next_run_driver_registration
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    #[cfg(test)]
    pub(crate) fn fail_next_recovery_commit_for_test(&self) {
        self.fail_next_recovery_commit
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    #[cfg(test)]
    pub(crate) fn fail_next_input_acceptance_commit_for_test(
        &self,
        run_id: &str,
    ) -> Result<(), StoreError> {
        self.get_run(run_id)?
            .ok_or_else(|| StoreError::RunNotFound(run_id.to_string()))?;
        self.fail_next_input_acceptance_commit
            .lock()
            .map_err(|_| StoreError::LockPoisoned)?
            .insert(run_id.to_string());
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn inject_after_physical_completion_for_test(
        &self,
        run_id: &str,
        inject: impl Fn() -> std::io::Result<()> + Send + Sync + 'static,
    ) -> Result<PhysicalCompletionFaultForTest, String> {
        let captured = std::sync::Arc::new(std::sync::Mutex::new(None));
        let observed = captured.clone();
        let run_id = run_id.to_string();
        // The original committed-event seam runs under authority/run locks.
        // Never query the store from this callback or move the fault before EOF.
        let installed = self
            .shadow
            .try_attach_event_hook(std::sync::Arc::new(move |event| {
                if event.run_id != run_id
                    || event.event_type != RuntimeEventKind::RecoveryBlocked
                    || event
                        .payload
                        .get("physical_owner_intent")
                        .and_then(|intent| intent.get("physical_terminal_observed"))
                        .and_then(serde_json::Value::as_bool)
                        != Some(true)
                {
                    return;
                }
                let mut result = observed.lock().unwrap_or_else(|error| error.into_inner());
                if result.is_none() {
                    *result = Some(inject().map(|()| event.clone()).map_err(|error| {
                        format!("inject after durable physical completion: {error}")
                    }));
                }
            }));
        if !installed {
            return Err("physical-completion fixture observer was already installed".into());
        }
        Ok(captured)
    }

    #[cfg(test)]
    fn fail_input_acceptance_commit_if_armed(&self, run_id: &str) -> Result<(), StoreError> {
        if self
            .fail_next_input_acceptance_commit
            .lock()
            .map_err(|_| StoreError::LockPoisoned)?
            .remove(run_id)
        {
            return Err(StoreError::Shadow(ShadowError::Io(
                "injected input acceptance commit failure before original SQL transaction".into(),
            )));
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn fail_next_recovery_projection_for_test(&self) {
        self.fail_next_recovery_projection
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    #[cfg(test)]
    pub(crate) fn fail_next_cell_started_for_test(&self) {
        self.fail_next_cell_started
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    #[cfg(test)]
    pub(crate) fn fail_next_cell_started_projection_for_test(&self) {
        self.fail_next_cell_started_projection
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    #[cfg(test)]
    pub(crate) fn fail_next_runtime_mutation_projection_for_test(&self) {
        self.fail_next_runtime_mutation_projection
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    #[cfg(test)]
    pub(crate) fn fail_cell_terminal_writes_for_test(&self, count: usize) {
        self.fail_cell_terminal_remaining
            .store(count, std::sync::atomic::Ordering::SeqCst);
    }

    #[cfg(test)]
    pub(crate) fn test_resource_scope(
        self: &std::sync::Arc<Self>,
    ) -> std::sync::Arc<crate::runtime::ApplicationLifecycleRetention> {
        if let Ok(root) = self.lifecycle_retention() {
            return root;
        }
        let root = crate::runtime::ApplicationLifecycleRetention::resource_scope_for_test();
        self.bind_lifecycle_retention(&root);
        root
    }

    /// Trusted fixture adapter: caller must first join the SAME backend and
    /// pass its original driver identity. This is not a production reset API.
    #[cfg(test)]
    pub(crate) async fn complete_joined_owner_for_test(
        &self,
        run_id: &str,
        owner_id: &str,
    ) -> Result<(), StoreError> {
        let original = self
            .unresolved_physical_owner_intents(run_id)?
            .into_iter()
            .find(|intent| intent.owner_id == owner_id)
            .ok_or_else(|| StoreError::RecoveryBlocked {
                run_id: run_id.to_string(),
                details: "joined backend does not match the original owner intent".to_string(),
            })?;
        let completed = self.record_physical_owner_completion(&original)?;
        {
            let mut supervisor = self
                .run_driver_supervisor
                .lock()
                .map_err(|_| StoreError::LockPoisoned)?;
            let pending = supervisor
                .uncertain_drivers
                .values_mut()
                .find(|pending| {
                    pending.intent.owner_id == owner_id && pending.intent.run_id == run_id
                })
                .ok_or_else(|| StoreError::RecoveryBlocked {
                    run_id: run_id.to_string(),
                    details: "original admitted uncertainty record is unavailable".to_string(),
                })?;
            pending.intent = completed;
            pending.physical_terminal_observed = true;
            pending.pending_terminal = Some(TaskRunStatus::Completed);
        }
        self.retry_run_settlement_debts().await
    }

    pub(crate) fn has_unsettled_driver_resources(&self) -> bool {
        self.run_driver_supervisor
            .lock()
            .map(|supervisor| {
                !supervisor.uncertain_drivers.is_empty()
                    || !supervisor.tool_receipts.is_empty()
                    || !supervisor.settlement_debts.is_empty()
            })
            .unwrap_or(true)
    }

    pub(crate) fn bind_lifecycle_retention(
        &self,
        root: &std::sync::Arc<crate::runtime::ApplicationLifecycleRetention>,
    ) {
        let mut binding = self
            .lifecycle_retention
            .write()
            .unwrap_or_else(|error| error.into_inner());
        if binding.upgrade().is_none()
            || std::sync::Weak::ptr_eq(&binding, &std::sync::Arc::downgrade(root))
        {
            *binding = std::sync::Arc::downgrade(root);
        }
    }

    fn lifecycle_retention(
        &self,
    ) -> Result<std::sync::Arc<crate::runtime::ApplicationLifecycleRetention>, StoreError> {
        self.lifecycle_retention.read().map_err(|_| StoreError::LockPoisoned)?.upgrade()
            .ok_or_else(|| StoreError::InvalidPlan("original application lifecycle resource owner is unavailable before driver admission".to_string()))
    }

    fn observe_run_driver_resources(&self, token: u64, run: &str, execution: Option<&str>) {
        let resources = self
            .run_driver_supervisor
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .execution_receipts
            .get(&token)
            .and_then(std::sync::Weak::upgrade);
        if let Some(resources) = resources {
            resources.observe_unsettled(run, execution);
        }
    }

    pub(crate) fn active_run_driver_receipt_count(&self) -> Result<usize, String> {
        self.run_driver_supervisor
            .lock()
            .map(|supervisor| {
                supervisor
                    .execution_receipts
                    .values()
                    .filter_map(std::sync::Weak::upgrade)
                    .map(|resources| resources.len())
                    .sum()
            })
            .map_err(|_| "TaskRuntime run driver supervisor is unavailable".to_string())
    }

    /// Transfer a resource acquired inside a framework-spawned tool task to
    /// the exact canonical driver. Unknown, stale, or mismatched context is
    /// rejected by returning ownership to the caller.
    #[cfg(test)]
    pub(crate) fn begin_run_tool_receipt<Receipt: RunDriverExecutionReceipt + 'static>(
        self: &std::sync::Arc<Self>,
        run_id: &str,
        receipt: Receipt,
    ) -> Result<Option<PhysicalOwnerIntent>, StoreError> {
        let mut owner = self
            .run_driver_supervisor
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(token) = owner
            .driver_contexts
            .values()
            .find(|context| context.run_id == run_id)
            .map(|context| context.driver_token)
        {
            let resources = owner
                .execution_receipts
                .get(&token)
                .and_then(std::sync::Weak::upgrade)
                .ok_or_else(|| {
                    StoreError::InvalidPlan(
                        "original driver resource owner is unavailable".to_string(),
                    )
                })?;
            drop(owner);
            resources
                .retain(receipt)
                .map_err(|_| StoreError::RecoveryBlocked {
                    run_id: run_id.to_string(),
                    details: "original resource owner already settled".to_string(),
                })?;
            return Ok(None);
        }
        if owner.tool_receipts.contains_key(run_id) {
            return Err(StoreError::RecoveryBlocked {
                run_id: run_id.to_string(),
                details: "original tool execution receipt is still owned".to_string(),
            });
        }
        let root = self.lifecycle_retention()?;
        let resources = std::sync::Arc::new(RunDriverResources::default());
        let generation = self.lease_active_workspace_generation()?;
        let mut intent = PhysicalOwnerIntent {
            run_id: run_id.to_string(),
            owner_id: format!("eko-tool-owner:{}", uuid::Uuid::new_v4()),
            execution_id: None,
            workspace_id: self.active_workspace_id(),
            process_epoch: None,
            physical_terminal_observed: false,
        };
        self.begin_physical_owner_intent(&mut intent)?;
        resources.retain(receipt).map_err(|_| {
            StoreError::InvalidPlan("new tool resource owner was already settled".to_string())
        })?;
        root.retain_driver(resources.clone());
        owner.tool_receipts.insert(
            run_id.to_string(),
            RetainedToolReceipt {
                intent: intent.clone(),
                _generation_lease: generation,
                resources: std::sync::Arc::downgrade(&resources),
                physical_terminal_observed: false,
            },
        );
        Ok(Some(intent))
    }

    pub(crate) async fn finish_run_tool_receipt(
        &self,
        intent: &PhysicalOwnerIntent,
    ) -> Result<(), StoreError> {
        let mut receipt = {
            let mut owner = self
                .run_driver_supervisor
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let Some(current) = owner.tool_receipts.get_mut(&intent.run_id) else {
                return Err(StoreError::InvalidPlan(
                    "tool receipt disappeared before completion".to_string(),
                ));
            };
            if current.intent != *intent {
                return Err(StoreError::InvalidPlan(
                    "tool completion identity mismatch".to_string(),
                ));
            }
            current.physical_terminal_observed = true;
            owner
                .tool_receipts
                .remove(&intent.run_id)
                .ok_or_else(|| StoreError::InvalidPlan("tool receipt disappeared".to_string()))?
        };
        let complete = self
            .record_physical_owner_completion(&receipt.intent)
            .and_then(|completed| {
                receipt.intent = completed;
                self.acknowledge_physical_owner_intent(&receipt.intent)
            });
        if let Err(error) = complete {
            self.run_driver_supervisor
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .tool_receipts
                .insert(intent.run_id.clone(), receipt);
            return Err(error);
        }
        if let Some(resources) = receipt.resources.upgrade() {
            resources.release().await;
            if let Ok(root) = self.lifecycle_retention() {
                root.release_driver(&resources);
            }
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn retain_run_driver_receipt_from_context<Receipt>(
        &self,
        run_id: &str,
        execution_context_id: &str,
        receipt: Receipt,
    ) -> Result<(), Receipt>
    where
        Receipt: RunDriverExecutionReceipt + 'static,
    {
        if !execution_context_id.starts_with(RunDriverReceiptOwner::EXECUTION_CONTEXT_PREFIX) {
            return Err(receipt);
        }
        let supervisor = self
            .run_driver_supervisor
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(context) = supervisor.driver_contexts.get(execution_context_id) else {
            return Err(receipt);
        };
        let token = context.driver_token;
        if context.run_id != run_id {
            return Err(receipt);
        }
        if !supervisor.driver_cancels.contains_key(&token) {
            return Err(receipt);
        }
        let resources = supervisor
            .execution_receipts
            .get(&token)
            .and_then(std::sync::Weak::upgrade);
        drop(supervisor);
        match resources {
            Some(resources) => resources.retain(receipt),
            None => Err(receipt),
        }
    }

    /// Retry durable terminal writes that previously failed while retaining
    /// their generation lease. A workspace transition remains Busy until the
    /// same original debt is durably settled; an observation is not release.
    pub(crate) async fn retry_run_settlement_debts(&self) -> Result<(), StoreError> {
        let known = {
            let mut owner = self
                .run_driver_supervisor
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let ids = owner
                .uncertain_drivers
                .iter()
                .filter(|(_, pending)| pending.physical_terminal_observed)
                .map(|(id, _)| *id)
                .collect::<Vec<_>>();
            ids.into_iter()
                .filter_map(|id| {
                    owner
                        .uncertain_drivers
                        .remove(&id)
                        .map(|record| (id, record))
                })
                .collect::<Vec<_>>()
        };
        for (token, mut pending) in known {
            let cleanup = (|| {
                if !pending.intent.physical_terminal_observed {
                    pending.intent = self.record_physical_owner_completion(&pending.intent)?;
                }
                if let Some(target) = pending.pending_terminal {
                    let run = self
                        .get_run(&pending.intent.run_id)?
                        .ok_or_else(|| StoreError::RunNotFound(pending.intent.run_id.clone()))?;
                    if !matches!(
                        run.status,
                        TaskRunStatus::Paused
                            | TaskRunStatus::Cancelled
                            | TaskRunStatus::Completed
                            | TaskRunStatus::Failed
                            | TaskRunStatus::Interrupted
                    ) {
                        self.finalize_run(
                            &pending.intent.run_id,
                            target,
                            Some(&pending.observation),
                        )?;
                    }
                } else if self.confirm_run_settled(&pending.intent.run_id).is_err() {
                    // Match the existing physical-owner fallback when a real
                    // successful future returned without settling its turn.
                    self.finalize_run(
                        &pending.intent.run_id,
                        TaskRunStatus::Failed,
                        Some(&pending.observation),
                    )?;
                }
                self.confirm_run_settled(&pending.intent.run_id)?;
                self.acknowledge_physical_owner_intent(&pending.intent)
            })();
            if let Err(error) = cleanup {
                pending.observation = error.to_string();
                self.run_driver_supervisor
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .uncertain_drivers
                    .insert(token, pending);
            } else {
                self.release_run_driver_receipts(token).await;
                self.run_driver_supervisor
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .driver_cancels
                    .remove(&token);
                drop(pending);
            }
        }
        let tools = self
            .run_driver_supervisor
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .tool_receipts
            .values()
            .filter(|pending| pending.physical_terminal_observed)
            .map(|pending| pending.intent.clone())
            .collect::<Vec<_>>();
        for intent in tools {
            self.finish_run_tool_receipt(&intent).await?;
        }
        let debts = {
            let mut supervisor = self
                .run_driver_supervisor
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            std::mem::take(&mut supervisor.settlement_debts)
        };
        let mut remaining = Vec::new();
        for mut debt in debts {
            let settlement = self.with_run_lock(&debt.run_id, || {
                let run = self.get_run(&debt.run_id)?
                    .ok_or_else(|| StoreError::RunNotFound(debt.run_id.clone()))?;
                let already_settled = matches!(run.status, TaskRunStatus::Paused
                    | TaskRunStatus::Cancelled | TaskRunStatus::Completed | TaskRunStatus::Failed | TaskRunStatus::Interrupted);
                if let Some(intent) = debt.physical_owner_intent.as_ref() {
                    let acknowledged = self.validate_physical_owner_completion_locked(intent)?;
                    if acknowledged && !already_settled {
                        return Err(StoreError::RecoveryBlocked {
                            run_id: debt.run_id.clone(),
                            details: "terminal debt has no matching original completion on the current source".to_string(),
                        });
                    }
                } else if !self.unresolved_physical_owner_intents(&debt.run_id)?.is_empty() {
                    return Err(StoreError::RecoveryBlocked {
                        run_id: debt.run_id.clone(),
                        details: "pre-execution debt cannot settle another physical owner".to_string(),
                    });
                }
                if !already_settled {
                    self.finalize_run_with_note_source_locked(&debt.run_id, debt.target, None, debt.note.as_deref())?;
                }
                if let Some(intent) = debt.physical_owner_intent.as_ref() {
                    self.acknowledge_physical_owner_intent_locked(intent)?;
                }
                Ok(())
            });
            match settlement {
                Ok(()) => {
                    if let Some(driver_token) = debt.driver_token {
                        self.release_run_driver_receipts(driver_token).await;
                    }
                    drop(debt.generation_lease);
                }
                Err(error) => {
                    debt.last_error = error.to_string();
                    remaining.push(debt);
                }
            }
        }
        if remaining.is_empty() {
            return Ok(());
        }
        let details = remaining
            .iter()
            .map(|debt| format!("{}: {}", debt.run_id, debt.last_error))
            .collect::<Vec<_>>()
            .join("; ");
        self.run_driver_supervisor
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .settlement_debts
            .extend(remaining);
        Err(StoreError::InvalidPlan(format!(
            "unsettled TaskRun terminal writes: {details}"
        )))
    }

    /// Final shutdown settlement for debts that remained after the last
    /// durable retry. Preserve typed diagnostics and admitted original receipts.
    /// Only a rejected pre-effect owner without an intent can release here.
    async fn abandon_run_settlement_debts(&self) -> Vec<AbandonedRunSettlement> {
        let debts = {
            let mut supervisor = self
                .run_driver_supervisor
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            std::mem::take(&mut supervisor.settlement_debts)
        };
        let mut abandoned = Vec::with_capacity(debts.len());
        for debt in debts {
            abandoned.push(AbandonedRunSettlement {
                run_id: debt.run_id.clone(),
                driver_token: debt.driver_token,
                root: debt.root.clone(),
                target: debt.target,
                error: debt.last_error.clone(),
            });
            // Missing/unreadable projection is not evidence that an admitted
            // original owner disappeared. The existing debt retains its fact.
            let protected = debt.physical_owner_intent.is_some()
                || self
                    .unresolved_physical_owner_intents(&debt.run_id)
                    .map(|intents| !intents.is_empty())
                    .unwrap_or(true);
            if protected {
                if let Some(token) = debt.driver_token {
                    self.observe_run_driver_resources(token, &debt.run_id, None);
                }
                // The public diagnostic field retains its historical name,
                // but an admitted original intent is not permission to drop
                // the actual receipt. Retry only the same durable settlement.
                self.run_driver_supervisor
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .settlement_debts
                    .push(debt);
                continue;
            }
            if let Some(driver_token) = debt.driver_token {
                self.release_run_driver_receipts(driver_token).await;
            }
            drop(debt.generation_lease);
        }
        abandoned
    }

    /// Finalize a run or quarantine the supplied generation receipt for a
    /// later retry. The receipt is never dropped on an unverified write.
    pub(crate) fn finalize_run_with_lease(
        &self,
        generation_lease: &mut Option<WorkspaceGenerationLease>,
        driver_token: Option<u64>,
        physical_owner_intent: Option<&PhysicalOwnerIntent>,
        run_id: &str,
        target: TaskRunStatus,
        note: Option<&str>,
    ) -> Result<TaskRun, StoreError> {
        match self.finalize_run(run_id, target, note) {
            Ok(run) => Ok(run),
            Err(error) => {
                if let Some(generation_lease) = generation_lease.take() {
                    self.run_driver_supervisor
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .settlement_debts
                        .push(RunSettlementDebt {
                            physical_owner_intent: physical_owner_intent.cloned(),
                            generation_lease,
                            driver_token,
                            run_id: run_id.to_string(),
                            root: self.shadow.root(),
                            target,
                            note: note.map(str::to_string),
                            last_error: error.to_string(),
                        });
                }
                Err(error)
            }
        }
    }

    /// Reserve canonical driver admission before any run mutation or secondary
    /// workspace-bound resource is acquired. Shutdown waits for every accepted
    /// reservation to register an exact driver or be dropped.
    pub(crate) fn reserve_run_driver_admission(
        self: &std::sync::Arc<Self>,
        run_id: String,
        cancel: echo_agent::agent::CancellationToken,
    ) -> Result<RunDriverAdmissionReservation, StoreError> {
        self.require_physical_owner_settled(&run_id)?;
        let mut supervisor = self
            .run_driver_supervisor
            .lock()
            .map_err(|_| StoreError::LockPoisoned)?;
        if !supervisor.accepting {
            return Err(StoreError::InvalidPlan(
                "task runtime is shutting down".to_string(),
            ));
        }
        supervisor.pending_admissions =
            supervisor
                .pending_admissions
                .checked_add(1)
                .ok_or_else(|| {
                    StoreError::InvalidPlan(
                        "TaskRun driver admission reservation capacity exhausted".to_string(),
                    )
                })?;
        drop(supervisor);
        let reservation = RunDriverAdmissionReservation {
            store: std::sync::Arc::clone(self),
            run_id,
            cancel,
            active: true,
        };
        #[cfg(test)]
        if let Some(barrier) = self
            .run_driver_admission_test_barrier
            .lock()
            .map_err(|_| StoreError::LockPoisoned)?
            .take()
        {
            barrier.reserved.send(()).map_err(|_| {
                StoreError::InvalidPlan(
                    "TaskRuntime admission test observer stopped before reservation".to_string(),
                )
            })?;
            barrier
                .release
                .recv_timeout(std::time::Duration::from_secs(5))
                .map_err(|error| {
                    StoreError::InvalidPlan(format!(
                        "TaskRuntime admission test barrier was not released: {error}"
                    ))
                })?;
        }
        Ok(reservation)
    }

    /// Register the exact owned driver before its caller performs any
    /// workspace-bound preparation or TaskRuntime mutation.
    pub(crate) fn register_run_driver<T>(
        self: &std::sync::Arc<Self>,
        admission: RunDriverAdmissionReservation,
        generation_lease: WorkspaceGenerationLease,
    ) -> Result<RegisteredRunDriver<T>, StoreError>
    where
        T: Send + 'static,
    {
        self.register_run_driver_with_requirement(admission, generation_lease)
    }

    pub(crate) fn register_observed_run_driver<T: Send + 'static>(
        self: &std::sync::Arc<Self>,
        admission: RunDriverAdmissionReservation,
        generation_lease: WorkspaceGenerationLease,
    ) -> Result<RegisteredRunDriver<T, RunDriverFailure>, StoreError> {
        self.register_run_driver_with_requirement(admission, generation_lease)
    }

    fn register_run_driver_with_requirement<T, E>(
        self: &std::sync::Arc<Self>,
        mut admission: RunDriverAdmissionReservation,
        generation_lease: WorkspaceGenerationLease,
    ) -> Result<RegisteredRunDriver<T, E>, StoreError>
    where
        T: Send + 'static,
        E: RunDriverFailureKind,
    {
        #[cfg(any(test, feature = "test-utils"))]
        if self
            .fail_next_run_driver_registration
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            return Err(StoreError::InvalidPlan(
                "injected TaskRun driver registration failure".to_string(),
            ));
        }
        if !std::sync::Arc::ptr_eq(self, &admission.store) {
            return Err(StoreError::InvalidPlan(
                "TaskRun driver admission belongs to another runtime store".to_string(),
            ));
        }
        let runtime_handle = tokio::runtime::Handle::try_current().map_err(|error| {
            StoreError::InvalidPlan(format!(
                "TaskRun driver registration requires an active Tokio runtime: {error}"
            ))
        })?;
        let root = self.lifecycle_retention()?;
        let resources = std::sync::Arc::new(RunDriverResources::default());
        let run_id = admission.run_id.clone();
        let cancel = admission.cancel.clone();
        let cancellation_registration =
            self.register_run_cancellation_internal(&run_id, cancel.clone())?;
        let (start_sender, start_receiver) = tokio::sync::oneshot::channel();
        let (result_sender, result_receiver) = tokio::sync::oneshot::channel();
        let mut supervisor = self
            .run_driver_supervisor
            .lock()
            .map_err(|_| StoreError::LockPoisoned)?;
        let driver_token = supervisor.next_driver_token.checked_add(1).ok_or_else(|| {
            StoreError::InvalidPlan("TaskRun driver token capacity exhausted".to_string())
        })?;
        supervisor.next_driver_token = driver_token;
        supervisor.reap_completed_drivers();
        let settlement_store = std::sync::Arc::clone(self);
        let driver_cancel = cancel.clone();
        let execution_context_id = loop {
            let candidate = format!(
                "{}{}",
                RunDriverReceiptOwner::EXECUTION_CONTEXT_PREFIX,
                uuid::Uuid::new_v4()
            );
            if !supervisor.driver_contexts.contains_key(&candidate) {
                break candidate;
            }
        };
        let receipt_owner = RunDriverReceiptOwner {
            resources: resources.clone(),
            execution_context_id: execution_context_id.clone(),
            run_id: run_id.clone(),
        };
        root.retain_driver(resources.clone());
        supervisor
            .execution_receipts
            .insert(driver_token, std::sync::Arc::downgrade(&resources));
        let operation = super::executor::TaskRuntimeOperation::new(std::sync::Arc::clone(self));
        let operation_reservation = operation.reserve_settlement("drive registered TaskRun")?;
        admission.active = false;
        supervisor.pending_admissions = supervisor.pending_admissions.saturating_sub(1);
        let reservations_idle = supervisor.pending_admissions == 0;
        if !supervisor.accepting {
            cancel.cancel();
        }
        supervisor
            .driver_cancels
            .insert(driver_token, cancel.clone());
        supervisor.driver_contexts.insert(
            execution_context_id.clone(),
            RunDriverExecutionContext {
                driver_token,
                run_id: run_id.clone(),
            },
        );
        let operation_driver_token = driver_token;
        let driver_execution_context_id = execution_context_id.clone();
        let driver_operation = operation.spawn_reserved_settlement(
            "drive registered TaskRun",
            operation_reservation,
            async move {
            let _original_root = root;
            let _original_resources = resources;
            let mut generation_lease = Some(generation_lease);
            let mut cancellation_registration = Some(cancellation_registration);
            let start = start_receiver.await;
            let mut owner_join_unknown = false;
            let (mut result, should_settle, mut intent) = match start {
                Ok(RunDriverStart::Execute(future)) => {
                    let workspace_id = settlement_store.shadow_generation.lock().unwrap_or_else(|error| error.into_inner()).workspace_id.clone();
                    let mut intent = PhysicalOwnerIntent { run_id: run_id.clone(), owner_id: driver_execution_context_id.clone(), execution_id: None, workspace_id, process_epoch: None, physical_terminal_observed: false };
                    match settlement_store.begin_physical_owner_intent(&mut intent) {
                        Ok(()) => {
                            let result = match tokio::spawn(future).await {
                                Ok(result) => result,
                                Err(error) => {
                                    owner_join_unknown = true;
                                    Err(E::owner_unsettled(run_id.clone(), Some(intent.owner_id.clone()), format!("TaskRun driver physical owner failed to join: {error}")))
                                },
                            };
                            (result, true, Some(intent))
                        }
                        Err(error) => (Err(E::from(error.to_string())), false, None),
                    }
                }
                Ok(RunDriverStart::PreparationFailed(error)) => (Err(E::from(error)), true, None),
                Ok(RunDriverStart::Reject(error)) => (Err(E::from(error)), false, None),
                Err(error) => (Err(E::from(format!("TaskRun driver preparation channel closed before start: {error}"))), false, None),
            };
            if owner_join_unknown || result.as_ref().err().is_some_and(RunDriverFailureKind::is_observation) {
                settlement_store.observe_run_driver_resources(driver_token, &run_id, intent.as_ref().and_then(|intent| intent.execution_id.as_deref()));
                if let (Some(intent), Some(generation_lease), Some(cancellation_registration)) = (intent.clone(), generation_lease.take(), cancellation_registration.take()) {
                    let observation = result.as_ref().err().map(ToString::to_string).unwrap_or_default();
                    settlement_store.run_driver_supervisor.lock().unwrap_or_else(|error| error.into_inner()).uncertain_drivers.insert(driver_token, RetainedUncertainDriver {
                        _generation_lease: generation_lease,
                        _cancellation_registration: cancellation_registration,
                        intent,
                        observation,
                        physical_terminal_observed: false,
                        pending_terminal: None,
                    });
                }
                let _ = result_sender.send(result);
                return Ok((driver_token, Ok(())));
            }
            if let Some(original) = intent.as_ref() {
                match settlement_store.record_physical_owner_completion(original) {
                    Ok(completed) => intent = Some(completed),
                    Err(error) => {
                        settlement_store.observe_run_driver_resources(driver_token, &run_id, original.execution_id.as_deref());
                        if let (Some(generation_lease), Some(cancellation_registration)) = (generation_lease.take(), cancellation_registration.take()) {
                            settlement_store.run_driver_supervisor.lock().unwrap_or_else(|error| error.into_inner()).uncertain_drivers.insert(driver_token, RetainedUncertainDriver {
                                _generation_lease: generation_lease, _cancellation_registration: cancellation_registration,
                                intent: original.clone(), observation: format!("{}; physical completion write failed: {error}", result.as_ref().err().map(ToString::to_string).unwrap_or_else(|| "original driver returned".to_string())), physical_terminal_observed: true,
                                pending_terminal: result.as_ref().err().map(|_| if driver_cancel.is_cancelled() { TaskRunStatus::Cancelled } else { TaskRunStatus::Failed }),
                            });
                        }
                        let _ = result_sender.send(Err(E::from(error.to_string())));
                        return Ok((driver_token, Ok(())));
                    }
                }
            }
            let operation_store = settlement_store.clone();
            let operation_run_id = run_id.clone();
            let operation_intent = intent.clone();
            let (settled_result, release_receipts, mut generation_lease) =
                super::executor::TaskRuntimeOperation::new(settlement_store.clone())
                    .run_owned("settle registered TaskRun", move || {
                let mut release_receipts = !should_settle;
                if should_settle {
                    // Read failures cannot change the original driver's error
                    // target. Re-evaluate cancellation at each settlement attempt.
                    let original_error_target = || {
                        if driver_cancel.is_cancelled() {
                            TaskRunStatus::Cancelled
                        } else {
                            TaskRunStatus::Failed
                        }
                    };
                    let settlement = match &result {
                        Ok(_) => operation_store
                            .confirm_run_settled(&operation_run_id),
                        Err(error) => match operation_store.get_run(&operation_run_id) {
                            // A missing run shares the terminal-settlement
                            // path: finalize pushes a durable settlement debt
                            // (with the shutdown-aware target) instead of
                            // silently passing.
                            Ok(Some(run)) if run.status == TaskRunStatus::Paused => Ok(()),
                            Err(read_error) => Err(read_error),
                            _ => {
                                let target = original_error_target();
                                operation_store
                                    .finalize_run_with_lease(
                                        &mut generation_lease,
                                        Some(driver_token),
                                        operation_intent.as_ref(),
                                        &operation_run_id,
                                        target,
                                        Some(&error.to_string()),
                                    )
                                    .map(|_| ())
                            }
                        },
                    };
                    if let Err(settlement_error) = settlement {
                        let original = result.as_ref().err().map(ToString::to_string).unwrap_or_else(|| {
                            "TaskRun driver returned before durable settlement".to_string()
                        });
                        if generation_lease.is_some() {
                            match operation_store.finalize_run_with_lease(
                                &mut generation_lease,
                                Some(driver_token),
                                operation_intent.as_ref(),
                                &operation_run_id,
                                if result.is_err() {
                                    original_error_target()
                                } else {
                                    TaskRunStatus::Failed
                                },
                                Some(&original),
                            ) {
                                Ok(_) => {
                                    release_receipts = true;
                                    result = Err(E::from(format!(
                                        "{original}; recovered non-terminal driver result after: {settlement_error}"
                                    )));
                                }
                                Err(recovery_error) => {
                                    let combined = format!(
                                        "{original}; terminal settlement failed: {settlement_error}; fallback terminal settlement failed: {recovery_error}"
                                    );
                                    result = Err(E::from(combined));
                                }
                            }
                        } else {
                            let combined =
                                format!("{original}; terminal settlement failed: {settlement_error}");
                            result = Err(E::from(combined));
                        }
                    } else {
                        release_receipts = true;
                    }
                }
                Ok((result, release_receipts, generation_lease))
            })
            .await?;
            result = settled_result;
            if release_receipts {
                if let Some(intent) = intent.as_ref()
                    && let Err(error) = settlement_store.acknowledge_physical_owner_intent(intent) {
                        settlement_store.observe_run_driver_resources(driver_token, &run_id, intent.execution_id.as_deref());
                        if let (Some(generation_lease), Some(cancellation_registration)) = (generation_lease.take(), cancellation_registration.take()) {
                            settlement_store.run_driver_supervisor.lock().unwrap_or_else(|error| error.into_inner()).uncertain_drivers.insert(driver_token, RetainedUncertainDriver {
                                _generation_lease: generation_lease,
                                _cancellation_registration: cancellation_registration,
                                intent: intent.clone(),
                                observation: format!("physical receipt is settled but owner intent cleanup failed: {error}"),
                                physical_terminal_observed: true,
                                pending_terminal: None,
                            });
                        }
                        let _ = result_sender.send(Err(E::from(error.to_string())));
                        return Ok((driver_token, Ok(())));
                    }
                settlement_store.release_run_driver_receipts(driver_token).await;
            }
            match result {
                Ok(value) => {
                    let _ = result_sender.send(Ok(value));
                }
                Err(error) => {
                    let _ = result_sender.send(Err(error.clone()));
                }
            }
            settlement_store
                .run_driver_supervisor
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .driver_cancels
                .remove(&driver_token);
            // A terminal write failure is owned by settlement_debts together
            // with the exact generation and execution receipts. Shutdown and
            // workspace transition retry that canonical debt and report only
            // if it remains unsettled.
            Ok((driver_token, Ok(())))
            },
        );
        supervisor.driver_settlements.spawn_on(
            async move {
                match driver_operation.await {
                    Ok(Ok(result)) => result,
                    Ok(Err(error)) => (operation_driver_token, Err(error.to_string())),
                    Err(error) => (
                        operation_driver_token,
                        Err(format!("TaskRun operation receipt was lost: {error}")),
                    ),
                }
            },
            &runtime_handle,
        );
        drop(supervisor);
        if reservations_idle {
            self.run_driver_admission_idle.notify_one();
        }
        #[cfg(test)]
        if let Some(barrier) = self
            .run_driver_registration_test_barrier
            .lock()
            .map_err(|_| StoreError::LockPoisoned)?
            .take()
        {
            barrier.registered.send(()).map_err(|_| {
                StoreError::InvalidPlan(
                    "TaskRuntime registration test observer stopped before registration"
                        .to_string(),
                )
            })?;
            barrier
                .release
                .recv_timeout(std::time::Duration::from_secs(5))
                .map_err(|error| {
                    StoreError::InvalidPlan(format!(
                        "TaskRuntime registration test barrier was not released: {error}"
                    ))
                })?;
        }
        Ok(RegisteredRunDriver {
            start_sender: Some(start_sender),
            result_receiver: Some(result_receiver),
            receipt_owner: Some(receipt_owner),
            preparation_started: false,
            active: true,
        })
    }

    /// Accept an owned TaskRun driver. The caller receives only a result
    /// waiter; cancellation of that waiter does not cancel the retained task.
    #[cfg(test)]
    pub(crate) fn spawn_run_driver<T, F, Factory>(
        self: &std::sync::Arc<Self>,
        admission: RunDriverAdmissionReservation,
        generation_lease: WorkspaceGenerationLease,
        factory: Factory,
    ) -> Result<tokio::sync::oneshot::Receiver<Result<T, String>>, StoreError>
    where
        T: Send + 'static,
        F: std::future::Future<Output = Result<T, String>> + Send + 'static,
        Factory: FnOnce(RunDriverReceiptOwner) -> F,
    {
        let registration = self.register_run_driver(admission, generation_lease)?;
        Ok(registration.start(factory))
    }

    async fn release_run_driver_receipts(&self, driver_token: u64) {
        let receipts = {
            let mut supervisor = self
                .run_driver_supervisor
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(context_id) =
                supervisor
                    .driver_contexts
                    .iter()
                    .find_map(|(context_id, context)| {
                        (context.driver_token == driver_token).then(|| context_id.clone())
                    })
            {
                supervisor.driver_contexts.remove(&context_id);
            }
            supervisor
                .execution_receipts
                .remove(&driver_token)
                .and_then(|resources| resources.upgrade())
        };
        // Receipts are acquired TaskRuntime -> memory -> pool. Release in the
        // inverse order so asynchronous pool settlement completes before the
        // workspace-bound memory generation can be rebound.
        if let Some(resources) = receipts {
            resources.release().await;
            if let Ok(root) = self.lifecycle_retention() {
                root.release_driver(&resources);
            }
        }
    }

    /// Atomically admit a binary/UI TaskRun driver, run its synchronous
    /// preparation while the current workspace generation is pinned, and
    /// transfer that pin to the canonical owned driver supervisor.
    pub fn spawn_supervised_run_driver<T, Prepared, Context, F, Factory, Preflight, Prepare>(
        self: &std::sync::Arc<Self>,
        run_id: String,
        cancel: echo_agent::agent::CancellationToken,
        preflight: Preflight,
        prepare: Prepare,
    ) -> Result<(Prepared, tokio::sync::oneshot::Receiver<Result<T, String>>), StoreError>
    where
        T: Send + 'static,
        Context: Send + 'static,
        F: std::future::Future<Output = Result<T, String>> + Send + 'static,
        Factory: FnOnce(RunDriverReceiptOwner) -> F,
        Preflight: FnOnce() -> Result<Context, StoreError> + Send + 'static,
        Prepare: FnOnce(Context) -> Result<(Prepared, Factory), StoreError>,
    {
        let admission = self.reserve_run_driver_admission(run_id, cancel)?;
        let generation_lease = self.lease_active_workspace_generation()?;
        let mut registration = self.register_run_driver(admission, generation_lease)?;
        let context = match preflight() {
            Ok(context) => context,
            Err(error) => {
                registration.reject(error.to_string());
                return Err(error);
            }
        };
        registration.mark_preparation_started();
        let (prepared, factory) = match prepare(context) {
            Ok(prepared) => prepared,
            Err(error) => {
                registration.fail_preparation(error.to_string());
                return Err(error);
            }
        };
        let waiter = registration.start(factory);
        Ok((prepared, waiter))
    }

    fn confirm_run_settled(&self, run_id: &str) -> Result<(), StoreError> {
        let Some(run) = self.get_run(run_id)? else {
            return Err(StoreError::RunNotFound(run_id.to_string()));
        };
        if matches!(
            run.status,
            TaskRunStatus::Completed
                | TaskRunStatus::Failed
                | TaskRunStatus::Cancelled
                | TaskRunStatus::Interrupted
                | TaskRunStatus::Paused
        ) {
            Ok(())
        } else if run.status == TaskRunStatus::Running
            && self
                .get_run_state(run_id)?
                .and_then(|snapshot| snapshot.continuation)
                .is_some_and(|state| state.enabled && state.active_turn.is_none())
        {
            // A long-horizon Goal may intentionally be Running between finite
            // RunTurns (for deferral or queued continuation). The event-folded
            // active-turn claim, not a driver future, is the authority here.
            Ok(())
        } else {
            Err(StoreError::InvalidPlan(format!(
                "TaskRun driver returned with non-terminal status {} for {run_id}",
                run.status.as_str()
            )))
        }
    }

    /// 在持有某 run 的 plan/state 写锁期间执行闭包 (F2-1 / F3-3 / F3-4)。
    ///
    /// 用 closure 模式而非返回 Guard: std::sync::MutexGuard 借自 &Mutex, 而
    /// Mutex 在 Arc 内, Arc 作为局部变量时 Guard 跨函数返回即悬垂 (自引用
    /// struct 在 Rust 里无法直接表达)。closure 把锁的获取与释放封装在内部,
    /// 闭包体内是临界区。revision compare-and-commit / transition_run 用它包裹
    /// "读事件 → 校验 → 追加 → 重建投影"全程。
    pub(super) fn with_run_lock<R>(
        &self,
        run_id: &str,
        f: impl FnOnce() -> Result<R, StoreError>,
    ) -> Result<R, StoreError> {
        let _operation = self.shadow_operation()?;
        let arc = self
            .plan_locks
            .entry(run_id.to_string())
            .or_insert_with(|| std::sync::Arc::new(std::sync::Mutex::new(())))
            .clone();
        // 持锁调用闭包; poison 时恢复 (与 working_dir 同款 into_inner, 不 panic)。
        let _guard = arc.lock().unwrap_or_else(|e| e.into_inner());
        f()
    }

    fn shadow_operation(&self) -> Result<ShadowOperation<'_>, StoreError> {
        let mut generation = self
            .shadow_generation
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if generation.transitioning {
            return Err(StoreError::WorkspaceTransitionBusy {
                active_operations: generation.active_operations,
            });
        }
        generation.active_operations = generation.active_operations.saturating_add(1);
        Ok(ShadowOperation { store: self })
    }

    /// Atomically close generation admission when no operation is active.
    /// Workspace IPC gets an observable Busy error instead of blocking a Tokio
    /// runtime thread.
    #[cfg(test)]
    pub(crate) async fn begin_workspace_transition(
        &self,
    ) -> Result<TaskRuntimeWorkspaceTransition<'_>, StoreError> {
        self.retry_run_settlement_debts().await?;
        for run in self.list_runs_in(&[
            TaskRunStatus::Pending,
            TaskRunStatus::Running,
            TaskRunStatus::Paused,
            TaskRunStatus::Completed,
            TaskRunStatus::Failed,
            TaskRunStatus::Cancelled,
            TaskRunStatus::Interrupted,
        ])? {
            self.require_physical_owner_settled(&run.run_id)?;
        }
        let mut generation = self
            .shadow_generation
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if generation.transitioning {
            return Err(StoreError::WorkspaceTransitionBusy {
                active_operations: generation.active_operations,
            });
        }
        generation.transitioning = true;
        let active_operations = generation.active_operations;
        drop(generation);
        let transition = TaskRuntimeWorkspaceTransition {
            store: self,
            active: true,
        };
        if active_operations != 0 {
            return Err(StoreError::WorkspaceTransitionBusy { active_operations });
        }
        Ok(transition)
    }

    /// Pin a multi-step application operation to one workspace generation.
    /// Individual store calls already take short leases; cron and other
    /// long-running adapters use this outer lease so a rebind cannot occur
    /// between their run creation, execution, and settlement writes.
    pub(crate) fn lease_active_workspace_generation(
        self: &std::sync::Arc<Self>,
    ) -> Result<WorkspaceGenerationLease, StoreError> {
        let mut generation = self
            .shadow_generation
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if generation.transitioning {
            return Err(StoreError::WorkspaceTransitionBusy {
                active_operations: generation.active_operations,
            });
        }
        generation.active_operations = generation.active_operations.saturating_add(1);
        drop(generation);
        Ok(WorkspaceGenerationLease {
            store: std::sync::Arc::downgrade(self),
        })
    }

    /// Pin the active TaskRuntime generation for an application foreground
    /// driver. Surfaces acquire this after foreground admission and before the
    /// memory-generation and agent-pool receipts.
    pub fn lease_foreground_generation(
        self: &std::sync::Arc<Self>,
    ) -> Result<TaskRuntimeGenerationReceipt, StoreError> {
        self.lease_active_workspace_generation()
            .map(|lease| TaskRuntimeGenerationReceipt { _lease: lease })
    }

    pub fn active_workspace_id(&self) -> String {
        self.shadow_generation
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .workspace_id
            .clone()
    }

    pub(crate) fn bind_command_cell_runtime(
        &self,
        runtime: std::sync::Weak<super::command_cells::CommandCellRuntimeService>,
    ) {
        *self
            .command_cell_runtime
            .write()
            .unwrap_or_else(|error| error.into_inner()) = Some(runtime);
    }

    /// 借用此原 Store 已绑定的产品日志；不按路径重开第二个 ChatEventLog。
    pub(crate) fn original_chat_event_log(
        &self,
    ) -> Option<std::sync::Arc<crate::chat_event_log::ChatEventLog>> {
        self.command_cell_runtime
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
            .map(|runtime| runtime.chat_events())
    }

    pub(crate) fn stop_owned_command_cells(&self, run_id: &str) -> Result<usize, StoreError> {
        let runtime = self
            .command_cell_runtime
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
            .and_then(std::sync::Weak::upgrade);
        Ok(runtime
            .map(|runtime| runtime.stop_run(self.command_cell_owner_id(), run_id))
            .unwrap_or(0))
    }

    pub(crate) fn command_cell_owner_id(&self) -> uuid::Uuid {
        self.command_cell_owner_id
    }

    #[cfg(test)]
    pub(crate) fn active_shadow_root(&self) -> PathBuf {
        self.shadow.root()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_run_for_active_workspace(
        &self,
        run_id: &str,
        conversation_id: &str,
        root_message_id: &str,
        domain_profile: DomainProfile,
        goal: &str,
        route: &str,
        attended_mode: AttendedMode,
    ) -> Result<TaskRun, StoreError> {
        self.create_run_for_active_workspace_with_profile(
            run_id,
            conversation_id,
            root_message_id,
            domain_profile,
            goal,
            route,
            attended_mode,
            TaskRunExecutionProfile::long_running(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_run_for_active_workspace_with_profile(
        &self,
        run_id: &str,
        conversation_id: &str,
        root_message_id: &str,
        domain_profile: DomainProfile,
        goal: &str,
        route: &str,
        attended_mode: AttendedMode,
        execution_profile: TaskRunExecutionProfile,
    ) -> Result<TaskRun, StoreError> {
        let _operation = self.shadow_operation()?;
        let workspace_id = self.active_workspace_id();
        self.create_run_with_profile(
            run_id,
            &workspace_id,
            conversation_id,
            root_message_id,
            domain_profile,
            goal,
            route,
            attended_mode,
            execution_profile,
        )
    }

    /// Build the read store over this store's authority, for read delegation.
    ///
    /// The same shadow object backs both the write authority and the read
    /// model, so a SQLite store reads its current rows through exactly the
    /// authorization path its writes used (no second owner).
    fn file_store(&self) -> Result<ShadowFileStore<'_>, StoreError> {
        let operation = self.shadow_operation()?;
        Ok(ShadowFileStore {
            _operation: operation,
            store: super::file_store::FileTaskStore::from_shadow(std::sync::Arc::clone(
                &self.shadow,
            )),
        })
    }

    // ── Runs ────────────────────────────────────────────────────────────

    /// Create a new run in `Pending` and emit `RunCreated`. Returns the
    /// existing run when `run_id` is already present.
    #[allow(clippy::too_many_arguments)] // run identity + routing fields all thread through
    pub fn create_run(
        &self,
        run_id: &str,
        workspace_id: &str,
        conversation_id: &str,
        root_message_id: &str,
        domain_profile: DomainProfile,
        goal: &str,
        route: &str,
        attended_mode: AttendedMode,
    ) -> Result<TaskRun, StoreError> {
        self.create_run_with_profile(
            run_id,
            workspace_id,
            conversation_id,
            root_message_id,
            domain_profile,
            goal,
            route,
            attended_mode,
            TaskRunExecutionProfile::long_running(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_run_with_profile(
        &self,
        run_id: &str,
        workspace_id: &str,
        conversation_id: &str,
        root_message_id: &str,
        domain_profile: DomainProfile,
        goal: &str,
        route: &str,
        attended_mode: AttendedMode,
        execution_profile: TaskRunExecutionProfile,
    ) -> Result<TaskRun, StoreError> {
        self.create_run_with_profile_result(
            run_id,
            workspace_id,
            conversation_id,
            root_message_id,
            domain_profile,
            goal,
            route,
            attended_mode,
            execution_profile,
        )
        .map(|(run, _created)| run)
    }

    /// Create-or-read one run and report whether this call committed
    /// `RunCreated`. Idempotent occurrence admission uses the flag to
    /// distinguish a first delivery from a re-delivery of the same slot; the
    /// read path itself is unchanged.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn create_run_with_profile_result(
        &self,
        run_id: &str,
        workspace_id: &str,
        conversation_id: &str,
        root_message_id: &str,
        domain_profile: DomainProfile,
        goal: &str,
        route: &str,
        attended_mode: AttendedMode,
        execution_profile: TaskRunExecutionProfile,
    ) -> Result<(TaskRun, bool), StoreError> {
        self.create_run_with_domain_result(
            run_id,
            workspace_id,
            conversation_id,
            root_message_id,
            domain_profile,
            goal,
            route,
            attended_mode,
            execution_profile,
            None,
            None,
            None,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn create_run_for_active_workspace_with_domain(
        &self,
        run_id: &str,
        conversation_id: &str,
        root_message_id: &str,
        domain_profile: DomainProfile,
        goal: &str,
        route: &str,
        attended_mode: AttendedMode,
        execution_profile: TaskRunExecutionProfile,
        domain_binding: Option<&crate::domain_plugin::DomainBinding>,
    ) -> Result<TaskRun, StoreError> {
        let _operation = self.shadow_operation()?;
        self.create_run_with_domain_result(
            run_id,
            &self.active_workspace_id(),
            conversation_id,
            root_message_id,
            domain_profile,
            goal,
            route,
            attended_mode,
            execution_profile,
            domain_binding,
            None,
            None,
            None,
        )
        .map(|(run, _)| run)
    }

    /// GUI/IM首轮在同一个RunCreated事实中保存完整源版本；旧入口不猜来源。
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn create_run_for_active_workspace_with_source(
        &self,
        run_id: &str,
        conversation_id: &str,
        root_message_id: &str,
        domain_profile: DomainProfile,
        goal: &str,
        route: &str,
        attended_mode: AttendedMode,
        execution_profile: TaskRunExecutionProfile,
        domain_binding: Option<&crate::domain_plugin::DomainBinding>,
        input: &RunInputSnapshot,
    ) -> Result<TaskRun, StoreError> {
        let _operation = self.shadow_operation()?;
        self.create_run_with_domain_result(
            run_id,
            &self.active_workspace_id(),
            conversation_id,
            root_message_id,
            domain_profile,
            goal,
            route,
            attended_mode,
            execution_profile,
            domain_binding,
            None,
            None,
            Some(input),
        )
        .map(|(run, _)| run)
    }

    /// Freeze notification and occurrence in the original Domain/Project
    /// RunCreated authority. This adapter does not reconstruct either binding.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn create_run_with_profile_and_notification_result(
        &self,
        run_id: &str,
        workspace_id: &str,
        conversation_id: &str,
        root_message_id: &str,
        domain_profile: DomainProfile,
        goal: &str,
        route: &str,
        attended_mode: AttendedMode,
        execution_profile: TaskRunExecutionProfile,
        notification: Option<&super::weixin_delivery::WeixinDeliveryTarget>,
        occurrence: Option<&super::occurrence::OccurrenceIdentity>,
    ) -> Result<(TaskRun, bool), StoreError> {
        self.create_run_with_domain_result(
            run_id,
            workspace_id,
            conversation_id,
            root_message_id,
            domain_profile,
            goal,
            route,
            attended_mode,
            execution_profile,
            None,
            notification,
            occurrence,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn create_run_with_domain_result(
        &self,
        run_id: &str,
        workspace_id: &str,
        conversation_id: &str,
        root_message_id: &str,
        domain_profile: DomainProfile,
        goal: &str,
        route: &str,
        attended_mode: AttendedMode,
        execution_profile: TaskRunExecutionProfile,
        domain_binding: Option<&crate::domain_plugin::DomainBinding>,
        notification: Option<&super::weixin_delivery::WeixinDeliveryTarget>,
        occurrence: Option<&super::occurrence::OccurrenceIdentity>,
        input_source: Option<&RunInputSnapshot>,
    ) -> Result<(TaskRun, bool), StoreError> {
        if let Some(input) = input_source {
            input.validate().map_err(StoreError::InvalidPlan)?;
            if input.identity.address.workspace_id != workspace_id
                || input.identity.address.conversation_id != conversation_id
                || input.payload.text != goal
            {
                return Err(StoreError::InvalidPlan(
                    "首轮原输入、完整Goal和任务地址不匹配".to_string(),
                ));
            }
        }
        if let Some(binding) = domain_binding {
            binding.validate().map_err(StoreError::InvalidPlan)?;
            if domain_profile != DomainProfile::General {
                return Err(StoreError::InvalidPlan("new domain tasks use the General host projection and an explicit plugin binding".to_string()));
            }
        }
        self.with_run_lock(run_id, || {
            if let Some(existing) = self.get_run(run_id)? {
                self.validate_run_project_binding(run_id)?;
                let existing_profile = self
                    .get_run_state(run_id)?
                    .map(|snapshot| snapshot.execution_profile)
                    .unwrap_or_default();
                // An idempotent caller that did not supply a binding reads the
                // original one, including legacy None. Never fill an old run
                // from today's config. An explicit different binding conflicts.
                let mut requested_profile = execution_profile;
                if requested_profile.subagent_depth_limit.is_none() {
                    requested_profile.subagent_depth_limit = existing_profile.subagent_depth_limit;
                }
                if existing.workspace_id != workspace_id
                    || existing.conversation_id != conversation_id
                    || existing.root_message_id != root_message_id
                    || existing.domain_profile != domain_profile
                    || existing.route != route
                    || existing.attended_mode != attended_mode
                    || domain_binding.is_some_and(|binding| {
                        existing.domain_binding.as_ref() != Some(&binding.reference())
                    })
                    || existing_profile != requested_profile
                {
                    return Err(StoreError::InvalidPlan(format!(
                        "TaskRun '{run_id}' already exists with a different immutable identity"
                    )));
                }
                if let Some(input) = input_source {
                    let state = self.get_run_state(run_id)?.ok_or_else(|| StoreError::RunNotFound(run_id.to_string()))?;
                    let original = state.event_index.accepted_user_inputs.get(&input.key()?);
                    if original.is_none_or(|accepted| accepted.role != RunInputRole::InitialGoal || accepted.source != input.source
                        || accepted.identity != input.identity || accepted.turn_id != root_message_id)
                        || matches!(existing.status, TaskRunStatus::Completed | TaskRunStatus::Cancelled | TaskRunStatus::Failed | TaskRunStatus::Interrupted)
                    {
                        return Err(StoreError::InvalidPlan("首轮输入原任务归属或执行状态不匹配，保留待恢复".to_string()));
                    }
                    let (journal, _) = self.shadow.settle_event_state(run_id)?;
                    if !matches!(journal, JournalDurabilityStatus::Confirmed) {
                        return Err(StoreError::InvalidPlan("首轮原输入接受尚未确认持久化，未执行".to_string()));
                    }
                }
                return Ok((existing, false));
            }

            if let Some(original_run) = notification
                .and_then(|target| target.wecom.as_ref())
                .and_then(|route| route.background_run.as_deref())
            {
                if original_run != run_id || occurrence.is_some()
                    || !conversation_id.starts_with("background:")
                    || !notification.is_some_and(|target| {
                        target.workspace_id == workspace_id && target.definition_id == run_id
                    })
                {
                    return Err(StoreError::InvalidPlan(
                        "企业微信后台通知与原任务、工作区或会话不匹配".into(),
                    ));
                }
            } else if notification.is_some() {
                let identity = occurrence.ok_or_else(|| {
                    StoreError::InvalidPlan(
                        "Weixin notification admission requires its original occurrence identity"
                            .to_string(),
                    )
                })?;
                identity.validate()?;
                if identity.run_id() != run_id || identity.workspace_id != workspace_id {
                    return Err(StoreError::InvalidPlan(
                        "Weixin notification occurrence does not match original TaskRun admission"
                            .to_string(),
                    ));
                }
            }
            let execution_profile = if execution_profile.subagent_depth_limit.is_some() {
                execution_profile
            } else {
                execution_profile.with_subagent_depth_limit(self.new_execution_subagent_depth())
            };

            let mut run = new_pending_run(
                run_id,
                workspace_id,
                conversation_id,
                root_message_id,
                domain_profile,
                goal,
                route,
                attended_mode,
            );

            run.domain_binding = domain_binding.map(crate::domain_plugin::DomainBinding::reference);

            // U1c phase-0/0bc step-2: file is the write authority. Append the
            // RunCreated event to events.jsonl and rebuild plan.json — no SQL
            // write.
            let created_event = RuntimeJournalEvent::for_append(
                run.run_id.as_str(),
                None,
                RuntimeEventKind::RunCreated,
                serde_json::json!({
                    "goal": goal,
                    "goal_revision": run.goal_revision,
                    "goal_sha256": run.goal_sha256,
                    "domain_profile": domain_profile.as_str(),
                    "workspace_id": run.workspace_id,
                    "conversation_id": run.conversation_id,
                    "root_message_id": run.root_message_id,
                    "route": run.route,
                    "attended_mode": attended_mode.as_str(),
                    "created_at": echo_agent::utils::time::to_local(run.created_at).to_rfc3339(),
                    "execution_profile": execution_profile,
                    "project_binding": self.project_execution_binding(),
                    "domain_binding": domain_binding,
                    "weixin_notification": notification,
                    "weixin_occurrence": if notification.is_some() { occurrence } else { None },
                }),
            );
            let mut initial=vec![created_event];
            if let Some(input)=input_source {
                initial.push(RuntimeJournalEvent::for_append(run_id,Some(root_message_id),RuntimeEventKind::RunInputAccepted,serde_json::json!({"turn_id":root_message_id,"role":RunInputRole::InitialGoal,"input_snapshot":input})));
            }
            let receipt=self.shadow.append_event_batch(run_id,initial)?;
            if !matches!(receipt.apply.journal,JournalDurabilityStatus::Confirmed){return Err(StoreError::InvalidPlan("initial Run/source was not confirmed durable".into()));}
            let sequence=i64::try_from(receipt.apply.last_sequence).map_err(|error|StoreError::InvalidPlan(error.to_string()))?;
            self.observe_projection_receipt(run_id,&self.refresh_committed_projection(run_id,sequence));
            self.spill_objective_artifact_if_bounded(run_id, run.goal_revision, &run.goal_sha256, goal);
            Ok((run, true))
        })
    }

    fn spill_objective_artifact_if_bounded(
        &self,
        run_id: &str,
        goal_revision: u64,
        goal_sha256: &str,
        goal: &str,
    ) {
        if goal.chars().count() <= OBJECTIVE_ARTIFACT_SPILL_CHARS {
            return;
        }
        if let Err(error) =
            self.shadow
                .write_objective_artifact(run_id, goal_revision, goal_sha256, goal)
        {
            tracing::warn!(run_id, %error, "objective artifact spill failed");
        }
    }

    pub fn objective_artifact_path(&self, run_id: &str) -> Option<std::path::PathBuf> {
        let run = self.get_run(run_id).ok().flatten()?;
        self.shadow
            .objective_artifact_path(run_id, run.goal_revision, &run.goal_sha256)
    }

    /// 在原输入 attempt 准许 mailbox 之前，持久接受准确 TaskRun 的源版本。
    /// 相同 ID/修订重试复用原 journal 事实；投递幂等仍由原 ConversationInput attempt 控制。
    pub fn accept_run_steer_input(
        &self,
        run_id: &str,
        turn_id: &str,
        source: crate::conversation_input::ConversationInputSource,
        identity: &crate::conversation_input::ConversationInputIdentity,
        payload: &crate::conversation_input::ConversationInputPayload,
    ) -> Result<RunInputAcceptance, StoreError> {
        let _operation = self.shadow_operation()?;
        let input = RunInputSnapshot {
            source,
            identity: identity.clone(),
            payload: payload.clone(),
        };
        self.with_run_lock(run_id, || {
            let event = self.prepare_input_acceptance_locked(run_id, turn_id, &input)?;
            if let Some(event) = event {
                #[cfg(test)]
                self.fail_input_acceptance_commit_if_armed(run_id)?;
                let receipt = self.shadow.append_event_batch(run_id, vec![event])?;
                if !matches!(receipt.apply.journal, JournalDurabilityStatus::Confirmed) {
                    return Err(StoreError::InvalidPlan(
                        "原任务输入接受尚未确认持久化，未投递".to_string(),
                    ));
                }
                let sequence = i64::try_from(receipt.apply.last_sequence).map_err(|_| {
                    StoreError::InvalidPlan("任务输入journal sequence超出游标范围".to_string())
                })?;
                let projection = self.refresh_committed_projection(run_id, sequence);
                self.observe_projection_receipt(run_id, &projection);
                Ok(RunInputAcceptance {
                    role: RunInputRole::Steer,
                    run_id: run_id.to_string(),
                    turn_id: turn_id.to_string(),
                    source,
                    identity: identity.clone(),
                    journal_sequence: sequence,
                    duplicate: false,
                })
            } else {
                let state = self
                    .get_run_state(run_id)?
                    .ok_or_else(|| StoreError::RunNotFound(run_id.to_string()))?;
                let mut receipt = state
                    .event_index
                    .accepted_user_inputs
                    .get(&input.key()?)
                    .cloned()
                    .ok_or_else(|| {
                        StoreError::InvalidPlan("原输入接受事实无法恢复，未投递".to_string())
                    })?;
                receipt.duplicate = true;
                Ok(receipt)
            }
        })
    }

    /// 只准备同一原journal的接受事实；调用者必须持有原run锁，且resume先核原expected CAS。
    fn prepare_input_acceptance_locked(
        &self,
        run_id: &str,
        turn_id: &str,
        input: &RunInputSnapshot,
    ) -> Result<Option<RuntimeJournalEvent>, StoreError> {
        input.validate().map_err(StoreError::InvalidPlan)?;
        let state = self
            .get_run_state(run_id)?
            .ok_or_else(|| StoreError::RunNotFound(run_id.to_string()))?;
        if turn_id.trim().is_empty()
            || state.run.workspace_id != input.identity.address.workspace_id
            || state.run.conversation_id != input.identity.address.conversation_id
            || matches!(
                state.run.status,
                TaskRunStatus::Completed
                    | TaskRunStatus::Cancelled
                    | TaskRunStatus::Failed
                    | TaskRunStatus::Interrupted
            )
        {
            return Err(StoreError::InvalidPlan(
                "任务输入不属于准确运行或目标已结束，未投递".to_string(),
            ));
        }
        if let Some(previous) = state.event_index.accepted_user_inputs.get(&input.key()?) {
            if previous.role != RunInputRole::Steer
                || previous.identity != input.identity
                || previous.source != input.source
                || previous.turn_id != turn_id
            {
                return Err(StoreError::InvalidPlan(
                    "同一任务输入修订发生身份或目标冲突，未投递".to_string(),
                ));
            }
            let (journal, _) = self.shadow.settle_event_state(run_id)?;
            if !matches!(journal, JournalDurabilityStatus::Confirmed) {
                return Err(StoreError::InvalidPlan(
                    "原任务输入接受尚未确认持久化，未投递".to_string(),
                ));
            }
            return Ok(None);
        }
        if state
            .event_index
            .accepted_user_inputs
            .values()
            .any(|previous| {
                previous.identity.address == input.identity.address
                    && previous.identity.input_id == input.identity.input_id
                    && previous.identity.revision > input.identity.revision
            })
        {
            return Err(StoreError::InvalidPlan(
                "原输入已有更新修订，旧修订未接受或投递".to_string(),
            ));
        }
        Ok(Some(RuntimeJournalEvent::for_append(
            run_id,
            Some(turn_id),
            RuntimeEventKind::RunInputAccepted,
            serde_json::json!({"turn_id":turn_id,"role":RunInputRole::Steer,"input_snapshot":input}),
        )))
    }

    /// 接受与恢复事件只在同一任务日志batch提交；不是与ChatEventLog的跨日志事务。
    fn commit_input_resume_events_locked(
        &self,
        run_id: &str,
        events: Vec<RuntimeJournalEvent>,
    ) -> Result<(), StoreError> {
        #[cfg(test)]
        if events
            .iter()
            .any(|event| event.event_type() == RuntimeEventKind::RunInputAccepted)
        {
            self.fail_input_acceptance_commit_if_armed(run_id)?;
        }
        let receipt = self.shadow.append_event_batch(run_id, events).map_err(|error| {
            match error {
                super::file_shadow::ShadowError::BatchOutcomeUnknown {batch_id,payload_digest,detail} => {
                    StoreError::ResumeOutcomeUnknown {run_id:run_id.to_string(),
                        details:format!("来源接受/恢复batch结果未知：batch={batch_id}, digest={payload_digest}; {detail}")}
                }
                other=>StoreError::Shadow(other),
            }
        })?;
        if !matches!(receipt.apply.journal, JournalDurabilityStatus::Confirmed) {
            return Err(StoreError::ResumeOutcomeUnknown {
                run_id: run_id.to_string(),
                details: "来源接受/恢复batch耐久未确认，原输入保留且未准许启动".to_string(),
            });
        }
        let sequence = i64::try_from(receipt.apply.last_sequence).map_err(|_| {
            StoreError::ResumeOutcomeUnknown {
                run_id: run_id.to_string(),
                details: "恢复batch游标超限，未准许启动".to_string(),
            }
        })?;
        let projection = self.refresh_committed_projection(run_id, sequence);
        self.observe_projection_receipt(run_id, &projection);
        Ok(())
    }

    /// 保留追加输入完整原文，避免在事实写入前丢失长消息尾部约束。
    /// 展示预览可独立截取；这里沿用原 Run journal 及 Result 错误边界。
    pub fn record_run_steer(
        &self,
        run_id: &str,
        turn_id: &str,
        text: &str,
    ) -> Result<(), StoreError> {
        let _operation = self.shadow_operation()?;
        self.with_run_lock(run_id, || {
            self.get_run(run_id)?
                .ok_or_else(|| StoreError::RunNotFound(run_id.to_string()))?;
            self.commit_runtime_event(RuntimeJournalEvent::for_append(
                run_id,
                Some(turn_id),
                RuntimeEventKind::RunSteerRecorded,
                serde_json::json!({ "turn_id": turn_id, "text": text }),
            ))?;
            Ok(())
        })
    }

    /// 为原 journal 中的一条用户约束导出可校验的有界读取引用。
    /// 路径取原本机产品数据根，不借 invocation cwd（它可能是远程项目）。
    pub(crate) fn recorded_user_steer_artifact(
        &self,
        run_id: &str,
        steer: &super::types::RecordedUserSteer,
    ) -> Result<crate::prepared_turn::InputResourceRef, StoreError> {
        let _operation = self.shadow_operation()?;
        let run = self
            .get_run(run_id)?
            .ok_or_else(|| StoreError::RunNotFound(run_id.to_string()))?;
        // 与现有 ProjectExecutionEnvironment::state_dir 和全局 .echo/tasks 布局相同。
        let task_root = self.shadow.root();
        let state_dir = task_root.parent().ok_or_else(|| {
            StoreError::InvalidPlan("原 TaskRuntime 产品数据根缺少父目录".to_string())
        })?;
        let spill_dir = state_dir.join("artifacts").join("user-input");
        let artifact = crate::prepared_turn::materialize_recorded_user_text(
            &steer.text,
            &spill_dir,
            &run.conversation_id,
            &steer.turn_id,
        )
        .map_err(|error| StoreError::InvalidPlan(format!("用户约束原文引用不可用：{error}")))?;
        let config = echo_agent::tools::artifact::ToolOutputArtifactConfig::new(
            state_dir.join("artifacts"),
            "conversation_or_30d",
        );
        let reference = echo_agent::tools::artifact::ToolOutputArtifactRef {
            path: artifact.path.clone(),
            artifact_bytes: artifact.bytes,
            payload_bytes: artifact.bytes,
            sha256: artifact
                .sha256
                .clone()
                .ok_or_else(|| StoreError::InvalidPlan("原文摘要缺失".to_string()))?,
            retention: config.retention.clone(),
        };
        // 复用与真实工具完全相同的本机 root/SHA/UTF-8 检查，不新建校验器。
        echo_agent::tools::files::artifact::read_artifact_page(
            &config,
            &reference,
            None,
            echo_agent::tools::files::artifact::ArtifactPageLimit::Bytes(1),
        )
        .map_err(|error| StoreError::InvalidPlan(format!("用户约束原文校验失败：{error}")))?;
        Ok(artifact)
    }

    /// 原始来源族和有界capsule共用同一只读入口。None选择当前已确认前缀；Some只重建原旧快照。
    pub(crate) fn raw_input_history_reference(
        &self,
        run_id: &str,
        requested_cut: Option<u64>,
    ) -> Result<RawInputHistoryReference, StoreError> {
        self.with_run_lock(run_id, || {
            let (durability, _) = self.shadow.settle_event_state(run_id)?;
            if !matches!(durability, JournalDurabilityStatus::Confirmed) {
                return Err(StoreError::InvalidPlan(
                    "原始输入来源耐久未确认，未准许模型继续".to_string(),
                ));
            }
            let snapshot = self
                .shadow
                .raw_input_history_snapshot(run_id, requested_cut)?;
            let artifact = if snapshot.source_records == 0 {
                None
            } else {
                let run = self
                    .get_run(run_id)?
                    .ok_or_else(|| StoreError::RunNotFound(run_id.to_string()))?;
                let task_root = self.shadow.root();
                let state_dir = task_root.parent().ok_or_else(|| {
                    StoreError::InvalidPlan("原TaskRuntime缺少产品数据根".to_string())
                })?;
                let source_turn = format!("raw-input-history-{}", snapshot.journal_identity);
                Some(
                    crate::prepared_turn::materialize_recorded_user_text(
                        &snapshot.text,
                        &state_dir.join("artifacts").join("user-input"),
                        &run.conversation_id,
                        &source_turn,
                    )
                    .map_err(|error| {
                        StoreError::InvalidPlan(format!("用户约束原文历史物化失败：{error}"))
                    })?,
                )
            };
            Ok(RawInputHistoryReference {
                run_id: snapshot.run_id,
                journal_identity: snapshot.journal_identity,
                observed_through_sequence: snapshot.observed_through_sequence,
                last_source_sequence: snapshot.last_source_sequence,
                source_records: snapshot.source_records,
                inline_initial_text: snapshot.inline_initial_text,
                artifact,
            })
        })
    }

    /// 实际请求必须使用该Run已发布的准确前缀。后继append不使合法旧前缀失效，也不混入旧文件。
    pub(crate) fn qualify_raw_input_history_reference(
        &self,
        run_id: &str,
        advertised: &RawInputHistoryReference,
    ) -> Result<(), StoreError> {
        if advertised.run_id != run_id {
            return Err(StoreError::InvalidPlan("原文引用属于其它Run".to_string()));
        }
        let expected =
            self.raw_input_history_reference(run_id, Some(advertised.observed_through_sequence))?;
        if serde_json::to_value(advertised)? != serde_json::to_value(expected)? {
            return Err(StoreError::InvalidPlan(
                "原文引用不属于准确journal代际或固定来源前缀".to_string(),
            ));
        }
        Ok(())
    }

    /// 只核实际请求是否已完整内联原文；不是意图分类，不赋予新输入任何Applied状态。
    pub(crate) fn raw_input_history_needs_reader(
        &self,
        run_id: &str,
        reference: &RawInputHistoryReference,
        visible: &[String],
    ) -> Result<bool, StoreError> {
        self.with_run_lock(run_id, || {
            let snapshot = self
                .shadow
                .raw_input_history_snapshot(run_id, Some(reference.observed_through_sequence))?;
            let run = self
                .get_run(run_id)?
                .ok_or_else(|| StoreError::RunNotFound(run_id.to_string()))?;
            for line in snapshot.text.lines().skip(1) {
                let record: serde_json::Value = serde_json::from_str(line)?;
                let event = record
                    .get("event")
                    .ok_or_else(|| StoreError::InvalidPlan("原文来源缺事件".to_string()))?;
                let accepted = event.get("event_type").and_then(serde_json::Value::as_str)
                    == Some("run_input_accepted");
                let payload = event
                    .get("payload")
                    .ok_or_else(|| StoreError::InvalidPlan("原文来源缺原始负载".to_string()))?;
                let text = if accepted {
                    payload.pointer("/input_snapshot/payload/text")
                } else {
                    payload.get("text")
                }
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| StoreError::InvalidPlan("原文来源缺文字".to_string()))?;
                let initial = accepted
                    && payload.get("role").and_then(serde_json::Value::as_str)
                        == Some("initial_goal");
                if initial && reference.inline_initial_text.as_deref() == Some(text) {
                    continue;
                }
                if visible.iter().any(|message| message == text) {
                    continue;
                }
                let turn = payload
                    .get("turn_id")
                    .and_then(serde_json::Value::as_str)
                    .or_else(|| event.get("step_id").and_then(serde_json::Value::as_str))
                    .unwrap_or_default();
                let turn_preview = turn
                    .chars()
                    .take(super::compact_context::MAX_TASK_TITLE_CHARS)
                    .collect::<String>();
                if text.chars().count() <= crate::prepared_turn::PREVIEW_CHARS
                    && visible.iter().any(|message| {
                        message.contains(&format!("- (turn {turn_preview}) {text}\n"))
                    })
                {
                    continue;
                }
                if initial
                    && run.goal == text
                    && visible.iter().any(|message| {
                        message.contains(&format!("Goal: {text}\n"))
                            || message.contains(&format!("Current user goal:\n{text}\n"))
                            || message
                                .contains(&format!("Objective:\n{text}\nContinuation contract:"))
                    })
                {
                    continue;
                }
                return Ok(true);
            }
            Ok(false)
        })
    }

    pub(crate) fn canonical_goal_reference(
        &self,
        run_id: &str,
    ) -> Result<Option<CanonicalGoalReference>, StoreError> {
        self.canonical_goal_reference_inner(run_id, false)
    }

    fn canonical_goal_reference_inner(
        &self,
        run_id: &str,
        force: bool,
    ) -> Result<Option<CanonicalGoalReference>, StoreError> {
        self.with_run_lock(run_id, || {
            let state = self
                .get_run_state(run_id)?
                .ok_or_else(|| StoreError::RunNotFound(run_id.to_string()))?;
            let inline_limit = if state
                .continuation
                .as_ref()
                .is_some_and(|continuation| continuation.enabled)
            {
                OBJECTIVE_ARTIFACT_SPILL_CHARS
            } else {
                super::compact_context::MAX_GOAL_CHARS
            };
            let run = state.run;
            if task_goal_sha256(&run.goal) != run.goal_sha256 {
                return Err(StoreError::InvalidPlan(
                    "当前Goal正文与原版本SHA不一致".to_string(),
                ));
            }
            if !force && run.goal.chars().count() <= inline_limit {
                return Ok(None);
            }
            let source = self.shadow.raw_input_history_snapshot(run_id, None)?;
            let task_root = self.shadow.root();
            let state_dir = task_root
                .parent()
                .ok_or_else(|| StoreError::InvalidPlan("原Goal缺产品data-root".to_string()))?;
            let turn = format!("goal-{}-r{}", source.journal_identity, run.goal_revision);
            let artifact = crate::prepared_turn::materialize_recorded_user_text(
                &run.goal,
                &state_dir.join("artifacts").join("user-input"),
                &run.conversation_id,
                &turn,
            )
            .map_err(|error| StoreError::InvalidPlan(format!("当前Goal全文物化失败：{error}")))?;
            if artifact.sha256.as_deref() != Some(run.goal_sha256.as_str()) {
                return Err(StoreError::InvalidPlan(
                    "当前Goal物化SHA未保持原Goal身份".to_string(),
                ));
            }
            Ok(Some(CanonicalGoalReference {
                run_id: run.run_id,
                journal_identity: source.journal_identity,
                goal_revision: run.goal_revision,
                goal_sha256: run.goal_sha256,
                artifact,
            }))
        })
    }

    pub(crate) fn qualify_canonical_goal_reference(
        &self,
        run_id: &str,
        advertised: &CanonicalGoalReference,
    ) -> Result<(), StoreError> {
        let expected = self
            .canonical_goal_reference_inner(run_id, true)?
            .ok_or_else(|| StoreError::InvalidPlan("当前Goal不再对应旧长Goal引用".to_string()))?;
        if serde_json::to_value(advertised)? != serde_json::to_value(expected)? {
            return Err(StoreError::InvalidPlan(
                "长Goal引用的Run、代际、revision或SHA已失效".to_string(),
            ));
        }
        Ok(())
    }

    /// Replace the sole authoritative Goal after an explicit local-user action.
    ///
    /// The event append is the transaction: its fold updates the Goal and keeps
    /// continuation deferred until a new Plan revision binds the new Goal.
    pub fn update_run_goal(
        &self,
        run_id: &str,
        expected_goal_revision: u64,
        new_goal: &str,
        reason: &str,
        actor_source: RunGoalActorSource,
    ) -> Result<TaskRun, StoreError> {
        let actor_user_id = crate::infra::load_or_create_cache_user_id();
        self.with_run_lock(run_id, || {
            if new_goal.trim().is_empty() {
                return Err(StoreError::GoalUpdateRejected {
                    run_id: run_id.to_string(),
                    reason: "new goal must not be empty".to_string(),
                });
            }
            if reason.trim().is_empty() {
                return Err(StoreError::GoalUpdateRejected {
                    run_id: run_id.to_string(),
                    reason: "update reason must not be empty".to_string(),
                });
            }
            if actor_user_id.trim().is_empty() {
                return Err(StoreError::GoalUpdateRejected {
                    run_id: run_id.to_string(),
                    reason: "local user identity is unavailable".to_string(),
                });
            }

            let run = self
                .get_run(run_id)?
                .ok_or_else(|| StoreError::RunNotFound(run_id.to_string()))?;
            if run.goal_revision != expected_goal_revision {
                return Err(StoreError::GoalConflict {
                    run_id: run_id.to_string(),
                    expected: expected_goal_revision,
                    current: run.goal_revision,
                });
            }
            if run.status != TaskRunStatus::Paused {
                return Err(StoreError::GoalUpdateRejected {
                    run_id: run_id.to_string(),
                    reason: format!(
                        "run must be paused, current status is {}",
                        run.status.as_str()
                    ),
                });
            }
            if self.is_run_active(run_id) {
                return Err(StoreError::GoalUpdateRejected {
                    run_id: run_id.to_string(),
                    reason: "run still has an active driver".to_string(),
                });
            }

            let new_goal_sha256 = task_goal_sha256(new_goal);
            if new_goal_sha256 == run.goal_sha256 {
                return Err(StoreError::GoalUpdateRejected {
                    run_id: run_id.to_string(),
                    reason: "new goal is unchanged".to_string(),
                });
            }
            let new_goal_revision =
                run.goal_revision
                    .checked_add(1)
                    .ok_or_else(|| StoreError::GoalUpdateRejected {
                        run_id: run_id.to_string(),
                        reason: "goal revision overflow".to_string(),
                    })?;

            if self
                .get_run_state(run_id)?
                .and_then(|state| state.continuation)
                .and_then(|state| state.active_turn)
                .is_some()
            {
                return Err(StoreError::GoalUpdateRejected {
                    run_id: run_id.to_string(),
                    reason: "run still has an active RunTurn".to_string(),
                });
            }
            if !self.active_invocations_settled(run_id)? {
                return Err(StoreError::GoalUpdateRejected {
                    run_id: run_id.to_string(),
                    reason: "run still has an active Subagent attempt".to_string(),
                });
            }
            if self
                .list_background_cells(run_id)?
                .iter()
                .any(BackgroundCellState::is_active)
            {
                return Err(StoreError::GoalUpdateRejected {
                    run_id: run_id.to_string(),
                    reason: "run still has an active command cell".to_string(),
                });
            }

            let updated_at = Utc::now();
            let events=vec![RuntimeJournalEvent::for_append(run_id,None,RuntimeEventKind::RunGoalUpdated,serde_json::json!({"new_goal":new_goal,"new_goal_revision":new_goal_revision,"new_goal_sha256":new_goal_sha256,"reason":reason,"actor_source":actor_source,"actor_user_id":actor_user_id,"updated_at":updated_at,"continuation_deferred_reason":"Goal changed; review the current work arrangement before continuing"}))];
            self.commit_runtime_events(run_id, events)?;
            self.spill_objective_artifact_if_bounded(
                run_id,
                new_goal_revision,
                &new_goal_sha256,
                new_goal,
            );
            self.get_run(run_id)?
                .ok_or_else(|| StoreError::RunNotFound(run_id.to_string()))
        })
    }

    /// Bind user-uploaded attachments to a run so plan-level subagents see the
    /// same images/files as the main agent.
    ///
    /// Follows the event-sourcing pattern: append a `RunAttachmentsUpdated`
    /// event then rewrite plan.json so subsequent `get_run` reads reflect it.
    pub fn set_run_attachments(
        &self,
        run_id: &str,
        attachments: &[crate::attachments::AttachmentRef],
    ) -> Result<(), StoreError> {
        self.with_run_lock(run_id, || {
            // Validate the run exists (mirrors set_task_status / transition_run).
            self.get_run(run_id)?
                .ok_or(StoreError::RunNotFound(run_id.to_string()))?;
            self.commit_runtime_event(RuntimeJournalEvent::for_append(
                run_id,
                None,
                RuntimeEventKind::RunAttachmentsUpdated,
                serde_json::json!({ "attachments": attachments }),
            ))?;
            Ok(())
        })
    }

    /// Serialize a run transition and durably append `RunStatusChanged`.
    /// Projection refresh is self-healing, not I/O failure-atomic with append.
    /// Rejects illegal transitions (see [`TaskRunStatus::can_transition_to`]).
    pub fn transition_run(&self, run_id: &str, next: TaskRunStatus) -> Result<TaskRun, StoreError> {
        // F3-3/F3-4: 串行化"读→验证→写", 防并发 transition 丢更新 + 崩溃中态。
        // 用 closure 包裹临界区 (见 with_run_lock 说明)。
        self.with_run_lock(run_id, || {
            if next == TaskRunStatus::Interrupted {
                return Err(StoreError::InvalidPlan(
                    "Interrupted is reserved for boot recovery after owner-epoch validation".into(),
                ));
            }
            // U1c phase-0/0bc step-2: file is the read/write authority. Read the
            // current run from the file to validate the transition, then append the
            // status-changed event + rewrite plan.json. No SQL write.
            let run = self
                .get_run(run_id)?
                .ok_or(StoreError::RunNotFound(run_id.to_string()))?;
            let current = run.status;
            if next == TaskRunStatus::Completed && !self.can_complete_run_from_actual_result(run_id)? {
                return Err(StoreError::InvalidPlan(
                    "run completion requires its successful direct result and settled physical work".into(),
                ));
            }
            if !current.can_transition_to(next) {
                return Err(StoreError::IllegalTransition {
                    run_id: run_id.to_string(),
                    from: current.as_str().to_string(),
                    to: next.as_str().to_string(),
                });
            }
            let now = Utc::now();
            let mut events = vec![RuntimeJournalEvent::for_append(
                run_id,
                None,
                RuntimeEventKind::RunStatusChanged,
                serde_json::json!({ "from": current.as_str(), "to": next.as_str() }),
            )];
            if next == TaskRunStatus::Cancelled {
                events.push(RuntimeJournalEvent::for_append(
                    run_id,
                    None,
                    RuntimeEventKind::RunCancelled,
                    serde_json::json!({}),
                ));
            }
            self.commit_runtime_events(run_id, events)?;
            let mut run = run;
            run.status = next;
            run.updated_at = now;
            Ok(run)
        })
    }

    fn can_complete_run_from_actual_result(&self, run_id: &str) -> Result<bool, StoreError> {
        let Some(state) = self.get_run_state(run_id)? else {
            return Ok(false);
        };
        let Some(result) = self.direct_run_result(run_id)? else {
            return Ok(false);
        };
        let current_turn = state
            .continuation
            .as_ref()
            .and_then(|continuation| continuation.last_turn.as_ref());
        let matches_turn = result.run_id == run_id
            && result.status == RunTurnStatus::Ended
            && current_turn.is_some_and(|turn| {
                turn.turn_id == result.turn_id && turn.status == RunTurnStatus::Ended
            });
        let has_answer = state.execution_profile.is_conversation_turn()
            || result
                .final_answer
                .as_deref()
                .is_some_and(|answer| !answer.trim().is_empty());
        Ok(matches_turn
            && has_answer
            && state
                .continuation
                .as_ref()
                .is_none_or(|continuation| continuation.active_turn.is_none())
            && self.active_invocations_settled(run_id)?
            && self.active_tool_boundaries(run_id)?.is_empty()
            && !self
                .list_background_cells(run_id)?
                .iter()
                .any(BackgroundCellState::is_active)
            && self.list_recovery_blockers(run_id)?.is_empty())
    }

    /// Persist and verify a terminal TaskRun status before execution receipts
    /// may be released. Existing completed/cancelled truth wins over a late
    /// driver failure.
    pub(crate) fn finalize_run(
        &self,
        run_id: &str,
        target: TaskRunStatus,
        note: Option<&str>,
    ) -> Result<TaskRun, StoreError> {
        self.finalize_run_evidence(run_id, target, note)
            .map(|(run, _settlement)| run)
    }

    /// Finalize a terminal run and classify the attempted transition.
    ///
    /// Success (`Completed`) evidence is only accepted from a running run.
    /// Once cancellation or pause has settled, late success is rejected with
    /// [`SuccessEvidenceSettlement::Late`] and the durable status is preserved;
    /// re-delivering an already committed terminal status is a
    /// [`SuccessEvidenceSettlement::Duplicate`] no-op.
    pub(crate) fn finalize_run_evidence(
        &self,
        run_id: &str,
        target: TaskRunStatus,
        note: Option<&str>,
    ) -> Result<(TaskRun, SuccessEvidenceSettlement), StoreError> {
        self.with_run_lock(run_id, || {
            self.finalize_run_with_note_source_locked(run_id, target, None, note)
        })
    }

    fn finalize_run_with_note_source_locked(
        &self,
        run_id: &str,
        target: TaskRunStatus,
        note_execution_id: Option<&str>,
        note: Option<&str>,
    ) -> Result<(TaskRun, SuccessEvidenceSettlement), StoreError> {
        if target == TaskRunStatus::Interrupted {
            return Err(StoreError::InvalidPlan(
                "Interrupted is reserved for boot recovery after owner-epoch validation".into(),
            ));
        }
        if !matches!(
            target,
            TaskRunStatus::Completed | TaskRunStatus::Failed | TaskRunStatus::Cancelled
        ) {
            return Err(StoreError::InvalidPlan(format!(
                "finalize_run requires a terminal status, got {}",
                target.as_str()
            )));
        }
        let current = self
            .get_run(run_id)?
            .ok_or_else(|| StoreError::RunNotFound(run_id.to_string()))?;
        let mut events = Vec::new();
        if let Some(note) = note {
            events.push(RuntimeJournalEvent::for_append(
                run_id,
                note_execution_id,
                RuntimeEventKind::Note,
                serde_json::json!({ "message": note }),
            ));
        }
        if current.status == target {
            if !events.is_empty() {
                self.commit_runtime_events(run_id, events)?;
            }
            return Ok((current, SuccessEvidenceSettlement::Duplicate));
        }
        if matches!(
            current.status,
            TaskRunStatus::Completed | TaskRunStatus::Cancelled | TaskRunStatus::Interrupted
        ) {
            if !events.is_empty() {
                self.commit_runtime_events(run_id, events)?;
            }
            let winner = current.status;
            return Ok((
                current,
                SuccessEvidenceSettlement::Late(LateSuccessEvidence::RunTerminal {
                    run_status: winner,
                }),
            ));
        }
        // Cancellation and pause settle before late evidence. A `Completed`
        // request must therefore start from `Running`; a paused run is only
        // restartable through an explicit resume, never through executor
        // success evidence that raced the interruption.
        if target == TaskRunStatus::Completed {
            if !self.can_complete_run_from_actual_result(run_id)? {
                return Err(StoreError::InvalidPlan(
                    "late completion has no successful direct result or has unsettled physical work".into(),
                ));
            }
            let settlement = classify_run_completion(current.status);
            if !settlement.is_committed() {
                if !events.is_empty() {
                    self.commit_runtime_events(run_id, events)?;
                }
                return Ok((current, settlement));
            }
        }
        let mut from = current.status;
        if target != TaskRunStatus::Cancelled && from != TaskRunStatus::Running {
            if !from.can_transition_to(TaskRunStatus::Running) {
                return Err(StoreError::IllegalTransition {
                    run_id: run_id.to_string(),
                    from: from.as_str().to_string(),
                    to: TaskRunStatus::Running.as_str().to_string(),
                });
            }
            events.push(RuntimeJournalEvent::for_append(
                run_id,
                None,
                RuntimeEventKind::RunStatusChanged,
                serde_json::json!({
                    "from": from.as_str(),
                    "to": TaskRunStatus::Running.as_str(),
                }),
            ));
            from = TaskRunStatus::Running;
        }
        if !from.can_transition_to(target) {
            return Err(StoreError::IllegalTransition {
                run_id: run_id.to_string(),
                from: from.as_str().to_string(),
                to: target.as_str().to_string(),
            });
        }
        events.push(RuntimeJournalEvent::for_append(
            run_id,
            None,
            RuntimeEventKind::RunStatusChanged,
            serde_json::json!({ "from": from.as_str(), "to": target.as_str() }),
        ));
        if target == TaskRunStatus::Cancelled {
            events.push(RuntimeJournalEvent::for_append(
                run_id,
                None,
                RuntimeEventKind::RunCancelled,
                serde_json::json!({}),
            ));
        }
        self.commit_runtime_events(run_id, events)?;

        let settled = self
            .get_run(run_id)?
            .ok_or_else(|| StoreError::RunNotFound(run_id.to_string()))?;
        if settled.status != target {
            return Err(StoreError::InvalidPlan(format!(
                "run {run_id} terminal write was not durable: expected {}, read back {}",
                target.as_str(),
                settled.status.as_str()
            )));
        }
        Ok((settled, SuccessEvidenceSettlement::Committed))
    }

    /// Resume a paused run: `Paused → Running`.
    ///
    /// Test-only convenience for state-machine fixtures. Production callers
    /// must carry a journal-bound [`TaskRunResumeIdentity`].
    #[cfg(test)]
    pub fn resume_task_run(&self, run_id: &str) -> Result<TaskRun, StoreError> {
        self.with_run_lock(run_id, || {
            let mut run = self.validate_resume_locked(run_id, None)?;
            self.append_resume_events(run_id, &run, true)?;
            run.status = TaskRunStatus::Running;
            run.updated_at = Utc::now();
            Ok(run)
        })
    }

    /// Resume one exact paused TaskRun epoch without claiming a continuation
    /// turn. Direct Run executors use this path; long-horizon chat
    /// uses [`Self::resume_and_claim_run_turn_expected`].
    pub fn resume_task_run_expected(
        &self,
        expected: &TaskRunResumeIdentity,
    ) -> Result<TaskRun, StoreError> {
        self.resume_task_run_expected_input(expected, None)
    }

    pub(crate) fn resume_task_run_expected_with_input(
        &self,
        expected: &TaskRunResumeIdentity,
        turn_id: &str,
        input: &RunInputSnapshot,
    ) -> Result<TaskRun, StoreError> {
        self.resume_task_run_expected_input(expected, Some((turn_id, input)))
    }

    fn resume_task_run_expected_input(
        &self,
        expected: &TaskRunResumeIdentity,
        input: Option<(&str, &RunInputSnapshot)>,
    ) -> Result<TaskRun, StoreError> {
        let run_id = expected.run_id.as_str();
        self.with_run_lock(run_id, || {
            let mut run = self.validate_resume_locked(run_id, Some(expected))?;
            if let Some((turn_id,input))=input {
                let mut events=self.prepare_resume_events(run_id,&run,true)?;
                if let Some(accepted)=self.prepare_input_acceptance_locked(run_id,turn_id,input)? {events.insert(0,accepted);}
                self.commit_input_resume_events_locked(run_id,events)?;
                run.status=TaskRunStatus::Running;run.updated_at=Utc::now();
                return Ok(run);
            }
            if let Err(error) = self.append_resume_events(run_id, &run, true) {
                let reconciled = self.get_run_state(run_id).map_err(|reconcile_error| {
                    StoreError::ResumeOutcomeUnknown {
                        run_id: run_id.to_string(),
                        details: format!(
                            "resume failed and journal reconciliation also failed: {error}; {reconcile_error}"
                        ),
                    }
                })?;
                match reconciled {
                    Some(snapshot)
                        if snapshot.run.status == TaskRunStatus::Running
                            && snapshot.journal_sequence > expected.journal_sequence =>
                    {
                        return Ok(snapshot.run);
                    }
                    Some(snapshot) if expected.validate_resumable(&snapshot).is_ok() => {
                        return Err(error);
                    }
                    Some(snapshot) => {
                        return Err(StoreError::ResumeOutcomeUnknown {
                            run_id: run_id.to_string(),
                            details: format!(
                                "resume could not be reconciled safely after {error}; current status is {} at journal sequence {}",
                                snapshot.run.status.as_str(),
                                snapshot.journal_sequence
                            ),
                        });
                    }
                    None => {
                        return Err(StoreError::ResumeOutcomeUnknown {
                            run_id: run_id.to_string(),
                            details: format!(
                                "resume could not be reconciled after {error}; TaskRun disappeared"
                            ),
                        });
                    }
                }
            }
            run.status = TaskRunStatus::Running;
            run.updated_at = Utc::now();
            Ok(run)
        })
    }

    fn validate_resume_locked(
        &self,
        run_id: &str,
        expected: Option<&TaskRunResumeIdentity>,
    ) -> Result<TaskRun, StoreError> {
        // Direct store callers keep the same physical-owner fence as driver admission.
        self.require_physical_owner_settled_locked(run_id)?;
        let blockers = self.list_recovery_blockers(run_id)?;
        if !blockers.is_empty() {
            let details = blockers
                .iter()
                .map(|blocker| {
                    format!(
                        "{}: {}",
                        blocker
                            .execution_id
                            .as_deref()
                            .unwrap_or("unknown-execution"),
                        blocker.reason
                    )
                })
                .collect::<Vec<_>>()
                .join("; ");
            return Err(StoreError::RecoveryBlocked {
                run_id: run_id.to_string(),
                details,
            });
        }
        let snapshot = self
            .get_run_state(run_id)?
            .ok_or_else(|| StoreError::RunNotFound(run_id.to_string()))?;
        self.validate_project_binding(snapshot.project_binding.as_ref())?;
        let run = snapshot.run.clone();
        if let Some(expected) = expected
            && let Err(error) = expected.validate_resumable(&snapshot)
        {
            // Audit allowlist: exact resume inspects only its post-capture
            // suffix. Execution-path Notes are diagnostic and can be
            // published just after driver idle; every other fact remains
            // identity-changing and is rejected.
            let after_sequence = i64::try_from(expected.journal_sequence).map_err(|_| {
                StoreError::InvalidPlan("TaskRuntime sequence exceeds EKO cursor".to_string())
            })?;
            let suffix = self.list_events(run_id, after_sequence)?;
            let diagnostic_only = !suffix.is_empty()
                && suffix.iter().all(|event| {
                    event.event_type == RuntimeEventKind::Note
                        && event
                            .payload
                            .get("kind")
                            .and_then(serde_json::Value::as_str)
                            == Some("execution_path")
                });
            if diagnostic_only {
                let mut semantic_snapshot = snapshot.clone();
                semantic_snapshot.journal_sequence = expected.journal_sequence;
                expected
                    .validate_resumable(&semantic_snapshot)
                    .map_err(StoreError::InvalidPlan)?;
            } else {
                let latest = suffix
                    .last()
                    .map(|event| format!("{} at sequence {}", event.event_type.as_str(), event.seq))
                    .unwrap_or_else(|| "unavailable".to_string());
                return Err(StoreError::InvalidPlan(format!(
                    "{error}; latest event after queued identity: {latest}"
                )));
            }
        }
        if let Some(continuation) = snapshot.continuation {
            if continuation.active_turn.is_some() {
                return Err(StoreError::InvalidPlan(format!(
                    "run {run_id} still has an active RunTurn; wait for exact driver settlement before resume"
                )));
            }
            if continuation
                .token_budget
                .is_some_and(|budget| continuation.tokens_used >= budget)
            {
                return Err(StoreError::InvalidPlan(format!(
                    "run {run_id} exhausted its continuation token budget"
                )));
            }
            if continuation
                .time_budget_seconds
                .is_some_and(|budget| continuation.time_used_seconds >= budget)
            {
                return Err(StoreError::InvalidPlan(format!(
                    "run {run_id} exhausted its continuation time budget"
                )));
            }
        }
        if !run.status.can_transition_to(TaskRunStatus::Running) {
            return Err(StoreError::IllegalTransition {
                run_id: run_id.to_string(),
                from: run.status.as_str().to_string(),
                to: TaskRunStatus::Running.as_str().to_string(),
            });
        }
        Ok(run)
    }

    fn append_resume_events(
        &self,
        run_id: &str,
        run: &TaskRun,
        reset_provider_retry: bool,
    ) -> Result<(), StoreError> {
        let events = self.prepare_resume_events(run_id, run, reset_provider_retry)?;
        self.commit_runtime_events(run_id, events)
    }

    fn prepare_resume_events(
        &self,
        run_id: &str,
        run: &TaskRun,
        reset_provider_retry: bool,
    ) -> Result<Vec<RuntimeJournalEvent>, StoreError> {
        let mut events = Vec::new();
        events.extend([
            RuntimeJournalEvent::for_append(
                run_id,
                None,
                RuntimeEventKind::RunStatusChanged,
                serde_json::json!({
                    "from": run.status.as_str(),
                    "to": TaskRunStatus::Running.as_str(),
                }),
            ),
            RuntimeJournalEvent::for_append(
                run_id,
                None,
                RuntimeEventKind::RunPauseReasonChanged,
                serde_json::json!({ "reason": serde_json::Value::Null }),
            ),
            RuntimeJournalEvent::for_append(
                run_id,
                None,
                RuntimeEventKind::RunContinuationResumed,
                serde_json::json!({
                    "deferred": false,
                    "reset_blocker_audit": true,
                    "reset_provider_retry": reset_provider_retry,
                }),
            ),
        ]);
        Ok(events)
    }

    /// Atomically mark a running run completed only when the latest committed
    /// revision is quiescent. A concurrent plan patch wins the same run lock
    /// and makes this return `false`, causing the executor to drain again.
    pub(crate) fn active_invocations_settled(&self, run_id: &str) -> Result<bool, StoreError> {
        let mut after = None;
        loop {
            let page = super::agent_invocation_store::AgentInvocationStore::read_parent_page(
                self,
                run_id,
                after.as_deref(),
                128,
            )
            .map_err(|error| StoreError::InvalidPlan(error.to_string()))?;
            if page.items.iter().any(|call| {
                call.invocation.status
                    != super::agent_invocation_store::AgentInvocationStatus::Settled
            }) {
                return Ok(false);
            }
            match page.next_after_id {
                Some(next) => after = Some(next),
                None => return Ok(true),
            }
        }
    }

    pub fn work_arrangement_page(
        &self,
        run_id: &str,
        after_id: Option<&str>,
        limit: u32,
    ) -> Result<super::work_arrangement::WorkTodoPage, StoreError> {
        super::work_arrangement::WorkArrangementStore::read_page(self, run_id, after_id, limit)
            .map_err(|error| StoreError::InvalidPlan(error.to_string()))
    }
    pub fn agent_invocation_page(
        &self,
        run_id: &str,
        after_id: Option<&str>,
        limit: u32,
    ) -> Result<super::agent_invocation_store::AgentInvocationPage, StoreError> {
        super::agent_invocation_store::AgentInvocationStore::read_parent_page(
            self, run_id, after_id, limit,
        )
        .map_err(|error| StoreError::InvalidPlan(error.to_string()))
    }

    pub fn complete_run_if_quiescent(&self, run_id: &str) -> Result<bool, StoreError> {
        self.with_run_lock(run_id, || {
            let run = self
                .get_run(run_id)?
                .ok_or_else(|| StoreError::RunNotFound(run_id.to_string()))?;
            if run.status == TaskRunStatus::Completed {
                return self.can_complete_run_from_actual_result(run_id);
            }
            if run.status != TaskRunStatus::Running {
                return Ok(false);
            }
            if !self.can_complete_run_from_actual_result(run_id)? {
                return Ok(false);
            }
            self.commit_runtime_event(RuntimeJournalEvent::for_append(
                run_id,
                None,
                RuntimeEventKind::RunStatusChanged,
                serde_json::json!({
                    "from": TaskRunStatus::Running.as_str(),
                    "to": TaskRunStatus::Completed.as_str(),
                    "settlement": "direct_result",
                }),
            ))?;
            Ok(true)
        })
    }

    // ── Task-level cancellation ────────────────────────────────────────────
    // These in-memory tokens let runtime control actions stop one Subagent
    // promptly without changing the immutable task specification.

    /// Register the active driver token and automatically restore/remove it
    /// when the returned guard is dropped.
    pub fn register_run_cancellation(
        self: &std::sync::Arc<Self>,
        run_id: &str,
        token: echo_agent::agent::CancellationToken,
    ) -> Result<RunCancellationRegistration, StoreError> {
        self.register_run_cancellation_internal(run_id, token)
    }

    fn register_run_cancellation_internal(
        self: &std::sync::Arc<Self>,
        run_id: &str,
        token: echo_agent::agent::CancellationToken,
    ) -> Result<RunCancellationRegistration, StoreError> {
        let registration_id = self
            .next_run_cancel_registration
            .try_update(
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
                |current| current.checked_add(1),
            )
            .map(|previous| previous.saturating_add(1))
            .map_err(|_| {
                StoreError::InvalidPlan(
                    "TaskRun cancellation registration capacity exhausted".to_string(),
                )
            })?;
        self.run_cancel_tokens
            .lock()
            .map_err(|_| StoreError::LockPoisoned)?
            .entry(run_id.to_string())
            .or_default()
            .push((registration_id, token));
        Ok(RunCancellationRegistration {
            store: std::sync::Arc::downgrade(self),
            run_id: run_id.to_string(),
            registration_id,
        })
    }

    /// Whether this store handle currently owns a live driver for `run_id`.
    /// Persisted `Running` alone is insufficient because a killed/restarted
    /// process can leave that status behind; cleanup uses this in-memory fact
    /// to avoid touching a worktree that an active run still owns.
    pub fn is_run_active(&self, run_id: &str) -> bool {
        self.run_cancel_tokens
            .lock()
            .map(|map| map.contains_key(run_id))
            .unwrap_or(false)
    }

    /// Protect an original in-process owner from orphan recovery through a
    /// second Store handle. A same-epoch unacknowledged intent remains a fence,
    /// including uncertain settlement; this is not a heartbeat/waiter registry.
    pub(crate) fn has_current_process_unsettled_owner(
        &self,
        run_id: &str,
    ) -> Result<bool, StoreError> {
        let state = self
            .get_run_state(run_id)?
            .ok_or_else(|| StoreError::RunNotFound(run_id.to_string()))?;
        let epoch = self.shadow.owner_process_epoch()?;
        uuid::Uuid::parse_str(epoch).map_err(|_| StoreError::RecoveryBlocked {
            run_id: run_id.to_string(),
            details: "current physical owner process epoch is unavailable".into(),
        })?;
        if let Some(error) = state.event_index.physical_owner_intent_error {
            return Err(StoreError::RecoveryBlocked {
                run_id: run_id.to_string(),
                details: error,
            });
        }
        let mut same_process = false;
        for intent in state.event_index.physical_owner_intents {
            if intent.run_id != run_id
                || intent.workspace_id != state.run.workspace_id
                || intent.owner_id.trim().is_empty()
            {
                return Err(StoreError::RecoveryBlocked {
                    run_id: run_id.to_string(),
                    details: "physical owner intent belongs to another run/workspace".into(),
                });
            }
            let original_epoch =
                intent
                    .process_epoch
                    .as_deref()
                    .ok_or_else(|| StoreError::RecoveryBlocked {
                        run_id: run_id.to_string(),
                        details: "original physical owner process epoch is unavailable".into(),
                    })?;
            uuid::Uuid::parse_str(original_epoch).map_err(|_| StoreError::RecoveryBlocked {
                run_id: run_id.to_string(),
                details: "original physical owner process epoch is invalid".into(),
            })?;
            same_process |= original_epoch == epoch;
        }
        let local = self
            .run_cancel_tokens
            .lock()
            .map_err(|_| StoreError::LockPoisoned)?
            .contains_key(run_id);
        Ok(local || same_process)
    }

    /// Wait until no live driver owns this run. The notification is armed
    /// before the state check so a release between the two cannot be missed.
    pub async fn wait_for_run_driver_idle(&self, run_id: &str) {
        loop {
            let released = self.run_driver_idle.notified();
            if !self.is_run_active(run_id) {
                return;
            }
            released.await;
        }
    }

    fn active_run_cancel_tokens(&self, run_id: &str) -> Vec<echo_agent::agent::CancellationToken> {
        self.run_cancel_tokens
            .lock()
            .ok()
            .and_then(|map| map.get(run_id).cloned())
            .map(|entries| entries.into_iter().map(|(_, token)| token).collect())
            .unwrap_or_default()
    }

    pub fn request_cancel(&self, run_id: &str) -> Result<bool, StoreError> {
        self.with_run_lock(run_id, || self.request_cancel_locked(run_id))
    }

    pub(crate) fn request_cancel_for_conversation(
        &self,
        run_id: &str,
        workspace_id: &str,
        conversation_id: &str,
    ) -> Result<bool, StoreError> {
        self.with_run_lock(run_id, || {
            self.get_run_for_conversation(run_id, workspace_id, conversation_id)?
                .ok_or_else(|| StoreError::RunNotFound(run_id.to_owned()))?;
            self.request_cancel_locked(run_id)
        })
    }

    fn request_cancel_locked(&self, run_id: &str) -> Result<bool, StoreError> {
        let continuation_cut = super::continuation::capture_generation_cut(self, run_id);
        let tokens = self.active_run_cancel_tokens(run_id);
        let unresolved = self.unresolved_physical_owner_intents(run_id)?;
        if !tokens.is_empty() || !unresolved.is_empty() {
            // The canonical same-claim request is durable before the live
            // token signal. It does not clear a claim or publish Cancelled.
            for token in &tokens {
                token.cancel();
            }
            self.stop_owned_command_cells(run_id)?;
            if tokens.is_empty() {
                return Err(StoreError::RecoveryBlocked {
                    run_id: run_id.to_string(),
                    details: "cancellation requested but original physical owner remains unknown"
                        .to_string(),
                });
            }
            return Ok(true);
        }
        let Some(run) = self.get_run(run_id)? else {
            return Ok(false);
        };
        match run.status {
            TaskRunStatus::Pending
            | TaskRunStatus::Running
            | TaskRunStatus::Paused
            | TaskRunStatus::Failed => {
                self.finalize_run_with_note_source_locked(
                    run_id,
                    TaskRunStatus::Cancelled,
                    None,
                    Some("cancelled original run"),
                )?;
                super::continuation::clear_launcher_at_cut(self, run_id, continuation_cut);
                self.stop_owned_command_cells(run_id)?;
                Ok(true)
            }
            TaskRunStatus::Cancelled | TaskRunStatus::Completed | TaskRunStatus::Interrupted => {
                Ok(false)
            }
        }
    }

    pub fn request_pause(&self, run_id: &str) -> Result<bool, StoreError> {
        self.request_pause_with_reason(run_id, RunPauseReason::User, None)
    }

    /// Pause an active driver while persisting the structured reason in the
    /// same durable transition event. Background command cells intentionally keep
    /// running; explicit cancellation is the only path that stops them.
    pub fn request_pause_with_reason(
        &self,
        run_id: &str,
        reason: RunPauseReason,
        detail: Option<&str>,
    ) -> Result<bool, StoreError> {
        let continuation_cut = super::continuation::capture_generation_cut(self, run_id);
        let tokens = self.active_run_cancel_tokens(run_id);
        let transition = self.with_run_lock(run_id, || {
            let run = self
                .get_run(run_id)?
                .ok_or_else(|| StoreError::RunNotFound(run_id.to_string()))?;
            if run.status != TaskRunStatus::Running {
                return Ok(false);
            }
            self.commit_runtime_events(
                run_id,
                vec![
                    RuntimeJournalEvent::for_append(
                        run_id,
                        None,
                        RuntimeEventKind::RunPauseReasonChanged,
                        serde_json::json!({
                            "reason": reason.as_str(),
                            "detail": detail.map(|text| text.chars().take(600).collect::<String>()),
                        }),
                    ),
                    RuntimeJournalEvent::for_append(
                        run_id,
                        None,
                        RuntimeEventKind::RunStatusChanged,
                        serde_json::json!({
                            "from": TaskRunStatus::Running.as_str(),
                            "to": TaskRunStatus::Paused.as_str(),
                        }),
                    ),
                ],
            )?;
            Ok(true)
        });
        let transitioned = transition?;
        if !transitioned {
            return Ok(false);
        }
        for token in tokens {
            token.cancel();
        }
        super::continuation::clear_launcher_at_cut(self, run_id, continuation_cut);
        Ok(true)
    }

    // ── Task / todo mutations ───────────────────────────────────────────

    fn commit_runtime_event(&self, event: RuntimeJournalEvent) -> Result<(), StoreError> {
        let run_id = event.run_id().to_string();
        self.commit_runtime_events(&run_id, vec![event])
    }

    pub(super) fn commit_runtime_events(
        &self,
        run_id: &str,
        events: Vec<RuntimeJournalEvent>,
    ) -> Result<(), StoreError> {
        let receipt = self.commit_runtime_events_with_receipt(run_id, events)?;
        self.observe_projection_receipt(run_id, &receipt);
        Ok(())
    }

    fn commit_runtime_events_with_receipt(
        &self,
        run_id: &str,
        events: Vec<RuntimeJournalEvent>,
    ) -> Result<ProjectionCommitReceipt, StoreError> {
        let committed = self.shadow.append_event_batch(run_id, events)?;
        let sequence = i64::try_from(committed.apply.last_sequence).map_err(|_| {
            StoreError::InvalidPlan("TaskRuntime sequence exceeds EKO cursor".to_string())
        })?;
        let projection = self.refresh_committed_projection(run_id, sequence);
        Ok(Self::classify_committed_projection(
            sequence,
            committed.apply.journal,
            committed.apply.checkpoint,
            projection,
        ))
    }

    fn observe_projection_receipt(&self, run_id: &str, receipt: &ProjectionCommitReceipt) {
        if let ProjectionCommitReceipt::CommittedProjectionDegraded { seq, detail } = receipt {
            tracing::warn!(
                run_id,
                seq,
                %detail,
                "TaskRuntime event committed; derived projection will self-heal on read"
            );
        }
    }

    fn refresh_committed_projection(
        &self,
        run_id: &str,
        last_committed_seq: i64,
    ) -> ProjectionCommitReceipt {
        match self.shadow.ensure_projections_current(run_id) {
            Ok(()) => ProjectionCommitReceipt::Durable {
                seq: last_committed_seq,
            },
            Err(error) => ProjectionCommitReceipt::CommittedProjectionDegraded {
                seq: last_committed_seq,
                detail: error.to_string(),
            },
        }
    }

    fn classify_committed_projection(
        sequence: i64,
        journal: JournalDurabilityStatus,
        checkpoint: CheckpointApplyStatus,
        projection: ProjectionCommitReceipt,
    ) -> ProjectionCommitReceipt {
        let mut degraded = Vec::new();
        match journal {
            JournalDurabilityStatus::Confirmed => {}
            JournalDurabilityStatus::Unconfirmed => {
                degraded.push("journal durability unconfirmed".to_string());
            }
            JournalDurabilityStatus::Degraded { error } => {
                degraded.push(format!("journal durability degraded: {error}"));
            }
        }
        if let CheckpointApplyStatus::Degraded { error } = checkpoint {
            degraded.push(format!("checkpoint durability degraded: {error}"));
        }
        if let ProjectionCommitReceipt::CommittedProjectionDegraded { detail, .. } = projection {
            degraded.push(format!("projection refresh degraded: {detail}"));
        }
        if degraded.is_empty() {
            ProjectionCommitReceipt::Durable { seq: sequence }
        } else {
            ProjectionCommitReceipt::CommittedProjectionDegraded {
                seq: sequence,
                detail: degraded.join("; "),
            }
        }
    }

    pub fn add_artifact(&self, a: &Artifact) -> Result<(), StoreError> {
        self.with_run_lock(&a.run_id, || {
            // U1c phase-0/0bc step-2: file authority. ArtifactProduced carries the
            // full artifact so FileTaskStore.list_artifacts can derive it. No SQL.
            self.commit_runtime_event(RuntimeJournalEvent::for_append(
                a.run_id.as_str(),
                None,
                RuntimeEventKind::ArtifactProduced,
                serde_json::json!({
                    "artifact_id": a.id,
                    "kind": a.kind.as_str(),
                    "title": a.title,
                    "execution_id": a.execution_id,
                    "path": a.path,
                    "metadata": a.metadata,
                }),
            ))
        })
    }

    // ── Read paths (used by Tauri query commands + recovery) ────────────

    pub fn get_run(&self, run_id: &str) -> Result<Option<TaskRun>, StoreError> {
        // U1c phase-0/0bc step-2: read delegates to the file store (file authority).
        self.file_store()?
            .get_run(run_id)
            .map_err(|e| StoreError::InvalidPlan(format!("current run read: {e}")))
    }

    pub(crate) fn get_run_for_conversation(
        &self,
        run_id: &str,
        workspace_id: &str,
        conversation_id: &str,
    ) -> Result<Option<TaskRun>, StoreError> {
        Ok(self.get_run(run_id)?.filter(|run| {
            run.workspace_id == workspace_id && run.conversation_id == conversation_id
        }))
    }

    /// Read just the `route` column for a given run. Returns `None` when the
    /// run does not exist.
    pub fn get_run_route(&self, run_id: &str) -> Result<Option<String>, StoreError> {
        // U1c phase-0/0bc step-2: delegate to file store, project the route field.
        self.file_store()?
            .get_run(run_id)
            .map_err(|e| StoreError::InvalidPlan(format!("current run read: {e}")))
            .map(|r| r.map(|r| r.route))
    }

    /// Latest run for a conversation (used by GUI to bind a chat to its run).
    pub fn latest_run_for_conversation(
        &self,
        conversation_id: &str,
    ) -> Result<Option<TaskRun>, StoreError> {
        self.file_store()?
            .latest_run_for_conversation(conversation_id)
            .map_err(|e| StoreError::InvalidPlan(format!("current run read: {e}")))
    }

    /// Latest run that belongs in the task UI. Eager conversation runs remain
    /// journaled but stay out of the complex-task projection until they commit
    /// a real plan; orchestrated direct runs remain visible without a plan.
    pub fn latest_task_ui_run_for_conversation(
        &self,
        conversation_id: &str,
    ) -> Result<Option<TaskRun>, StoreError> {
        let runs = self
            .file_store()?
            .list_runs()
            .map_err(|error| StoreError::InvalidPlan(format!("current run read: {error}")))?;
        for run in runs
            .into_iter()
            .filter(|run| run.conversation_id == conversation_id)
        {
            let store = self.file_store()?;
            let Some(snapshot) = store
                .get_run_state(&run.run_id)
                .map_err(|error| StoreError::InvalidPlan(error.to_string()))?
            else {
                continue;
            };
            if store
                .task_ui_visible(&snapshot)
                .map_err(|error| StoreError::InvalidPlan(error.to_string()))?
            {
                return Ok(Some(run));
            }
        }
        Ok(None)
    }

    /// Find an in-progress (Running or Paused) run for a conversation, if any.
    /// Used by the interrupt-detection logic: if a user sends a new message
    /// while a run is still executing, the system should prompt them rather
    /// than silently starting a second run.
    pub fn find_in_progress_run_by_conversation(
        &self,
        conversation_id: &str,
    ) -> Result<Option<TaskRun>, StoreError> {
        self.file_store()?
            .find_in_progress_run_by_conversation(conversation_id)
            .map_err(|e| StoreError::InvalidPlan(format!("current run read: {e}")))
    }

    pub fn list_runs_in(&self, statuses: &[TaskRunStatus]) -> Result<Vec<TaskRun>, StoreError> {
        self.file_store()?
            .list_runs_in(statuses)
            .map_err(|e| StoreError::InvalidPlan(format!("current run read: {e}")))
    }

    /// Finite formal-task inventory; cursor identity is verified on every read.
    pub fn query_task_runs_page(
        &self,
        workspace_generation: &str,
        statuses: &[TaskRunStatus],
        limit: usize,
        continuation: Option<&str>,
    ) -> Result<TaskRunPage, StoreError> {
        self.file_store()?
            .task_run_page(
                &self.active_workspace_id(),
                workspace_generation,
                statuses,
                limit,
                continuation,
            )
            .map_err(|error| StoreError::InvalidPlan(error.to_string()))
    }

    /// A single bounded journal request. A look-ahead record proves whether a
    /// further page exists without fetching the complete tail or losing i64 precision.
    pub fn query_task_event_page(
        &self,
        run_id: &str,
        after_sequence: i64,
        limit: usize,
    ) -> Result<TaskEventPage, StoreError> {
        if after_sequence < 0 || !(1..=256).contains(&limit) {
            return Err(StoreError::InvalidPlan(
                "event page requires a nonnegative sequence and limit 1..256".into(),
            ));
        }
        let snapshot = self
            .get_run_state(run_id)?
            .ok_or_else(|| StoreError::RunNotFound(run_id.to_string()))?;
        let after = u64::try_from(after_sequence)
            .map_err(|error| StoreError::InvalidPlan(error.to_string()))?;
        if after > snapshot.journal_sequence {
            return Err(StoreError::InvalidPlan(
                "event cursor is ahead of this journal; refresh required".into(),
            ));
        }
        let mut events = self.query_events_bounded(
            run_id,
            RuntimeEventQuery::new(after_sequence, limit.saturating_add(1)),
        )?;
        if events.is_empty() && after < snapshot.journal_sequence {
            return Err(StoreError::InvalidPlan(
                "event history is unavailable before its current head; refresh required".into(),
            ));
        }
        let mut expected = after_sequence;
        for event in &events {
            expected = expected
                .checked_add(1)
                .ok_or_else(|| StoreError::InvalidPlan("event sequence overflow".into()))?;
            if event.seq != expected || event.run_id != run_id {
                return Err(StoreError::InvalidPlan(
                    "event history has a gap or belongs to another run; refresh required".into(),
                ));
            }
        }
        let has_more = events.len() > limit;
        events.truncate(limit);
        let next_after_sequence = events.last().map_or(after_sequence, |event| event.seq);
        Ok(TaskEventPage {
            events,
            next_after_sequence,
            has_more,
        })
    }

    pub fn list_runs_for_conversation(
        &self,
        conversation_id: &str,
    ) -> Result<Vec<TaskRun>, StoreError> {
        self.file_store()?
            .runs_in_conversation(&self.active_workspace_id(), conversation_id, None)
            .map_err(|error| StoreError::InvalidPlan(format!("current run read: {error}")))
    }

    /// 调度方传入原触发会话。两条足以判定歧义，读取失败由调用方保留为不可用。
    pub(crate) fn occurrence_candidates(
        &self,
        conversation: &str,
    ) -> Result<Vec<RunSummary>, StoreError> {
        self.file_store()?
            .run_summaries_in_conversation(&self.active_workspace_id(), conversation, Some(2))
            .map_err(|error| StoreError::InvalidPlan(format!("current run read: {error}")))
    }

    fn list_run_summaries_in(
        &self,
        statuses: &[TaskRunStatus],
    ) -> Result<Vec<RunSummary>, StoreError> {
        self.file_store()?
            .list_run_summaries_in(statuses)
            .map_err(|error| StoreError::InvalidPlan(format!("current run read: {error}")))
    }

    /// 聚合删除在请求取消前使用，实际删除前还需在新的读快照里再次核对。
    pub(crate) fn runs_for_conversation_deletion(
        &self,
        conversation_id: &str,
    ) -> Result<Vec<TaskRun>, StoreError> {
        let store = self.file_store()?;
        let scope = self.active_workspace_id();
        if let Some(database) = self.sqlite_database() {
            return super::business_tables::runs_for_conversation_deletion(
                &database,
                &scope,
                conversation_id,
            )
            .map_err(Into::into);
        }
        store
            .runs_in_conversation(&scope, conversation_id, None)
            .map_err(|error| StoreError::InvalidPlan(format!("current run read: {error}")))
    }

    /// Remove every TaskRun owned by one conversation after its drivers have
    /// settled. The outer conversation deletion transaction owns retries; this
    /// primitive owns only TaskRuntime files and process-local projections.
    pub fn remove_conversation(&self, conversation_id: &str) -> Result<(), StoreError> {
        // 保持原代次的操作租约直到所有 Run 删除并完成本地清理。
        let _operation = self.shadow_operation()?;
        let runs = self.runs_for_conversation_deletion(conversation_id)?;
        let active_run_ids = runs
            .iter()
            .filter(|run| self.is_run_active(&run.run_id))
            .map(|run| run.run_id.clone())
            .collect::<Vec<_>>();
        if !active_run_ids.is_empty() {
            return Err(StoreError::ConversationHasActiveRuns {
                conversation_id: conversation_id.to_string(),
                run_ids: active_run_ids,
            });
        }

        let run_ids = runs.into_iter().map(|run| run.run_id).collect::<Vec<_>>();
        for run_id in &run_ids {
            self.stop_owned_command_cells(run_id)?;
        }
        let removal = self.shadow.remove_runs(&run_ids);
        let committed_degraded = matches!(
            &removal,
            Err(super::file_shadow::ShadowError::CommittedDeletionDegraded { .. })
        );
        if removal.is_err() && !committed_degraded {
            return removal.map_err(Into::into);
        }
        for run_id in &run_ids {
            super::continuation::clear_launcher(self, run_id);
            self.plan_locks.remove(run_id);
        }
        if let Ok(mut tokens) = self.run_cancel_tokens.lock() {
            for run_id in &run_ids {
                tokens.remove(run_id);
            }
        }
        removal.map_err(Into::into)
    }

    pub(crate) fn active_tool_boundaries(
        &self,
        run_id: &str,
    ) -> Result<Vec<ActiveToolBoundary>, StoreError> {
        Ok(self
            .get_run_state(run_id)?
            .map(|state| state.event_index.active_tools)
            .unwrap_or_default())
    }

    fn unresolved_physical_owner_intents(
        &self,
        run_id: &str,
    ) -> Result<Vec<PhysicalOwnerIntent>, StoreError> {
        let state = self.get_run_state(run_id)?;
        if let Some(error) = state
            .as_ref()
            .and_then(|state| state.event_index.physical_owner_intent_error.as_ref())
        {
            return Err(StoreError::RecoveryBlocked {
                run_id: run_id.to_string(),
                details: error.clone(),
            });
        }
        Ok(state
            .map(|state| state.event_index.physical_owner_intents)
            .unwrap_or_default())
    }

    fn require_physical_owner_settled(&self, run_id: &str) -> Result<(), StoreError> {
        self.with_run_lock(run_id, || {
            self.require_physical_owner_settled_locked(run_id)
        })
    }

    // Caller owns the original per-run mutex; no recursive acquisition.
    pub(super) fn unsettled_physical_owner_intents_locked(
        &self,
        run_id: &str,
    ) -> Result<Vec<PhysicalOwnerIntent>, StoreError> {
        let mut intents = self.unresolved_physical_owner_intents(run_id)?;
        if self.confirm_run_settled(run_id).is_ok() {
            for intent in intents
                .iter()
                .filter(|intent| intent.physical_terminal_observed)
            {
                self.acknowledge_physical_owner_intent_locked(intent)?;
            }
            intents = self.unresolved_physical_owner_intents(run_id)?;
        }
        Ok(intents)
    }

    fn require_physical_owner_settled_locked(&self, run_id: &str) -> Result<(), StoreError> {
        let intents = self.unsettled_physical_owner_intents_locked(run_id)?;
        if intents.is_empty() {
            return Ok(());
        }
        Err(StoreError::RecoveryBlocked {
            run_id: run_id.to_string(),
            details: format!(
                "physical settlement is not confirmed for owner {}",
                intents
                    .iter()
                    .map(|intent| intent.owner_id.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        })
    }

    fn begin_physical_owner_intent(
        &self,
        intent: &mut PhysicalOwnerIntent,
    ) -> Result<(), StoreError> {
        if intent.run_id.trim().is_empty()
            || intent.owner_id.trim().is_empty()
            || intent.workspace_id.trim().is_empty()
        {
            return Err(StoreError::InvalidPlan(
                "physical owner intent identity is empty".to_string(),
            ));
        }
        // This is the only new-owner journal boundary. Callers cannot omit or
        // supply a foreign epoch, including when retaining an uncertain tool.
        intent.process_epoch = Some(self.shadow.owner_process_epoch()?.to_string());
        self.with_run_lock(&intent.run_id, || {
            self.require_physical_owner_settled_locked(&intent.run_id)?;
            self.commit_runtime_event(RuntimeJournalEvent::for_append(
                &intent.run_id, intent.execution_id.as_deref(), RuntimeEventKind::RecoveryBlocked,
                serde_json::json!({ "physical_owner_intent": intent, "reason": "physical owner settlement is not confirmed" }),
            ))
        })
    }

    fn record_physical_owner_completion(
        &self,
        intent: &PhysicalOwnerIntent,
    ) -> Result<PhysicalOwnerIntent, StoreError> {
        self.with_run_lock(&intent.run_id, || {
            if !self
                .unresolved_physical_owner_intents(&intent.run_id)?
                .iter()
                .any(|current| current == intent)
            {
                return Err(StoreError::RecoveryBlocked {
                    run_id: intent.run_id.clone(),
                    details: "physical receipt identity does not match the retained intent"
                        .to_string(),
                });
            }
            let mut completed = intent.clone();
            completed.physical_terminal_observed = true;
            self.commit_runtime_event(RuntimeJournalEvent::for_append(
                &intent.run_id,
                intent.execution_id.as_deref(),
                RuntimeEventKind::RecoveryBlocked,
                serde_json::json!({"physical_owner_intent":completed}),
            ))?;
            Ok(completed)
        })
    }

    /// Only the existing physical driver completion path calls this. Public
    /// cancel/retry/recovery requests are deliberately not clearing evidence.
    fn acknowledge_physical_owner_intent(
        &self,
        intent: &PhysicalOwnerIntent,
    ) -> Result<(), StoreError> {
        if !intent.physical_terminal_observed {
            return Err(StoreError::RecoveryBlocked {
                run_id: intent.run_id.clone(),
                details: "owner intent has no physical completion receipt".to_string(),
            });
        }
        self.with_run_lock(&intent.run_id, || {
            self.acknowledge_physical_owner_intent_locked(intent)
        })
    }

    fn acknowledge_physical_owner_intent_locked(
        &self,
        intent: &PhysicalOwnerIntent,
    ) -> Result<(), StoreError> {
        if self.validate_physical_owner_completion_locked(intent)? {
            return Ok(());
        }
        self.commit_runtime_event(RuntimeJournalEvent::for_append(
            &intent.run_id,
            intent.execution_id.as_deref(),
            RuntimeEventKind::RecoveryResolved,
            serde_json::json!({ "physical_owner_intent": intent }),
        ))
    }

    // True means an already acknowledged identity on an available canonical
    // source; missing state is never the empty/acknowledged case.
    fn validate_physical_owner_completion_locked(
        &self,
        intent: &PhysicalOwnerIntent,
    ) -> Result<bool, StoreError> {
        if !intent.physical_terminal_observed {
            return Err(StoreError::RecoveryBlocked {
                run_id: intent.run_id.clone(),
                details: "owner intent has no physical completion receipt".to_string(),
            });
        }
        let state =
            self.get_run_state(&intent.run_id)?
                .ok_or_else(|| StoreError::RecoveryBlocked {
                    run_id: intent.run_id.clone(),
                    details:
                        "original owner source is unavailable during physical receipt validation"
                            .to_string(),
                })?;
        if let Some(error) = state.event_index.physical_owner_intent_error {
            return Err(StoreError::RecoveryBlocked {
                run_id: intent.run_id.clone(),
                details: error,
            });
        }
        let pending = state.event_index.physical_owner_intents;
        if pending.is_empty() {
            return Ok(true);
        }
        if !pending.iter().all(|current| current == intent) {
            return Err(StoreError::RecoveryBlocked {
                run_id: intent.run_id.clone(),
                details: "physical completion does not match the original owner intent".to_string(),
            });
        }
        Ok(false)
    }

    /// Close old executions after admitting this database's original producer owner.
    /// Current-process owners keep their physical lifetime. Committed output and
    /// unknown external effects stay readable; no old execution is relaunched.
    pub fn recover_incomplete(&self) -> Result<usize, StoreError> {
        let _operation = self.shadow_operation()?;
        let recovered_calls =
            super::agent_invocation_store::AgentInvocationStore::recover_interrupted_calls(self)
                .map_err(|error| StoreError::InvalidPlan(error.to_string()))?;
        tracing::debug!(recovered_calls, "closed calls whose producer process ended");
        let runs = self.list_run_summaries_in(&[
            TaskRunStatus::Pending,
            TaskRunStatus::Running,
            TaskRunStatus::Paused,
        ])?;
        let mut recovered = 0_usize;
        for run in &runs {
            if self.recover_interrupted_run(run)? {
                recovered = recovered.saturating_add(1);
            }
        }
        let database = self.sqlite_database().ok_or_else(|| {
            StoreError::InvalidPlan("Run recovery requires its SQLite owner".into())
        })?;
        let terminal_runs = super::business_tables::terminal_runs_with_unsettled_owners(
            &database,
            &self.active_workspace_id(),
        )?;
        for run_id in terminal_runs {
            self.with_run_lock(&run_id, || {
                if let Some(events) = self.interrupted_process_owner_events_locked(&run_id)?
                    && !events.is_empty()
                {
                    self.commit_runtime_events(&run_id, events)?;
                }
                Ok(())
            })?;
        }
        Ok(recovered)
    }

    /// Retire an old process admission fence, without fabricating physical EOF.
    fn interrupted_process_owner_events_locked(
        &self,
        run_id: &str,
    ) -> Result<Option<Vec<RuntimeJournalEvent>>, StoreError> {
        let current_epoch = self.shadow.owner_process_epoch()?;
        let intents = self.unresolved_physical_owner_intents(run_id)?;
        if intents.iter().any(|intent| {
            intent
                .process_epoch
                .as_ref()
                .is_some_and(|epoch| uuid::Uuid::parse_str(epoch).is_err())
        }) {
            return Err(StoreError::RecoveryBlocked {
                run_id: run_id.to_string(),
                details: "physical owner intent contains an invalid process epoch".to_string(),
            });
        }
        if intents
            .iter()
            .any(|intent| intent.process_epoch.as_deref() == Some(current_epoch))
        {
            return Ok(None);
        }
        // Only the admitted process stamps this epoch. A missing epoch is a
        // retired older record, never proof that a current tool has ended.
        let events = intents
            .into_iter()
            .filter(|intent| intent.process_epoch.as_deref() != Some(current_epoch))
            .map(|intent| {
                RuntimeJournalEvent::for_append(
                    run_id,
                    intent.execution_id.as_deref(),
                    RuntimeEventKind::RecoveryResolved,
                    serde_json::json!({
                        "physical_owner_intent": intent,
                        "reason": "owner_process_interrupted",
                        "recovery_process_epoch": current_epoch,
                    }),
                )
            })
            .collect();
        Ok(Some(events))
    }

    fn recover_interrupted_run(&self, run: &RunSummary) -> Result<bool, StoreError> {
        self.with_run_lock(&run.run_id, || {
            let state = self.get_run_state(&run.run_id)?
                .ok_or_else(|| StoreError::RunNotFound(run.run_id.clone()))?;
            if self.is_run_active(&run.run_id) {
                return Ok(false);
            }
            let Some(mut events) = self.interrupted_process_owner_events_locked(&run.run_id)? else {
                return Ok(false);
            };
            if self.has_current_process_unsettled_owner(&run.run_id)? {
                return Ok(false);
            }
            let active = state.continuation.as_ref().and_then(|value| value.active_turn.as_ref());
            let cells = state.background_cells.iter().filter(|cell| cell.is_active()).map(|cell| {
                serde_json::json!({
                    "cell_id":cell.cell_id,"name":cell.name,"call_id":cell.call_id,
                    "total_output_bytes":cell.total_output_bytes,"output_truncated":cell.output_truncated,
                    "output_excerpt":cell.output_excerpt,"artifact_path":cell.artifact_path,
                    "artifact_sha256":cell.artifact_sha256,
                })
            }).collect::<Vec<_>>();
            let has_unsettled_activity = active.is_some()
                || !cells.is_empty()
                || !self.active_invocations_settled(&run.run_id)?
                || !state.event_index.active_tools.is_empty()
                || !events.is_empty()
                || !state.event_index.recovery_blockers.is_empty();
            // Preserve an explicit user pause only when no old execution owner
            // or physical obligation remains. Pending means accepted but never
            // started; it is retired too, so boot never replays admission.
            if run.status == TaskRunStatus::Paused && !has_unsettled_activity
            {
                return Ok(false);
            }
            for tool in &state.event_index.active_tools {
                if !tool.replay_safe {
                    events.push(RuntimeJournalEvent::for_append(
                        &run.run_id, tool.execution_id.as_deref(), RuntimeEventKind::RecoveryBlocked,
                        serde_json::json!({"execution_id":tool.execution_id,"call_id":tool.call_id,
                            "tool_name":tool.tool_name,"reason":"process ended before this external tool effect was settled"}),
                    ));
                }
            }
            events.push(RuntimeJournalEvent::for_append(
                &run.run_id, None, RuntimeEventKind::RunStatusChanged,
                serde_json::json!({"from":run.status.as_str(),"to":TaskRunStatus::Interrupted.as_str(),
                    "recovery":{"kind":"boot_recovery","active_turn":active,"cells":cells,
                    "tools":state.event_index.active_tools,"preserve_pause":false}}),
            ));
            #[cfg(test)]
            if self.fail_next_recovery_commit.swap(false, std::sync::atomic::Ordering::SeqCst) {
                return Err(StoreError::InvalidPlan("injected recovery commit failure before original SQL transaction".into()));
            }
            self.commit_runtime_events(&run.run_id, events)?;
            #[cfg(test)]
            if self.fail_next_recovery_projection.swap(false, std::sync::atomic::Ordering::SeqCst) {
                let seq = self.get_run_state(&run.run_id)?.ok_or_else(|| StoreError::RunNotFound(run.run_id.clone()))?.journal_sequence;
                return Err(StoreError::Shadow(ShadowError::CommittedProjectionDegraded {
                    seq: i64::try_from(seq).map_err(|error| StoreError::InvalidPlan(error.to_string()))?,
                    detail:"injected degraded observation after committed recovery".into(),
                }));
            }
            Ok(true)
        })
    }

    pub fn list_events(
        &self,
        run_id: &str,
        since_seq: i64,
    ) -> Result<Vec<RuntimeTaskEvent>, StoreError> {
        self.file_store()?
            .list_events(run_id, since_seq)
            .map_err(|e| StoreError::InvalidPlan(format!("current run read: {e}")))
    }

    /// Execute a bounded event query at the journal boundary. Filtering is
    /// applied while scanning fixed-size pages, so unrelated events cannot
    /// consume the caller's result limit and the complete suffix is never
    /// materialized as an intermediate vector.
    pub fn query_events_bounded(
        &self,
        run_id: &str,
        query: RuntimeEventQuery,
    ) -> Result<Vec<RuntimeTaskEvent>, StoreError> {
        const SCAN_PAGE_SIZE: usize = 256;

        if query.limit == 0 {
            return Ok(Vec::new());
        }
        let store = self.file_store()?;
        let mut after_sequence = query.after_sequence;
        let mut matched = Vec::with_capacity(query.limit.min(SCAN_PAGE_SIZE));
        loop {
            let events = store
                .list_events_bounded(run_id, after_sequence, SCAN_PAGE_SIZE)
                .map_err(|error| StoreError::InvalidPlan(format!("current run read: {error}")))?;
            let event_count = events.len();
            if event_count == 0 {
                break;
            }
            for event in events {
                after_sequence = event.seq;
                let execution_matches = query
                    .execution_id
                    .as_deref()
                    .is_none_or(|execution_id| event.step_id.as_deref() == Some(execution_id));
                let type_matches =
                    query.event_types.is_empty() || query.event_types.contains(&event.event_type);
                if execution_matches && type_matches {
                    matched.push(event);
                    if matched.len() >= query.limit {
                        return Ok(matched);
                    }
                }
            }
            if event_count < SCAN_PAGE_SIZE {
                break;
            }
        }
        Ok(matched)
    }

    /// Read the deterministic checkpoint-backed run-state projection.
    pub fn get_run_state(&self, run_id: &str) -> Result<Option<RunStateSnapshot>, StoreError> {
        self.file_store()?
            .get_run_state(run_id)
            .map_err(|error| StoreError::InvalidPlan(format!("current run read: {error}")))
    }

    /// Configure long-horizon execution without introducing a second Goal store.
    pub fn configure_run_continuation(
        &self,
        run_id: &str,
        enabled: bool,
        _auto_resume_after_restart: bool,
        token_budget: Option<u64>,
        time_budget_seconds: Option<u64>,
    ) -> Result<RunContinuationState, StoreError> {
        self.with_run_lock(run_id, || {
            self.get_run(run_id)?
                .ok_or_else(|| StoreError::RunNotFound(run_id.to_string()))?;
            let current = self
                .get_run_state(run_id)?
                .and_then(|state| state.continuation);
            let unchanged = current.as_ref().is_some_and(|state| {
                state.enabled == enabled
                    && state.token_budget == token_budget
                    && state.time_budget_seconds == time_budget_seconds
            });
            if !unchanged {
                self.commit_runtime_event(RuntimeJournalEvent::for_append(
                    run_id,
                    None,
                    RuntimeEventKind::RunContinuationConfigured,
                    serde_json::json!({
                        "enabled": enabled,
                        "token_budget": token_budget,
                        "time_budget_seconds": time_budget_seconds,
                    }),
                ))?;
            }
            self.get_run_state(run_id)?
                .and_then(|state| state.continuation)
                .ok_or_else(|| {
                    StoreError::InvalidPlan(format!(
                        "continuation projection missing after configuration for {run_id}"
                    ))
                })
        })
    }

    /// Persist a deterministic cross-RunTurn retry schedule for one typed
    /// transient provider failure. Provider display text is deliberately not
    /// stored here; callers pass a stable, non-sensitive fingerprint.
    pub fn schedule_provider_retry(
        &self,
        run_id: &str,
        error_fingerprint: &str,
    ) -> Result<ProviderRetryDisposition, StoreError> {
        self.schedule_provider_retry_at(run_id, error_fingerprint, Utc::now())
    }

    #[cfg(test)]
    pub(crate) fn schedule_provider_retry_at_for_test(
        &self,
        run_id: &str,
        error_fingerprint: &str,
        now: DateTime<Utc>,
    ) -> Result<ProviderRetryDisposition, StoreError> {
        self.schedule_provider_retry_at(run_id, error_fingerprint, now)
    }

    fn schedule_provider_retry_at(
        &self,
        run_id: &str,
        error_fingerprint: &str,
        now: DateTime<Utc>,
    ) -> Result<ProviderRetryDisposition, StoreError> {
        if error_fingerprint.trim().is_empty() {
            return Err(StoreError::InvalidPlan(
                "provider retry fingerprint must not be empty".to_string(),
            ));
        }
        let continuation_cut = super::continuation::capture_generation_cut(self, run_id);
        let tokens = self.active_run_cancel_tokens(run_id);
        let disposition = self.with_run_lock(run_id, || {
            let run = self
                .get_run(run_id)?
                .ok_or_else(|| StoreError::RunNotFound(run_id.to_string()))?;
            let continuation = self
                .get_run_state(run_id)?
                .and_then(|snapshot| snapshot.continuation)
                .filter(|state| state.enabled)
                .ok_or_else(|| {
                    StoreError::InvalidPlan(format!(
                        "run {run_id} is not configured for long-horizon continuation"
                    ))
                })?;
            let budget_pause = continuation.pause.as_ref().is_some_and(|pause| {
                matches!(
                    pause.reason,
                    RunPauseReason::TokenBudget | RunPauseReason::TimeBudget
                )
            });
            if run.status != TaskRunStatus::Running
                && !(run.status == TaskRunStatus::Paused && budget_pause)
            {
                return Err(StoreError::InvalidPlan(format!(
                    "provider retry requires a Running or budget-paused run, current status is {}",
                    run.status.as_str()
                )));
            }
            if continuation.active_turn.is_some() {
                return Err(StoreError::InvalidPlan(format!(
                    "provider retry cannot be scheduled while run {run_id} has an active RunTurn"
                )));
            }
            let previous_retry = continuation.provider_retry.as_ref();
            let attempt_count = previous_retry
                .map(|retry| retry.attempt_count.saturating_add(1))
                .unwrap_or(1);
            let first_failure_at = previous_retry
                .map(|retry| retry.first_failure_at)
                .unwrap_or(now);
            let delay_millis = stable_provider_retry_delay_millis(
                run_id,
                error_fingerprint,
                attempt_count,
            );
            let delay_i64 = i64::try_from(delay_millis).unwrap_or(i64::MAX);
            let next_retry_at = now
                .checked_add_signed(chrono::Duration::milliseconds(delay_i64))
                .ok_or_else(|| {
                    StoreError::InvalidPlan("provider retry deadline overflow".to_string())
                })?;
            let attempts_exhausted = attempt_count >= MAX_PROVIDER_RETRY_ATTEMPTS;
            let token_budget_exhausted = continuation
                .token_budget
                .is_some_and(|budget| continuation.tokens_used >= budget);
            let time_budget_exhausted = continuation
                .time_budget_seconds
                .is_some_and(|budget| continuation.time_used_seconds >= budget);
            let exhausted =
                attempts_exhausted || token_budget_exhausted || time_budget_exhausted;
            let pause_detail = exhausted.then(|| {
                if attempts_exhausted {
                    format!(
                        "provider remained unavailable after {attempt_count} durable attempts"
                    )
                } else if token_budget_exhausted {
                    "provider retry stopped because the TaskRun token budget is exhausted"
                        .to_string()
                } else {
                    "provider retry stopped because the TaskRun time budget is exhausted"
                        .to_string()
                }
            });
            self.commit_runtime_event(RuntimeJournalEvent::for_append(
                run_id,
                None,
                RuntimeEventKind::RunProviderRetryScheduled,
                serde_json::json!({
                    "error_fingerprint": error_fingerprint,
                    "attempt_count": attempt_count,
                    "delay_millis": delay_millis,
                    "next_retry_at": echo_agent::utils::time::to_local(next_retry_at).to_rfc3339(),
                    "first_failure_at": echo_agent::utils::time::to_local(first_failure_at).to_rfc3339(),
                    "exhausted": exhausted,
                    "pause_reason": exhausted.then(|| RunPauseReason::ProviderUnavailable.as_str()),
                    "pause_detail": pause_detail,
                }),
            ))?;
            let state = self
                .get_run_state(run_id)?
                .and_then(|snapshot| snapshot.continuation)
                .and_then(|state| state.provider_retry)
                .ok_or_else(|| {
                    StoreError::InvalidPlan(format!(
                        "provider retry projection missing after schedule for {run_id}"
                    ))
                })?;
            Ok(if exhausted {
                ProviderRetryDisposition::Exhausted(state)
            } else {
                ProviderRetryDisposition::Scheduled(state)
            })
        })?;
        if matches!(disposition, ProviderRetryDisposition::Exhausted(_)) {
            for token in tokens {
                token.cancel();
            }
            super::continuation::clear_launcher_at_cut(self, run_id, continuation_cut);
        }
        Ok(disposition)
    }

    /// Update only the budgets of an already-enabled continuation. Product
    /// surfaces use this instead of the bootstrap configuration API so a typo
    /// cannot silently turn an ordinary one-shot run into a long-horizon run.
    pub fn update_run_continuation_budgets(
        &self,
        run_id: &str,
        token_budget: Option<u64>,
        time_budget_seconds: Option<u64>,
    ) -> Result<RunContinuationState, StoreError> {
        if token_budget == Some(0) || time_budget_seconds == Some(0) {
            return Err(StoreError::InvalidPlan(
                "continuation budgets must be positive or omitted".to_string(),
            ));
        }
        let continuation_cut = super::continuation::capture_generation_cut(self, run_id);
        let tokens = self.active_run_cancel_tokens(run_id);
        let (updated, paused) = self.with_run_lock(run_id, || {
            let run = self
                .get_run(run_id)?
                .ok_or_else(|| StoreError::RunNotFound(run_id.to_string()))?;
            let current = self
                .get_run_state(run_id)?
                .and_then(|snapshot| snapshot.continuation)
                .filter(|continuation| continuation.enabled)
                .ok_or_else(|| {
                    StoreError::InvalidPlan(format!(
                        "run {run_id} is not configured for long-horizon continuation"
                    ))
                })?;
            let pause_reason = if run.status == TaskRunStatus::Running
                && token_budget.is_some_and(|budget| current.tokens_used >= budget)
            {
                Some(RunPauseReason::TokenBudget)
            } else if run.status == TaskRunStatus::Running
                && time_budget_seconds.is_some_and(|budget| current.time_used_seconds >= budget)
            {
                Some(RunPauseReason::TimeBudget)
            } else {
                None
            };
            let pause_detail = pause_reason.map(|reason| match reason {
                RunPauseReason::TokenBudget => {
                    "the lowered continuation token budget is already exhausted"
                }
                RunPauseReason::TimeBudget => {
                    "the lowered continuation time budget is already exhausted"
                }
                _ => "the lowered continuation budget is already exhausted",
            });
            self.commit_runtime_event(RuntimeJournalEvent::for_append(
                run_id,
                None,
                RuntimeEventKind::RunContinuationConfigured,
                serde_json::json!({
                    "enabled": true,
                    "token_budget": token_budget,
                    "time_budget_seconds": time_budget_seconds,
                    "pause_reason": pause_reason.map(RunPauseReason::as_str),
                    "pause_detail": pause_detail,
                }),
            ))?;
            let updated = self
                .get_run_state(run_id)?
                .and_then(|state| state.continuation)
                .ok_or_else(|| {
                    StoreError::InvalidPlan(format!(
                        "continuation projection missing after budget update for {run_id}"
                    ))
                })?;
            Ok((updated, pause_reason.is_some()))
        })?;
        if paused {
            for token in tokens {
                token.cancel();
            }
            super::continuation::clear_launcher_at_cut(self, run_id, continuation_cut);
        }
        Ok(updated)
    }

    /// Atomically claim the next RunTurn ordinal when this run is eligible.
    pub fn claim_run_turn(
        &self,
        run_id: &str,
        turn_id: &str,
        origin: RunTurnOrigin,
        transcript_visibility: TurnVisibility,
    ) -> Result<RunTurnClaimOutcome, StoreError> {
        self.with_run_lock(run_id, || {
            let run = self
                .get_run(run_id)?
                .ok_or_else(|| StoreError::RunNotFound(run_id.to_string()))?;
            let snapshot = self
                .get_run_state(run_id)?
                .ok_or_else(|| StoreError::RunNotFound(run_id.to_string()))?;
            let runtime_active = snapshot
                .background_cells
                .iter()
                .any(BackgroundCellState::is_active);
            if matches!(
                origin,
                RunTurnOrigin::Continuation | RunTurnOrigin::Recovery
            ) && runtime_active
                && snapshot
                    .continuation
                    .as_ref()
                    .is_some_and(|state| state.enabled)
            {
                let continuation = snapshot.continuation.as_ref();
                if continuation.is_some_and(|state| !state.deferred) {
                    self.commit_runtime_event(RuntimeJournalEvent::for_append(
                        run_id,
                        None,
                        RuntimeEventKind::RunContinuationDeferred,
                        serde_json::json!({
                            "deferred": true,
                            "reason": "runtime_active_at_claim",
                        }),
                    ))?;
                }
                return Ok(RunTurnClaimOutcome::NotSubmitted(
                    ContinuationNotSubmittedReason::Deferred,
                ));
            }
            let event = match self.prepare_run_turn_start(
                run_id,
                turn_id,
                origin,
                transcript_visibility,
                run.status,
                &snapshot,
            )? {
                RunTurnClaimPreparation::Start(event) => event,
                RunTurnClaimPreparation::NotSubmitted(reason) => {
                    return Ok(RunTurnClaimOutcome::NotSubmitted(reason));
                }
            };
            self.commit_runtime_events(run_id, vec![event])?;
            self.read_claimed_run_turn(run_id, turn_id)
        })
    }

    /// Atomically validate one queued resume identity, resume the exact paused
    /// run, and claim its first resumed RunTurn in one journal batch.
    pub fn resume_and_claim_run_turn_expected(
        &self,
        expected: &TaskRunResumeIdentity,
        turn_id: &str,
        origin: RunTurnOrigin,
        transcript_visibility: TurnVisibility,
    ) -> Result<RunTurnClaimOutcome, StoreError> {
        self.resume_and_claim_run_turn_expected_input(
            expected,
            turn_id,
            origin,
            transcript_visibility,
            None,
        )
    }

    pub(crate) fn resume_and_claim_run_turn_expected_with_input(
        &self,
        expected: &TaskRunResumeIdentity,
        turn_id: &str,
        origin: RunTurnOrigin,
        transcript_visibility: TurnVisibility,
        input: &RunInputSnapshot,
    ) -> Result<RunTurnClaimOutcome, StoreError> {
        self.resume_and_claim_run_turn_expected_input(
            expected,
            turn_id,
            origin,
            transcript_visibility,
            Some(input),
        )
    }

    fn resume_and_claim_run_turn_expected_input(
        &self,
        expected: &TaskRunResumeIdentity,
        turn_id: &str,
        origin: RunTurnOrigin,
        transcript_visibility: TurnVisibility,
        input: Option<&RunInputSnapshot>,
    ) -> Result<RunTurnClaimOutcome, StoreError> {
        let run_id = expected.run_id.as_str();
        self.with_run_lock(run_id, || {
            if origin != RunTurnOrigin::Resume {
                return Err(StoreError::InvalidPlan(
                    "expected TaskRun resume identity requires RunTurn origin resume".to_string(),
                ));
            }
            let run = self.validate_resume_locked(run_id, Some(expected))?;
            let mut snapshot = self
                .get_run_state(run_id)?
                .ok_or_else(|| StoreError::RunNotFound(run_id.to_string()))?;
            let continuation = snapshot.continuation.get_or_insert_with(Default::default);
            continuation.deferred = false;
            continuation.deferred_reason = None;
            continuation.provider_retry = None;
            continuation.blocker_audit = None;
            let start = match self.prepare_run_turn_start(
                run_id,
                turn_id,
                origin,
                transcript_visibility,
                TaskRunStatus::Running,
                &snapshot,
            )? {
                RunTurnClaimPreparation::Start(event) => event,
                RunTurnClaimPreparation::NotSubmitted(reason) => {
                    return Ok(RunTurnClaimOutcome::NotSubmitted(reason));
                }
            };
            let mut events = self.prepare_resume_events(run_id, &run, true)?;
            events.push(start);
            if let Some(input) = input {
                if let Some(accepted) =
                    self.prepare_input_acceptance_locked(run_id, turn_id, input)?
                {
                    events.insert(0, accepted);
                }
                self.commit_input_resume_events_locked(run_id, events)?;
            } else {
                self.commit_runtime_events(run_id, events)?;
            }
            self.read_claimed_run_turn(run_id, turn_id)
        })
    }

    fn prepare_run_turn_start(
        &self,
        run_id: &str,
        turn_id: &str,
        origin: RunTurnOrigin,
        transcript_visibility: TurnVisibility,
        run_status: TaskRunStatus,
        snapshot: &RunStateSnapshot,
    ) -> Result<RunTurnClaimPreparation, StoreError> {
        if turn_id.trim().is_empty() {
            return Err(StoreError::InvalidPlan(
                "RunTurn id must not be empty".to_string(),
            ));
        }
        if run_status != TaskRunStatus::Running {
            return Ok(RunTurnClaimPreparation::NotSubmitted(
                ContinuationNotSubmittedReason::RunNotRunning,
            ));
        }
        let state = snapshot.continuation.clone().unwrap_or_default();
        let rejected = if !state.enabled {
            Some(ContinuationNotSubmittedReason::Disabled)
        } else if state.deferred {
            Some(ContinuationNotSubmittedReason::Deferred)
        } else if state
            .provider_retry
            .as_ref()
            .is_some_and(|retry| retry.exhausted || retry.next_retry_at > Utc::now())
        {
            Some(ContinuationNotSubmittedReason::ProviderRetryBackoff)
        } else if state.active_turn.is_some() {
            Some(ContinuationNotSubmittedReason::AlreadyRunning)
        } else if state
            .token_budget
            .is_some_and(|budget| state.tokens_used >= budget)
        {
            Some(ContinuationNotSubmittedReason::TokenBudgetExhausted)
        } else if state
            .time_budget_seconds
            .is_some_and(|budget| state.time_used_seconds >= budget)
        {
            Some(ContinuationNotSubmittedReason::TimeBudgetExhausted)
        } else {
            None
        };
        if let Some(reason) = rejected {
            return Ok(RunTurnClaimPreparation::NotSubmitted(reason));
        }
        if snapshot.event_index.started_turns.contains(turn_id) {
            return Err(StoreError::InvalidPlan(format!(
                "RunTurn id {turn_id} was already used by {run_id}"
            )));
        }
        Ok(RunTurnClaimPreparation::Start(
            RuntimeJournalEvent::for_append(
                run_id,
                None,
                RuntimeEventKind::RunTurnStarted,
                serde_json::json!({
                    "event_id": format!("{run_id}:{turn_id}:started"),
                    "turn_id": turn_id,
                    "ordinal": state.next_turn_ordinal.max(1),
                    "origin": origin.as_str(),
                    "transcript_visibility": transcript_visibility.as_str(),
                }),
            ),
        ))
    }

    fn read_claimed_run_turn(
        &self,
        run_id: &str,
        turn_id: &str,
    ) -> Result<RunTurnClaimOutcome, StoreError> {
        self.get_run_state(run_id)?
            .and_then(|snapshot| snapshot.continuation)
            .and_then(|state| state.active_turn)
            .map(RunTurnClaimOutcome::Started)
            .ok_or_else(|| {
                StoreError::InvalidPlan(format!(
                    "active RunTurn missing after claim for {run_id}:{turn_id}"
                ))
            })
    }

    /// Account a provider usage envelope exactly once. Returns true once the
    /// optional user token budget is exhausted.
    pub fn account_run_turn_usage(
        &self,
        run_id: &str,
        turn_id: &str,
        provider_event_id: &str,
        input_tokens: u64,
        output_tokens: u64,
    ) -> Result<bool, StoreError> {
        let continuation_cut = super::continuation::capture_generation_cut(self, run_id);
        let tokens = self.active_run_cancel_tokens(run_id);
        let exhausted = self.with_run_lock(run_id, || {
            let active_turn_id = self
                .get_run_state(run_id)?
                .and_then(|snapshot| snapshot.continuation)
                .and_then(|state| state.active_turn)
                .map(|turn| turn.turn_id);
            if active_turn_id.as_deref() != Some(turn_id) {
                return Err(StoreError::InvalidPlan(format!(
                    "usage event targets inactive RunTurn {turn_id} in {run_id}"
                )));
            }
            let event_id = format!("{run_id}:{turn_id}:usage:{provider_event_id}");
            let current = self
                .get_run_state(run_id)?
                .and_then(|snapshot| snapshot.continuation)
                .unwrap_or_default();
            let already_recorded = self
                .get_run_state(run_id)?
                .is_some_and(|state| state.event_index.accounted_usage.contains(&event_id));
            let added_tokens = input_tokens.saturating_add(output_tokens);
            let will_exhaust = !already_recorded
                && current.token_budget.is_some_and(|budget| {
                    current.tokens_used.saturating_add(added_tokens) >= budget
                });
            if !already_recorded {
                self.commit_runtime_event(RuntimeJournalEvent::for_append(
                    run_id,
                    None,
                    RuntimeEventKind::RunTurnUsageAccounted,
                    serde_json::json!({
                        "event_id": event_id,
                        "turn_id": turn_id,
                        "provider_event_id": provider_event_id,
                        "input_tokens": input_tokens,
                        "output_tokens": output_tokens,
                        "source_scope": "primary_turn",
                        "pause_reason": will_exhaust.then_some(RunPauseReason::TokenBudget.as_str()),
                        "pause_detail": will_exhaust.then_some("the configured token budget was reached at a provider usage boundary"),
                    }),
                ))?;
            }
            let state = self
                .get_run_state(run_id)?
                .and_then(|snapshot| snapshot.continuation)
                .unwrap_or_default();
            Ok(state
                .token_budget
                .is_some_and(|budget| state.tokens_used >= budget))
        })?;
        if exhausted {
            for token in tokens {
                token.cancel();
            }
            super::continuation::clear_launcher_at_cut(self, run_id, continuation_cut);
        }
        Ok(exhausted)
    }

    /// Fold one PlanTask Subagent usage source into the owning Goal budget.
    /// Duration is charged only without an active parent RunTurn; otherwise
    /// that RunTurn's wall clock already includes the Subagent execution.
    #[allow(clippy::too_many_arguments)]
    pub fn account_subagent_usage(
        &self,
        run_id: &str,
        execution_id: &str,
        source_event_id: &str,
        input_tokens: u64,
        output_tokens: u64,
        duration_ms: u64,
    ) -> Result<bool, StoreError> {
        let continuation_cut = super::continuation::capture_generation_cut(self, run_id);
        let tokens = self.active_run_cancel_tokens(run_id);
        let exhausted = self.with_run_lock(run_id, || {
            let Some(current) = self
                .get_run_state(run_id)?
                .and_then(|snapshot| snapshot.continuation)
                .filter(|continuation| continuation.enabled)
            else {
                return Ok(false);
            };
            let state = self.get_run_state(run_id)?;
            let database=self.sqlite_database().ok_or_else(||StoreError::InvalidPlan("ordinary invocation usage lost original SQL owner".into()))?;
            let assigned=database.read_blocking(None,|connection|connection.query_row("SELECT EXISTS(SELECT 1 FROM echo_agent_task_record c JOIN echo_agent_task_run r ON r.run_id=c.run_id WHERE r.workspace_id=?1 AND c.record_kind='agent_invocation' AND c.record_id=?2)",echo_agent::sqlite::rusqlite::params![self.active_workspace_id(),execution_id],|row|row.get::<_,bool>(0)).map_err(|error|echo_agent::error::ReactError::Other(error.to_string())))?;
            if !assigned{return Err(StoreError::InvalidPlan("usage source has no original ordinary invocation".into()));}
            let event_id =
                format!("{run_id}:subagent:{execution_id}:usage:{source_event_id}");
            let already_recorded = state
                .as_ref()
                .is_some_and(|state| state.event_index.accounted_usage.contains(&event_id));
            let active_turn_id = current
                .active_turn
                .as_ref()
                .map(|turn| turn.turn_id.clone());
            let elapsed_seconds = if active_turn_id.is_some() || duration_ms == 0 {
                0
            } else {
                duration_ms.saturating_add(999) / 1_000
            };
            let added_tokens = input_tokens.saturating_add(output_tokens);
            let token_exhausted = !already_recorded
                && current.token_budget.is_some_and(|budget| {
                    current.tokens_used.saturating_add(added_tokens) >= budget
                });
            let time_exhausted = !already_recorded
                && !token_exhausted
                && current.time_budget_seconds.is_some_and(|budget| {
                    current.time_used_seconds.saturating_add(elapsed_seconds) >= budget
                });
            let pause_reason = if token_exhausted {
                Some(RunPauseReason::TokenBudget)
            } else if time_exhausted {
                Some(RunPauseReason::TimeBudget)
            } else {
                None
            };
            if !already_recorded {
                self.commit_runtime_event(RuntimeJournalEvent::for_append(
                    run_id,
                    Some(execution_id),
                    RuntimeEventKind::RunTurnUsageAccounted,
                    serde_json::json!({
                        "event_id": event_id,
                        "turn_id": active_turn_id,
                        "source_scope": "subagent",
                        "source_event_id": source_event_id,
                        "execution_id": execution_id,
                        "input_tokens": input_tokens,
                        "output_tokens": output_tokens,
                        "duration_ms": duration_ms,
                        "elapsed_seconds": elapsed_seconds,
                        "pause_reason": pause_reason.map(RunPauseReason::as_str),
                        "pause_detail": pause_reason.map(|reason| match reason {
                            RunPauseReason::TokenBudget => "an ordinary Agent invocation reached the configured token budget",
                            RunPauseReason::TimeBudget => "an ordinary Agent invocation reached the configured time budget",
                            _ => "an ordinary Agent invocation reached a configured budget",
                        }),
                    }),
                ))?;
            }
            let state = self
                .get_run_state(run_id)?
                .and_then(|snapshot| snapshot.continuation)
                .unwrap_or_default();
            Ok(state
                .token_budget
                .is_some_and(|budget| state.tokens_used >= budget)
                || state
                    .time_budget_seconds
                    .is_some_and(|budget| state.time_used_seconds >= budget))
        })?;
        if exhausted {
            for token in tokens {
                token.cancel();
            }
            super::continuation::clear_launcher_at_cut(self, run_id, continuation_cut);
        }
        Ok(exhausted)
    }

    pub fn record_run_turn_compaction(
        &self,
        run_id: &str,
        turn_id: &str,
        provider_event_id: &str,
    ) -> Result<(), StoreError> {
        self.with_run_lock(run_id, || {
            let active_turn_id = self
                .get_run_state(run_id)?
                .and_then(|snapshot| snapshot.continuation)
                .and_then(|state| state.active_turn)
                .map(|turn| turn.turn_id);
            if active_turn_id.as_deref() != Some(turn_id) {
                return Err(StoreError::InvalidPlan(format!(
                    "compaction event targets inactive RunTurn {turn_id} in {run_id}"
                )));
            }
            let event_id = format!("{run_id}:{turn_id}:compact:{provider_event_id}");
            let already_recorded = self
                .get_run_state(run_id)?
                .is_some_and(|state| state.event_index.accounted_compactions.contains(&event_id));
            if already_recorded {
                return Ok(());
            }
            self.commit_runtime_event(RuntimeJournalEvent::for_append(
                run_id,
                None,
                RuntimeEventKind::RunTurnCompacted,
                serde_json::json!({
                    "event_id": event_id,
                    "turn_id": turn_id,
                }),
            ))?;
            Ok(())
        })
    }

    /// Finish the active RunTurn exactly once and return the rebuilt state.
    pub fn finish_run_turn(
        &self,
        run_id: &str,
        completion: RunTurnCompletion<'_>,
    ) -> Result<RunContinuationState, StoreError> {
        self.finish_run_turn_with_agent_failure(run_id, completion, None)
    }

    pub(crate) fn finish_run_turn_with_agent_failure(
        &self,
        run_id: &str,
        completion: RunTurnCompletion<'_>,
        agent_failure: Option<&echo_agent::error::AgentFailure>,
    ) -> Result<RunContinuationState, StoreError> {
        self.finish_run_turn_with_result(run_id, completion, agent_failure, None)
    }

    pub(crate) fn finish_run_turn_with_result(
        &self,
        run_id: &str,
        completion: RunTurnCompletion<'_>,
        agent_failure: Option<&echo_agent::error::AgentFailure>,
        final_answer: Option<Option<&str>>,
    ) -> Result<RunContinuationState, StoreError> {
        self.with_run_lock(run_id, || {
            let state=self.get_run_state(run_id)?.ok_or_else(||StoreError::RunNotFound(run_id.to_string()))?;
            let continuation=state.continuation.clone().ok_or_else(||StoreError::InvalidPlan("RunTurn has no current continuation".into()))?;
            if state.event_index.finished_turns.contains(completion.turn_id) {
                if let Some(answer)=final_answer
                    && let Some(original)=self.direct_result_for_turn(run_id,completion.turn_id)? {
                        let event=self.shadow.current_direct_result(run_id,completion.turn_id)?.ok_or_else(||StoreError::InvalidPlan("original direct terminal is missing".into()))?;
                        if event.payload.get("elapsed_seconds").and_then(serde_json::Value::as_u64)!=Some(completion.elapsed_seconds)
                            || event.payload.get("error_fingerprint").and_then(serde_json::Value::as_str)!=completion.error_fingerprint
                            || event.payload.get("agent_failure")!=Some(&serde_json::to_value(agent_failure)?) {
                            return Err(StoreError::InvalidPlan("RunTurn terminal conflicts with its original outcome receipt".into()));
                        }
                        if original.status!=completion.status || original.final_message_id.as_deref()!=completion.final_message_id
                            || original.final_answer.as_deref()!=answer {
                            return Err(StoreError::InvalidPlan("RunTurn terminal conflicts with its original current result".into()));
                        }
                    }
                return Ok(continuation);
            }
            if continuation.active_turn.as_ref().map(|turn|turn.turn_id.as_str())!=Some(completion.turn_id) {
                return Err(StoreError::InvalidPlan(format!("finish targets inactive RunTurn {} in {run_id}",completion.turn_id)));
            }
            let direct=final_answer.is_some();
            let mut payload=serde_json::json!({
                "event_id":format!("{run_id}:{}:finished",completion.turn_id),
                "turn_id":completion.turn_id,"status":completion.status.as_str(),
                "elapsed_seconds":completion.elapsed_seconds,"final_message_id":completion.final_message_id,
                "error_fingerprint":completion.error_fingerprint,"agent_failure":agent_failure,
            });
            if let Some(answer)=final_answer.filter(|_|direct) {
                let native=match answer.filter(|_|completion.status==RunTurnStatus::Ended) {
                    Some(answer)=>self.shadow.current_native_final(run_id,completion.turn_id,completion.final_message_id,answer)?,
                    None=>None,
                };
                let source=if let Some(native)=native.filter(|_|completion.status==RunTurnStatus::Ended && answer.is_some()) {
                    let envelope=super::terminal_records::native_envelope(&native)?;
                    match envelope.payload {
                        echo_agent::agent::AgentEvent::FinalAnswer(ref text)
                            if Some(text.as_str())==answer
                                && envelope.message_id.as_ref().map(|id|id.as_str())==completion.final_message_id =>
                            super::terminal_records::DirectResultSource::Native {event_id:envelope.event_id.to_string()},
                        _=>return Err(StoreError::InvalidPlan("RunTurn receipt disagrees with its original native final answer".into())),
                    }
                } else {
                    super::terminal_records::DirectResultSource::Receipt {final_answer:answer.map(str::to_string)}
                };
                payload["direct_result"]=serde_json::to_value(source)?;
            }
            {
                // The original progress policy reads its finite current index;
                // trimming display history cannot change continuation decisions.
                let (fingerprint,made_progress)=match self.shadow.current_progress(run_id)? {
                    Some(progress)=>progress,
                    None=>return Err(StoreError::InvalidPlan("current RunTurn progress authority is unavailable".into()))
                };
                payload["progress_fingerprint"]=serde_json::json!(fingerprint);
                payload["made_progress"]=serde_json::json!(made_progress);
                payload["blocker_fingerprint"]=serde_json::json!((!made_progress).then(||blocker_fingerprint(completion.error_fingerprint,&fingerprint)));
            }
            let mut events=vec![RuntimeJournalEvent::for_append(run_id,None,RuntimeEventKind::RunTurnFinished,payload)];
            if state.run.status==TaskRunStatus::Running {
                let open=!continuation.enabled || self.is_run_driver_admission_open();
                let ready=if direct {
                    (state.execution_profile.is_conversation_turn() || final_answer.flatten().is_some_and(|answer|!answer.trim().is_empty())) && open && self.active_invocations_settled(run_id)?
                        && self.active_tool_boundaries(run_id)?.is_empty()
                        && !self.list_background_cells(run_id)?.iter().any(BackgroundCellState::is_active)
                        && self.list_recovery_blockers(run_id)?.is_empty()
                } else { false };
                let status=match completion.status {
                    RunTurnStatus::Ended if ready=>Some(TaskRunStatus::Completed),
                    RunTurnStatus::Cancelled if direct && open=>Some(TaskRunStatus::Cancelled),
                    RunTurnStatus::Failed if direct && open && agent_failure.is_some_and(|failure|!failure.retryable && !super::compact_context::is_required_context_unavailable(failure))=>Some(TaskRunStatus::Failed),
                    _=>None,
                };
                if let Some(status)=status {
                    events.push(RuntimeJournalEvent::for_append(run_id,None,RuntimeEventKind::RunStatusChanged,serde_json::json!({
                        "from":state.run.status.as_str(),"to":status.as_str(),"completed_with_run_turn":completion.turn_id,
                        "settlement":"direct_result",
                    })));
                }
            }
            self.commit_runtime_events(run_id,events)?;
            self.get_run_state(run_id)?.and_then(|state|state.continuation)
                .ok_or_else(||StoreError::InvalidPlan("RunTurn current terminal projection is missing".into()))
        })
    }

    pub fn set_continuation_deferred(
        &self,
        run_id: &str,
        deferred: bool,
    ) -> Result<(), StoreError> {
        self.with_run_lock(run_id, || {
            self.get_run(run_id)?
                .ok_or_else(|| StoreError::RunNotFound(run_id.to_string()))?;
            let current = self
                .get_run_state(run_id)?
                .and_then(|snapshot| snapshot.continuation)
                .is_some_and(|state| state.deferred);
            if current == deferred {
                return Ok(());
            }
            self.commit_runtime_event(RuntimeJournalEvent::for_append(
                run_id,
                None,
                if deferred {
                    RuntimeEventKind::RunContinuationDeferred
                } else {
                    RuntimeEventKind::RunContinuationResumed
                },
                serde_json::json!({ "deferred": deferred }),
            ))?;
            Ok(())
        })
    }

    /// Atomically clear a deferred continuation only when no task or command
    /// cell is active. Every producer of those facts uses the same run lock, so
    /// terminal settlement cannot observe a mixed runtime generation.
    pub(crate) fn resume_deferred_continuation_if_quiet(
        &self,
        run_id: &str,
    ) -> Result<bool, StoreError> {
        self.with_run_lock(run_id, || {
            let snapshot = self
                .get_run_state(run_id)?
                .ok_or_else(|| StoreError::RunNotFound(run_id.to_string()))?;
            let runtime_active = snapshot
                .background_cells
                .iter()
                .any(BackgroundCellState::is_active);
            let resumable = snapshot.run.status == TaskRunStatus::Running
                && !runtime_active
                && snapshot
                    .continuation
                    .is_some_and(|continuation| continuation.enabled && continuation.deferred);
            if !resumable {
                return Ok(false);
            }
            self.commit_runtime_event(RuntimeJournalEvent::for_append(
                run_id,
                None,
                RuntimeEventKind::RunContinuationResumed,
                serde_json::json!({ "deferred": false, "reason": "runtime_quiet" }),
            ))?;
            Ok(true)
        })
    }

    /// Atomically preserve deferral when execution activity appears before a
    /// queued continuation claims its next RunTurn.
    pub(crate) fn defer_continuation_if_runtime_active(
        &self,
        run_id: &str,
    ) -> Result<bool, StoreError> {
        self.with_run_lock(run_id, || {
            let snapshot = self
                .get_run_state(run_id)?
                .ok_or_else(|| StoreError::RunNotFound(run_id.to_string()))?;
            let runtime_active = snapshot
                .background_cells
                .iter()
                .any(BackgroundCellState::is_active);
            if !runtime_active || snapshot.run.status != TaskRunStatus::Running {
                return Ok(false);
            }
            let continuation = snapshot.continuation.unwrap_or_default();
            if !continuation.enabled {
                return Ok(false);
            }
            if !continuation.deferred {
                self.commit_runtime_event(RuntimeJournalEvent::for_append(
                    run_id,
                    None,
                    RuntimeEventKind::RunContinuationDeferred,
                    serde_json::json!({
                        "deferred": true,
                        "reason": "runtime_active",
                    }),
                ))?;
            }
            Ok(true)
        })
    }

    /// Atomically observe active cells and defer continuation under the same
    /// run lock used by terminal cell persistence.
    pub fn defer_continuation_for_active_cells(&self, run_id: &str) -> Result<usize, StoreError> {
        self.with_run_lock(run_id, || {
            self.get_run(run_id)?
                .ok_or_else(|| StoreError::RunNotFound(run_id.to_string()))?;
            let active_cells = self
                .list_background_cells(run_id)?
                .into_iter()
                .filter(BackgroundCellState::is_active)
                .count();
            if active_cells == 0 {
                return Ok(0);
            }
            let deferred = self
                .get_run_state(run_id)?
                .and_then(|snapshot| snapshot.continuation)
                .is_some_and(|state| state.deferred);
            if !deferred {
                self.commit_runtime_event(RuntimeJournalEvent::for_append(
                    run_id,
                    None,
                    RuntimeEventKind::RunContinuationDeferred,
                    serde_json::json!({
                        "deferred": true,
                        "reason": "background_cells_active",
                    }),
                ))?;
            }
            Ok(active_cells)
        })
    }

    pub fn record_run_pause_reason(
        &self,
        run_id: &str,
        reason: RunPauseReason,
        detail: Option<&str>,
    ) -> Result<(), StoreError> {
        self.with_run_lock(run_id, || {
            self.get_run(run_id)?
                .ok_or_else(|| StoreError::RunNotFound(run_id.to_string()))?;
            self.commit_runtime_event(RuntimeJournalEvent::for_append(
                run_id,
                None,
                RuntimeEventKind::RunPauseReasonChanged,
                serde_json::json!({
                    "reason": reason.as_str(),
                    "detail": detail.map(|text| text.chars().take(600).collect::<String>()),
                }),
            ))?;
            Ok(())
        })
    }

    /// Fold the append-only cell lifecycle events for one run.
    pub fn list_background_cells(
        &self,
        run_id: &str,
    ) -> Result<Vec<BackgroundCellState>, StoreError> {
        Ok(self
            .get_run_state(run_id)?
            .map(|state| state.background_cells)
            .unwrap_or_default())
    }

    /// Persist one cell launch exactly once. The framework registry remains
    /// the execution authority; this event is the EKO recovery/UI projection.
    #[allow(clippy::too_many_arguments)]
    pub fn record_background_cell_started(
        &self,
        run_id: &str,
        cell_id: &str,
        name: &str,
        command_hash: &str,
        turn_id: Option<&str>,
        execution_id: Option<&str>,
        call_id: Option<&str>,
    ) -> Result<ProjectionCommitReceipt, StoreError> {
        self.with_run_lock(run_id, || {
            self.get_run(run_id)?
                .ok_or_else(|| StoreError::RunNotFound(run_id.to_string()))?;
            #[cfg(test)]
            if self
                .fail_next_cell_started
                .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                return Err(StoreError::InvalidPlan(
                    "injected BackgroundCellStarted append failure".to_string(),
                ));
            }
            let retention = echo_agent::utils::retention::ContentRetentionPolicy {
                max_string_chars: 240,
                ..Default::default()
            };
            let payload = serde_json::json!({
                "cell_id": cell_id,
                "name": retention.sanitize_text(name),
                "command_hash": command_hash,
                "turn_id": turn_id,
                "execution_id": execution_id,
                "call_id": call_id,
                "phase": BackgroundCellPhase::Prepared,
                "artifact_status": BackgroundCellArtifactStatus::NotRequested,
            });
            let current = self
                .get_run_state(run_id)?
                .ok_or_else(|| StoreError::RunNotFound(run_id.to_string()))?;
            let existing = current
                .background_cells
                .into_iter()
                .find(|cell| cell.cell_id == cell_id);
            let current_seq = i64::try_from(current.journal_sequence).map_err(|_| {
                StoreError::InvalidPlan("TaskRuntime sequence exceeds EKO cursor".to_string())
            })?;
            let append_receipt;
            if let Some(existing) = existing {
                if existing.name != retention.sanitize_text(name)
                    || existing.command_hash != command_hash
                    || existing.turn_id.as_deref() != turn_id
                    || existing.execution_id.as_deref() != execution_id
                    || existing.call_id.as_deref() != call_id
                {
                    return Err(StoreError::InvalidPlan(format!(
                        "conflicting BackgroundCellStarted fact for cell {cell_id}"
                    )));
                }
                append_receipt = None;
            } else {
                append_receipt = Some(self.shadow.append_event_line_with_receipt(
                    run_id,
                    call_id,
                    RuntimeEventKind::BackgroundCellStarted,
                    payload,
                )?);
            }
            let committed_seq = append_receipt
                .as_ref()
                .map_or(current_seq, |(event, _, _)| event.seq);
            #[cfg(test)]
            let inject_projection_degradation = self
                .fail_next_cell_started_projection
                .swap(false, std::sync::atomic::Ordering::SeqCst);
            #[cfg(not(test))]
            let inject_projection_degradation = false;
            let projection = if inject_projection_degradation {
                ProjectionCommitReceipt::CommittedProjectionDegraded {
                    seq: committed_seq,
                    detail: "injected BackgroundCellStarted projection failure".to_string(),
                }
            } else {
                self.refresh_committed_projection(run_id, committed_seq)
            };
            let Some((_, apply, _)) = append_receipt else {
                let (journal, _) = self.shadow.settle_event_state(run_id)?;
                return Ok(Self::classify_committed_projection(
                    committed_seq,
                    journal,
                    CheckpointApplyStatus::NotDue,
                    projection,
                ));
            };
            Ok(Self::classify_committed_projection(
                committed_seq,
                apply.journal,
                apply.checkpoint,
                projection,
            ))
        })
    }

    /// Persist one terminal cell result exactly once. Durable excerpts are
    /// redacted and bounded before they enter events.jsonl.
    #[allow(clippy::too_many_arguments)]
    pub fn record_background_cell_finished(
        &self,
        run_id: &str,
        cell_id: &str,
        name: &str,
        phase: BackgroundCellPhase,
        terminal_cause: Option<BackgroundCellTerminalCause>,
        terminal_message: Option<&str>,
        exit_code: Option<i32>,
        artifact_status: BackgroundCellArtifactStatus,
        artifact_message: Option<&str>,
        total_output_bytes: u64,
        output_truncated: bool,
        output_excerpt: Option<&str>,
        artifact_path: Option<&str>,
        artifact_sha256: Option<&str>,
        call_id: Option<&str>,
    ) -> Result<(), StoreError> {
        self.with_run_lock(run_id, || {
            self.record_background_cell_finished_locked(
                run_id,
                cell_id,
                name,
                phase,
                terminal_cause,
                terminal_message,
                exit_code,
                artifact_status,
                artifact_message,
                total_output_bytes,
                output_truncated,
                output_excerpt,
                artifact_path,
                artifact_sha256,
                call_id,
            )
        })
    }

    // Reuse the same terminal publication while boot recovery already holds
    // the original run lock; do not recursively acquire that mutex.
    #[allow(clippy::too_many_arguments)]
    fn record_background_cell_finished_locked(
        &self,
        run_id: &str,
        cell_id: &str,
        name: &str,
        phase: BackgroundCellPhase,
        terminal_cause: Option<BackgroundCellTerminalCause>,
        terminal_message: Option<&str>,
        exit_code: Option<i32>,
        artifact_status: BackgroundCellArtifactStatus,
        artifact_message: Option<&str>,
        total_output_bytes: u64,
        output_truncated: bool,
        output_excerpt: Option<&str>,
        artifact_path: Option<&str>,
        artifact_sha256: Option<&str>,
        call_id: Option<&str>,
    ) -> Result<(), StoreError> {
        self.get_run(run_id)?
            .ok_or_else(|| StoreError::RunNotFound(run_id.to_string()))?;
        #[cfg(test)]
        if self
            .fail_cell_terminal_remaining
            .try_update(
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
                |remaining| remaining.checked_sub(1),
            )
            .is_ok()
        {
            return Err(StoreError::InvalidPlan(
                "injected BackgroundCellFinished append failure".to_string(),
            ));
        }
        let retention = echo_agent::utils::retention::ContentRetentionPolicy {
            max_string_chars: 1_200,
            ..Default::default()
        };
        let payload = serde_json::json!({
            "cell_id": cell_id,
            "name": retention.sanitize_text(name),
            "phase": phase,
            "terminal_cause": terminal_cause,
            "terminal_message": terminal_message.map(|text| retention.sanitize_text(text)),
            "exit_code": exit_code,
            "artifact_status": artifact_status,
            "artifact_message": artifact_message.map(|text| retention.sanitize_text(text)),
            "total_output_bytes": total_output_bytes,
            "output_truncated": output_truncated,
            "output_excerpt": output_excerpt.map(|text| retention.sanitize_text(text)),
            "artifact_path": artifact_path,
            "artifact_sha256": artifact_sha256,
            "call_id": call_id,
        });
        let existing = self
            .list_background_cells(run_id)?
            .into_iter()
            .find(|cell| cell.cell_id == cell_id && !cell.is_active());
        if let Some(existing) = existing {
            if existing.phase != phase
                || existing.terminal_cause != terminal_cause
                || existing.terminal_message.as_deref()
                    != terminal_message
                        .map(|text| retention.sanitize_text(text))
                        .as_deref()
                || existing.exit_code != exit_code
                || existing.artifact_status != artifact_status
                || existing.artifact_message.as_deref()
                    != artifact_message
                        .map(|text| retention.sanitize_text(text))
                        .as_deref()
                || existing.total_output_bytes != total_output_bytes
                || existing.output_truncated != output_truncated
                || existing.output_excerpt.as_deref()
                    != output_excerpt
                        .map(|text| retention.sanitize_text(text))
                        .as_deref()
                || existing.artifact_path.as_deref() != artifact_path
                || existing.artifact_sha256.as_deref() != artifact_sha256
                || existing.call_id.as_deref() != call_id
            {
                return Err(StoreError::InvalidPlan(format!(
                    "conflicting BackgroundCellFinished fact for cell {cell_id}"
                )));
            }
        } else {
            self.commit_runtime_event(RuntimeJournalEvent::for_append(
                run_id,
                call_id,
                RuntimeEventKind::BackgroundCellFinished,
                payload,
            ))?;
        }
        Ok(())
    }

    pub fn list_artifacts(&self, run_id: &str) -> Result<Vec<Artifact>, StoreError> {
        self.file_store()?
            .list_artifacts(run_id)
            .map_err(|e| StoreError::InvalidPlan(format!("current run read: {e}")))
    }

    /// Append a free-form `Note` event for diagnostics / trace breadcrumbs.
    pub fn note(
        &self,
        run_id: &str,
        execution_id: Option<&str>,
        message: &str,
    ) -> Result<(), StoreError> {
        let _operation = self.shadow_operation()?;
        self.commit_runtime_event(RuntimeJournalEvent::for_append(
            run_id,
            execution_id,
            RuntimeEventKind::Note,
            serde_json::json!({ "message": message }),
        ))
    }

    /// Store a lossless Agent observation in the existing run journal. The
    /// payload never mutates task/run/attempt terminal state.
    pub(crate) fn record_native_agent_event_for(
        &self,
        run_id: &str,
        source: &NativeAgentSource,
        payload: serde_json::Value,
    ) -> Result<(), StoreError> {
        let raw = payload
            .get("agent_envelope")
            .cloned()
            .ok_or_else(|| StoreError::InvalidPlan("native source envelope missing".into()))?;
        let envelope: echo_agent::agent::EventEnvelope = serde_json::from_value(raw)?;
        self.record_native_agent_batch_for(
            run_id,
            source,
            vec![RuntimeJournalEvent::new(
                run_id,
                envelope.execution_id.as_ref().map(ToString::to_string),
                RuntimeEventKind::Note,
                payload,
                envelope.timestamp,
            )],
        )
    }

    pub(crate) fn bind_native_primary_source(
        self: &Arc<Self>,
        run_id: &str,
        identity: &echo_agent::agent::EventIdentity,
    ) -> Result<NativeAgentSource, StoreError> {
        identity
            .validate()
            .map_err(|error| StoreError::InvalidPlan(error.to_string()))?;
        let state = self
            .get_run_state(run_id)?
            .ok_or_else(|| StoreError::RunNotFound(run_id.into()))?;
        let turn = state
            .continuation
            .as_ref()
            .and_then(|state| state.active_turn.as_ref())
            .ok_or_else(|| {
                StoreError::InvalidPlan(
                    "native primary source must bind after its real RunTurn claim".into(),
                )
            })?;
        if state.run.status != TaskRunStatus::Running
            || turn.status != RunTurnStatus::Running
            || turn.turn_id != identity.turn_id.as_str()
            || identity.run_id.as_ref().map(|id| id.as_str()) != Some(run_id)
            || identity.conversation_id.as_ref().map(|id| id.as_str())
                != Some(state.run.conversation_id.as_str())
        {
            return Err(StoreError::InvalidPlan(
                "native primary binding differs from the admitted original RunTurn/scope".into(),
            ));
        }
        let database = self.sqlite_database().ok_or_else(|| {
            StoreError::InvalidPlan("native primary original SQL owner is absent".into())
        })?;
        let owner = super::work_arrangement::RunRecordOwner::bind(
            self.clone(),
            run_id,
            database.product_data_generation(),
        )
        .map_err(|error| StoreError::InvalidPlan(error.to_string()))?;
        let value = NativePrimaryBinding {
            id: native_primary_binding_id(identity.turn_id.as_str()),
            turn_id: identity.turn_id.to_string(),
            conversation_id: state.run.conversation_id,
            message_id: identity.message_id.as_ref().map(ToString::to_string),
            execution_id: identity.execution_id.as_ref().map(ToString::to_string),
            process_epoch: self.owner_process_epoch()?.into(),
        };
        owner.write(|connection|{
            let head:Vec<u8>=connection.query_row("SELECT position FROM echo_agent_task_record WHERE run_id=?1 AND record_kind='authority' AND record_id='current'",[run_id],|row|row.get(0))?;
            anyhow::ensure!(echo_agent::sqlite::decode_sequence(&head)?==state.journal_sequence,"native primary admission changed before original source capture");

            if let Some(original)=super::work_arrangement::read_record::<NativePrimaryBinding>(connection,&owner.identity,"native_primary_source",&value.id)?{anyhow::ensure!(original.value==value,"native primary original coordinates cannot be rebound");return Ok(());}
            super::work_arrangement::save_record(connection,&owner.identity,"native_primary_source",value.clone(),0)?;Ok(())
        }).map_err(|error|StoreError::InvalidPlan(error.to_string()))?;
        Ok(NativeAgentSource::Primary {
            turn_id: value.turn_id,
            driver_execution_id: value.execution_id,
        })
    }

    /// The original connection is already in the ToolRepo admission TX.
    /// No synthetic event envelope is needed to prove a real primary producer.
    pub(crate) fn validate_primary_tool_effect_in_connection(
        &self,
        connection: &echo_agent::sqlite::rusqlite::Connection,
        owner: &super::work_arrangement::WorkRecordIdentity,
        identity: &echo_agent::agent::EventIdentity,
        producer_epoch: &str,
    ) -> Result<(), StoreError> {
        let state = super::business_tables::load_run_state_in_connection(
            connection,
            &owner.scope_id,
            &owner.owner_run_id,
        )?
        .ok_or_else(|| StoreError::RunNotFound(owner.owner_run_id.clone()))?;
        let active = state
            .continuation
            .as_ref()
            .and_then(|continuation| continuation.active_turn.as_ref())
            .ok_or_else(|| {
                StoreError::InvalidPlan("primary tool has no active original RunTurn".into())
            })?;
        if state.run.status != TaskRunStatus::Running
            || active.status != RunTurnStatus::Running
            || active.turn_id != identity.turn_id.as_str()
            || identity.run_id.as_ref().map(|id| id.as_str()) != Some(owner.owner_run_id.as_str())
        {
            return Err(StoreError::InvalidPlan(
                "primary tool is outside its original active RunTurn".into(),
            ));
        }
        let binding = super::work_arrangement::read_record::<NativePrimaryBinding>(
            connection,
            owner,
            "native_primary_source",
            &native_primary_binding_id(identity.turn_id.as_str()),
        )
        .map_err(|error| StoreError::InvalidPlan(error.to_string()))?
        .ok_or_else(|| {
            StoreError::InvalidPlan("primary tool lost its original admitted source binding".into())
        })?
        .value;
        if binding.process_epoch != producer_epoch
            || binding.turn_id != identity.turn_id.as_str()
            || binding.conversation_id != owner.owner_conversation_id
            || identity.conversation_id.as_ref().map(|id| id.as_str())
                != Some(binding.conversation_id.as_str())
            || identity.execution_id.as_ref().map(|id| id.as_str())
                != binding.execution_id.as_deref()
            || identity.message_id.as_ref().map(|id| id.as_str()) != binding.message_id.as_deref()
        {
            return Err(StoreError::InvalidPlan(
                "primary tool changed its original producer coordinates".into(),
            ));
        }
        Ok(())
    }

    fn validate_native_agent_source(
        &self,
        run_id: &str,
        source: &NativeAgentSource,
        envelope: &echo_agent::agent::EventEnvelope,
        observed_agent: Option<&str>,
        require_active: bool,
    ) -> Result<(), StoreError> {
        let state = self
            .get_run_state(run_id)?
            .ok_or_else(|| StoreError::RunNotFound(run_id.into()))?;
        if envelope.run_id.as_ref().map(|id| id.as_str()) != Some(run_id)
            || state.run.workspace_id != self.active_workspace_id()
        {
            return Err(StoreError::InvalidPlan(
                "native producer original runtime scope differs".into(),
            ));
        }
        match source {
            NativeAgentSource::Invocation {
                session_id,
                execution_id,
            } => {
                let call = super::agent_invocation_store::AgentInvocationStore::read_execution(
                    self,
                    execution_id,
                )
                .map_err(|error| StoreError::InvalidPlan(error.to_string()))?
                .ok_or_else(|| {
                    StoreError::InvalidPlan(
                        "native child current invocation authority is absent".into(),
                    )
                })?;
                let call = call.invocation;
                if observed_agent.is_some_and(|agent| agent != call.agent_role)
                    || call.session_id != *session_id
                    || call.execution_id != *execution_id
                    || call.parent_run_id != run_id
                    || (require_active
                        && call.status
                            != super::agent_invocation_store::AgentInvocationStatus::Running)
                    || call.producer_epoch != self.owner_process_epoch()?
                    || (require_active && (call.outcome.is_some() || call.result.is_some()))
                    || envelope.execution_id.as_ref().map(|id| id.as_str())
                        != Some(execution_id.as_str())
                    || envelope.conversation_id.as_ref().map(|id| id.as_str())
                        != Some(call.conversation_id.as_str())
                    || envelope.turn_id.as_str() != call.turn_id
                {
                    return Err(StoreError::InvalidPlan("native child event contradicts admitted original invocation/session/source".into()));
                }
            }
            NativeAgentSource::Primary {
                turn_id,
                driver_execution_id,
            } => {
                let database = self.sqlite_database().ok_or_else(|| {
                    StoreError::InvalidPlan("native primary SQL owner absent".into())
                })?;
                let owner = super::work_arrangement::WorkRecordIdentity {
                    database_id: database.database_id().into(),
                    product_data_generation: database.product_data_generation().into(),
                    scope_id: state.run.workspace_id.clone(),
                    scope_generation: database.product_data_generation().into(),
                    owner_run_id: run_id.into(),
                    owner_conversation_id: state.run.conversation_id.clone(),
                };
                let binding = database
                    .read_blocking(None, |connection| {
                        super::work_arrangement::read_record::<NativePrimaryBinding>(
                            connection,
                            &owner,
                            "native_primary_source",
                            &native_primary_binding_id(turn_id),
                        )
                        .map_err(super::work_arrangement::react_error)
                    })?
                    .ok_or_else(|| {
                        StoreError::InvalidPlan(
                            "native primary original admitted source binding is absent".into(),
                        )
                    })?
                    .value;
                if binding.process_epoch != self.owner_process_epoch()?
                    || binding.turn_id != *turn_id
                    || binding.execution_id != *driver_execution_id
                    || envelope.execution_id.as_ref().map(|id| id.as_str())
                        != binding.execution_id.as_deref()
                    || envelope.turn_id.as_str() != binding.turn_id
                    || envelope.conversation_id.as_ref().map(|id| id.as_str())
                        != Some(binding.conversation_id.as_str())
                    || envelope.message_id.as_ref().map(|id| id.as_str())
                        != binding.message_id.as_deref()
                {
                    return Err(StoreError::InvalidPlan(
                        "native primary frame contradicts its original bound owner coordinates"
                            .into(),
                    ));
                }
                if require_active
                    && state
                        .continuation
                        .as_ref()
                        .and_then(|state| state.active_turn.as_ref())
                        .is_none_or(|turn| {
                            turn.turn_id != *turn_id || turn.status != RunTurnStatus::Running
                        })
                {
                    return Err(StoreError::InvalidPlan(
                        "fresh native primary source no longer owns its admitted RunTurn".into(),
                    ));
                }
            }
        }
        Ok(())
    }

    pub(crate) fn record_native_agent_batch_for(
        &self,
        run_id: &str,
        source: &NativeAgentSource,
        events: Vec<RuntimeJournalEvent>,
    ) -> Result<(), StoreError> {
        if events.is_empty() {
            return Ok(());
        }
        self.with_run_lock(run_id, || {
            self.get_run(run_id)?
                .ok_or_else(|| StoreError::RunNotFound(run_id.to_string()))?;
            let mut fresh = Vec::new();
            let mut identities = std::collections::BTreeMap::new();
            for event in events {
                let projected = event.project(1).map_err(|_| {
                    StoreError::InvalidPlan("native fact projection overflow".into())
                })?;
                let envelope = super::terminal_records::native_envelope(&projected)?;
                self.validate_native_agent_source(
                    run_id,
                    source,
                    &envelope,
                    projected
                        .payload
                        .get("agent")
                        .and_then(serde_json::Value::as_str),
                    false,
                )?;
                if projected.run_id != run_id || projected.timestamp != envelope.timestamp {
                    return Err(StoreError::InvalidPlan(
                        "native fact changed its original run/timestamp".into(),
                    ));
                }
                let id = envelope.event_id.to_string();
                let canonical = serde_json::to_value(&event)?;
                if let Some(previous) = identities.insert(id.clone(), canonical.clone()) {
                    if previous != canonical {
                        return Err(StoreError::InvalidPlan(
                            "native event identity conflicts inside its original batch".into(),
                        ));
                    }
                    continue;
                }
                if let Some(original) = self.shadow.current_native_fact(run_id, &id)? {
                    if original.payload == projected.payload
                        && original.step_id == projected.step_id
                    {
                        continue;
                    }
                    return Err(StoreError::InvalidPlan(
                        "native event identity conflicts with its committed original envelope"
                            .into(),
                    ));
                }
                self.validate_native_agent_source(
                    run_id,
                    source,
                    &envelope,
                    projected
                        .payload
                        .get("agent")
                        .and_then(serde_json::Value::as_str),
                    true,
                )?;
                fresh.push(event);
            }
            if fresh.is_empty() {
                return Ok(());
            }
            self.commit_runtime_events(run_id, fresh)
        })
    }

    /// Persist trigger/scheduling metadata without expanding the TaskRun state
    /// model. Consumers may rebuild this projection from the append-only event.
    pub fn record_trigger_metadata(
        &self,
        run_id: &str,
        source: &str,
        kind: &str,
        prompt: &str,
        priority: u8,
    ) -> Result<(), StoreError> {
        let _operation = self.shadow_operation()?;
        self.commit_runtime_event(RuntimeJournalEvent::for_append(
            run_id,
            None,
            RuntimeEventKind::Note,
            serde_json::json!({
                "kind": "trigger_metadata",
                "source": source,
                "task_kind": kind,
                "prompt": prompt,
                "priority": priority.min(10),
            }),
        ))
    }

    pub fn record_execution_path(
        &self,
        run_id: &str,
        observed_path: &str,
    ) -> Result<(), StoreError> {
        let _operation = self.shadow_operation()?;
        self.commit_runtime_event(RuntimeJournalEvent::for_append(
            run_id,
            None,
            RuntimeEventKind::Note,
            serde_json::json!({
                "kind": "execution_path",
                "observed_path": observed_path,
            }),
        ))
    }

    /// Persist a tool dispatch before execution. Raw arguments are deliberately
    /// excluded from the durable event to avoid leaking secrets or inflating
    /// the run file; `call_id` is the idempotency/correlation key.
    pub fn record_tool_started(
        &self,
        run_id: &str,
        execution_id: &str,
        call_id: &str,
        tool_name: &str,
        replay_safe: bool,
    ) -> Result<(), StoreError> {
        let _operation = self.shadow_operation()?;
        self.commit_runtime_event(RuntimeJournalEvent::for_append(
            run_id,
            Some(execution_id),
            RuntimeEventKind::ToolStarted,
            serde_json::json!({
                "execution_id": execution_id,
                "call_id": call_id,
                "tool_name": tool_name,
                "replay_safe": replay_safe,
            }),
        ))
    }

    /// Persist a tool terminal fact. The result preview is diagnostic only;
    /// canonical tool output remains in the agent checkpoint/transcript.
    #[allow(clippy::too_many_arguments)]
    pub fn record_tool_finished(
        &self,
        run_id: &str,
        execution_id: &str,
        call_id: &str,
        tool_name: &str,
        success: bool,
        result: &str,
        failure: Option<&echo_agent::tools::ToolFailure>,
    ) -> Result<(), StoreError> {
        let _operation = self.shadow_operation()?;
        let event_type = if success {
            RuntimeEventKind::ToolCompleted
        } else {
            RuntimeEventKind::ToolFailed
        };
        self.commit_runtime_event(RuntimeJournalEvent::for_append(
            run_id,
            Some(execution_id),
            event_type,
            serde_json::json!({
                "execution_id": execution_id,
                "call_id": call_id,
                "tool_name": tool_name,
                "success": success,
                "result_preview": bounded_event_text(result, 500),
                "result_chars": result.chars().count(),
                "failure": failure,
            }),
        ))
    }

    /// Current unresolved recovery barriers, folded from append-only events.
    /// 人工核对实际执行效果后解除该来源的恢复屏障；不重放工具、不伪造成功。
    pub fn resolve_recovery_execution(
        &self,
        run_id: &str,
        execution_id: Option<&str>,
        call_id: Option<&str>,
        decision: RecoveryDecision,
        reason: &str,
    ) -> Result<(), StoreError> {
        if reason.trim().is_empty() {
            return Err(StoreError::InvalidPlan(
                "execution recovery requires the explicit user's inspection reason".into(),
            ));
        }
        let user = crate::infra::load_or_create_cache_user_id();
        if user.trim().is_empty() {
            return Err(StoreError::InvalidPlan(
                "execution recovery original local user is unavailable".into(),
            ));
        }
        self.with_run_lock(run_id,||{
            let run=self.get_run(run_id)?.ok_or_else(||StoreError::RunNotFound(run_id.into()))?;
            if !matches!(
                run.status,
                TaskRunStatus::Paused | TaskRunStatus::Interrupted
            ) || self.is_run_active(run_id)
            {
                return Err(StoreError::InvalidPlan(
                    "execution recovery requires its original paused or interrupted, physically idle run"
                        .into(),
                ));
            }
            self.require_physical_owner_settled_locked(run_id)?;
            let original=self.list_recovery_blockers(run_id)?.into_iter().find(|blocker|blocker.execution_id.as_deref()==execution_id && blocker.call_id.as_deref()==call_id).ok_or_else(||StoreError::InvalidPlan("execution recovery target has no original source barrier".into()))?;
            self.commit_runtime_event(RuntimeJournalEvent::for_append(run_id,execution_id,RuntimeEventKind::RecoveryResolved,serde_json::json!({"execution_id":original.execution_id,"call_id":original.call_id,"tool_name":original.tool_name,"decision":decision.as_str(),"actor_user_id":user,"reason":reason,"effect":"only_original_recovery_barrier_released"})))
        })
    }

    pub fn list_recovery_blockers(&self, run_id: &str) -> Result<Vec<RecoveryBlocker>, StoreError> {
        Ok(self
            .get_run_state(run_id)?
            .ok_or_else(|| StoreError::RunNotFound(run_id.into()))?
            .event_index
            .recovery_blockers)
    }
}

impl TaskRuntimeStore {
    pub(crate) fn with_weixin_delivery_lock<R>(
        &self,
        run_id: &str,
        operation: impl FnOnce() -> Result<R, StoreError>,
    ) -> Result<R, StoreError> {
        self.with_run_lock(run_id, operation)
    }
}
