//! 普通工作安排的当前事实。Todo 不拥有执行器，也不隐式创建正式任务节点。

use std::sync::Arc;

use anyhow::{Result, ensure};
use echo_agent::error::ReactError;
use echo_agent::sqlite::rusqlite::{Connection, OptionalExtension, params};
use echo_agent::sqlite::{
    CODEC_JSON, SqliteDatabase, decode_sequence, encode_sequence, get_content, put_json,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use super::store::TaskRuntimeStore;
use super::types::TaskRun;

/// 捕获原宿主一次确定的归属，不在后续调用中重新选择 GUI 焦点或数据库。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkRecordIdentity {
    pub database_id: String,
    pub product_data_generation: String,
    pub scope_id: String,
    pub scope_generation: String,
    pub owner_run_id: String,
    pub owner_conversation_id: String,
}

#[derive(Clone)]
pub(super) struct RunRecordOwner {
    pub(super) database: SqliteDatabase,
    pub(super) identity: WorkRecordIdentity,
    // 保持原 TaskRuntime/producer lease，不能从保活句柄反向寻找别的服务。
    _runtime: Arc<TaskRuntimeStore>,
}

pub(super) fn react_error(error: impl std::fmt::Display) -> ReactError {
    ReactError::Other(error.to_string())
}

pub(super) fn required(value: &str, field: &str) -> Result<()> {
    ensure!(!value.trim().is_empty(), "{field} must not be empty");
    Ok(())
}

pub(super) fn decode_value<T: DeserializeOwned>(connection: &Connection, id: &str) -> Result<T> {
    let (codec, bytes) = get_content(connection, id)?
        .ok_or_else(|| anyhow::anyhow!("work record content {id} is missing"))?;
    if codec == super::terminal_records::TASK_TEXT_CODEC {
        let value = super::terminal_records::decode_runtime_text(connection, &bytes)
            .map_err(react_error)?;
        return Ok(serde_json::from_value(value)?);
    }
    ensure!(
        codec == CODEC_JSON,
        "work record content has unsupported codec {codec}"
    );
    Ok(serde_json::from_slice(&bytes)?)
}

impl RunRecordOwner {
    pub(super) fn bind(
        runtime: Arc<TaskRuntimeStore>,
        run_id: &str,
        scope_generation: &str,
    ) -> Result<Self> {
        required(run_id, "owner run")?;
        required(scope_generation, "scope generation")?;
        let database = runtime.sqlite_database().ok_or_else(|| {
            anyhow::anyhow!("ordinary work requires the original SQLite TaskRuntime owner")
        })?;
        ensure!(
            scope_generation == database.product_data_generation(),
            "ordinary work scope generation does not match the original database product generation"
        );
        let run = runtime
            .get_run(run_id)?
            .ok_or_else(|| anyhow::anyhow!("ordinary work owner run does not exist"))?;
        ensure!(
            run.workspace_id == runtime.active_workspace_id(),
            "ordinary work belongs to another runtime scope"
        );
        let owner = Self {
            identity: WorkRecordIdentity {
                database_id: database.database_id().to_string(),
                product_data_generation: database.product_data_generation().to_string(),
                scope_id: run.workspace_id,
                scope_generation: scope_generation.to_string(),
                owner_run_id: run_id.to_string(),
                owner_conversation_id: run.conversation_id,
            },
            database,
            _runtime: runtime,
        };
        owner.read(|_| Ok(()))?;
        Ok(owner)
    }

    pub(super) fn producer_epoch(&self) -> Result<&'static str> {
        Ok(self._runtime.owner_process_epoch()?)
    }

    /// 每次事务都核当前 owner、原 logical scope 和真实权威内容；不从历史修补。
    pub(super) fn validate(&self, connection: &Connection) -> Result<()> {
        validate_record_identity(connection, &self.identity)
    }

    pub(super) fn read<T>(&self, operation: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        self.database
            .read_blocking(None, |connection| {
                self.validate(connection).map_err(react_error)?;
                operation(connection).map_err(react_error)
            })
            .map_err(Into::into)
    }

    pub(super) fn write<T>(&self, operation: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        self.database
            .transaction_blocking(None, |connection| {
                self.validate(connection).map_err(react_error)?;
                operation(connection).map_err(react_error)
            })
            .map_err(Into::into)
    }
}

pub(super) fn validate_record_identity(
    connection: &Connection,
    identity: &WorkRecordIdentity,
) -> Result<()> {
    validate_record_identity_for(connection, identity, false)
}

/// 备份只读验证保留合法删除事实；不会借此重新授予执行权限。
pub(super) fn validate_restore_identity(
    connection: &Connection,
    identity: &WorkRecordIdentity,
) -> Result<()> {
    validate_record_identity_for(connection, identity, true)
}

fn validate_record_identity_for(
    connection: &Connection,
    identity: &WorkRecordIdentity,
    retain_deleted: bool,
) -> Result<()> {
    let metadata: (String, String) = connection.query_row(
            "SELECT database_id,product_data_generation FROM echo_agent_database_metadata WHERE singleton=1",
            [], |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
    ensure!(
        metadata.0 == identity.database_id
            && metadata.1 == identity.product_data_generation
            && metadata.1 == identity.scope_generation,
        "ordinary work database identity or generation changed"
    );
    let row: Option<(String, String, String, Vec<u8>, String)> = connection.query_row(
            "SELECT workspace_id,conversation_id,status,revision,payload_content_id FROM echo_agent_task_run WHERE run_id=?1 AND workspace_id=?2",
            params![identity.owner_run_id,identity.scope_id],
            |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?,row.get(4)?)),
        ).optional()?;
    let (scope, conversation, status, revision, content) = row.ok_or_else(|| {
        anyhow::anyhow!("ordinary work owner is missing or belongs to another scope")
    })?;
    let deleted: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM echo_agent_task_record WHERE run_id=?1 AND record_kind='deletion')",
            [&identity.owner_run_id], |row| row.get(0),
        )?;
    ensure!(
        retain_deleted || !deleted,
        "ordinary work owner was deleted"
    );
    let run: TaskRun = decode_value(connection, &content)?;
    ensure!(
        run.run_id == identity.owner_run_id
            && scope == identity.scope_id
            && conversation == identity.owner_conversation_id
            && run.workspace_id == scope
            && run.conversation_id == conversation
            && run.status.as_str() == status,
        "ordinary work owner row disagrees with its typed current value"
    );
    let revision = decode_sequence(&revision)?;
    let authority_count: i64 = connection.query_row(
        "SELECT count(*) FROM echo_agent_task_record WHERE run_id=?1 AND record_kind='authority'",
        [&identity.owner_run_id],
        |row| row.get(0),
    )?;
    ensure!(
        authority_count == 1,
        "ordinary work owner has conflicting current authority records"
    );
    let authority: Option<(Vec<u8>, String)> = connection.query_row(
            "SELECT position,payload_content_id FROM echo_agent_task_record WHERE run_id=?1 AND record_kind='authority' AND record_id='current'",
            [&identity.owner_run_id], |row| Ok((row.get(0)?,row.get(1)?)),
        ).optional()?;
    let (position, content) =
        authority.ok_or_else(|| anyhow::anyhow!("ordinary work owner has no current authority"))?;
    let authority: super::business_tables::state::TaskRuntimeAuthorityRecord =
        decode_value(connection, &content)?;
    ensure!(
        authority.run_id == identity.owner_run_id
            && authority.conversation_id == conversation
            && authority.scope_id == scope
            && authority.revision == revision
            && authority.head_sequence == decode_sequence(&position)?
            && authority.head_sequence > 0,
        "ordinary work owner authority does not match its current head"
    );
    Ok(())
}

/// 沿同库、同logical scope的显式关联读取原owner坐标，不查registry或新建runtime。
pub(super) fn related_record_identity(
    connection: &Connection,
    original: &WorkRecordIdentity,
    run_id: &str,
) -> Result<WorkRecordIdentity> {
    required(run_id, "related original run")?;
    let conversation: String = connection.query_row(
        "SELECT conversation_id FROM echo_agent_task_run WHERE run_id=?1 AND workspace_id=?2",
        params![run_id, original.scope_id],
        |row| row.get(0),
    )?;
    Ok(WorkRecordIdentity {
        owner_run_id: run_id.to_string(),
        owner_conversation_id: conversation,
        ..original.clone()
    })
}

/// 普通Todo的原typed当前行校验；合法保留删除不授执行或完成资格。
#[cfg(test)]
pub(crate) fn validate_restore_record(
    connection: &Connection,
    owner: &WorkRecordIdentity,
    kind: &str,
    record_id: &str,
) -> Result<bool> {
    if kind != "work_todo" {
        return Ok(false);
    }
    validate_restore_identity(connection, owner)?;
    ensure!(
        read_session_todo(connection, owner, record_id)?.is_some(),
        "restored Todo current record disappeared"
    );
    Ok(true)
}

/// 借用原运行时的只读调用，原physical owner与生命周期由调用者继续持有。
pub(super) fn read_with_runtime<T>(
    runtime: &TaskRuntimeStore,
    run_id: &str,
    operation: impl FnOnce(&Connection, &WorkRecordIdentity) -> Result<T>,
) -> Result<T> {
    let database = runtime
        .sqlite_database()
        .ok_or_else(|| anyhow::anyhow!("ordinary work read requires its original SQLite owner"))?;
    let run = runtime
        .get_run(run_id)?
        .ok_or_else(|| anyhow::anyhow!("ordinary work read has no original Run"))?;
    ensure!(
        run.workspace_id == runtime.active_workspace_id(),
        "ordinary work read belongs to another runtime scope"
    );
    let identity = WorkRecordIdentity {
        database_id: database.database_id().to_string(),
        product_data_generation: database.product_data_generation().to_string(),
        scope_id: run.workspace_id,
        scope_generation: database.product_data_generation().to_string(),
        owner_run_id: run.run_id,
        owner_conversation_id: run.conversation_id,
    };
    database
        .read_blocking(None, |connection| {
            validate_record_identity(connection, &identity).map_err(react_error)?;
            operation(connection, &identity).map_err(react_error)
        })
        .map_err(Into::into)
}

pub(super) fn record_identity_in_connection(
    connection: &Connection,
    database: &SqliteDatabase,
    scope: &str,
    run_id: &str,
) -> Result<WorkRecordIdentity> {
    let conversation: String = connection.query_row(
        "SELECT conversation_id FROM echo_agent_task_run WHERE run_id=?1 AND workspace_id=?2",
        params![run_id, scope],
        |row| row.get(0),
    )?;
    let identity = WorkRecordIdentity {
        database_id: database.database_id().to_string(),
        product_data_generation: database.product_data_generation().to_string(),
        scope_id: scope.to_string(),
        scope_generation: database.product_data_generation().to_string(),
        owner_run_id: run_id.to_string(),
        owner_conversation_id: conversation,
    };
    validate_record_identity(connection, &identity)?;
    Ok(identity)
}

pub(super) trait CurrentWorkValue: Serialize + DeserializeOwned + PartialEq + Clone {
    fn record_id(&self) -> &str;
    fn status(&self) -> &str;
    fn validate(&self) -> Result<()>;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct CurrentWorkRecord<T> {
    pub(super) owner: WorkRecordIdentity,
    pub(super) revision: u64,
    pub(super) value: T,
}

pub(super) fn read_record<T: CurrentWorkValue>(
    connection: &Connection,
    owner: &WorkRecordIdentity,
    kind: &str,
    id: &str,
) -> Result<Option<CurrentWorkRecord<T>>> {
    let row: Option<(Option<String>, Vec<u8>, String)> = connection.query_row(
        "SELECT status,position,payload_content_id FROM echo_agent_task_record WHERE run_id=?1 AND record_kind=?2 AND record_id=?3",
        params![owner.owner_run_id,kind,id],
        |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?)),
    ).optional()?;
    let Some((status, position, content)) = row else {
        return Ok(None);
    };
    let size: i64 = connection.query_row(
        "SELECT byte_length FROM echo_agent_content_blob WHERE content_id=?1",
        [&content],
        |row| row.get(0),
    )?;
    ensure!(
        (0..=65_536).contains(&size),
        "ordinary work current payload exceeds its bounded size"
    );
    let record: CurrentWorkRecord<T> = decode_value(connection, &content)?;
    ensure!(
        record.owner == *owner
            && record.revision > 0
            && record.revision == decode_sequence(&position)?
            && record.value.record_id() == id
            && Some(record.value.status()) == status.as_deref(),
        "ordinary work record does not match its selected owner/row/revision/status"
    );
    record.value.validate()?;
    Ok(Some(record))
}

pub(super) fn save_record<T: CurrentWorkValue>(
    connection: &Connection,
    owner: &WorkRecordIdentity,
    kind: &str,
    value: T,
    expected_revision: u64,
) -> Result<CurrentWorkRecord<T>> {
    value.validate()?;
    let current: Option<CurrentWorkRecord<T>> =
        read_record(connection, owner, kind, value.record_id())?;
    let next_revision = expected_revision
        .checked_add(1)
        .ok_or_else(|| anyhow::anyhow!("ordinary work revision exhausted"))?;
    // 回应丢失的同值重试只返回原提交；不同内容仍按原修订拒绝。
    if let Some(current) = &current
        && current.revision == next_revision
        && current.value == value
    {
        return Ok(current.clone());
    }
    ensure!(
        current.as_ref().map_or(0, |record| record.revision) == expected_revision,
        "ordinary work revision conflict"
    );
    let record = CurrentWorkRecord {
        owner: owner.clone(),
        revision: next_revision,
        value,
    };
    let content_id = put_json(connection, CODEC_JSON, &record)?;
    let bytes: i64 = connection.query_row(
        "SELECT byte_length FROM echo_agent_content_blob WHERE content_id=?1",
        [&content_id],
        |row| row.get(0),
    )?;
    ensure!(
        (0..=65_536).contains(&bytes),
        "ordinary work current payload exceeds its bounded size"
    );
    if expected_revision == 0 {
        connection.execute(
            "INSERT INTO echo_agent_task_record(run_id,record_kind,record_id,status,position,payload_content_id) VALUES(?1,?2,?3,?4,?5,?6)",
            params![owner.owner_run_id,kind,record.value.record_id(),record.value.status(),encode_sequence(next_revision).to_vec(),content_id],
        )?;
    } else {
        let changed = connection.execute(
            "UPDATE echo_agent_task_record SET status=?4,position=?5,payload_content_id=?6 WHERE run_id=?1 AND record_kind=?2 AND record_id=?3 AND position=?7",
            params![owner.owner_run_id,kind,record.value.record_id(),record.value.status(),encode_sequence(next_revision).to_vec(),content_id,encode_sequence(expected_revision).to_vec()],
        )?;
        ensure!(
            changed == 1,
            "ordinary work current row changed during commit"
        );
    }
    Ok(record)
}

pub(super) fn list_record_ids(
    connection: &Connection,
    owner: &WorkRecordIdentity,
    kind: &str,
    after_id: Option<&str>,
    limit: u32,
) -> Result<(Vec<String>, Option<String>)> {
    ensure!(
        (1..=256).contains(&limit),
        "ordinary work page limit must be 1..256"
    );
    let mut statement = connection.prepare(
        "SELECT record_id FROM echo_agent_task_record WHERE run_id=?1 AND record_kind=?2 AND record_id>?3 ORDER BY record_id LIMIT ?4",
    )?;
    let mut ids = statement
        .query_map(
            params![
                owner.owner_run_id,
                kind,
                after_id.unwrap_or(""),
                i64::from(limit) + 1
            ],
            |row| row.get::<_, String>(0),
        )?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let next = if ids.len() > usize::try_from(limit)? {
        ids.pop();
        ids.last().cloned()
    } else {
        None
    };
    Ok((ids, next))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkTodoStatus {
    Pending,
    InProgress,
    Completed,
}

impl WorkTodoStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::InProgress => "in_progress",
            Self::Completed => "completed",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkTodoInput {
    pub todo_id: String,
    pub content: String,
    pub status: WorkTodoStatus,
}

impl CurrentWorkValue for WorkTodoInput {
    fn record_id(&self) -> &str {
        &self.todo_id
    }
    fn status(&self) -> &str {
        self.status.as_str()
    }
    fn validate(&self) -> Result<()> {
        required(&self.todo_id, "todo id")?;
        required(&self.content, "todo content")?;
        ensure!(
            self.todo_id.chars().count() <= 256 && self.content.chars().count() <= 4096,
            "ordinary todo exceeds its bounded id/content size"
        );
        Ok(())
    }
}

/// 主模型的工作进度；不携带执行者、依赖或正式节点 claim。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkTodo {
    pub owner: WorkRecordIdentity,
    #[serde(with = "decimal_u64")]
    pub revision: u64,
    #[serde(flatten)]
    pub item: WorkTodoInput,
}

impl From<CurrentWorkRecord<WorkTodoInput>> for WorkTodo {
    fn from(record: CurrentWorkRecord<WorkTodoInput>) -> Self {
        Self {
            owner: record.owner,
            revision: record.revision,
            item: record.value,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkTodoPage {
    pub items: Vec<WorkTodo>,
    pub next_after_id: Option<String>,
}

/// 复用原 SQLite 当前记录和生命周期，不拥有 DAG 或新的执行调度。
#[derive(Clone)]
pub struct WorkArrangementStore {
    owner: RunRecordOwner,
}

impl WorkArrangementStore {
    pub fn read_page(
        runtime: &TaskRuntimeStore,
        run_id: &str,
        after_id: Option<&str>,
        limit: u32,
    ) -> Result<WorkTodoPage> {
        read_with_runtime(runtime, run_id, |connection, owner| {
            let (ids, next_after_id) =
                list_session_todo_ids(connection, &owner.owner_conversation_id, after_id, limit)?;
            let items = ids
                .iter()
                .map(|id| {
                    read_session_todo(connection, owner, id)?.ok_or_else(|| {
                        anyhow::anyhow!("ordinary Todo disappeared inside its original read")
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            Ok(WorkTodoPage {
                items,
                next_after_id,
            })
        })
    }

    pub fn bind(
        runtime: Arc<TaskRuntimeStore>,
        run_id: &str,
        scope_generation: &str,
    ) -> Result<Self> {
        Ok(Self {
            owner: RunRecordOwner::bind(runtime, run_id, scope_generation)?,
        })
    }

    /// expected_revision=0 仅创建；普通完成勾选只更新这一行。
    pub fn update(&self, todo: WorkTodoInput, expected_revision: u64) -> Result<WorkTodo> {
        self.owner.write(|connection| {
            save_session_todo(connection, &self.owner.identity, todo, expected_revision)
        })
    }

    pub fn get(&self, todo_id: &str) -> Result<Option<WorkTodo>> {
        self.owner
            .read(|connection| read_session_todo(connection, &self.owner.identity, todo_id))
    }

    pub fn list(&self, after_id: Option<&str>, limit: u32) -> Result<WorkTodoPage> {
        self.owner.read(|connection| {
            let (ids, next_after_id) = list_session_todo_ids(
                connection,
                &self.owner.identity.owner_conversation_id,
                after_id,
                limit,
            )?;
            let items = ids
                .iter()
                .map(|id| {
                    read_session_todo(connection, &self.owner.identity, id)?
                        .ok_or_else(|| anyhow::anyhow!("ordinary todo disappeared inside its read"))
                })
                .collect::<Result<Vec<_>>>()?;
            Ok(WorkTodoPage {
                items,
                next_after_id,
            })
        })
    }
}

impl TaskRuntimeStore {
    /// Remove only the session Todo rows owned by this already captured
    /// TaskRuntime database. Aggregate conversation deletion calls this as its
    /// own idempotent short step before removing the Run rows.
    pub fn remove_conversation_work_todos(
        &self,
        conversation_id: &str,
    ) -> std::result::Result<usize, super::store::StoreError> {
        if conversation_id.trim().is_empty() {
            return Err(super::store::StoreError::InvalidPlan(
                "conversation Todo cleanup requires a nonempty original conversation id".into(),
            ));
        }
        let database = self.sqlite_database().ok_or_else(|| {
            super::store::StoreError::InvalidPlan(
                "conversation Todo cleanup requires its original SQLite owner".into(),
            )
        })?;
        let scope = self.active_workspace_id();
        if database
            .workspace_id()
            .is_some_and(|database_scope| database_scope != scope.as_str())
        {
            return Err(super::store::StoreError::InvalidPlan(
                "conversation Todo cleanup database differs from its original TaskRuntime scope"
                    .into(),
            ));
        }
        database
            .transaction_blocking(None, |connection| {
                connection
                    .execute(
                        "DELETE FROM echo_agent_work_todo WHERE conversation_id=?1",
                        [conversation_id],
                    )
                    .map_err(react_error)
            })
            .map_err(|error| super::store::StoreError::InvalidPlan(error.to_string()))
    }
}

fn read_session_todo(
    connection: &Connection,
    owner: &WorkRecordIdentity,
    todo_id: &str,
) -> Result<Option<WorkTodo>> {
    required(todo_id, "todo id")?;
    let row: Option<(String, Vec<u8>, String)> = connection
        .query_row(
            "SELECT status,revision,payload_content_id FROM echo_agent_work_todo WHERE conversation_id=?1 AND todo_id=?2",
            params![owner.owner_conversation_id, todo_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((status, revision, content_id)) = row else {
        return Ok(None);
    };
    let byte_length: i64 = connection.query_row(
        "SELECT byte_length FROM echo_agent_content_blob WHERE content_id=?1",
        [&content_id],
        |row| row.get(0),
    )?;
    ensure!(
        (0..=65_536).contains(&byte_length),
        "ordinary Todo current payload exceeds its bound"
    );
    let item: WorkTodoInput = decode_value(connection, &content_id)?;
    ensure!(
        item.todo_id == todo_id && item.status.as_str() == status,
        "ordinary Todo payload disagrees with its session current row"
    );
    item.validate()?;
    Ok(Some(WorkTodo {
        owner: owner.clone(),
        revision: decode_sequence(&revision)?,
        item,
    }))
}

fn save_session_todo(
    connection: &Connection,
    owner: &WorkRecordIdentity,
    item: WorkTodoInput,
    expected_revision: u64,
) -> Result<WorkTodo> {
    item.validate()?;
    let current = read_session_todo(connection, owner, &item.todo_id)?;
    let next_revision = expected_revision
        .checked_add(1)
        .ok_or_else(|| anyhow::anyhow!("ordinary Todo revision exhausted"))?;
    if let Some(current) = current.as_ref()
        && current.revision == next_revision
        && current.item == item
    {
        return Ok(current.clone());
    }
    ensure!(
        current.as_ref().map_or(0, |value| value.revision) == expected_revision,
        "ordinary Todo revision conflict"
    );
    let payload_content_id = put_json(connection, CODEC_JSON, &item)?;
    let byte_length: i64 = connection.query_row(
        "SELECT byte_length FROM echo_agent_content_blob WHERE content_id=?1",
        [&payload_content_id],
        |row| row.get(0),
    )?;
    ensure!(
        (0..=65_536).contains(&byte_length),
        "ordinary Todo current payload exceeds its bound"
    );
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
    let changed = if expected_revision == 0 {
        connection.execute(
            "INSERT INTO echo_agent_work_todo(conversation_id,todo_id,status,revision,payload_content_id,updated_at) VALUES(?1,?2,?3,?4,?5,?6)",
            params![owner.owner_conversation_id, item.todo_id, item.status.as_str(), encode_sequence(next_revision).to_vec(), payload_content_id, now],
        )?
    } else {
        connection.execute(
            "UPDATE echo_agent_work_todo SET status=?3,revision=?4,payload_content_id=?5,updated_at=?6 WHERE conversation_id=?1 AND todo_id=?2 AND revision=?7",
            params![owner.owner_conversation_id, item.todo_id, item.status.as_str(), encode_sequence(next_revision).to_vec(), payload_content_id, now, encode_sequence(expected_revision).to_vec()],
        )?
    };
    ensure!(
        changed == 1,
        "ordinary Todo current row changed during commit"
    );
    Ok(WorkTodo {
        owner: owner.clone(),
        revision: next_revision,
        item,
    })
}

fn list_session_todo_ids(
    connection: &Connection,
    conversation_id: &str,
    after_id: Option<&str>,
    limit: u32,
) -> Result<(Vec<String>, Option<String>)> {
    required(conversation_id, "conversation id")?;
    ensure!(
        (1..=256).contains(&limit),
        "ordinary Todo page limit must be 1..256"
    );
    let mut statement = connection.prepare(
        "SELECT todo_id FROM echo_agent_work_todo WHERE conversation_id=?1 AND todo_id>?2 ORDER BY todo_id LIMIT ?3",
    )?;
    let mut ids = statement
        .query_map(
            params![
                conversation_id,
                after_id.unwrap_or(""),
                i64::from(limit) + 1
            ],
            |row| row.get::<_, String>(0),
        )?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let next_after_id = if ids.len() > usize::try_from(limit)? {
        ids.pop();
        ids.last().cloned()
    } else {
        None
    };
    Ok((ids, next_after_id))
}

/// IPC/工具使用十进制字符串承载无损修订；SQL仍用原u64/BLOB8。
pub(super) mod decimal_u64 {
    use serde::{Deserialize, Deserializer, Serializer};
    pub fn serialize<S: Serializer>(value: &u64, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&value.to_string())
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
        let value = String::deserialize(deserializer)?;
        value.parse().map_err(serde::de::Error::custom)
    }
}

/// 只管理主模型的工作安排，不建立正式节点或调度Subagent。
pub struct WorkTodoUpdateTool {
    runtime: Option<Arc<TaskRuntimeStore>>,
}
/// 只读普通Todo当前行，和正式DAG任务列表分别表达。
pub struct WorkTodoListTool {
    runtime: Option<Arc<TaskRuntimeStore>>,
}

impl WorkTodoUpdateTool {
    pub fn new(runtime: Arc<TaskRuntimeStore>) -> Self {
        Self {
            runtime: Some(runtime),
        }
    }

    /// 子工具只消费本次调用已验证宿主作用域中的原 owner。
    pub fn from_invocation() -> Self {
        Self { runtime: None }
    }
}
impl WorkTodoListTool {
    pub fn new(runtime: Arc<TaskRuntimeStore>) -> Self {
        Self {
            runtime: Some(runtime),
        }
    }

    /// 子工具只消费本次调用已验证宿主作用域中的原 owner。
    pub fn from_invocation() -> Self {
        Self { runtime: None }
    }
}

/// 仅在本次已验证的宿主scope中取得原owner；绝不推导/创建run。
fn bound_tool_run(
    expected_runtime: Option<&Arc<TaskRuntimeStore>>,
    context: &echo_agent::tools::ToolContext,
) -> Result<(Arc<TaskRuntimeStore>, String, String)> {
    ensure!(
        context.tool_execution_scope.is_some(),
        "todo tool requires its original invocation scope"
    );
    let resources = crate::chat_resources::current_chat_resources()
        .ok_or_else(|| anyhow::anyhow!("todo tool invocation has no captured chat resources"))?;
    let original = resources
        .store
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("todo tool original TaskRuntime is unavailable"))?;
    if let Some(expected) = expected_runtime {
        ensure!(
            Arc::ptr_eq(original, expected),
            "todo tool belongs to another TaskRuntime owner"
        );
    }
    let runtime = original.clone();
    let run_id = context
        .run_id
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("todo tool requires a real admitted run"))?;
    let receipt = resources
        .workspace_io_receipt
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("todo tool requires its original workspace I/O receipt"))?;
    ensure!(
        receipt.matches_tool_context(context),
        "todo tool received another workspace generation"
    );
    ensure!(
        context.conversation_id.as_deref() == resources.conv_id.as_deref()
            && runtime.active_workspace_id() == resources.execution_scope.workspace_id(),
        "todo tool original conversation/scope changed"
    );
    let generation = runtime
        .sqlite_database()
        .ok_or_else(|| anyhow::anyhow!("todo tool original SQLite owner is unavailable"))?
        .product_data_generation()
        .to_string();
    Ok((runtime, run_id.clone(), generation))
}

impl echo_agent::tools::Tool for WorkTodoUpdateTool {
    fn name(&self) -> &str {
        "todo_update"
    }
    fn description(&self) -> &str {
        "Create or update a work-list item. Progress only; does not create DAG nodes, choose an Agent, or prove task completion."
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({"type":"object","properties":{"todo_id":{"type":"string"},"content":{"type":"string"},"status":{"type":"string","enum":["pending","in_progress","completed"]},"expected_revision":{"type":"string","description":"0 creates; otherwise the current item revision"}},"required":["todo_id","content","status","expected_revision"],"additionalProperties":false})
    }
    fn execute_with_context<'a>(
        &'a self,
        parameters: echo_agent::tools::ToolParameters,
        context: &'a echo_agent::tools::ToolContext,
    ) -> futures::future::BoxFuture<'a, echo_agent::error::Result<echo_agent::tools::ToolResult>>
    {
        let future = Box::pin(async move {
            let (runtime, run_id, generation) =
                bound_tool_run(self.runtime.as_ref(), context).map_err(react_error)?;
            let parsed = (|| -> Result<(WorkTodoInput, u64)> {
                let get = |name: &str| {
                    parameters
                        .get(name)
                        .and_then(serde_json::Value::as_str)
                        .ok_or_else(|| anyhow::anyhow!("{name} must be a string"))
                };
                let status = match get("status")? {
                    "pending" => WorkTodoStatus::Pending,
                    "in_progress" => WorkTodoStatus::InProgress,
                    "completed" => WorkTodoStatus::Completed,
                    _ => anyhow::bail!("unsupported work-list status"),
                };
                let revision = get("expected_revision")?.parse::<u64>()?;
                Ok((
                    WorkTodoInput {
                        todo_id: get("todo_id")?.to_string(),
                        content: get("content")?.to_string(),
                        status,
                    },
                    revision,
                ))
            })();
            let (todo, revision) = match parsed {
                Ok(value) => value,
                Err(error) => {
                    return Ok(echo_agent::tools::ToolResult::invalid_arguments(
                        error.to_string(),
                    ));
                }
            };
            let result = super::executor::TaskRuntimeOperation::new(runtime.clone())
                .run_owned("update ordinary work item", move || {
                    WorkArrangementStore::bind(runtime, &run_id, &generation)
                        .and_then(|store| store.update(todo, revision))
                        .map_err(|error| super::store::StoreError::InvalidPlan(error.to_string()))
                })
                .await
                .map_err(react_error)?;
            Ok(echo_agent::tools::ToolResult::success_json(
                serde_json::to_value(result).map_err(react_error)?,
            ))
        });
        match context.tool_execution_scope.as_ref() {
            Some(scope) => scope.scope(context, future),
            None => future,
        }
    }
}

impl echo_agent::tools::Tool for WorkTodoListTool {
    fn name(&self) -> &str {
        "todo_list"
    }
    fn description(&self) -> &str {
        "Read current work-list progress; entries do not represent Agent or formal DAG execution outcomes."
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({"type":"object","properties":{"after_id":{"type":"string"},"limit":{"type":"integer","minimum":1,"maximum":256}},"additionalProperties":false})
    }
    fn risk_level(&self) -> echo_agent::tools::ToolRiskLevel {
        echo_agent::tools::ToolRiskLevel::ReadOnly
    }
    fn execute_with_context<'a>(
        &'a self,
        parameters: echo_agent::tools::ToolParameters,
        context: &'a echo_agent::tools::ToolContext,
    ) -> futures::future::BoxFuture<'a, echo_agent::error::Result<echo_agent::tools::ToolResult>>
    {
        let future = Box::pin(async move {
            let (runtime, run_id, generation) =
                bound_tool_run(self.runtime.as_ref(), context).map_err(react_error)?;
            let after = match parameters.get("after_id") {
                None => None,
                Some(serde_json::Value::String(value)) => Some(value.clone()),
                _ => {
                    return Ok(echo_agent::tools::ToolResult::invalid_arguments(
                        "after_id must be a string",
                    ));
                }
            };
            let limit = match parameters.get("limit") {
                None => 100,
                Some(value) => match value
                    .as_u64()
                    .and_then(|value| u32::try_from(value).ok())
                    .filter(|value| (1..=256).contains(value))
                {
                    Some(value) => value,
                    None => {
                        return Ok(echo_agent::tools::ToolResult::invalid_arguments(
                            "limit must be an integer in 1..256",
                        ));
                    }
                },
            };
            let result = super::executor::TaskRuntimeOperation::new(runtime.clone())
                .run_owned("list ordinary work items", move || {
                    WorkArrangementStore::bind(runtime, &run_id, &generation)
                        .and_then(|store| store.list(after.as_deref(), limit))
                        .map_err(|error| super::store::StoreError::InvalidPlan(error.to_string()))
                })
                .await
                .map_err(react_error)?;
            Ok(echo_agent::tools::ToolResult::success_json(
                serde_json::to_value(result).map_err(react_error)?,
            ))
        });
        match context.tool_execution_scope.as_ref() {
            Some(scope) => scope.scope(context, future),
            None => future,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{AttendedMode, DomainProfile};
    use super::*;
    use echo_agent::sqlite::DatabaseKind;

    pub(super) fn fixture() -> Result<(SqliteDatabase, Arc<TaskRuntimeStore>)> {
        let database = SqliteDatabase::open_in_memory_core(
            DatabaseKind::Workspace,
            "ordinary-work-generation",
            Some("ordinary-work-scope"),
        )?;
        let runtime = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
            database.clone(),
            "ordinary-work-scope",
        )?);
        for (id, conversation_id) in [
            ("parent-one", "conversation-parent-one"),
            ("parent-one-followup", "conversation-parent-one"),
            ("parent-two", "conversation-parent-two"),
        ] {
            runtime.create_run(
                id,
                "ordinary-work-scope",
                conversation_id,
                "message",
                DomainProfile::General,
                "ordinary user goal",
                "chat",
                AttendedMode::Attended,
            )?;
        }
        Ok((database, runtime))
    }

    #[test]
    fn main_agent_todo_progress_never_creates_dag_or_completes_run() -> Result<()> {
        let (_, runtime) = fixture()?;
        let store =
            WorkArrangementStore::bind(runtime.clone(), "parent-one", "ordinary-work-generation")?;
        let before = runtime
            .get_run("parent-one")?
            .ok_or_else(|| anyhow::anyhow!("missing fixture run"))?;
        let created = store.update(
            WorkTodoInput {
                todo_id: "research".into(),
                content: "主模型自己完成🌿".into(),
                status: WorkTodoStatus::Pending,
            },
            0,
        )?;
        let done = store.update(
            WorkTodoInput {
                status: WorkTodoStatus::Completed,
                ..created.item
            },
            created.revision,
        )?;
        assert_eq!(done.item.status, WorkTodoStatus::Completed);
        assert_eq!(
            serde_json::to_value(&done)?
                .get("revision")
                .and_then(serde_json::Value::as_str),
            Some("2")
        );
        let after = runtime
            .get_run("parent-one")?
            .ok_or_else(|| anyhow::anyhow!("missing fixture run"))?;
        assert_eq!(before.status, after.status);
        assert!(serde_json::to_value(&after)?.get("plan_id").is_none());
        let database = runtime
            .sqlite_database()
            .ok_or_else(|| anyhow::anyhow!("original SQL owner missing"))?;
        let graphs:i64=database.read_blocking(None,|connection|connection.query_row("SELECT count(*) FROM sqlite_schema WHERE name IN ('echo_agent_plan_task','echo_agent_task_dependency','echo_agent_subagent_run')",[],|row|row.get(0)).map_err(react_error))?;
        assert_eq!(graphs, 0);
        assert_eq!(store.list(None, 1)?.items.len(), 1);
        assert_eq!(
            WorkArrangementStore::read_page(runtime.as_ref(), "parent-one", None, 1)?
                .items
                .len(),
            1
        );
        Ok(())
    }

    #[test]
    fn todo_is_shared_by_followup_runs_only_within_the_original_database_conversation() -> Result<()>
    {
        let (database, runtime) = fixture()?;
        let first =
            WorkArrangementStore::bind(runtime.clone(), "parent-one", "ordinary-work-generation")?;
        let created = first.update(
            WorkTodoInput {
                todo_id: "continue-research".into(),
                content: "check the saved result".into(),
                status: WorkTodoStatus::InProgress,
            },
            0,
        )?;

        let followup = WorkArrangementStore::bind(
            runtime.clone(),
            "parent-one-followup",
            "ordinary-work-generation",
        )?;
        let page = followup.list(None, 10)?;
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].owner.owner_run_id, "parent-one-followup");
        assert_eq!(page.items[0].revision, created.revision);
        assert_eq!(page.items[0].item, created.item);

        let completed = followup.update(
            WorkTodoInput {
                status: WorkTodoStatus::Completed,
                ..created.item
            },
            created.revision,
        )?;
        assert_eq!(completed.revision, 2);
        let from_original_run = first
            .get("continue-research")?
            .ok_or_else(|| anyhow::anyhow!("original run no longer sees its session Todo"))?;
        assert_eq!(from_original_run.revision, completed.revision);
        assert_eq!(from_original_run.item, completed.item);
        assert_eq!(from_original_run.owner.owner_run_id, "parent-one");
        assert!(
            first
                .update(
                    WorkTodoInput {
                        todo_id: completed.item.todo_id.clone(),
                        content: "stale writer payload".into(),
                        status: completed.item.status,
                    },
                    1,
                )
                .is_err_and(|error| error.to_string().contains("revision conflict"))
        );

        let unrelated =
            WorkArrangementStore::bind(runtime.clone(), "parent-two", "ordinary-work-generation")?;
        assert!(unrelated.list(None, 10)?.items.is_empty());
        let rows: i64 = database.read_blocking(None, |connection| {
            connection
                .query_row(
                    "SELECT count(*) FROM echo_agent_work_todo WHERE conversation_id='conversation-parent-one'",
                    [],
                    |row| row.get(0),
                )
                .map_err(react_error)
        })?;
        assert_eq!(rows, 1, "multiple Runs must update one session current row");
        Ok(())
    }

    #[test]
    fn identical_conversation_ids_in_distinct_sqlite_owners_do_not_share_todos() -> Result<()> {
        let (first_database, first_runtime) = fixture()?;
        let first = WorkArrangementStore::bind(
            first_runtime.clone(),
            "parent-one",
            "ordinary-work-generation",
        )?;
        first.update(
            WorkTodoInput {
                todo_id: "private-item".into(),
                content: "first physical owner".into(),
                status: WorkTodoStatus::Pending,
            },
            0,
        )?;

        let second_database = SqliteDatabase::open_in_memory_core(
            DatabaseKind::Workspace,
            "ordinary-work-generation-second",
            Some("ordinary-work-scope"),
        )?;
        let second_runtime = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
            second_database,
            "ordinary-work-scope",
        )?);
        second_runtime.create_run(
            "parent-one",
            "ordinary-work-scope",
            "conversation-parent-one",
            "message",
            DomainProfile::General,
            "same logical session id, another database",
            "chat",
            AttendedMode::Attended,
        )?;
        let second = WorkArrangementStore::bind(
            second_runtime,
            "parent-one",
            "ordinary-work-generation-second",
        )?;
        assert!(second.list(None, 10)?.items.is_empty());
        second.update(
            WorkTodoInput {
                todo_id: "private-item".into(),
                content: "second physical owner".into(),
                status: WorkTodoStatus::Completed,
            },
            0,
        )?;
        assert_eq!(
            first.get("private-item")?.map(|todo| todo.item.content),
            Some("first physical owner".into())
        );
        assert_eq!(first_database.workspace_id(), Some("ordinary-work-scope"));
        Ok(())
    }

    #[test]
    fn task_runtime_conversation_cleanup_is_idempotent_and_scope_bound() -> Result<()> {
        let (database, runtime) = fixture()?;
        for (run_id, todo_id) in [
            ("parent-one", "first-run-todo"),
            ("parent-one-followup", "followup-run-todo"),
            ("parent-two", "other-conversation-todo"),
        ] {
            WorkArrangementStore::bind(runtime.clone(), run_id, "ordinary-work-generation")?
                .update(
                    WorkTodoInput {
                        todo_id: todo_id.into(),
                        content: format!("todo from {run_id}"),
                        status: WorkTodoStatus::Pending,
                    },
                    0,
                )?;
        }
        assert_eq!(
            runtime.remove_conversation_work_todos("conversation-parent-one")?,
            2
        );
        assert_eq!(
            runtime.remove_conversation_work_todos("conversation-parent-one")?,
            0,
            "aggregate deletion retry is an idempotent no-op"
        );
        assert!(
            WorkArrangementStore::bind(
                runtime.clone(),
                "parent-one-followup",
                "ordinary-work-generation",
            )?
            .list(None, 10)?
            .items
            .is_empty()
        );
        assert_eq!(
            WorkArrangementStore::bind(runtime.clone(), "parent-two", "ordinary-work-generation",)?
                .list(None, 10)?
                .items
                .len(),
            1
        );
        let rows: i64 = database.read_blocking(None, |connection| {
            connection
                .query_row("SELECT count(*) FROM echo_agent_work_todo", [], |row| {
                    row.get(0)
                })
                .map_err(react_error)
        })?;
        assert_eq!(rows, 1);
        assert!(runtime.remove_conversation_work_todos("  ").is_err());
        Ok(())
    }

    #[test]
    fn concurrent_todo_writers_observe_one_atomic_entity_revision() -> Result<()> {
        let (_, runtime) = fixture()?;
        let store = WorkArrangementStore::bind(runtime, "parent-one", "ordinary-work-generation")?;
        store.update(
            WorkTodoInput {
                todo_id: "item".into(),
                content: "original".into(),
                status: WorkTodoStatus::Pending,
            },
            0,
        )?;
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let handles = ["writer-a", "writer-b"]
            .into_iter()
            .map(|content| {
                let store = store.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    store
                        .update(
                            WorkTodoInput {
                                todo_id: "item".into(),
                                content: content.into(),
                                status: WorkTodoStatus::InProgress,
                            },
                            1,
                        )
                        .is_ok()
                })
            })
            .collect::<Vec<_>>();
        let mut successes = 0;
        for handle in handles {
            if handle
                .join()
                .map_err(|_| anyhow::anyhow!("todo writer thread failed"))?
            {
                successes += 1;
            }
        }
        assert_eq!(successes, 1);
        assert_eq!(store.get("item")?.map(|value| value.revision), Some(2));
        Ok(())
    }

    #[test]
    fn todo_rollback_keeps_original_current_fact_and_canonical_swap_is_rejected() -> Result<()> {
        let (database, runtime) = fixture()?;
        let store =
            WorkArrangementStore::bind(runtime.clone(), "parent-one", "ordinary-work-generation")?;
        for id in ["a", "b"] {
            store.update(
                WorkTodoInput {
                    todo_id: id.into(),
                    content: format!("item {id}"),
                    status: WorkTodoStatus::Pending,
                },
                0,
            )?;
        }
        database.transaction_blocking(None,|connection|connection.execute_batch("CREATE TRIGGER refuse_todo_update BEFORE UPDATE ON echo_agent_work_todo BEGIN SELECT RAISE(ABORT,'original todo write refusal'); END;").map_err(react_error))?;
        assert!(
            store
                .update(
                    WorkTodoInput {
                        todo_id: "a".into(),
                        content: "cannot commit".into(),
                        status: WorkTodoStatus::Completed
                    },
                    1
                )
                .is_err()
        );
        assert_eq!(
            store.get("a")?.map(|value| value.item.content),
            Some("item a".into())
        );
        database.transaction_blocking(None,|connection|connection.execute_batch("DROP TRIGGER refuse_todo_update; UPDATE echo_agent_work_todo SET payload_content_id=(SELECT payload_content_id FROM echo_agent_work_todo WHERE conversation_id='conversation-parent-one' AND todo_id='b') WHERE conversation_id='conversation-parent-one' AND todo_id='a';").map_err(react_error))?;
        assert!(store.get("a").is_err());
        assert!(WorkArrangementStore::bind(runtime, "parent-one", "another-generation").is_err());
        Ok(())
    }

    #[tokio::test]
    async fn todo_tools_reject_missing_invocation_owner_without_creating_runs() -> Result<()> {
        use echo_agent::tools::Tool;
        let (database, runtime) = fixture()?;
        let tool = WorkTodoUpdateTool::new(runtime);
        assert!(
            tool.execute_with_context(Default::default(), &Default::default())
                .await
                .is_err()
        );
        assert!(
            WorkTodoUpdateTool::from_invocation()
                .execute_with_context(Default::default(), &Default::default())
                .await
                .is_err()
        );
        assert!(
            WorkTodoListTool::from_invocation()
                .execute_with_context(Default::default(), &Default::default())
                .await
                .is_err()
        );
        let count: i64 = database.read_blocking(None, |connection| {
            connection
                .query_row("SELECT count(*) FROM echo_agent_work_todo", [], |row| {
                    row.get(0)
                })
                .map_err(react_error)
        })?;
        assert_eq!(count, 0);
        Ok(())
    }
}

#[cfg(test)]
mod persistent_generation_tests {
    use super::super::agent_invocation_store::{
        AgentInvocationInput, AgentInvocationOutcome, AgentInvocationStatus, AgentInvocationStore,
        AgentSession, AgentSessionInput,
    };
    use super::super::{AttendedMode, DomainProfile};
    use super::*;
    use echo_agent::tools::{Tool, ToolContext};

    struct ReceiptSink;
    impl crate::chat_driver::ChatSink for ReceiptSink {
        fn on_event(&self, _event: crate::chat_driver::ChatDriverEvent) -> bool {
            true
        }
    }

    fn context(
        runtime: Arc<TaskRuntimeStore>,
        root: &std::path::Path,
        turn: &str,
    ) -> Result<ToolContext> {
        let receipt = crate::state::ScopedWorkspaceIoReceipt::global_for_test(root);
        let guards = receipt.invocation().resource_guards();
        let resources = Arc::new(crate::chat_resources::ChatResources {
            notification_source: None,
            execution_scope: crate::workspace::WorkspaceExecutionScope::global(root),
            workspace_io_receipt: Some(receipt),
            pool: None,
            store: Some(runtime),
            sink: Arc::new(ReceiptSink),
            webhook_emitter: None,
            conv_id: Some("parent-conversation".into()),
            root_message_id: "message".into(),
            attachments: Vec::new(),
            cancel: echo_agent::agent::CancellationToken::new(),
            review_integration: None,
            memory_generation: None,
            human_loop_provider: None,
        });
        let execution = format!("execution-{turn}");
        let identity = echo_agent::agent::EventIdentity::new("fresh-receipt-stream", turn)?
            .with_conversation_id("parent-conversation")?
            .with_run_id("owner")?
            .with_message_id("message")?
            .with_execution_id(execution.clone())?;
        let scope = crate::chat_resources::ChatToolExecutionScope::capture(resources, identity)
            .map_err(anyhow::Error::msg)?;
        Ok(ToolContext {
            tool_execution_scope: Some(scope),
            resource_guards: guards,
            conversation_id: Some("parent-conversation".into()),
            run_id: Some("owner".into()),
            turn_id: Some(turn.into()),
            message_id: Some("message".into()),
            execution_id: Some(execution),
            ..Default::default()
        })
    }

    fn call(
        execution: &str,
        status: AgentInvocationStatus,
        outcome: Option<AgentInvocationOutcome>,
    ) -> AgentInvocationInput {
        AgentInvocationInput {
            execution_id: execution.into(),
            session_id: "session".into(),
            parent_run_id: "owner".into(),
            parent_execution_id: Some(format!("parent-{execution}")),
            turn_id: format!("turn-{execution}"),
            status,
            outcome,
            result: None,
        }
    }

    #[tokio::test]
    async fn fresh_receipt_after_cold_reopen_uses_persisted_database_generation_without_rewriting_session()
    -> Result<()> {
        const GENERATION: &str = "persistent-database-product-generation";
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("state.sqlite");
        let original_session: AgentSession;
        {
            let database = SqliteDatabase::open_workspace_core(&path, GENERATION, "global")?;
            let runtime = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
                database.clone(),
                "global",
            )?);
            runtime.create_run(
                "owner",
                "global",
                "parent-conversation",
                "message",
                DomainProfile::General,
                "ordinary resumed work",
                "chat",
                AttendedMode::Attended,
            )?;
            let context = context(runtime.clone(), directory.path(), "first-turn")?;
            let mut parameters = echo_agent::tools::ToolParameters::new();
            parameters.insert("todo_id".into(), serde_json::json!("item"));
            parameters.insert("content".into(), serde_json::json!("durable work progress"));
            parameters.insert("status".into(), serde_json::json!("pending"));
            parameters.insert("expected_revision".into(), serde_json::json!("0"));
            let result = WorkTodoUpdateTool::from_invocation()
                .execute_with_context(parameters, &context)
                .await?;
            ensure!(
                result.success,
                "ordinary todo creation through original host scope failed"
            );
            let store = AgentInvocationStore::bind(runtime, "owner", GENERATION)?;
            original_session = store.register_session(AgentSessionInput {
                session_id: "session".into(),
                agent_id: "agent".into(),
                agent_role: "researcher".into(),
                conversation_id: "child-conversation".into(),
            })?;
            store.record_call(call("first", AgentInvocationStatus::Accepted, None), 0)?;
            store.record_call(call("first", AgentInvocationStatus::Running, None), 1)?;
            store.record_call(
                call(
                    "first",
                    AgentInvocationStatus::Settled,
                    Some(AgentInvocationOutcome::Failed),
                ),
                2,
            )?;
        }
        let database = SqliteDatabase::open_workspace_core(&path, GENERATION, "global")?;
        let runtime = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
            database.clone(),
            "global",
        )?);
        let fresh_receipt =
            crate::state::ScopedWorkspaceIoReceipt::global_for_test(directory.path());
        assert_ne!(
            fresh_receipt.host_generation(),
            database.product_data_generation()
        );
        assert!(
            WorkArrangementStore::bind(runtime.clone(), "owner", fresh_receipt.host_generation())
                .is_err()
        );
        let fresh_context = context(runtime.clone(), directory.path(), "cold-new-turn")?;
        let result = WorkTodoListTool::from_invocation()
            .execute_with_context(Default::default(), &fresh_context)
            .await?;
        ensure!(
            result.success,
            "cold current Todo read through fresh host receipt failed"
        );
        let todo = WorkArrangementStore::bind(runtime.clone(), "owner", GENERATION)?
            .get("item")?
            .ok_or_else(|| anyhow::anyhow!("cold Todo missing"))?;
        assert_eq!(todo.owner.scope_generation, GENERATION);
        let store = AgentInvocationStore::locate_session(runtime, "session", GENERATION)?
            .ok_or_else(|| anyhow::anyhow!("cold settled session missing"))?;
        assert_eq!(store.session("session")?, Some(original_session));
        let continued =
            store.record_call(call("after-cold", AgentInvocationStatus::Accepted, None), 0)?;
        assert_eq!(continued.owner.scope_generation, GENERATION);
        assert_eq!(continued.owner.product_data_generation, GENERATION);
        Ok(())
    }
}
