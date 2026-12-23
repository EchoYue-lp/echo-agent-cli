//! 独立子会话和普通 Agent 调用的当前记录，复用原 Run owner。
//! 应用无图调用保留自己的准入、结果和控制，不制造正式节点或另一份终态。

use std::sync::Arc;

use anyhow::{Result, bail, ensure};
use echo_agent::sqlite::rusqlite::{Connection, params};
use echo_agent::sqlite::{CODEC_JSON, decode_sequence, encode_sequence, put_json};
use serde::{Deserialize, Serialize};

use super::store::TaskRuntimeStore;
use super::work_arrangement::{
    CurrentWorkRecord, CurrentWorkValue, RunRecordOwner, WorkRecordIdentity, list_record_ids,
    read_record, required, save_record,
};

const SESSION_KIND: &str = "agent_session";
const CALL_KIND: &str = "agent_invocation";
const SESSION_HEAD_KIND: &str = "session_active_invocation";

/// 只索引该子会话最近获准的调用；真实运行/UNKNOWN/终态始终读调用当前行。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SessionInvocationHead {
    session_id: String,
    execution_id: Option<String>,
}

impl CurrentWorkValue for SessionInvocationHead {
    fn record_id(&self) -> &str {
        &self.session_id
    }
    fn status(&self) -> &str {
        "bound"
    }
    fn validate(&self) -> Result<()> {
        required(&self.session_id, "session admission identity")?;
        ensure!(
            self.session_id.chars().count() <= 512,
            "session admission identity is too large"
        );
        if let Some(execution) = &self.execution_id {
            required(execution, "session admission execution")?;
            ensure!(
                execution.chars().count() <= 512,
                "session admission execution is too large"
            );
        }
        Ok(())
    }
}

fn session_head(
    connection: &Connection,
    owner: &WorkRecordIdentity,
    session_id: &str,
) -> Result<CurrentWorkRecord<SessionInvocationHead>> {
    read_record(connection, owner, SESSION_HEAD_KIND, session_id)?.ok_or_else(|| {
        anyhow::anyhow!(
            "agent session lost its original admission pointer; execution remains blocked"
        )
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSessionInput {
    pub session_id: String,
    pub agent_id: String,
    pub agent_role: String,
    pub conversation_id: String,
}

impl CurrentWorkValue for AgentSessionInput {
    fn record_id(&self) -> &str {
        &self.session_id
    }
    fn status(&self) -> &str {
        "registered"
    }
    fn validate(&self) -> Result<()> {
        for (name, value) in [
            ("session", &self.session_id),
            ("agent", &self.agent_id),
            ("role", &self.agent_role),
            ("conversation", &self.conversation_id),
        ] {
            required(value, name)?;
            ensure!(
                value.chars().count() <= 512,
                "agent session identity exceeds its bounded size"
            );
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSession {
    pub owner: WorkRecordIdentity,
    #[serde(with = "super::work_arrangement::decimal_u64")]
    pub revision: u64,
    #[serde(flatten)]
    pub session: AgentSessionInput,
}

impl From<CurrentWorkRecord<AgentSessionInput>> for AgentSession {
    fn from(record: CurrentWorkRecord<AgentSessionInput>) -> Self {
        Self {
            owner: record.owner,
            revision: record.revision,
            session: record.value,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentInvocationStatus {
    Accepted,
    Running,
    Paused,
    Settled,
}

impl AgentInvocationStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Running => "running",
            Self::Paused => "paused",
            Self::Settled => "settled",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentInvocationOutcome {
    Completed,
    Failed,
    Cancelled,
    Interrupted,
    Unknown,
    Rejected,
}

/// 原结果事件及其精确调用来源；结果正文独立进共享 content pool。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentInvocationResultInput {
    pub source_execution_id: String,
    pub source_event_id: Option<String>,
    pub value: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentInvocationResultRef {
    pub source_execution_id: String,
    pub source_event_id: Option<String>,
    pub content_id: String,
    #[serde(with = "super::work_arrangement::decimal_u64")]
    pub byte_length: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentInvocationInput {
    pub execution_id: String,
    pub session_id: String,
    pub parent_run_id: String,
    pub parent_execution_id: Option<String>,
    pub turn_id: String,
    pub status: AgentInvocationStatus,
    pub outcome: Option<AgentInvocationOutcome>,
    pub result: Option<AgentInvocationResultInput>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentInvocationValue {
    /// 来自原运行owner的真实进程epoch，不由调用者声明或在冷恢复中换签。
    pub producer_epoch: String,
    pub execution_id: String,
    pub session_id: String,
    pub agent_id: String,
    pub agent_role: String,
    pub conversation_id: String,
    pub parent_run_id: String,
    pub parent_execution_id: Option<String>,
    pub turn_id: String,
    pub status: AgentInvocationStatus,
    pub outcome: Option<AgentInvocationOutcome>,
    pub result: Option<AgentInvocationResultRef>,
}

impl CurrentWorkValue for AgentInvocationValue {
    fn record_id(&self) -> &str {
        &self.execution_id
    }
    fn status(&self) -> &str {
        self.status.as_str()
    }
    fn validate(&self) -> Result<()> {
        for (name, value) in [
            ("producer epoch", &self.producer_epoch),
            ("execution", &self.execution_id),
            ("session", &self.session_id),
            ("agent", &self.agent_id),
            ("role", &self.agent_role),
            ("conversation", &self.conversation_id),
            ("parent run", &self.parent_run_id),
            ("turn", &self.turn_id),
        ] {
            required(value, name)?;
            ensure!(
                value.chars().count() <= 512,
                "agent invocation identity exceeds its bounded size"
            );
        }
        if let Some(parent) = &self.parent_execution_id {
            required(parent, "parent execution")?;
            ensure!(
                parent.chars().count() <= 512 && parent != &self.execution_id,
                "agent invocation parent identity is invalid"
            );
        }
        ensure!(
            (self.status == AgentInvocationStatus::Settled) == self.outcome.is_some(),
            "settled invocation requires its real outcome; active invocation cannot claim an outcome"
        );
        ensure!(
            self.status == AgentInvocationStatus::Settled || self.result.is_none(),
            "active invocation cannot claim a terminal result"
        );
        if let Some(result) = &self.result {
            ensure!(
                result.source_execution_id == self.execution_id,
                "agent result belongs to another execution"
            );
            if let Some(source) = &result.source_event_id {
                required(source, "result source event")?;
                ensure!(
                    source.chars().count() <= 512,
                    "agent result source identity is too large"
                );
            }
            required(&result.content_id, "result content")?;
            ensure!(
                result.sha256.len() == 64 && result.sha256.chars().all(|c| c.is_ascii_hexdigit()),
                "agent result SHA is invalid"
            );
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentInvocation {
    pub owner: WorkRecordIdentity,
    #[serde(with = "super::work_arrangement::decimal_u64")]
    pub revision: u64,
    #[serde(flatten)]
    pub invocation: AgentInvocationValue,
}

/// 执行租约与会话归属使用同一短事务。提交失败不得发布半个调用。
fn persist_execution(
    transaction: &echo_agent::sqlite::rusqlite::Transaction<'_>,
    scope_id: &str,
    value: &AgentInvocationValue,
) -> Result<()> {
    use echo_agent::execution::{ExecutionAdmission, ExecutionKind, TerminalStatus};
    use echo_agent::sqlite::execution;

    let id = echo_agent::execution::agent_execution_id(scope_id, &value.execution_id);
    let kind = ExecutionKind::Subagent;
    match value.status {
        AgentInvocationStatus::Accepted => {
            let lease = execution::admit_in(
                transaction,
                ExecutionAdmission {
                    execution_id: id.clone(),
                    scope_id: scope_id.to_owned(),
                    parent_execution_id: value
                        .parent_execution_id
                        .as_deref()
                        .map(|parent| echo_agent::execution::agent_execution_id(scope_id, parent)),
                    kind,
                    payload_ref: None,
                },
            )?;
            ensure!(
                lease.owner.producer_epoch == value.producer_epoch,
                "execution producer changed during admission"
            );
        }
        AgentInvocationStatus::Running | AgentInvocationStatus::Paused => {
            execution::start_current_in(transaction, &id, kind)?;
        }
        AgentInvocationStatus::Settled => {
            let (status, reason) = match value.outcome {
                Some(AgentInvocationOutcome::Completed) => (TerminalStatus::Settled, "completed"),
                Some(AgentInvocationOutcome::Failed) => (TerminalStatus::Settled, "failed"),
                Some(AgentInvocationOutcome::Rejected) => (TerminalStatus::Cancelled, "rejected"),
                Some(AgentInvocationOutcome::Cancelled) => (TerminalStatus::Cancelled, "cancelled"),
                Some(AgentInvocationOutcome::Unknown) => (TerminalStatus::Unknown, "unknown"),
                Some(AgentInvocationOutcome::Interrupted) => {
                    (TerminalStatus::Unknown, "interrupted")
                }
                None => bail!("missing invocation outcome"),
            };
            execution::settle_current_in(transaction, &id, kind, status, reason)?;
        }
    }
    Ok(())
}

impl From<CurrentWorkRecord<AgentInvocationValue>> for AgentInvocation {
    fn from(record: CurrentWorkRecord<AgentInvocationValue>) -> Self {
        Self {
            owner: record.owner,
            revision: record.revision,
            invocation: record.value,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentInvocationPage {
    pub items: Vec<AgentInvocation>,
    /// 游标覆盖本次实际扫描的前缀；session筛选后空页也可能仍有下一页。
    pub next_after_id: Option<String>,
}

#[derive(Clone)]
pub struct AgentInvocationStore {
    owner: RunRecordOwner,
}

/// 原宿主在进入工具事务前捕获的调用坐标；不携带服务或另一份当前状态。
pub(crate) struct AgentInvocationEffectSource<'a> {
    pub(crate) parent_owner: &'a WorkRecordIdentity,
    pub(crate) session_id: &'a str,
    pub(crate) execution_id: &'a str,
    pub(crate) conversation_id: &'a str,
    pub(crate) turn_id: &'a str,
    pub(crate) role: Option<&'a str>,
    pub(crate) producer_epoch: &'a str,
}

impl AgentInvocationStore {
    /// 与原 ToolRepo/GoalStart 共用调用者的事务，绝不重入数据库或重选稳定owner。
    pub(crate) fn validate_effect_source(
        connection: &Connection,
        source: AgentInvocationEffectSource<'_>,
    ) -> Result<()> {
        super::work_arrangement::validate_record_identity(connection, source.parent_owner)?;
        required(source.producer_epoch, "original effect producer epoch")?;
        let role = source
            .role
            .ok_or_else(|| anyhow::anyhow!("child effect lost its selected role"))?;
        required(role, "original effect role")?;
        let link = read_record::<AgentInvocationLink>(
            connection,
            source.parent_owner,
            LINK_KIND,
            source.execution_id,
        )?
        .ok_or_else(|| anyhow::anyhow!("child effect lost its original source-parent link"))?;
        ensure!(
            link.value.session_id == source.session_id,
            "child effect source-parent link belongs to another session"
        );
        let owner = super::work_arrangement::related_record_identity(
            connection,
            source.parent_owner,
            &link.value.stable_owner_run_id,
        )?;
        super::work_arrangement::validate_record_identity(connection, &owner)?;
        let call = read_call_for_owner(connection, &owner, source.execution_id)?
            .ok_or_else(|| anyhow::anyhow!("child effect has no original invocation"))?;
        let value = &call.invocation;
        ensure!(
            value.parent_run_id == source.parent_owner.owner_run_id
                && value.session_id == source.session_id
                && value.execution_id == source.execution_id
                && value.conversation_id == source.conversation_id
                && value.turn_id == source.turn_id
                && value.producer_epoch == source.producer_epoch
                && value.status == AgentInvocationStatus::Running
                && value.agent_role == role,
            "child effect does not match its original active invocation/session/producer"
        );
        Ok(())
    }

    /// 目标证据按真实 execution 精确定位其原稳定 owner；不按当前父Run猜库。
    pub fn read_execution(
        runtime: &TaskRuntimeStore,
        execution_id: &str,
    ) -> Result<Option<AgentInvocation>> {
        let Some(run_id) = execution_owner(runtime, execution_id)? else {
            return Ok(None);
        };
        super::work_arrangement::read_with_runtime(runtime, &run_id, |connection, owner| {
            read_call_for_owner(connection, owner, execution_id)
        })
    }

    /// 显式读取完整结果时沿原content读取验证整体SHA；普通页保持正文Deferred。
    pub fn read_execution_result(
        runtime: &TaskRuntimeStore,
        execution_id: &str,
    ) -> Result<Option<(AgentInvocation, Option<serde_json::Value>)>> {
        let Some(run_id) = execution_owner(runtime, execution_id)? else {
            return Ok(None);
        };
        super::work_arrangement::read_with_runtime(runtime, &run_id, |connection, owner| {
            let Some(call) = read_call_for_owner(connection, owner, execution_id)? else {
                return Ok(None);
            };
            let value = call
                .invocation
                .result
                .as_ref()
                .map(|result| super::work_arrangement::decode_value(connection, &result.content_id))
                .transpose()?;
            Ok(Some((call, value)))
        })
    }

    pub fn read_page(
        runtime: &TaskRuntimeStore,
        run_id: &str,
        after_id: Option<&str>,
        limit: u32,
    ) -> Result<AgentInvocationPage> {
        super::work_arrangement::read_with_runtime(runtime, run_id, |connection, owner| {
            let (ids, next_after_id) =
                list_record_ids(connection, owner, CALL_KIND, after_id, limit)?;
            let items = ids
                .iter()
                .map(|id| {
                    read_call_for_owner(connection, owner, id)?.ok_or_else(|| {
                        anyhow::anyhow!("ordinary invocation disappeared inside its original read")
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            Ok(AgentInvocationPage {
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

    /// 跨父Turn只点查已登记的稳定owner，不从Pool或全局注册表猜测。
    pub fn locate_session(
        runtime: Arc<TaskRuntimeStore>,
        session_id: &str,
        scope_generation: &str,
    ) -> Result<Option<Self>> {
        required(session_id, "session")?;
        let database = runtime.sqlite_database().ok_or_else(|| {
            anyhow::anyhow!("agent session lookup requires its original SQLite runtime")
        })?;
        ensure!(
            scope_generation == database.product_data_generation(),
            "agent session lookup generation does not match the original database product generation"
        );
        let scope = runtime.active_workspace_id();
        let owners = database.read_blocking(None, |connection| {
            session_owners(connection, &scope, session_id)
                .map_err(super::work_arrangement::react_error)
        })?;
        let Some(run_id) = owners.first() else {
            return Ok(None);
        };
        ensure!(
            owners.len() == 1,
            "agent session has multiple current owners in this scope"
        );
        let store = Self::bind(runtime, run_id, scope_generation)?;
        ensure!(
            store.session(session_id)?.is_some(),
            "located agent session is missing its current record"
        );
        Ok(Some(store))
    }

    pub fn register_session(&self, session: AgentSessionInput) -> Result<AgentSession> {
        session.validate()?;
        self.owner.write(|connection| {
            let owners = session_owners(
                connection,
                &self.owner.identity.scope_id,
                &session.session_id,
            )?;
            ensure!(
                owners
                    .iter()
                    .all(|id| id == &self.owner.identity.owner_run_id)
                    && owners.len() <= 1,
                "agent session already belongs to another stable owner"
            );
            if let Some(current) = read_record::<AgentSessionInput>(
                connection,
                &self.owner.identity,
                SESSION_KIND,
                &session.session_id,
            )? {
                ensure!(
                    current.value == session,
                    "agent session identity or role cannot be replaced"
                );
                session_head(connection, &self.owner.identity, &session.session_id)?;
                return Ok(current.into());
            }
            let admission = SessionInvocationHead {
                session_id: session.session_id.clone(),
                execution_id: None,
            };
            let stored = save_record(connection, &self.owner.identity, SESSION_KIND, session, 0)?;
            save_record(
                connection,
                &self.owner.identity,
                SESSION_HEAD_KIND,
                admission,
                0,
            )?;
            Ok(stored.into())
        })
    }

    pub fn session(&self, session_id: &str) -> Result<Option<AgentSession>> {
        self.owner.read(|connection| {
            read_record::<AgentSessionInput>(
                connection,
                &self.owner.identity,
                SESSION_KIND,
                session_id,
            )
            .and_then(|value| {
                if value.is_some() {
                    session_head(connection, &self.owner.identity, session_id)?;
                }
                Ok(value.map(Into::into))
            })
        })
    }

    pub fn record_call(
        &self,
        input: AgentInvocationInput,
        expected_revision: u64,
    ) -> Result<AgentInvocation> {
        let producer_epoch = self.owner.producer_epoch()?.to_string();
        self.owner.write(|connection|{
            let session=read_record::<AgentSessionInput>(connection,&self.owner.identity,SESSION_KIND,&input.session_id)?
                .ok_or_else(||anyhow::anyhow!("agent invocation requires its registered original session"))?;
            // 同一 BEGIN IMMEDIATE 事务内复核 owner 反查；读路径已有，写路径补上。
            ensure_session_has_single_owner(connection, &self.owner.identity, &input.session_id)?;
            let source_owner=RunRecordOwnerIdentityCheck { run_id:&input.parent_run_id,scope_id:&self.owner.identity.scope_id };
            source_owner.validate(connection)?;
            let result=if let Some(result)=input.result {
                ensure!(result.source_execution_id==input.execution_id,"result source belongs to another execution");
                let content_id=put_json(connection,CODEC_JSON,&result.value)?;
                let (byte_length,sha256)=content_witness(connection,&content_id)?;
                Some(AgentInvocationResultRef { source_execution_id:result.source_execution_id,source_event_id:result.source_event_id,
                    content_id,byte_length,sha256 })
            } else { None };
            let value=AgentInvocationValue { producer_epoch:producer_epoch.clone(), execution_id:input.execution_id,session_id:input.session_id,
                agent_id:session.value.agent_id,agent_role:session.value.agent_role,conversation_id:session.value.conversation_id,
                parent_run_id:input.parent_run_id,parent_execution_id:input.parent_execution_id,turn_id:input.turn_id,
                status:input.status,outcome:input.outcome,result };
            value.validate()?;
            let current=read_record::<AgentInvocationValue>(connection,&self.owner.identity,CALL_KIND,&value.execution_id)?;
            let head=session_head(connection,&self.owner.identity,&value.session_id)?;
            if value.status==AgentInvocationStatus::Accepted {
                let duplicate:bool=connection.query_row("SELECT EXISTS(SELECT 1 FROM echo_product_task_record t JOIN echo_product_task_run r ON r.run_id=t.run_id WHERE t.record_kind='agent_invocation' AND t.record_id=?1 AND r.workspace_id=?2)",params![value.execution_id,self.owner.identity.scope_id],|row|row.get(0))?;
                ensure!(!duplicate,"agent execution already has its original current owner; do not start another producer");
                ensure!(current.is_none(),"agent invocation was already admitted; query the original call instead of starting it again");
                if let Some(previous)=&head.value.execution_id {
                    let previous=read_call_for_owner(connection,&self.owner.identity,previous)?
                        .ok_or_else(||anyhow::anyhow!("session admission points to a missing call; execution remains blocked"))?;
                    ensure!(previous.invocation.session_id==value.session_id
                        && previous.invocation.status==AgentInvocationStatus::Settled
                        && (previous.invocation.outcome!=Some(AgentInvocationOutcome::Unknown)
                            || previous.invocation.producer_epoch!=producer_epoch),
                        "agent session has an active or current-process unknown prior invocation; execution remains blocked");
                }
            } else if current.as_ref().is_some_and(|call|call.value.status!=AgentInvocationStatus::Settled) {
                ensure!(head.value.execution_id.as_deref()==Some(value.execution_id.as_str()),
                    "agent invocation no longer owns this session admission");
            }
            if let Some(current)=&current {
                ensure!(current.value.producer_epoch==producer_epoch,"original invocation producer belongs to an earlier process; explicit owner recovery is required");
                validate_original_call(&current.value,&value)?;
                if current.value==value {
                    ensure!(expected_revision==current.revision || expected_revision.checked_add(1)==Some(current.revision),"agent invocation revision conflict");
                    validate_result_pin(connection,&self.owner.identity,&current.value,current.revision)?;
                    return Ok(current.clone().into());
                }
                ensure!(current.value.status!=AgentInvocationStatus::Settled,"settled agent invocation cannot be overwritten by a late outcome");
                if value.status==AgentInvocationStatus::Settled && value.outcome==Some(AgentInvocationOutcome::Completed) {
                    ensure!(current.value.status!=AgentInvocationStatus::Accepted,"unstarted agent invocation cannot report completed work");
                }
                ensure!(value.status!=AgentInvocationStatus::Accepted,"agent invocation cannot return to accepted");
                ensure!(current.value.status!=AgentInvocationStatus::Accepted || value.status!=AgentInvocationStatus::Paused,
                    "unstarted invocation cannot report a running pause");
            } else {
                ensure!(value.status==AgentInvocationStatus::Accepted && expected_revision==0,
                    "new agent invocation must first persist acceptance");
            }
            persist_execution(connection, &self.owner.identity.scope_id, &value)?;
            let stored=save_record(connection,&self.owner.identity,CALL_KIND,value,expected_revision)?;
            if stored.value.status==AgentInvocationStatus::Accepted {
                let parent=super::work_arrangement::record_identity_in_connection(connection,&self.owner.database,&self.owner.identity.scope_id,&stored.value.parent_run_id)?;
                save_record(connection,&parent,LINK_KIND,AgentInvocationLink {execution_id:stored.value.execution_id.clone(),session_id:stored.value.session_id.clone(),stable_owner_run_id:self.owner.identity.owner_run_id.clone()},0)?;
                save_record(connection,&self.owner.identity,SESSION_HEAD_KIND,
                    SessionInvocationHead {session_id:stored.value.session_id.clone(),execution_id:Some(stored.value.execution_id.clone())},head.revision)?;
            }
            if let Some(result)=&stored.value.result {
                connection.execute(
                    "INSERT INTO echo_product_task_record(run_id,record_kind,record_id,status,position,payload_content_id) VALUES(?1,'agent_invocation_result',?2,'settled',?3,?4) ON CONFLICT(run_id,record_kind,record_id) DO NOTHING",
                    params![self.owner.identity.owner_run_id,stored.value.execution_id,encode_sequence(stored.revision).to_vec(),result.content_id],
                )?;
            }
            validate_result_pin(connection,&self.owner.identity,&stored.value,stored.revision)?;
            Ok(stored.into())
        })
    }

    pub fn call(&self, execution_id: &str) -> Result<Option<AgentInvocation>> {
        self.owner
            .read(|connection| read_call_for_owner(connection, &self.owner.identity, execution_id))
    }

    pub fn list_calls(
        &self,
        session_id: Option<&str>,
        after_id: Option<&str>,
        limit: u32,
    ) -> Result<AgentInvocationPage> {
        self.owner.read(|connection| {
            if let Some(id) = session_id {
                ensure!(
                    read_record::<AgentSessionInput>(
                        connection,
                        &self.owner.identity,
                        SESSION_KIND,
                        id
                    )?
                    .is_some(),
                    "agent session is not registered here"
                );
            }
            let (ids, next_after_id) =
                list_record_ids(connection, &self.owner.identity, CALL_KIND, after_id, limit)?;
            let mut items = Vec::new();
            for id in ids {
                let call = read_call_for_owner(connection, &self.owner.identity, &id)?.ok_or_else(
                    || anyhow::anyhow!("agent invocation disappeared inside its read"),
                )?;
                if session_id.is_none_or(|id| call.invocation.session_id == id) {
                    items.push(call);
                }
            }
            Ok(AgentInvocationPage {
                items,
                next_after_id,
            })
        })
    }

    pub fn result(&self, execution_id: &str) -> Result<Option<serde_json::Value>> {
        self.owner.read(|connection| {
            let Some(call) = read_call_for_owner(connection, &self.owner.identity, execution_id)?
            else {
                return Ok(None);
            };
            call.invocation
                .result
                .map(|result| super::work_arrangement::decode_value(connection, &result.content_id))
                .transpose()
        })
    }
}

pub(crate) fn read_call_for_owner(
    connection: &Connection,
    owner: &WorkRecordIdentity,
    execution_id: &str,
) -> Result<Option<AgentInvocation>> {
    let Some(call) =
        read_record::<AgentInvocationValue>(connection, owner, CALL_KIND, execution_id)?
    else {
        return Ok(None);
    };
    let session =
        read_record::<AgentSessionInput>(connection, owner, SESSION_KIND, &call.value.session_id)?
            .ok_or_else(|| anyhow::anyhow!("agent invocation lost its original session"))?;
    ensure!(
        session.value.agent_id == call.value.agent_id
            && session.value.agent_role == call.value.agent_role
            && session.value.conversation_id == call.value.conversation_id,
        "agent invocation disagrees with its original session identity"
    );
    let owners = session_owners(connection, &owner.scope_id, &call.value.session_id)?;
    ensure!(
        owners.len() == 1 && owners.first() == Some(&owner.owner_run_id),
        "agent invocation session has conflicting current owners"
    );
    RunRecordOwnerIdentityCheck {
        run_id: &call.value.parent_run_id,
        scope_id: &owner.scope_id,
    }
    .validate_current(connection, false)?;
    let head = session_head(connection, owner, &call.value.session_id)?;
    if call.value.status != AgentInvocationStatus::Settled {
        ensure!(
            head.value.execution_id.as_deref() == Some(call.value.execution_id.as_str()),
            "active invocation lost its original session admission"
        );
    }
    let parent_conversation: String = connection.query_row(
        "SELECT conversation_id FROM echo_product_task_run WHERE run_id=?1 AND workspace_id=?2",
        params![call.value.parent_run_id, owner.scope_id],
        |row| row.get(0),
    )?;
    let parent_owner = WorkRecordIdentity {
        owner_run_id: call.value.parent_run_id.clone(),
        owner_conversation_id: parent_conversation,
        ..owner.clone()
    };
    let link = read_record::<AgentInvocationLink>(
        connection,
        &parent_owner,
        LINK_KIND,
        &call.value.execution_id,
    )?
    .ok_or_else(|| anyhow::anyhow!("invocation lost its original source-parent link"))?;
    ensure!(
        link.value.session_id == call.value.session_id
            && link.value.stable_owner_run_id == owner.owner_run_id,
        "invocation source-parent link disagrees with its original session/owner"
    );
    validate_result_pin(connection, owner, &call.value, call.revision)?;
    Ok(Some(call.into()))
}

fn execution_owner(runtime: &TaskRuntimeStore, execution_id: &str) -> Result<Option<String>> {
    required(execution_id, "invocation execution")?;
    let database = runtime.sqlite_database().ok_or_else(|| {
        anyhow::anyhow!("invocation lookup requires original SQLite runtime owner")
    })?;
    let scope = runtime.active_workspace_id();
    let owners = database.read_blocking(None, |connection| {
        execution_owners(connection, &scope, execution_id)
            .map_err(super::work_arrangement::react_error)
    })?;
    ensure!(
        owners.len() <= 1,
        "invocation execution has multiple current owners in this scope"
    );
    Ok(owners.into_iter().next())
}

fn execution_owners(
    connection: &Connection,
    scope: &str,
    execution_id: &str,
) -> Result<Vec<String>> {
    let mut query=connection.prepare("SELECT t.run_id FROM echo_product_task_record t JOIN echo_product_task_run r ON r.run_id=t.run_id WHERE t.record_kind='agent_invocation' AND t.record_id=?1 AND r.workspace_id=?2 ORDER BY t.run_id LIMIT 2")?;
    Ok(query
        .query_map(params![execution_id, scope], |row| row.get::<_, String>(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?)
}

/// 只读原数据库的精确execution身份；保留旧epoch、终态与合法tombstone。
pub(crate) fn read_execution_in_connection(
    connection: &Connection,
    source_owner: &WorkRecordIdentity,
    execution_id: &str,
) -> Result<Option<AgentInvocation>> {
    required(execution_id, "original execution lookup")?;
    super::work_arrangement::validate_restore_identity(connection, source_owner)?;
    let owners = execution_owners(connection, &source_owner.scope_id, execution_id)?;
    ensure!(
        owners.len() <= 1,
        "invocation execution has conflicting current owners"
    );
    let Some(run_id) = owners.first() else {
        return Ok(None);
    };
    let owner = super::work_arrangement::related_record_identity(connection, source_owner, run_id)?;
    super::work_arrangement::validate_restore_identity(connection, &owner)?;
    read_call_for_owner(connection, &owner, execution_id)
}

fn session_owners(connection: &Connection, scope: &str, session_id: &str) -> Result<Vec<String>> {
    let mut query=connection.prepare(
        "SELECT t.run_id FROM echo_product_task_record t JOIN echo_product_task_run r ON r.run_id=t.run_id WHERE t.record_kind='agent_session' AND t.record_id=?1 AND r.workspace_id=?2 ORDER BY t.run_id LIMIT 2",
    )?;
    Ok(query
        .query_map(params![session_id, scope], |row| row.get::<_, String>(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?)
}

/// 同一写事务内复核 session 仍只有一个原 stable owner；损坏/旁路直写时 fail closed。
fn ensure_session_has_single_owner(
    connection: &Connection,
    owner: &WorkRecordIdentity,
    session_id: &str,
) -> Result<()> {
    let owners = session_owners(connection, &owner.scope_id, session_id)?;
    ensure!(
        owners.len() == 1 && owners.first() == Some(&owner.owner_run_id),
        "agent session current owner disagrees with its original admission"
    );
    Ok(())
}

fn validate_original_call(
    before: &AgentInvocationValue,
    after: &AgentInvocationValue,
) -> Result<()> {
    ensure!(
        before.producer_epoch == after.producer_epoch
            && before.execution_id == after.execution_id
            && before.session_id == after.session_id
            && before.agent_id == after.agent_id
            && before.agent_role == after.agent_role
            && before.conversation_id == after.conversation_id
            && before.parent_run_id == after.parent_run_id
            && before.parent_execution_id == after.parent_execution_id
            && before.turn_id == after.turn_id,
        "agent invocation cannot change its original input/session/parent identity"
    );
    Ok(())
}

struct RunRecordOwnerIdentityCheck<'a> {
    run_id: &'a str,
    scope_id: &'a str,
}
impl RunRecordOwnerIdentityCheck<'_> {
    fn validate(&self, connection: &Connection) -> Result<()> {
        self.validate_current(connection, true)
    }
    fn validate_current(&self, connection: &Connection, require_live: bool) -> Result<()> {
        use echo_agent::sqlite::rusqlite::OptionalExtension;
        required(self.run_id, "parent run")?;
        let row:Option<(String,String,String)>=connection.query_row(
            "SELECT conversation_id,status,payload_content_id FROM echo_product_task_run WHERE run_id=?1 AND workspace_id=?2",
            params![self.run_id,self.scope_id],|row|Ok((row.get(0)?,row.get(1)?,row.get(2)?)),
        ).optional()?;
        let (conversation, status, content) = row.ok_or_else(|| {
            anyhow::anyhow!("agent invocation parent run is missing or belongs to another scope")
        })?;
        let run: super::types::TaskRun =
            super::work_arrangement::decode_value(connection, &content)?;
        ensure!(
            run.run_id == self.run_id
                && run.workspace_id == self.scope_id
                && run.conversation_id == conversation
                && run.status.as_str() == status,
            "agent invocation parent row disagrees with its original typed identity"
        );
        if require_live {
            let deleted:bool=connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM echo_product_task_record WHERE run_id=?1 AND record_kind='deletion')",
                [self.run_id],|row|row.get(0),
            )?;
            ensure!(!deleted, "agent invocation parent run was deleted");
        }
        Ok(())
    }
}

fn content_witness(connection: &Connection, content_id: &str) -> Result<(u64, String)> {
    let (codec, bytes, sha): (String, i64, Vec<u8>) = connection.query_row(
        "SELECT codec,byte_length,sha256 FROM echo_agent_content_blob WHERE content_id=?1",
        [content_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    ensure!(
        codec == CODEC_JSON && bytes >= 0 && sha.len() == 32,
        "agent result content header is invalid"
    );
    Ok((
        u64::try_from(bytes)?,
        sha.iter().map(|b| format!("{b:02x}")).collect(),
    ))
}

fn validate_result_pin(
    connection: &Connection,
    owner: &WorkRecordIdentity,
    value: &AgentInvocationValue,
    revision: u64,
) -> Result<()> {
    use echo_agent::sqlite::rusqlite::OptionalExtension;
    let pin:Option<(Option<String>,Vec<u8>,String)>=connection.query_row(
        "SELECT status,position,payload_content_id FROM echo_product_task_record WHERE run_id=?1 AND record_kind='agent_invocation_result' AND record_id=?2",
        params![owner.owner_run_id,value.execution_id],|row|Ok((row.get(0)?,row.get(1)?,row.get(2)?)),
    ).optional()?;
    match (&value.result, pin) {
        (None, None) => Ok(()),
        (Some(result), Some((status, position, content))) => {
            ensure!(
                status.as_deref() == Some("settled")
                    && decode_sequence(&position)? == revision
                    && content == result.content_id,
                "agent result pin does not match original invocation"
            );
            let (bytes, sha) = content_witness(connection, &content)?;
            ensure!(
                bytes == result.byte_length && sha == result.sha256,
                "agent result content witness changed"
            );
            Ok(())
        }
        _ => bail!("agent result reference and its current FK pin disagree"),
    }
}

const LINK_KIND: &str = "agent_invocation_link";

/// 来源父Run的派生定位引用，只指向真实当前调用，不复制状态或outcome。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct AgentInvocationLink {
    execution_id: String,
    session_id: String,
    stable_owner_run_id: String,
}
impl CurrentWorkValue for AgentInvocationLink {
    fn record_id(&self) -> &str {
        &self.execution_id
    }
    fn status(&self) -> &str {
        "bound"
    }
    fn validate(&self) -> Result<()> {
        for (name, value) in [
            ("link execution", &self.execution_id),
            ("link session", &self.session_id),
            ("link original owner", &self.stable_owner_run_id),
        ] {
            required(value, name)?;
            ensure!(
                value.chars().count() <= 512,
                "invocation parent link identity exceeds its bounded size"
            );
        }
        Ok(())
    }
}

impl AgentInvocationStore {
    /// 只列本次实际来源父Run；未读后缀仍以原keyset游标表示，不借用存储owner当父Run。
    pub fn read_parent_page(
        runtime: &TaskRuntimeStore,
        run_id: &str,
        after_id: Option<&str>,
        limit: u32,
    ) -> Result<AgentInvocationPage> {
        let database = runtime.sqlite_database().ok_or_else(|| {
            anyhow::anyhow!("invocation parent page requires original SQLite owner")
        })?;
        super::work_arrangement::read_with_runtime(runtime, run_id, |connection, parent_owner| {
            let (ids, next_after_id) =
                list_record_ids(connection, parent_owner, LINK_KIND, after_id, limit)?;
            let mut items = Vec::with_capacity(ids.len());
            for id in ids {
                let link =
                    read_record::<AgentInvocationLink>(connection, parent_owner, LINK_KIND, &id)?
                        .ok_or_else(|| {
                        anyhow::anyhow!("parent invocation link disappeared inside its read")
                    })?;
                let owner = super::work_arrangement::record_identity_in_connection(
                    connection,
                    &database,
                    &parent_owner.scope_id,
                    &link.value.stable_owner_run_id,
                )?;
                let call = read_call_for_owner(connection, &owner, &link.value.execution_id)?
                    .ok_or_else(|| {
                        anyhow::anyhow!("parent invocation link lost its original current call")
                    })?;
                ensure!(
                    call.invocation.parent_run_id == run_id
                        && call.invocation.session_id == link.value.session_id,
                    "parent invocation link changed its original source/session"
                );
                items.push(call);
            }
            Ok(AgentInvocationPage {
                items,
                next_after_id,
            })
        })
    }

    /// 显式生产恢复入口。构造与普通读取不调用；原TaskRuntime已持有本库producer lease。
    pub fn recover_interrupted_calls(runtime: &TaskRuntimeStore) -> Result<usize> {
        let database = runtime
            .sqlite_database()
            .ok_or_else(|| anyhow::anyhow!("invocation recovery requires original SQLite owner"))?;
        let scope = runtime.active_workspace_id();
        let current_epoch = runtime.owner_process_epoch()?.to_string();
        required(&current_epoch, "original current producer epoch")?;
        let mut recovered = 0_usize;
        for status in [
            AgentInvocationStatus::Accepted,
            AgentInvocationStatus::Running,
            AgentInvocationStatus::Paused,
            AgentInvocationStatus::Settled,
        ] {
            let mut cursor = (String::new(), String::new());
            loop {
                let (last,count,changed)=database.transaction_blocking(None,|connection|{
                    let page=(||->Result<Vec<(String,String)>> {
                        let mut query=connection.prepare("SELECT c.run_id,c.record_id FROM echo_product_task_record c INDEXED BY idx_task_record_pending JOIN echo_product_task_run r ON r.run_id=c.run_id WHERE c.record_kind='agent_invocation' AND c.status=?1 AND r.workspace_id=?2 AND (c.run_id,c.record_id)>(?3,?4) AND NOT EXISTS(SELECT 1 FROM echo_product_task_record d WHERE d.run_id=c.run_id AND d.record_kind='deletion') ORDER BY c.run_id,c.record_id LIMIT 256")?;
                        Ok(query.query_map(params![status.as_str(),scope,cursor.0,cursor.1],|row|Ok((row.get::<_,String>(0)?,row.get::<_,String>(1)?)))?.collect::<std::result::Result<Vec<_>,_>>()?)
                    })().map_err(super::work_arrangement::react_error)?;
                    let last=page.last().cloned();let count=page.len();let mut changed=0_usize;
                    for (run_id,execution_id) in page {
                        let result=(||->Result<bool> {
                            let owner=super::work_arrangement::record_identity_in_connection(connection,&database,&scope,&run_id)?;
                            let original=read_call_for_owner(connection,&owner,&execution_id)?.ok_or_else(||anyhow::anyhow!("active invocation disappeared inside recovery transaction"))?;
                            ensure!(original.invocation.status==status,"active invocation row disagrees with its selected recovery status");
                            if original.invocation.producer_epoch==current_epoch {return Ok(false);}
                            if status==AgentInvocationStatus::Settled && original.invocation.outcome!=Some(AgentInvocationOutcome::Unknown) {return Ok(false);}
                            required(&original.invocation.producer_epoch,"original retired producer epoch")?;
                            if status != AgentInvocationStatus::Settled {
                                // 会话中断与原物理效果未知分开记录。只恢复旧代次，不重试外部调用。
                                echo_agent::sqlite::execution::recover_execution_in(
                                    connection, &echo_agent::execution::agent_execution_id(&scope,&execution_id), echo_agent::execution::ExecutionKind::Subagent,
                                    &original.invocation.producer_epoch,
                                )?;
                                let value=AgentInvocationValue {status:AgentInvocationStatus::Settled,outcome:Some(AgentInvocationOutcome::Interrupted),..original.invocation.clone()};
                                // Physical tool uncertainty remains on its original ToolCall row.
                                save_record(connection,&owner,CALL_KIND,value,original.revision)?;
                            }
                            let head=session_head(connection,&owner,&original.invocation.session_id)?;
                            if head.value.execution_id.as_deref()==Some(execution_id.as_str()) {
                                save_record(connection,&owner,SESSION_HEAD_KIND,
                                    SessionInvocationHead {session_id:original.invocation.session_id,execution_id:None},head.revision)?;
                                return Ok(true);
                            }
                            Ok(status!=AgentInvocationStatus::Settled)
                        })().map_err(super::work_arrangement::react_error)?;
                        if result {changed=changed.checked_add(1).ok_or_else(||super::work_arrangement::react_error("recovered invocation count overflow"))?;}
                    }
                    Ok((last,count,changed))
                })?;
                recovered = recovered
                    .checked_add(changed)
                    .ok_or_else(|| anyhow::anyhow!("recovered invocation total overflow"))?;
                let Some(last) = last else {
                    break;
                };
                cursor = last;
                if count < 256 {
                    break;
                }
            }
        }
        Ok(recovered)
    }
}

/// 普通调用控制沿 Framework 原消息队列/轮次观察阶段，不复制正式任务 identity。
pub use echo_agent::subagent::SubagentCommandPhase as AgentInvocationCommandPhase;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentInvocationCommandOperation {
    SendMessage,
    Interrupt,
}

/// 原控制效果尚未证实或已明确拒绝；不表示 Agent 调用的运行结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentInvocationCommandObservation {
    Rejected,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentInvocationCommandInput {
    pub command_id: String,
    pub execution_id: String,
    pub session_id: String,
    pub operation: AgentInvocationCommandOperation,
    pub message_sha256: Option<String>,
    pub phase: AgentInvocationCommandPhase,
    pub observation: Option<AgentInvocationCommandObservation>,
    pub detail: Option<String>,
}

impl CurrentWorkValue for AgentInvocationCommandInput {
    fn record_id(&self) -> &str {
        &self.command_id
    }
    fn status(&self) -> &str {
        match self.observation {
            Some(AgentInvocationCommandObservation::Rejected) => "rejected",
            Some(AgentInvocationCommandObservation::Unknown) => "unknown",
            None => self.phase.as_str(),
        }
    }
    fn validate(&self) -> Result<()> {
        for (field, value) in [
            ("command", &self.command_id),
            ("execution", &self.execution_id),
            ("session", &self.session_id),
        ] {
            required(value, field)?;
            ensure!(
                value.chars().count() <= 512,
                "ordinary invocation command identity is too large"
            );
        }
        match (&self.operation, &self.message_sha256) {
            (AgentInvocationCommandOperation::SendMessage, Some(sha)) => ensure!(
                sha.len() == 64
                    && sha
                        .chars()
                        .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c)),
                "message command requires the original lowercase SHA256"
            ),
            (AgentInvocationCommandOperation::Interrupt, None) => {}
            _ => bail!("message SHA presence does not match the original command operation"),
        }
        if let Some(detail) = &self.detail {
            ensure!(
                detail.chars().count() <= 4096,
                "ordinary command detail exceeds its bounded size"
            );
        }
        if let Some(observation) = self.observation {
            ensure!(
                self.detail
                    .as_deref()
                    .is_some_and(|value| !value.trim().is_empty()),
                "uncertain/rejected command requires its actual detail"
            );
            match observation {
                AgentInvocationCommandObservation::Rejected => ensure!(
                    self.phase == AgentInvocationCommandPhase::Persisted,
                    "accepted command cannot become an admission rejection"
                ),
                AgentInvocationCommandObservation::Unknown => ensure!(
                    self.phase != AgentInvocationCommandPhase::TurnSettled,
                    "settled command cannot claim unknown queue/turn observation"
                ),
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentInvocationCommand {
    pub owner: WorkRecordIdentity,
    #[serde(with = "super::work_arrangement::decimal_u64")]
    pub revision: u64,
    #[serde(flatten)]
    pub command: AgentInvocationCommandInput,
    /// 只属于本次存储操作的返回信息；不是另一份持久命令状态。
    #[serde(skip)]
    pub replayed: bool,
}

impl AgentInvocationCommand {
    fn from_record(record: CurrentWorkRecord<AgentInvocationCommandInput>, replayed: bool) -> Self {
        Self {
            owner: record.owner,
            revision: record.revision,
            command: record.value,
            replayed,
        }
    }
}

const INVOCATION_COMMAND_KIND: &str = "agent_invocation_command";

fn command_phase_rank(phase: AgentInvocationCommandPhase) -> u8 {
    match phase {
        AgentInvocationCommandPhase::Persisted => 0,
        AgentInvocationCommandPhase::MailboxAccepted => 1,
        AgentInvocationCommandPhase::Drained => 2,
        AgentInvocationCommandPhase::TurnSettled => 3,
    }
}

impl AgentInvocationStore {
    pub fn command(&self, command_id: &str) -> Result<Option<AgentInvocationCommand>> {
        self.owner.read(|connection| {
            let Some(record) = read_record::<AgentInvocationCommandInput>(
                connection,
                &self.owner.identity,
                INVOCATION_COMMAND_KIND,
                command_id,
            )?
            else {
                return Ok(None);
            };
            let _ = self.validate_command_target(connection, &record.value)?;
            Ok(Some(AgentInvocationCommand::from_record(record, true)))
        })
    }

    /// 调用者只可在首次 Persisted 且 replayed=false 后执行原 Framework 控制。
    /// 回应丢失或 UNKNOWN 的重入只读原事实，不能据此重投消息/重跑模型。
    pub fn record_command(
        &self,
        input: AgentInvocationCommandInput,
        expected_revision: u64,
    ) -> Result<AgentInvocationCommand> {
        self.owner.write(|connection|{
            input.validate()?;
            let target_call=self.validate_command_target(connection,&input)?;
            let current=read_record::<AgentInvocationCommandInput>(connection,&self.owner.identity,INVOCATION_COMMAND_KIND,&input.command_id)?;
            if let Some(current)=current {
                let original=&current.value;
                ensure!(original.command_id==input.command_id && original.execution_id==input.execution_id
                    && original.session_id==input.session_id && original.operation==input.operation && original.message_sha256==input.message_sha256,
                    "ordinary command id cannot be rebound to another target/operation/message");
                if original==&input {
                    ensure!(expected_revision==current.revision || expected_revision.checked_add(1)==Some(current.revision),"ordinary command revision conflict");
                    return Ok(AgentInvocationCommand::from_record(current,true));
                }
                ensure!(current.revision==expected_revision,"ordinary command revision conflict");
                ensure!(original.phase!=AgentInvocationCommandPhase::TurnSettled
                    && original.observation!=Some(AgentInvocationCommandObservation::Rejected),"settled or rejected command cannot be overwritten by a late observation");
                ensure!(command_phase_rank(input.phase)>=command_phase_rank(original.phase),"ordinary command cannot move its actual observation backwards");
                if original.observation==Some(AgentInvocationCommandObservation::Unknown) && input.observation.is_none() {
                    ensure!(input.phase!=AgentInvocationCommandPhase::Persisted,"unknown command cannot become retryable without a real Framework queue/turn receipt");
                }
            } else {
                ensure!(expected_revision==0 && input.phase==AgentInvocationCommandPhase::Persisted
                    && input.observation.is_none() && input.detail.is_none(),"ordinary command must first persist its original request before Framework control");
            }
            // exact replay (original == input) 已在上方只读返回；走到这里的首次写入
            // 或 phase/observation 推进必须在同一事务内复核原父 Run 仍 live（01a §3.4）。
            ensure_command_parent_live(connection, &self.owner.identity, &target_call)?;
            let record=save_record(connection,&self.owner.identity,INVOCATION_COMMAND_KIND,input,expected_revision)?;
            Ok(AgentInvocationCommand::from_record(record,false))
        })
    }

    fn validate_command_target(
        &self,
        connection: &Connection,
        input: &AgentInvocationCommandInput,
    ) -> Result<AgentInvocation> {
        validate_command_target(connection, &self.owner.identity, input)
    }
}

fn validate_command_target(
    connection: &Connection,
    owner: &WorkRecordIdentity,
    input: &AgentInvocationCommandInput,
) -> Result<AgentInvocation> {
    let call = read_call_for_owner(connection, owner, &input.execution_id)?
        .ok_or_else(|| anyhow::anyhow!("ordinary command target invocation is missing"))?;
    ensure!(
        call.invocation.session_id == input.session_id,
        "ordinary command target session does not match original invocation"
    );
    Ok(call)
}

/// 命令写事务内复核原父 Run 仍 live；读路径与 restore 校验继续允许合法墓碑。
fn ensure_command_parent_live(
    connection: &Connection,
    owner: &WorkRecordIdentity,
    call: &AgentInvocation,
) -> Result<()> {
    RunRecordOwnerIdentityCheck {
        run_id: &call.invocation.parent_run_id,
        scope_id: &owner.scope_id,
    }
    .validate(connection)
}

fn validate_full_result(connection: &Connection, call: &AgentInvocation) -> Result<()> {
    if let Some(result) = &call.invocation.result {
        let _: serde_json::Value =
            super::work_arrangement::decode_value(connection, &result.content_id)?;
    }
    Ok(())
}

/// 只核备份中的真实保留事实，不取得producer、结算调用或重发控制命令。
pub(crate) fn validate_restore_record(
    connection: &Connection,
    owner: &WorkRecordIdentity,
    kind: &str,
    record_id: &str,
) -> Result<bool> {
    if !matches!(
        kind,
        SESSION_KIND
            | SESSION_HEAD_KIND
            | CALL_KIND
            | LINK_KIND
            | "agent_invocation_result"
            | INVOCATION_COMMAND_KIND
    ) {
        return Ok(false);
    }
    super::work_arrangement::validate_restore_identity(connection, owner)?;
    match kind {
        SESSION_KIND | SESSION_HEAD_KIND => {
            let session =
                read_record::<AgentSessionInput>(connection, owner, SESSION_KIND, record_id)?
                    .ok_or_else(|| {
                        anyhow::anyhow!("restored session/head lost original session")
                    })?;
            let owners = session_owners(connection, &owner.scope_id, record_id)?;
            ensure!(
                owners.len() == 1 && owners.first() == Some(&owner.owner_run_id),
                "restored session has conflicting owners"
            );
            let head = session_head(connection, owner, record_id)?;
            if let Some(execution) = &head.value.execution_id {
                let call = read_call_for_owner(connection, owner, execution)?.ok_or_else(|| {
                    anyhow::anyhow!("restored session admission lost its invocation")
                })?;
                ensure!(
                    call.invocation.session_id == session.value.session_id,
                    "restored head belongs to another session"
                );
                validate_full_result(connection, &call)?;
            }
        }
        CALL_KIND | "agent_invocation_result" => {
            let owners = execution_owners(connection, &owner.scope_id, record_id)?;
            ensure!(
                owners.len() == 1 && owners.first() == Some(&owner.owner_run_id),
                "restored invocation has conflicting owners"
            );
            let call = read_call_for_owner(connection, owner, record_id)?
                .ok_or_else(|| anyhow::anyhow!("restored result/invocation lost original call"))?;
            if kind == "agent_invocation_result" {
                ensure!(
                    call.invocation.result.is_some(),
                    "restored result has no original invocation reference"
                );
            }
            validate_full_result(connection, &call)?;
        }
        LINK_KIND => {
            let link = read_record::<AgentInvocationLink>(connection, owner, LINK_KIND, record_id)?
                .ok_or_else(|| anyhow::anyhow!("restored parent link disappeared"))?;
            let stable = super::work_arrangement::related_record_identity(
                connection,
                owner,
                &link.value.stable_owner_run_id,
            )?;
            super::work_arrangement::validate_restore_identity(connection, &stable)?;
            let call = read_call_for_owner(connection, &stable, &link.value.execution_id)?
                .ok_or_else(|| anyhow::anyhow!("restored parent link lost original call"))?;
            ensure!(
                call.invocation.parent_run_id == owner.owner_run_id
                    && call.invocation.session_id == link.value.session_id,
                "restored parent link changed its original source"
            );
            validate_full_result(connection, &call)?;
        }
        INVOCATION_COMMAND_KIND => {
            let command =
                read_record::<AgentInvocationCommandInput>(connection, owner, kind, record_id)?
                    .ok_or_else(|| anyhow::anyhow!("restored invocation command disappeared"))?;
            let _ = validate_command_target(connection, owner, &command.value)?;
        }
        _ => bail!("unsupported invocation record kind"),
    }
    Ok(true)
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod identity_scope_tests;

#[cfg(test)]
mod session_admission_tests;

#[cfg(test)]
mod command_tests;

#[cfg(test)]
mod cold_owner_recovery_tests;

#[cfg(test)]
mod parent_link_atomicity_tests;
