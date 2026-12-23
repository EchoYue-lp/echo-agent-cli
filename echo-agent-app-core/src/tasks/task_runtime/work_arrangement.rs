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

    pub(super) fn write<T>(
        &self,
        operation: impl FnOnce(&echo_agent::sqlite::rusqlite::Transaction<'_>) -> Result<T>,
    ) -> Result<T> {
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
            "SELECT workspace_id,conversation_id,status,revision,payload_content_id FROM echo_product_task_run WHERE run_id=?1 AND workspace_id=?2",
            params![identity.owner_run_id,identity.scope_id],
            |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?,row.get(4)?)),
        ).optional()?;
    let (scope, conversation, status, revision, content) = row.ok_or_else(|| {
        anyhow::anyhow!("ordinary work owner is missing or belongs to another scope")
    })?;
    let deleted: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM echo_product_task_record WHERE run_id=?1 AND record_kind='deletion')",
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
        "SELECT count(*) FROM echo_product_task_record WHERE run_id=?1 AND record_kind='authority'",
        [&identity.owner_run_id],
        |row| row.get(0),
    )?;
    ensure!(
        authority_count == 1,
        "ordinary work owner has conflicting current authority records"
    );
    let authority: Option<(Vec<u8>, String)> = connection.query_row(
            "SELECT position,payload_content_id FROM echo_product_task_record WHERE run_id=?1 AND record_kind='authority' AND record_id='current'",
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
        "SELECT conversation_id FROM echo_product_task_run WHERE run_id=?1 AND workspace_id=?2",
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
        "SELECT conversation_id FROM echo_product_task_run WHERE run_id=?1 AND workspace_id=?2",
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
        "SELECT status,position,payload_content_id FROM echo_product_task_record WHERE run_id=?1 AND record_kind=?2 AND record_id=?3",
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
            "INSERT INTO echo_product_task_record(run_id,record_kind,record_id,status,position,payload_content_id) VALUES(?1,?2,?3,?4,?5,?6)",
            params![owner.owner_run_id,kind,record.value.record_id(),record.value.status(),encode_sequence(next_revision).to_vec(),content_id],
        )?;
    } else {
        let changed = connection.execute(
            "UPDATE echo_product_task_record SET status=?4,position=?5,payload_content_id=?6 WHERE run_id=?1 AND record_kind=?2 AND record_id=?3 AND position=?7",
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
        "SELECT record_id FROM echo_product_task_record WHERE run_id=?1 AND record_kind=?2 AND record_id>?3 ORDER BY record_id LIMIT ?4",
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
                        "DELETE FROM echo_product_task_todo WHERE conversation_id=?1",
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
            "SELECT status,revision,payload_content_id FROM echo_product_task_todo WHERE conversation_id=?1 AND todo_id=?2",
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
            "INSERT INTO echo_product_task_todo(conversation_id,todo_id,status,revision,payload_content_id,updated_at) VALUES(?1,?2,?3,?4,?5,?6)",
            params![owner.owner_conversation_id, item.todo_id, item.status.as_str(), encode_sequence(next_revision).to_vec(), payload_content_id, now],
        )?
    } else {
        connection.execute(
            "UPDATE echo_product_task_todo SET status=?3,revision=?4,payload_content_id=?5,updated_at=?6 WHERE conversation_id=?1 AND todo_id=?2 AND revision=?7",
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
        "SELECT todo_id FROM echo_product_task_todo WHERE conversation_id=?1 AND todo_id>?2 ORDER BY todo_id LIMIT ?3",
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
mod tests;

#[cfg(test)]
mod persistent_generation_tests;
