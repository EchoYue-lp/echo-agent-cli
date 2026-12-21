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
                let duplicate:bool=connection.query_row("SELECT EXISTS(SELECT 1 FROM echo_agent_task_record t JOIN echo_agent_task_run r ON r.run_id=t.run_id WHERE t.record_kind='agent_invocation' AND t.record_id=?1 AND r.workspace_id=?2)",params![value.execution_id,self.owner.identity.scope_id],|row|row.get(0))?;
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
            let stored=save_record(connection,&self.owner.identity,CALL_KIND,value,expected_revision)?;
            if stored.value.status==AgentInvocationStatus::Accepted {
                let parent=super::work_arrangement::record_identity_in_connection(connection,&self.owner.database,&self.owner.identity.scope_id,&stored.value.parent_run_id)?;
                save_record(connection,&parent,LINK_KIND,AgentInvocationLink {execution_id:stored.value.execution_id.clone(),session_id:stored.value.session_id.clone(),stable_owner_run_id:self.owner.identity.owner_run_id.clone()},0)?;
                save_record(connection,&self.owner.identity,SESSION_HEAD_KIND,
                    SessionInvocationHead {session_id:stored.value.session_id.clone(),execution_id:Some(stored.value.execution_id.clone())},head.revision)?;
            }
            if let Some(result)=&stored.value.result {
                connection.execute(
                    "INSERT INTO echo_agent_task_record(run_id,record_kind,record_id,status,position,payload_content_id) VALUES(?1,'agent_invocation_result',?2,'settled',?3,?4) ON CONFLICT(run_id,record_kind,record_id) DO NOTHING",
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
        "SELECT conversation_id FROM echo_agent_task_run WHERE run_id=?1 AND workspace_id=?2",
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
    let mut query=connection.prepare("SELECT t.run_id FROM echo_agent_task_record t JOIN echo_agent_task_run r ON r.run_id=t.run_id WHERE t.record_kind='agent_invocation' AND t.record_id=?1 AND r.workspace_id=?2 ORDER BY t.run_id LIMIT 2")?;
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
        "SELECT t.run_id FROM echo_agent_task_record t JOIN echo_agent_task_run r ON r.run_id=t.run_id WHERE t.record_kind='agent_session' AND t.record_id=?1 AND r.workspace_id=?2 ORDER BY t.run_id LIMIT 2",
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
            "SELECT conversation_id,status,payload_content_id FROM echo_agent_task_run WHERE run_id=?1 AND workspace_id=?2",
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
                "SELECT EXISTS(SELECT 1 FROM echo_agent_task_record WHERE run_id=?1 AND record_kind='deletion')",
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
        "SELECT status,position,payload_content_id FROM echo_agent_task_record WHERE run_id=?1 AND record_kind='agent_invocation_result' AND record_id=?2",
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
                        let mut query=connection.prepare("SELECT c.run_id,c.record_id FROM echo_agent_task_record c INDEXED BY idx_task_record_pending JOIN echo_agent_task_run r ON r.run_id=c.run_id WHERE c.record_kind='agent_invocation' AND c.status=?1 AND r.workspace_id=?2 AND (c.run_id,c.record_id)>(?3,?4) AND NOT EXISTS(SELECT 1 FROM echo_agent_task_record d WHERE d.run_id=c.run_id AND d.record_kind='deletion') ORDER BY c.run_id,c.record_id LIMIT 256")?;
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
mod tests {
    use super::super::{AttendedMode, DomainProfile};
    use super::*;
    use echo_agent::sqlite::{DatabaseKind, SqliteDatabase};

    fn fixture() -> Result<(SqliteDatabase, Arc<TaskRuntimeStore>, AgentInvocationStore)> {
        let database = SqliteDatabase::open_in_memory_core(
            DatabaseKind::Workspace,
            "independent-invocation-generation",
            Some("scope"),
        )?;
        let runtime = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
            database.clone(),
            "scope",
        )?);
        for id in ["first-parent", "later-parent"] {
            runtime.create_run(
                id,
                "scope",
                &format!("conversation-{id}"),
                "message",
                DomainProfile::General,
                "ordinary work",
                "chat",
                AttendedMode::Attended,
            )?;
        }
        let store = AgentInvocationStore::bind(
            runtime.clone(),
            "first-parent",
            "independent-invocation-generation",
        )?;
        store.register_session(AgentSessionInput {
            session_id: "session".into(),
            agent_id: "agent-entity".into(),
            agent_role: "researcher".into(),
            conversation_id: "child-conversation".into(),
        })?;
        Ok((database, runtime, store))
    }

    fn accepted(execution: &str, parent: &str) -> AgentInvocationInput {
        AgentInvocationInput {
            execution_id: execution.into(),
            session_id: "session".into(),
            parent_run_id: parent.into(),
            parent_execution_id: Some(format!("execution-{parent}")),
            turn_id: format!("turn-{execution}"),
            status: AgentInvocationStatus::Accepted,
            outcome: None,
            result: None,
        }
    }

    #[test]
    fn effect_source_uses_actual_parent_link_inside_the_original_transaction() -> Result<()> {
        let (database, runtime, store) = fixture()?;
        let first = store.record_call(accepted("first", "first-parent"), 0)?;
        store.record_call(
            AgentInvocationInput {
                status: AgentInvocationStatus::Settled,
                outcome: Some(AgentInvocationOutcome::Rejected),
                ..accepted("first", "first-parent")
            },
            first.revision,
        )?;
        let second = store.record_call(accepted("continued", "later-parent"), 0)?;
        store.record_call(
            AgentInvocationInput {
                status: AgentInvocationStatus::Running,
                ..accepted("continued", "later-parent")
            },
            second.revision,
        )?;
        let epoch = runtime.owner_process_epoch()?;
        let parent = database.read_blocking(None, |connection| {
            super::super::work_arrangement::related_record_identity(
                connection,
                &store.owner.identity,
                "later-parent",
            )
            .map_err(super::super::work_arrangement::react_error)
        })?;
        database.transaction_blocking(None, |connection| {
            AgentInvocationStore::validate_effect_source(
                connection,
                AgentInvocationEffectSource {
                    parent_owner: &parent,
                    session_id: "session",
                    execution_id: "continued",
                    conversation_id: "child-conversation",
                    turn_id: "turn-continued",
                    role: Some("researcher"),
                    producer_epoch: epoch,
                },
            )
            .map_err(super::super::work_arrangement::react_error)
        })?;
        for (label, session, execution, conversation, turn, role, producer) in [
            (
                "session",
                "other-session",
                "continued",
                "child-conversation",
                "turn-continued",
                Some("researcher"),
                epoch,
            ),
            (
                "execution",
                "session",
                "other-execution",
                "child-conversation",
                "turn-continued",
                Some("researcher"),
                epoch,
            ),
            (
                "conversation",
                "session",
                "continued",
                "other-conversation",
                "turn-continued",
                Some("researcher"),
                epoch,
            ),
            (
                "turn",
                "session",
                "continued",
                "child-conversation",
                "other-turn",
                Some("researcher"),
                epoch,
            ),
            (
                "role",
                "session",
                "continued",
                "child-conversation",
                "turn-continued",
                Some("other-role"),
                epoch,
            ),
            (
                "missing-role",
                "session",
                "continued",
                "child-conversation",
                "turn-continued",
                None,
                epoch,
            ),
            (
                "epoch",
                "session",
                "continued",
                "child-conversation",
                "turn-continued",
                Some("researcher"),
                "foreign-epoch",
            ),
        ] {
            let refused = database.transaction_blocking(None, |connection| {
                AgentInvocationStore::validate_effect_source(
                    connection,
                    AgentInvocationEffectSource {
                        parent_owner: &parent,
                        session_id: session,
                        execution_id: execution,
                        conversation_id: conversation,
                        turn_id: turn,
                        role,
                        producer_epoch: producer,
                    },
                )
                .map_err(super::super::work_arrangement::react_error)
            });
            assert!(
                refused.is_err(),
                "incorrect {label} gained child effect admission"
            );
        }
        let rejected=database.transaction_blocking(None,|connection|{
            connection.execute("DELETE FROM echo_agent_task_record WHERE run_id='later-parent' AND record_kind='agent_invocation_link' AND record_id='continued'",[])
                .map_err(super::super::work_arrangement::react_error)?;
            AgentInvocationStore::validate_effect_source(connection,AgentInvocationEffectSource {
                parent_owner:&parent,session_id:"session",execution_id:"continued",
                conversation_id:"child-conversation",turn_id:"turn-continued",role:Some("researcher"),producer_epoch:epoch,
            }).map_err(super::super::work_arrangement::react_error)
        });
        assert!(rejected.is_err());
        let restored = AgentInvocationStore::read_execution(runtime.as_ref(), "continued")?
            .ok_or_else(|| {
                anyhow::anyhow!("failed effect validation changed original call/link")
            })?;
        assert_eq!(restored.owner.owner_run_id, "first-parent");
        assert_eq!(restored.invocation.parent_run_id, "later-parent");
        assert_eq!(restored.invocation.status, AgentInvocationStatus::Running);
        Ok(())
    }

    #[test]
    fn restore_checks_each_original_invocation_reference_without_settling_live_calls() -> Result<()>
    {
        let (database, runtime, store) = fixture()?;
        let accepted_call = store.record_call(accepted("restore-call", "first-parent"), 0)?;
        let running = store.record_call(
            AgentInvocationInput {
                status: AgentInvocationStatus::Running,
                ..accepted("restore-call", "first-parent")
            },
            accepted_call.revision,
        )?;
        database.read_blocking(None, |connection| {
            for (kind, id) in [
                (SESSION_KIND, "session"),
                (SESSION_HEAD_KIND, "session"),
                (CALL_KIND, "restore-call"),
                (LINK_KIND, "restore-call"),
            ] {
                assert!(
                    validate_restore_record(connection, &store.owner.identity, kind, id)
                        .map_err(super::super::work_arrangement::react_error)?
                );
            }
            assert!(
                !validate_restore_record(connection, &store.owner.identity, "work_todo", "absent")
                    .map_err(super::super::work_arrangement::react_error)?
            );
            Ok(())
        })?;
        assert_eq!(
            store
                .call("restore-call")?
                .map(|call| call.invocation.status),
            Some(AgentInvocationStatus::Running)
        );
        store.record_call(
            AgentInvocationInput {
                status: AgentInvocationStatus::Settled,
                outcome: Some(AgentInvocationOutcome::Failed),
                result: Some(AgentInvocationResultInput {
                    source_execution_id: "restore-call".into(),
                    source_event_id: None,
                    value: serde_json::json!({"failure":"kept","max":u64::MAX}),
                }),
                ..accepted("restore-call", "first-parent")
            },
            running.revision,
        )?;
        database.read_blocking(None, |connection| {
            assert!(
                validate_restore_record(
                    connection,
                    &store.owner.identity,
                    "agent_invocation_result",
                    "restore-call"
                )
                .map_err(super::super::work_arrangement::react_error)?
            );
            Ok(())
        })?;
        for (deleted_kind, checked_kind, checked_id) in [
            (SESSION_KIND, SESSION_HEAD_KIND, "session"),
            (CALL_KIND, LINK_KIND, "restore-call"),
            (CALL_KIND, "agent_invocation_result", "restore-call"),
        ] {
            let rejected = database.transaction_blocking(None, |connection| {
                connection
                    .execute(
                        "DELETE FROM echo_agent_task_record WHERE run_id=?1 AND record_kind=?2",
                        params![store.owner.identity.owner_run_id, deleted_kind],
                    )
                    .map_err(super::super::work_arrangement::react_error)?;
                validate_restore_record(connection, &store.owner.identity, checked_kind, checked_id)
                    .map(|_| ())
                    .map_err(super::super::work_arrangement::react_error)
            });
            assert!(rejected.is_err(), "orphan {checked_kind} was accepted");
        }
        let original =
            AgentInvocationStore::read_execution_result(runtime.as_ref(), "restore-call")?
                .ok_or_else(|| anyhow::anyhow!("restore validation changed original result"))?;
        assert_eq!(
            original.0.invocation.outcome,
            Some(AgentInvocationOutcome::Failed)
        );
        assert_eq!(
            original
                .1
                .and_then(|value| value.get("max").and_then(serde_json::Value::as_u64)),
            Some(u64::MAX)
        );
        Ok(())
    }

    #[test]
    fn retained_deleted_owner_is_restore_valid_but_never_effect_admitted() -> Result<()> {
        use super::super::business_tables;
        use super::super::work_arrangement::{WorkArrangementStore, WorkTodoInput, WorkTodoStatus};
        let (database, runtime, store) = fixture()?;
        let call = store.record_call(accepted("retained-call", "first-parent"), 0)?;
        store.record_call(
            AgentInvocationInput {
                status: AgentInvocationStatus::Running,
                ..accepted("retained-call", "first-parent")
            },
            call.revision,
        )?;
        WorkArrangementStore::bind(
            runtime.clone(),
            "first-parent",
            database.product_data_generation(),
        )?
        .update(
            WorkTodoInput {
                todo_id: "retained-todo".into(),
                content: "unfinished work stays unfinished".into(),
                status: WorkTodoStatus::InProgress,
            },
            0,
        )?;
        business_tables::authority::SqliteRunAuthority::open(
            database.clone(),
            "scope",
            "first-parent",
        )?
        .delete("retained-owner-deletion", chrono::Utc::now())?;
        assert!(
            store.call("retained-call").is_err(),
            "normal lookup accepted a deleted owner"
        );
        let epoch = runtime.owner_process_epoch()?;
        database.read_blocking(None, |connection| {
            let owner = business_tables::validate_restore_run(
                connection,
                database.database_id(),
                database.product_data_generation(),
                "first-parent",
            )
            .map_err(super::super::work_arrangement::react_error)?;
            for (kind, id) in [
                ("authority", "current"),
                ("fold_residual", "current"),
                ("deletion", "deleted"),
            ] {
                assert!(
                    business_tables::validate_restore_record(connection, &owner, kind, id)
                        .map_err(super::super::work_arrangement::react_error)?
                );
            }
            assert!(
                super::super::work_arrangement::validate_restore_record(
                    connection,
                    &owner,
                    "work_todo",
                    "retained-todo"
                )
                .map_err(super::super::work_arrangement::react_error)?
            );
            for (kind, id) in [
                (SESSION_KIND, "session"),
                (SESSION_HEAD_KIND, "session"),
                (CALL_KIND, "retained-call"),
                (LINK_KIND, "retained-call"),
            ] {
                assert!(
                    validate_restore_record(connection, &owner, kind, id)
                        .map_err(super::super::work_arrangement::react_error)?
                );
            }
            let retained = read_execution_in_connection(connection, &owner, "retained-call")
                .map_err(super::super::work_arrangement::react_error)?
                .ok_or_else(|| {
                    super::super::work_arrangement::react_error("restored invocation disappeared")
                })?;
            assert_eq!(retained.invocation.status, AgentInvocationStatus::Running);
            assert_eq!(retained.invocation.outcome, None);
            assert!(retained.invocation.result.is_none());
            assert!(
                AgentInvocationStore::validate_effect_source(
                    connection,
                    AgentInvocationEffectSource {
                        parent_owner: &owner,
                        session_id: "session",
                        execution_id: "retained-call",
                        conversation_id: "child-conversation",
                        turn_id: "turn-retained-call",
                        role: Some("researcher"),
                        producer_epoch: epoch,
                    }
                )
                .is_err(),
                "restore validation revived a deleted effect owner"
            );
            Ok(())
        })?;
        Ok(())
    }

    #[test]
    fn same_session_continues_across_parent_turns_and_failure_remains_failed() -> Result<()> {
        let (database, runtime, store) = fixture()?;
        let first = store.record_call(accepted("call-one", "first-parent"), 0)?;
        let running = AgentInvocationInput {
            status: AgentInvocationStatus::Running,
            ..accepted("call-one", "first-parent")
        };
        let running = store.record_call(running, first.revision)?;
        let terminal = AgentInvocationInput {
            status: AgentInvocationStatus::Settled,
            outcome: Some(AgentInvocationOutcome::Failed),
            result: Some(AgentInvocationResultInput {
                source_execution_id: "call-one".into(),
                source_event_id: None,
                value: serde_json::json!({"error":"original model failure","exact":18_446_744_073_709_551_615_u64}),
            }),
            ..accepted("call-one", "first-parent")
        };
        let failed = store.record_call(terminal.clone(), running.revision)?;
        assert_eq!(failed.invocation.status, AgentInvocationStatus::Settled);
        assert_eq!(
            failed.invocation.outcome,
            Some(AgentInvocationOutcome::Failed)
        );
        assert_eq!(
            store.record_call(terminal, running.revision)?.revision,
            failed.revision
        );
        let later = AgentInvocationStore::locate_session(
            runtime.clone(),
            "session",
            "independent-invocation-generation",
        )?
        .ok_or_else(|| anyhow::anyhow!("lost original session"))?;
        let second = later.record_call(accepted("call-two", "later-parent"), 0)?;
        assert_eq!(second.owner.owner_run_id, "first-parent");
        assert_eq!(second.invocation.parent_run_id, "later-parent");
        assert_eq!(later.list_calls(Some("session"), None, 256)?.items.len(), 2);
        let count: i64 = database.read_blocking(None, |connection| {
            connection
                .query_row("SELECT count(*) FROM sqlite_schema WHERE name IN ('echo_agent_plan_task','echo_agent_task_dependency','echo_agent_subagent_run')", [], |row| {
                    row.get(0)
                })
                .map_err(super::super::work_arrangement::react_error)
        })?;
        assert_eq!(count, 0);
        let exact = AgentInvocationStore::read_execution_result(runtime.as_ref(), "call-one")?
            .ok_or_else(|| anyhow::anyhow!("exact original call disappeared"))?;
        assert_eq!(exact.0.owner.owner_run_id, "first-parent");
        assert_eq!(
            exact
                .1
                .and_then(|value| value.get("exact").and_then(serde_json::Value::as_u64)),
            Some(u64::MAX)
        );
        assert!(
            AgentInvocationStore::read_execution(runtime.as_ref(), "genuinely-absent")?.is_none()
        );
        assert_eq!(
            later
                .result("call-one")?
                .and_then(|value| value.get("exact").and_then(serde_json::Value::as_u64)),
            Some(u64::MAX)
        );
        assert_eq!(
            AgentInvocationStore::read_page(runtime.as_ref(), "first-parent", None, 256)?
                .items
                .len(),
            2
        );
        let todos = super::super::work_arrangement::WorkArrangementStore::bind(
            runtime,
            "first-parent",
            "independent-invocation-generation",
        )?;
        todos.update(
            super::super::work_arrangement::WorkTodoInput {
                todo_id: "todo".into(),
                content: "main owns progress".into(),
                status: super::super::work_arrangement::WorkTodoStatus::Completed,
            },
            0,
        )?;
        assert_eq!(
            later.call("call-one")?.map(|call| call.invocation.outcome),
            Some(Some(AgentInvocationOutcome::Failed))
        );
        Ok(())
    }

    #[test]
    fn unstarted_success_late_outcome_and_session_replacement_are_rejected() -> Result<()> {
        let (_, _, store) = fixture()?;
        let first = store.record_call(accepted("call", "first-parent"), 0)?;
        let success = AgentInvocationInput {
            status: AgentInvocationStatus::Settled,
            outcome: Some(AgentInvocationOutcome::Completed),
            ..accepted("call", "first-parent")
        };
        assert!(store.record_call(success, first.revision).is_err());
        let rejected = AgentInvocationInput {
            status: AgentInvocationStatus::Settled,
            outcome: Some(AgentInvocationOutcome::Rejected),
            ..accepted("call", "first-parent")
        };
        let rejected = store.record_call(rejected, first.revision)?;
        assert!(
            store
                .record_call(
                    AgentInvocationInput {
                        status: AgentInvocationStatus::Settled,
                        outcome: Some(AgentInvocationOutcome::Failed),
                        ..accepted("call", "first-parent")
                    },
                    rejected.revision
                )
                .is_err()
        );
        assert!(
            store
                .register_session(AgentSessionInput {
                    session_id: "session".into(),
                    agent_id: "replacement".into(),
                    agent_role: "researcher".into(),
                    conversation_id: "child-conversation".into()
                })
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn result_source_and_source_parent_scope_are_validated_before_commit() -> Result<()> {
        let (database, runtime, store) = fixture()?;
        store.record_call(accepted("call", "first-parent"), 0)?;
        let running = store.record_call(
            AgentInvocationInput {
                status: AgentInvocationStatus::Running,
                ..accepted("call", "first-parent")
            },
            1,
        )?;
        let wrong = AgentInvocationInput {
            status: AgentInvocationStatus::Settled,
            outcome: Some(AgentInvocationOutcome::Failed),
            result: Some(AgentInvocationResultInput {
                source_execution_id: "another-call".into(),
                source_event_id: None,
                value: serde_json::json!("must not commit"),
            }),
            ..accepted("call", "first-parent")
        };
        assert!(store.record_call(wrong, running.revision).is_err());
        assert_eq!(
            store.call("call")?.map(|value| value.invocation.status),
            Some(AgentInvocationStatus::Running)
        );
        let other = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
            database,
            "another-scope",
        )?);
        other.create_run(
            "foreign-parent",
            "another-scope",
            "foreign-conversation",
            "message",
            DomainProfile::General,
            "foreign goal",
            "chat",
            AttendedMode::Attended,
        )?;
        assert!(
            store
                .record_call(accepted("foreign-child", "foreign-parent"), 0)
                .is_err()
        );
        assert!(
            AgentInvocationStore::locate_session(
                other,
                "session",
                "independent-invocation-generation"
            )?
            .is_none()
        );
        let replacement = AgentInvocationStore::bind(
            runtime,
            "later-parent",
            "independent-invocation-generation",
        )?;
        assert!(
            replacement
                .register_session(AgentSessionInput {
                    session_id: "session".into(),
                    agent_id: "agent-entity".into(),
                    agent_role: "researcher".into(),
                    conversation_id: "child-conversation".into()
                })
                .is_err()
        );
        Ok(())
    }
}

#[cfg(test)]
mod identity_scope_tests {
    use super::super::{AttendedMode, DomainProfile};
    use super::*;
    use echo_agent::sqlite::{DatabaseKind, SqliteDatabase};

    const GENERATION: &str = "identity-scope-generation";

    fn fixture() -> Result<(SqliteDatabase, Arc<TaskRuntimeStore>, AgentInvocationStore)> {
        let database = SqliteDatabase::open_in_memory_core(
            DatabaseKind::Workspace,
            GENERATION,
            Some("scope"),
        )?;
        let runtime = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
            database.clone(),
            "scope",
        )?);
        // The run component must be initialized before another Echo owner
        // table exists: inspect_task_runtime_schema treats an initialized
        // database with a missing run component as damaged authority.
        crate::tool_execution::ensure_tool_execution_schema(&database)?;
        for id in ["first-parent", "later-parent", "third-parent"] {
            runtime.create_run(
                id,
                "scope",
                &format!("conversation-{id}"),
                "message",
                DomainProfile::General,
                "ordinary work",
                "chat",
                AttendedMode::Attended,
            )?;
        }
        let store = AgentInvocationStore::bind(runtime.clone(), "first-parent", GENERATION)?;
        store.register_session(session_input())?;
        Ok((database, runtime, store))
    }

    fn session_input() -> AgentSessionInput {
        AgentSessionInput {
            session_id: "session".into(),
            agent_id: "agent-entity".into(),
            agent_role: "researcher".into(),
            conversation_id: "child-conversation".into(),
        }
    }

    fn accepted(execution: &str, parent: &str) -> AgentInvocationInput {
        AgentInvocationInput {
            execution_id: execution.into(),
            session_id: "session".into(),
            parent_run_id: parent.into(),
            parent_execution_id: None,
            turn_id: format!("turn-{execution}"),
            status: AgentInvocationStatus::Accepted,
            outcome: None,
            result: None,
        }
    }

    fn running(execution: &str, parent: &str) -> AgentInvocationInput {
        AgentInvocationInput {
            status: AgentInvocationStatus::Running,
            ..accepted(execution, parent)
        }
    }

    fn failed_with_result(
        execution: &str,
        parent: &str,
        value: Option<serde_json::Value>,
    ) -> AgentInvocationInput {
        AgentInvocationInput {
            status: AgentInvocationStatus::Settled,
            outcome: Some(AgentInvocationOutcome::Failed),
            result: value.map(|value| AgentInvocationResultInput {
                source_execution_id: execution.into(),
                source_event_id: None,
                value,
            }),
            ..accepted(execution, parent)
        }
    }

    fn command_input(command_id: &str, execution: &str) -> AgentInvocationCommandInput {
        AgentInvocationCommandInput {
            command_id: command_id.into(),
            execution_id: execution.into(),
            session_id: "session".into(),
            operation: AgentInvocationCommandOperation::Interrupt,
            message_sha256: None,
            phase: AgentInvocationCommandPhase::Persisted,
            observation: None,
            detail: None,
        }
    }

    fn validate_restore(
        database: &SqliteDatabase,
    ) -> Result<super::super::restore_validation::RunRestoreInventory> {
        Ok(database.read_blocking(None, |connection| {
            super::super::restore_validation::validate_current_records(connection)
                .map_err(super::super::work_arrangement::react_error)
        })?)
    }

    fn session_owner_count(database: &SqliteDatabase) -> Result<i64> {
        Ok(database.read_blocking(None, |connection| {
            connection
                .query_row(
                    "SELECT COUNT(*) FROM echo_agent_task_record t JOIN echo_agent_task_run r ON r.run_id=t.run_id WHERE t.record_kind='agent_session' AND t.record_id='session'",
                    [],
                    |row| row.get::<_, i64>(0),
                )
                .map_err(super::super::work_arrangement::react_error)
        })?)
    }

    #[test]
    fn same_ids_are_isolated_by_scope_and_never_rebound() -> Result<()> {
        let (database, runtime, store) = fixture()?;
        let first = store.record_call(accepted("call", "first-parent"), 0)?;
        assert_eq!(first.owner.owner_run_id, "first-parent");

        let other = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
            database.clone(),
            "another-scope",
        )?);
        other.create_run(
            "foreign-owner",
            "another-scope",
            "foreign-conversation",
            "message",
            DomainProfile::General,
            "foreign work",
            "chat",
            AttendedMode::Attended,
        )?;
        let foreign = AgentInvocationStore::bind(other.clone(), "foreign-owner", GENERATION)?;
        foreign.register_session(session_input())?;
        let foreign_call = foreign.record_call(accepted("call", "foreign-owner"), 0)?;
        assert_eq!(foreign_call.owner.owner_run_id, "foreign-owner");

        // 同一物理库、不同逻辑 scope：同 session / execution id 各归各的 owner。
        assert_eq!(session_owner_count(&database)?, 2);
        let local_owner =
            AgentInvocationStore::locate_session(runtime.clone(), "session", GENERATION)?
                .ok_or_else(|| anyhow::anyhow!("local session owner missing"))?;
        assert_eq!(
            local_owner
                .call("call")?
                .map(|call| call.owner.owner_run_id),
            Some("first-parent".to_string())
        );
        let foreign_owner =
            AgentInvocationStore::locate_session(other.clone(), "session", GENERATION)?
                .ok_or_else(|| anyhow::anyhow!("foreign session owner missing"))?;
        assert_eq!(
            foreign_owner
                .call("call")?
                .map(|call| call.owner.owner_run_id),
            Some("foreign-owner".to_string())
        );
        assert_eq!(
            AgentInvocationStore::read_execution(runtime.as_ref(), "call")?
                .map(|call| call.owner.owner_run_id),
            Some("first-parent".to_string())
        );
        assert_eq!(
            AgentInvocationStore::read_execution(other.as_ref(), "call")?
                .map(|call| call.owner.owner_run_id),
            Some("foreign-owner".to_string())
        );

        // 同 scope 内任何 owner 都不能被换绑，也不能用原 execution id 重新接纳。
        let replacement = AgentInvocationStore::bind(runtime.clone(), "later-parent", GENERATION)?;
        assert!(replacement.register_session(session_input()).is_err());
        assert!(
            store
                .record_call(accepted("call", "later-parent"), 0)
                .is_err()
        );
        assert!(
            foreign
                .record_call(accepted("call", "foreign-owner"), 0)
                .is_err()
        );
        assert!(validate_restore(&database).is_ok());
        Ok(())
    }

    #[test]
    fn sql_allows_cross_run_duplicate_session_owner_but_service_and_restore_refuse() -> Result<()> {
        let (database, runtime, store) = fixture()?;
        store.record_call(accepted("call", "first-parent"), 0)?;
        assert!(validate_restore(&database).is_ok());

        // 旁路直写：绕过 register_session，把同一个 session 再挂到 later-parent
        // （并写足 head），证明 SQL 的 run 局部主键本身拦不住跨 Run 重号。
        let later = AgentInvocationStore::bind(runtime.clone(), "later-parent", GENERATION)?;
        database.transaction_blocking(None, |connection| {
            super::save_record(
                connection,
                &later.owner.identity,
                SESSION_KIND,
                session_input(),
                0,
            )
            .map_err(super::super::work_arrangement::react_error)?;
            super::save_record(
                connection,
                &later.owner.identity,
                SESSION_HEAD_KIND,
                SessionInvocationHead {
                    session_id: "session".into(),
                    execution_id: None,
                },
                0,
            )
            .map_err(super::super::work_arrangement::react_error)?;
            Ok(())
        })?;
        assert_eq!(session_owner_count(&database)?, 2);

        // 读路径、恢复入口、写事务内 owner 复核与 restore 校验全部 fail closed。
        assert!(
            AgentInvocationStore::locate_session(runtime.clone(), "session", GENERATION).is_err()
        );
        assert!(store.call("call").is_err());
        assert!(AgentInvocationStore::read_execution(runtime.as_ref(), "call").is_err());
        assert!(AgentInvocationStore::recover_interrupted_calls(runtime.as_ref()).is_err());
        assert!(
            later
                .record_call(accepted("blocked", "later-parent"), 0)
                .is_err()
        );
        assert!(
            store
                .record_call(accepted("blocked-too", "first-parent"), 0)
                .is_err()
        );
        assert!(validate_restore(&database).is_err());
        Ok(())
    }

    #[test]
    fn parent_tombstone_blocks_late_result_and_command_advance_but_keeps_original_reads()
    -> Result<()> {
        let (database, runtime, store) = fixture()?;
        let accepted_call = store.record_call(accepted("late-call", "later-parent"), 0)?;
        let running_call =
            store.record_call(running("late-call", "later-parent"), accepted_call.revision)?;
        let command = store.record_command(command_input("late-command", "late-call"), 0)?;
        let parent_owner = AgentInvocationStore::bind(runtime.clone(), "later-parent", GENERATION)?
            .owner
            .identity
            .clone();
        let epoch = runtime.owner_process_epoch()?.to_string();

        super::super::business_tables::authority::SqliteRunAuthority::open(
            database.clone(),
            "scope",
            "later-parent",
        )?
        .delete("delete-lost-parent", chrono::Utc::now())?;

        // 原调用、原命令仍按 owner 只读；晚到结果写被拒。
        assert_eq!(
            store.call("late-call")?.map(|call| call.invocation.status),
            Some(AgentInvocationStatus::Running)
        );
        let original_command = store
            .command("late-command")?
            .ok_or_else(|| anyhow::anyhow!("original command disappeared"))?;
        assert_eq!(original_command.command, command.command);
        let late_write = store.record_call(
            failed_with_result(
                "late-call",
                "later-parent",
                Some(serde_json::json!({"late": true})),
            ),
            running_call.revision,
        );
        assert!(
            late_write.is_err(),
            "a tombstoned parent must refuse late result/state writes"
        );

        // exact replay 仍只读原记录；任何 phase 推进被拒（G2）。
        let replay =
            store.record_command(original_command.command.clone(), original_command.revision)?;
        assert!(replay.replayed);
        let mut advanced = original_command.command.clone();
        advanced.phase = AgentInvocationCommandPhase::MailboxAccepted;
        assert!(
            store
                .record_command(advanced, original_command.revision)
                .is_err()
        );

        // effect 入口在同一个已删父 Run 上同样拒绝。
        let refused = database.transaction_blocking(None, |connection| {
            AgentInvocationStore::validate_effect_source(
                connection,
                AgentInvocationEffectSource {
                    parent_owner: &parent_owner,
                    session_id: "session",
                    execution_id: "late-call",
                    conversation_id: "child-conversation",
                    turn_id: "turn-late-call",
                    role: Some("researcher"),
                    producer_epoch: &epoch,
                },
            )
            .map_err(super::super::work_arrangement::react_error)
        });
        assert!(refused.is_err());

        // 保留的墓碑事实仍通过生产恢复校验（只读）。
        validate_restore(&database)?;
        Ok(())
    }

    #[test]
    fn continuation_after_parent_tombstone_keeps_original_owner_and_new_parent_link() -> Result<()>
    {
        let (database, runtime, store) = fixture()?;
        let first = store.record_call(accepted("call-one", "first-parent"), 0)?;
        let first_running =
            store.record_call(running("call-one", "first-parent"), first.revision)?;
        store.record_call(
            failed_with_result("call-one", "first-parent", None),
            first_running.revision,
        )?;

        let second = store.record_call(accepted("call-two", "later-parent"), 0)?;
        let second_running =
            store.record_call(running("call-two", "later-parent"), second.revision)?;
        store.record_call(
            failed_with_result(
                "call-two",
                "later-parent",
                Some(serde_json::json!({"exact": u64::MAX})),
            ),
            second_running.revision,
        )?;

        // 删除的是真实父 Run（later-parent），stable owner 仍是 first-parent。
        super::super::business_tables::authority::SqliteRunAuthority::open(
            database.clone(),
            "scope",
            "later-parent",
        )?
        .delete("delete-parent-after-settle", chrono::Utc::now())?;

        let continued = store.record_call(accepted("call-three", "third-parent"), 0)?;
        assert_eq!(continued.owner.owner_run_id, "first-parent");
        assert_eq!(continued.invocation.parent_run_id, "third-parent");

        let third_page =
            AgentInvocationStore::read_parent_page(runtime.as_ref(), "third-parent", None, 256)?;
        assert_eq!(third_page.items.len(), 1);
        assert_eq!(third_page.items[0].owner.owner_run_id, "first-parent");
        assert_eq!(third_page.items[0].invocation.execution_id, "call-three");
        assert!(
            AgentInvocationStore::read_parent_page(runtime.as_ref(), "later-parent", None, 256)
                .is_err()
        );

        // 原父 Run 的调用与结果仍按原 stable owner 可读；原 link 行未被级联清理。
        let retained = AgentInvocationStore::read_execution_result(runtime.as_ref(), "call-two")?
            .ok_or_else(|| anyhow::anyhow!("retained call-two disappeared"))?;
        assert_eq!(retained.0.owner.owner_run_id, "first-parent");
        assert_eq!(
            retained
                .1
                .and_then(|value| value.get("exact").and_then(serde_json::Value::as_u64)),
            Some(u64::MAX)
        );
        assert_eq!(store.list_calls(Some("session"), None, 256)?.items.len(), 3);
        validate_restore(&database)?;
        Ok(())
    }

    #[test]
    fn owner_tombstone_keeps_original_records_for_restore_but_refuses_new_work() -> Result<()> {
        let (database, runtime, store) = fixture()?;
        let accepted_call = store.record_call(accepted("owned-call", "first-parent"), 0)?;
        let running_call = store.record_call(
            running("owned-call", "first-parent"),
            accepted_call.revision,
        )?;
        store.record_call(
            failed_with_result(
                "owned-call",
                "first-parent",
                Some(serde_json::json!({"max": u64::MAX})),
            ),
            running_call.revision,
        )?;
        store.record_command(command_input("owned-command", "owned-call"), 0)?;

        super::super::business_tables::authority::SqliteRunAuthority::open(
            database.clone(),
            "scope",
            "first-parent",
        )?
        .delete("delete-owned-owner", chrono::Utc::now())?;

        assert!(store.call("owned-call").is_err());
        assert!(
            AgentInvocationStore::locate_session(runtime.clone(), "session", GENERATION).is_err()
        );
        assert!(
            store
                .record_call(accepted("new-owned", "first-parent"), 0)
                .is_err()
        );
        // 只读生产恢复校验仍接受保留的六类原事实。
        validate_restore(&database)?;
        Ok(())
    }
}

#[cfg(test)]
mod session_admission_tests {
    use super::super::{AttendedMode, DomainProfile};
    use super::*;
    use echo_agent::sqlite::{DatabaseKind, SqliteDatabase};

    fn fixture() -> Result<(SqliteDatabase, Arc<TaskRuntimeStore>, AgentInvocationStore)> {
        let database = SqliteDatabase::open_in_memory_core(
            DatabaseKind::Workspace,
            "session-admission-generation",
            Some("scope"),
        )?;
        let runtime = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
            database.clone(),
            "scope",
        )?);
        runtime.create_run(
            "owner",
            "scope",
            "parent-conversation",
            "message",
            DomainProfile::General,
            "ordinary work",
            "chat",
            AttendedMode::Attended,
        )?;
        let store =
            AgentInvocationStore::bind(runtime.clone(), "owner", "session-admission-generation")?;
        store.register_session(AgentSessionInput {
            session_id: "session".into(),
            agent_id: "agent".into(),
            agent_role: "researcher".into(),
            conversation_id: "child-conversation".into(),
        })?;
        Ok((database, runtime, store))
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
            parent_execution_id: Some("parent-execution".into()),
            turn_id: format!("turn-{execution}"),
            status,
            outcome,
            result: None,
        }
    }

    #[test]
    fn two_store_handles_share_session_admission_and_failed_settlement_allows_continuation()
    -> Result<()> {
        let (_, runtime, first) = fixture()?;
        let second = AgentInvocationStore::bind(runtime, "owner", "session-admission-generation")?;
        first.record_call(call("original", AgentInvocationStatus::Accepted, None), 0)?;
        assert!(
            second
                .record_call(call("parallel", AgentInvocationStatus::Accepted, None), 0)
                .is_err()
        );
        assert!(
            second
                .record_call(call("original", AgentInvocationStatus::Accepted, None), 0)
                .is_err(),
            "accepted retry must not authorize a second producer"
        );
        assert!(second.call("parallel")?.is_none());
        first.record_call(call("original", AgentInvocationStatus::Running, None), 1)?;
        assert!(
            second
                .record_call(call("parallel", AgentInvocationStatus::Accepted, None), 0)
                .is_err()
        );
        first.record_call(
            call(
                "original",
                AgentInvocationStatus::Settled,
                Some(AgentInvocationOutcome::Failed),
            ),
            2,
        )?;
        let continued =
            second.record_call(call("continued", AgentInvocationStatus::Accepted, None), 0)?;
        assert_eq!(continued.invocation.status, AgentInvocationStatus::Accepted);
        assert_eq!(
            first.call("original")?.map(|call| call.invocation.outcome),
            Some(Some(AgentInvocationOutcome::Failed))
        );
        Ok(())
    }

    #[test]
    fn competing_session_acceptances_commit_only_one_call() -> Result<()> {
        let (_, runtime, first) = fixture()?;
        let second = AgentInvocationStore::bind(runtime, "owner", "session-admission-generation")?;
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let handles = [(first.clone(), "one"), (second, "two")]
            .into_iter()
            .map(|(store, execution)| {
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    store
                        .record_call(call(execution, AgentInvocationStatus::Accepted, None), 0)
                        .is_ok()
                })
            })
            .collect::<Vec<_>>();
        let mut accepted = 0;
        for handle in handles {
            if handle
                .join()
                .map_err(|_| anyhow::anyhow!("session admission thread failed"))?
            {
                accepted += 1;
            }
        }
        assert_eq!(accepted, 1);
        assert_eq!(first.list_calls(Some("session"), None, 256)?.items.len(), 1);
        Ok(())
    }

    #[test]
    fn cold_reopen_does_not_release_accepted_or_unknown_session_and_missing_pointer_is_rejected()
    -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("state.sqlite");
        {
            let database =
                SqliteDatabase::open_workspace_core(&path, "cold-session-generation", "scope")?;
            let runtime = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
                database, "scope",
            )?);
            runtime.create_run(
                "owner",
                "scope",
                "parent-conversation",
                "message",
                DomainProfile::General,
                "ordinary work",
                "chat",
                AttendedMode::Attended,
            )?;
            let store = AgentInvocationStore::bind(runtime, "owner", "cold-session-generation")?;
            store.register_session(AgentSessionInput {
                session_id: "session".into(),
                agent_id: "agent".into(),
                agent_role: "researcher".into(),
                conversation_id: "child-conversation".into(),
            })?;
            store.record_call(call("original", AgentInvocationStatus::Accepted, None), 0)?;
        }
        {
            let database =
                SqliteDatabase::open_workspace_core(&path, "cold-session-generation", "scope")?;
            let runtime = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
                database, "scope",
            )?);
            let store = AgentInvocationStore::locate_session(
                runtime,
                "session",
                "cold-session-generation",
            )?
            .ok_or_else(|| anyhow::anyhow!("cold session lost"))?;
            assert_eq!(
                store.call("original")?.map(|call| call.invocation.status),
                Some(AgentInvocationStatus::Accepted)
            );
            assert!(
                store
                    .record_call(
                        call("must-not-retry", AgentInvocationStatus::Accepted, None),
                        0
                    )
                    .is_err()
            );
            store.record_call(
                call(
                    "original",
                    AgentInvocationStatus::Settled,
                    Some(AgentInvocationOutcome::Unknown),
                ),
                1,
            )?;
        }
        let database =
            SqliteDatabase::open_workspace_core(&path, "cold-session-generation", "scope")?;
        let runtime = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
            database.clone(),
            "scope",
        )?);
        let store =
            AgentInvocationStore::locate_session(runtime, "session", "cold-session-generation")?
                .ok_or_else(|| anyhow::anyhow!("unknown session lost"))?;
        assert_eq!(
            store.call("original")?.map(|call| call.invocation.outcome),
            Some(Some(AgentInvocationOutcome::Unknown))
        );
        assert!(
            store
                .record_call(
                    call("must-not-retry", AgentInvocationStatus::Accepted, None),
                    0
                )
                .is_err()
        );
        database.transaction_blocking(None,|connection|connection.execute("DELETE FROM echo_agent_task_record WHERE run_id='owner' AND record_kind='session_active_invocation'",[]).map(|_|()).map_err(super::super::work_arrangement::react_error))?;
        assert!(store.session("session").is_err());
        assert!(
            store
                .record_call(
                    call("missing-pointer", AgentInvocationStatus::Accepted, None),
                    0
                )
                .is_err()
        );
        Ok(())
    }
}

#[cfg(test)]
mod command_tests {
    use super::super::{AttendedMode, DomainProfile};
    use super::*;
    use echo_agent::sqlite::{DatabaseKind, SqliteDatabase};
    use sha2::{Digest, Sha256};

    fn message_sha(message: &str) -> String {
        Sha256::digest(message.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }
    fn fixture() -> Result<(SqliteDatabase, Arc<TaskRuntimeStore>, AgentInvocationStore)> {
        let database = SqliteDatabase::open_in_memory_core(
            DatabaseKind::Workspace,
            "command-generation",
            Some("scope"),
        )?;
        let runtime = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
            database.clone(),
            "scope",
        )?);
        runtime.create_run(
            "owner",
            "scope",
            "parent-conversation",
            "message",
            DomainProfile::General,
            "ordinary work",
            "chat",
            AttendedMode::Attended,
        )?;
        let store = AgentInvocationStore::bind(runtime.clone(), "owner", "command-generation")?;
        store.register_session(AgentSessionInput {
            session_id: "session".into(),
            agent_id: "agent".into(),
            agent_role: "researcher".into(),
            conversation_id: "child-conversation".into(),
        })?;
        let call = AgentInvocationInput {
            execution_id: "execution".into(),
            session_id: "session".into(),
            parent_run_id: "owner".into(),
            parent_execution_id: Some("parent-execution".into()),
            turn_id: "turn".into(),
            status: AgentInvocationStatus::Accepted,
            outcome: None,
            result: None,
        };
        store.record_call(call.clone(), 0)?;
        store.record_call(
            AgentInvocationInput {
                status: AgentInvocationStatus::Running,
                ..call
            },
            1,
        )?;
        Ok((database, runtime, store))
    }
    fn request() -> AgentInvocationCommandInput {
        AgentInvocationCommandInput {
            command_id: "command".into(),
            execution_id: "execution".into(),
            session_id: "session".into(),
            operation: AgentInvocationCommandOperation::SendMessage,
            message_sha256: Some(message_sha("original follow-up instruction")),
            phase: AgentInvocationCommandPhase::Persisted,
            observation: None,
            detail: None,
        }
    }

    #[test]
    fn same_command_competing_handles_grant_only_one_original_framework_effect() -> Result<()> {
        let (_, runtime, first) = fixture()?;
        let second = AgentInvocationStore::bind(runtime, "owner", "command-generation")?;
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let handles = [first.clone(), second]
            .into_iter()
            .map(|store| {
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    store
                        .record_command(request(), 0)
                        .map(|receipt| !receipt.replayed)
                })
            })
            .collect::<Vec<_>>();
        let mut granted = 0;
        for handle in handles {
            if handle
                .join()
                .map_err(|_| anyhow::anyhow!("command writer thread failed"))??
            {
                granted += 1;
            }
        }
        assert_eq!(granted, 1);
        assert!(
            first
                .command("command")?
                .is_some_and(|value| value.replayed)
        );
        assert!(
            first
                .record_command(
                    AgentInvocationCommandInput {
                        message_sha256: Some(message_sha("different instruction")),
                        ..request()
                    },
                    0
                )
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn command_turn_settlement_preserves_independent_invocation_and_goal_facts() -> Result<()> {
        let (_, runtime, store) = fixture()?;
        let original_goal = serde_json::to_value(runtime.get_run("owner")?)?;
        let mut receipt = store.record_command(request(), 0)?;
        for phase in [
            AgentInvocationCommandPhase::MailboxAccepted,
            AgentInvocationCommandPhase::Drained,
            AgentInvocationCommandPhase::TurnSettled,
        ] {
            receipt = store.record_command(
                AgentInvocationCommandInput {
                    phase,
                    ..receipt.command
                },
                receipt.revision,
            )?;
        }
        assert_eq!(
            receipt.command.phase,
            AgentInvocationCommandPhase::TurnSettled
        );
        let call = store
            .call("execution")?
            .ok_or_else(|| anyhow::anyhow!("missing original call"))?;
        assert_eq!(call.invocation.status, AgentInvocationStatus::Running);
        assert_eq!(call.invocation.outcome, None);
        assert_eq!(
            serde_json::to_value(runtime.get_run("owner")?)?,
            original_goal,
            "command turn settlement cannot sign a different Goal/Run current result"
        );
        assert!(
            store
                .record_command(
                    AgentInvocationCommandInput {
                        phase: AgentInvocationCommandPhase::MailboxAccepted,
                        ..request()
                    },
                    receipt.revision
                )
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn unknown_command_is_not_reissued_and_only_real_tracking_can_advance_it() -> Result<()> {
        let (_, _, store) = fixture()?;
        let original = store.record_command(request(), 0)?;
        let unknown = store.record_command(
            AgentInvocationCommandInput {
                observation: Some(AgentInvocationCommandObservation::Unknown),
                detail: Some("original framework response was lost".into()),
                ..request()
            },
            original.revision,
        )?;
        assert!(store.record_command(request(), unknown.revision).is_err());
        assert_eq!(
            store
                .command("command")?
                .and_then(|record| record.command.observation),
            Some(AgentInvocationCommandObservation::Unknown)
        );
        assert!(
            store
                .record_command(
                    AgentInvocationCommandInput {
                        command_id: "foreign-target".into(),
                        session_id: "another-session".into(),
                        ..request()
                    },
                    0
                )
                .is_err()
        );
        let observed = store.record_command(
            AgentInvocationCommandInput {
                phase: AgentInvocationCommandPhase::MailboxAccepted,
                ..request()
            },
            unknown.revision,
        )?;
        assert_eq!(
            observed.command.phase,
            AgentInvocationCommandPhase::MailboxAccepted
        );
        assert_eq!(observed.command.observation, None);
        Ok(())
    }

    #[test]
    fn command_persistence_failure_rolls_back_request_and_keeps_previous_actual_receipt()
    -> Result<()> {
        let (database, _, store) = fixture()?;
        database.transaction_blocking(None,|connection|connection.execute_batch("CREATE TRIGGER refuse_invocation_command_insert BEFORE INSERT ON echo_agent_task_record WHEN NEW.record_kind='agent_invocation_command' BEGIN SELECT RAISE(ABORT,'original command persistence refusal'); END;").map_err(super::super::work_arrangement::react_error))?;
        assert!(store.record_command(request(), 0).is_err());
        assert!(store.command("command")?.is_none());
        database.transaction_blocking(None, |connection| {
            connection
                .execute_batch("DROP TRIGGER refuse_invocation_command_insert;")
                .map_err(super::super::work_arrangement::react_error)
        })?;
        let original = store.record_command(request(), 0)?;
        database.transaction_blocking(None,|connection|connection.execute_batch("CREATE TRIGGER refuse_invocation_command_update BEFORE UPDATE ON echo_agent_task_record WHEN OLD.record_kind='agent_invocation_command' BEGIN SELECT RAISE(ABORT,'original command settlement refusal'); END;").map_err(super::super::work_arrangement::react_error))?;
        assert!(
            store
                .record_command(
                    AgentInvocationCommandInput {
                        phase: AgentInvocationCommandPhase::MailboxAccepted,
                        ..request()
                    },
                    original.revision
                )
                .is_err()
        );
        let current = store
            .command("command")?
            .ok_or_else(|| anyhow::anyhow!("lost persisted command"))?;
        assert_eq!(current.revision, original.revision);
        assert_eq!(
            current.command.phase,
            AgentInvocationCommandPhase::Persisted
        );
        assert!(
            current.replayed,
            "external accepted but failed SQL update must not grant a second send"
        );
        Ok(())
    }
}

#[cfg(test)]
mod cold_owner_recovery_tests {
    use super::super::{AttendedMode, DomainProfile, RuntimeEventKind};
    use super::*;
    use echo_agent::sqlite::{DatabaseKind, SqliteDatabase};

    const SELECTOR: &str = "tasks::task_runtime::agent_invocation_store::cold_owner_recovery_tests::cold_process_recovery_preserves_real_epochs_and_blocks_unknown_reexecution";
    const CHILD_ROLE: &str = "ECHO_CALL_OWNER_RECOVERY_TEST_ROLE";
    const CHILD_ROOT: &str = "ECHO_CALL_OWNER_RECOVERY_TEST_ROOT";
    const CHILD_NONCE: &str = "ECHO_CALL_OWNER_RECOVERY_TEST_NONCE";
    const GENERATION: &str = "real-process-invocation-generation";

    fn call(execution: &str, session: &str, status: AgentInvocationStatus) -> AgentInvocationInput {
        AgentInvocationInput {
            execution_id: execution.into(),
            session_id: session.into(),
            parent_run_id: "owner".into(),
            parent_execution_id: Some(format!("parent-{execution}")),
            turn_id: format!("turn-{execution}"),
            status,
            outcome: None,
            result: None,
        }
    }
    fn create_owner(runtime: &TaskRuntimeStore) -> Result<()> {
        runtime.create_run(
            "owner",
            "scope",
            "parent-conversation",
            "message",
            DomainProfile::General,
            "original recovery work",
            "chat",
            AttendedMode::Attended,
        )?;
        Ok(())
    }
    fn register(store: &AgentInvocationStore, session: &str) -> Result<()> {
        store.register_session(AgentSessionInput {
            session_id: session.into(),
            agent_id: format!("agent-{session}"),
            agent_role: "researcher".into(),
            conversation_id: format!("conversation-{session}"),
        })?;
        Ok(())
    }

    #[test]
    fn live_epoch_same_process_handles_do_not_retire_active_calls_and_parent_links_are_exact()
    -> Result<()> {
        let database = SqliteDatabase::open_in_memory_core(
            DatabaseKind::Workspace,
            GENERATION,
            Some("scope"),
        )?;
        let first = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
            database.clone(),
            "scope",
        )?);
        create_owner(&first)?;
        first.create_run(
            "later-parent",
            "scope",
            "later-conversation",
            "later-message",
            DomainProfile::General,
            "later explicit work",
            "chat",
            AttendedMode::Attended,
        )?;
        let store = AgentInvocationStore::bind(first.clone(), "owner", GENERATION)?;
        register(&store, "first-session")?;
        store.record_call(
            call("live", "first-session", AgentInvocationStatus::Accepted),
            0,
        )?;
        store.record_call(
            call("live", "first-session", AgentInvocationStatus::Running),
            1,
        )?;
        let epoch = first.owner_process_epoch()?.to_string();
        let second = TaskRuntimeStore::open_for_workspace_sqlite(database, "scope")?;
        assert_eq!(second.owner_process_epoch()?, epoch);
        assert_eq!(AgentInvocationStore::recover_interrupted_calls(&second)?, 0);
        let active = AgentInvocationStore::read_execution(&second, "live")?
            .ok_or_else(|| anyhow::anyhow!("live original call missing"))?;
        assert_eq!(active.invocation.status, AgentInvocationStatus::Running);
        assert_eq!(active.invocation.producer_epoch, epoch);
        assert_eq!(
            AgentInvocationStore::read_parent_page(&second, "owner", None, 1)?
                .items
                .len(),
            1
        );
        assert!(
            AgentInvocationStore::read_parent_page(&second, "later-parent", None, 1)?
                .items
                .is_empty()
        );
        store.record_call(
            AgentInvocationInput {
                outcome: Some(AgentInvocationOutcome::Failed),
                status: AgentInvocationStatus::Settled,
                ..call("live", "first-session", AgentInvocationStatus::Accepted)
            },
            2,
        )?;
        let continued = AgentInvocationInput {
            parent_run_id: "later-parent".into(),
            ..call(
                "continued",
                "first-session",
                AgentInvocationStatus::Accepted,
            )
        };
        store.record_call(continued, 0)?;
        let parent = AgentInvocationStore::read_parent_page(&second, "later-parent", None, 1)?;
        assert_eq!(
            parent
                .items
                .first()
                .map(|call| call.owner.owner_run_id.as_str()),
            Some("owner")
        );
        assert_eq!(
            parent
                .items
                .first()
                .map(|call| call.invocation.parent_run_id.as_str()),
            Some("later-parent")
        );
        assert_eq!(AgentInvocationStore::recover_interrupted_calls(&second)?, 0);
        Ok(())
    }

    fn child(root: &std::path::Path, role: &str, nonce: &str) -> Result<()> {
        let root = root.canonicalize()?;
        let manifest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(root.join("invocation.json"))?)?;
        ensure!(
            manifest.get("selector").and_then(serde_json::Value::as_str) == Some(SELECTOR)
                && manifest.get("nonce").and_then(serde_json::Value::as_str) == Some(nonce),
            "independent process has no original test invocation proof"
        );
        let parent_pid = manifest
            .get("parent_pid")
            .and_then(serde_json::Value::as_u64)
            .ok_or_else(|| anyhow::anyhow!("original parent identity missing"))?;
        ensure!(
            parent_pid != u64::from(std::process::id()),
            "cold probe must be an independent process"
        );
        let database =
            SqliteDatabase::open_workspace_core(root.join("state.sqlite"), GENERATION, "scope")?;
        let runtime = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
            database, "scope",
        )?);
        if role == "seed" {
            create_owner(&runtime)?;
            let store = AgentInvocationStore::bind(runtime.clone(), "owner", GENERATION)?;
            for (session, status) in [
                ("accepted", AgentInvocationStatus::Accepted),
                ("running", AgentInvocationStatus::Running),
                ("paused", AgentInvocationStatus::Paused),
            ] {
                register(&store, session)?;
                store.record_call(call(session, session, AgentInvocationStatus::Accepted), 0)?;
                if status != AgentInvocationStatus::Accepted {
                    store.record_call(call(session, session, AgentInvocationStatus::Running), 1)?;
                }
                if status == AgentInvocationStatus::Paused {
                    store.record_call(call(session, session, AgentInvocationStatus::Paused), 2)?;
                }
            }
            register(&store, "unknown")?;
            store.record_call(
                call("unknown-effect", "unknown", AgentInvocationStatus::Accepted),
                0,
            )?;
            store.record_call(
                call("unknown-effect", "unknown", AgentInvocationStatus::Running),
                1,
            )?;
            store.record_call(
                AgentInvocationInput {
                    outcome: Some(AgentInvocationOutcome::Unknown),
                    status: AgentInvocationStatus::Settled,
                    ..call("unknown-effect", "unknown", AgentInvocationStatus::Accepted)
                },
                2,
            )?;
            // 模拟原后台调用所引用的父Run已经结束；仍经原领域事件与事务，不写假SQL行。
            runtime.shadow.append_event_batch(
                "owner",
                vec![
                    super::super::run_authority::RuntimeJournalEvent::for_append(
                        "owner",
                        None,
                        RuntimeEventKind::RunStatusChanged,
                        serde_json::json!({"from":"pending","to":"running"}),
                    ),
                    super::super::run_authority::RuntimeJournalEvent::for_append(
                        "owner",
                        None,
                        RuntimeEventKind::RunStatusChanged,
                        serde_json::json!({"from":"running","to":"completed"}),
                    ),
                ],
            )?;
            let report = serde_json::json!({"role":role,"nonce":nonce,"pid":std::process::id(),"producer_epoch":runtime.owner_process_epoch()?,"parent_run_status":runtime.get_run("owner")?.map(|run|run.status),"calls":AgentInvocationStore::read_page(&runtime,"owner",None,256)?});
            std::fs::write(root.join("seed.json"), serde_json::to_vec(&report)?)?;
            println!("cold-owner-seed={report}");
        } else if role == "recover" {
            let seed: serde_json::Value =
                serde_json::from_slice(&std::fs::read(root.join("seed.json"))?)?;
            let old_epoch = seed
                .get("producer_epoch")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| anyhow::anyhow!("original producer epoch missing"))?;
            let epoch = runtime.owner_process_epoch()?;
            ensure!(
                epoch != old_epoch,
                "cold process must obtain a new original producer epoch"
            );
            assert_eq!(
                runtime.get_run("owner")?.map(|run| run.status),
                Some(super::super::types::TaskRunStatus::Completed)
            );
            for (execution, status) in [
                ("accepted", AgentInvocationStatus::Accepted),
                ("running", AgentInvocationStatus::Running),
                ("paused", AgentInvocationStatus::Paused),
            ] {
                let original = AgentInvocationStore::read_execution(&runtime, execution)?
                    .ok_or_else(|| {
                        anyhow::anyhow!("original call missing before explicit recovery")
                    })?;
                assert_eq!(
                    original.invocation.status, status,
                    "readonly construction must not retire another producer"
                );
                assert_eq!(original.invocation.producer_epoch, old_epoch);
            }
            let recovered_parent_runs = runtime.recover_incomplete()?;
            assert_eq!(
                recovered_parent_runs, 0,
                "completed parent Run must not be re-executed during call recovery"
            );
            let mut recovered_calls = 0_usize;
            let store = AgentInvocationStore::bind(runtime.clone(), "owner", GENERATION)?;
            runtime.create_run(
                "new-parent",
                "scope",
                "parent-conversation",
                "new-message",
                DomainProfile::General,
                "continue from saved results",
                "chat",
                AttendedMode::Attended,
            )?;
            runtime.transition_run("new-parent", super::super::types::TaskRunStatus::Running)?;
            for execution in ["accepted", "running", "paused"] {
                let recovered = store
                    .call(execution)?
                    .ok_or_else(|| anyhow::anyhow!("recovered original call missing"))?;
                assert_eq!(
                    recovered.invocation.producer_epoch, old_epoch,
                    "recovery cannot re-sign the old producer"
                );
                assert_eq!(recovered.invocation.status, AgentInvocationStatus::Settled);
                assert_eq!(
                    recovered.invocation.outcome,
                    Some(AgentInvocationOutcome::Interrupted)
                );
                recovered_calls += 1;
                assert!(
                    recovered.invocation.result.is_none(),
                    "recovery cannot invent a result"
                );
                // The original execution cannot be replayed, but an explicit
                // later invocation may reuse the saved session with a fresh ID.
                assert!(
                    store
                        .record_call(
                            call(execution, execution, AgentInvocationStatus::Accepted),
                            0
                        )
                        .is_err()
                );
                let mut new_input = call(
                    &format!("new-{execution}"),
                    execution,
                    AgentInvocationStatus::Accepted,
                );
                new_input.parent_run_id = "new-parent".into();
                let new = store.record_call(new_input, 0)?;
                assert_eq!(new.invocation.producer_epoch, epoch);
                assert_ne!(
                    new.invocation.execution_id,
                    recovered.invocation.execution_id
                );
                assert_eq!(new.invocation.session_id, recovered.invocation.session_id);
                assert_eq!(
                    store.call(execution)?.map(|call| call.invocation.outcome),
                    Some(Some(AgentInvocationOutcome::Interrupted))
                );
            }
            let unknown_store = AgentInvocationStore::bind(runtime.clone(), "owner", GENERATION)?;
            let unknown = unknown_store
                .call("unknown-effect")?
                .ok_or_else(|| anyhow::anyhow!("unknown effect record disappeared"))?;
            assert_eq!(unknown.invocation.status, AgentInvocationStatus::Settled);
            assert_eq!(
                unknown.invocation.outcome,
                Some(AgentInvocationOutcome::Unknown)
            );
            assert!(unknown.invocation.result.is_none());
            assert!(
                unknown_store
                    .record_call(
                        call("unknown-effect", "unknown", AgentInvocationStatus::Accepted),
                        0
                    )
                    .is_err(),
                "unknown execution ID cannot be replayed"
            );
            let mut continued_input = call(
                "new-after-unknown",
                "unknown",
                AgentInvocationStatus::Accepted,
            );
            continued_input.parent_run_id = "new-parent".into();
            let continued = unknown_store.record_call(continued_input, 0)?;
            assert_ne!(
                continued.invocation.execution_id,
                unknown.invocation.execution_id
            );
            assert_eq!(
                continued.invocation.session_id,
                unknown.invocation.session_id
            );
            assert_eq!(
                unknown_store
                    .call("unknown-effect")?
                    .map(|call| call.invocation.outcome),
                Some(Some(AgentInvocationOutcome::Unknown))
            );
            assert_eq!(
                AgentInvocationStore::recover_interrupted_calls(&runtime)?,
                0
            );
            assert_eq!(recovered_calls, 3);
            let report = serde_json::json!({"role":role,"nonce":nonce,"pid":std::process::id(),"producer_epoch":epoch,"original_epoch":old_epoch,"parent_run_status":runtime.get_run("owner")?.map(|run|run.status),"recovered":recovered_calls,"recovered_parent_runs":recovered_parent_runs,"calls":AgentInvocationStore::read_page(&runtime,"owner",None,256)?});
            std::fs::write(root.join("recover.json"), serde_json::to_vec(&report)?)?;
            println!("cold-owner-recovery={report}");
        } else {
            bail!("unsupported independent process recovery role");
        }
        Ok(())
    }

    #[test]
    fn cold_process_recovery_preserves_real_epochs_and_blocks_unknown_reexecution() -> Result<()> {
        if let Ok(role) = std::env::var(CHILD_ROLE) {
            let root = std::path::PathBuf::from(std::env::var(CHILD_ROOT)?);
            return child(&root, &role, &std::env::var(CHILD_NONCE)?);
        }
        let root = tempfile::Builder::new()
            .prefix("echo-call-epoch-proof-")
            .tempdir()?;
        let nonce = uuid::Uuid::new_v4().to_string();
        std::fs::write(
            root.path().join("invocation.json"),
            serde_json::to_vec(
                &serde_json::json!({"parent_pid":std::process::id(),"selector":SELECTOR,"nonce":nonce}),
            )?,
        )?;
        let program = std::env::current_exe()?;
        for role in ["seed", "recover"] {
            let output = std::process::Command::new(&program)
                .arg(SELECTOR)
                .args(["--exact", "--nocapture", "--test-threads=1"])
                .env(CHILD_ROLE, role)
                .env(CHILD_ROOT, root.path())
                .env(CHILD_NONCE, &nonce)
                .output()?;
            let stdout = String::from_utf8(output.stdout)?;
            let stderr = String::from_utf8(output.stderr)?;
            println!(
                "cold-owner-child-role={role} exit={}\n{stdout}\n{stderr}",
                output.status
            );
            ensure!(
                output.status.success(),
                "independent recovery child {role} failed: {}",
                output.status
            );
            ensure!(
                stdout.contains("test result: ok. 1 passed; 0 failed; 0 ignored;"),
                "independent recovery child must run exactly the original nonzero selector"
            );
        }
        let seed: serde_json::Value =
            serde_json::from_slice(&std::fs::read(root.path().join("seed.json"))?)?;
        let recovered: serde_json::Value =
            serde_json::from_slice(&std::fs::read(root.path().join("recover.json"))?)?;
        assert_eq!(seed.get("nonce"), Some(&serde_json::json!(nonce)));
        assert_eq!(recovered.get("nonce"), seed.get("nonce"));
        assert_ne!(seed.get("pid"), recovered.get("pid"));
        assert_ne!(seed.get("producer_epoch"), recovered.get("producer_epoch"));
        assert_eq!(recovered.get("original_epoch"), seed.get("producer_epoch"));
        assert_eq!(
            recovered
                .get("recovered")
                .and_then(serde_json::Value::as_u64),
            Some(3)
        );
        Ok(())
    }
}

#[cfg(test)]
mod parent_link_atomicity_tests {
    use super::super::{AttendedMode, DomainProfile};
    use super::*;
    use echo_agent::sqlite::{DatabaseKind, SqliteDatabase};
    #[test]
    fn parent_link_and_original_acceptance_commit_together_and_missing_link_never_hides_a_call()
    -> Result<()> {
        let database = SqliteDatabase::open_in_memory_core(
            DatabaseKind::Workspace,
            "parent-link-generation",
            Some("scope"),
        )?;
        let runtime = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
            database.clone(),
            "scope",
        )?);
        runtime.create_run(
            "owner",
            "scope",
            "conversation",
            "message",
            DomainProfile::General,
            "original work",
            "chat",
            AttendedMode::Attended,
        )?;
        let store = AgentInvocationStore::bind(runtime.clone(), "owner", "parent-link-generation")?;
        store.register_session(AgentSessionInput {
            session_id: "session".into(),
            agent_id: "agent".into(),
            agent_role: "researcher".into(),
            conversation_id: "child-conversation".into(),
        })?;
        let input = AgentInvocationInput {
            execution_id: "execution".into(),
            session_id: "session".into(),
            parent_run_id: "owner".into(),
            parent_execution_id: Some("parent".into()),
            turn_id: "turn".into(),
            status: AgentInvocationStatus::Accepted,
            outcome: None,
            result: None,
        };
        database.transaction_blocking(None,|connection|connection.execute_batch("CREATE TRIGGER refuse_parent_invocation_link BEFORE INSERT ON echo_agent_task_record WHEN NEW.record_kind='agent_invocation_link' BEGIN SELECT RAISE(ABORT,'original parent link persistence failure'); END;").map_err(super::super::work_arrangement::react_error))?;
        assert!(store.record_call(input.clone(), 0).is_err());
        assert!(store.call("execution")?.is_none());
        assert!(
            AgentInvocationStore::read_parent_page(&runtime, "owner", None, 256)?
                .items
                .is_empty()
        );
        database.transaction_blocking(None, |connection| {
            connection
                .execute_batch("DROP TRIGGER refuse_parent_invocation_link;")
                .map_err(super::super::work_arrangement::react_error)
        })?;
        store.record_call(input, 0)?;
        assert_eq!(
            AgentInvocationStore::read_parent_page(&runtime, "owner", None, 256)?
                .items
                .len(),
            1
        );
        database.transaction_blocking(None, |connection| {
            connection
                .execute(
                    "DELETE FROM echo_agent_task_record WHERE record_kind='agent_invocation_link'",
                    [],
                )
                .map(|_| ())
                .map_err(super::super::work_arrangement::react_error)
        })?;
        assert!(
            store.call("execution").is_err(),
            "a lost derived link cannot silently become another original owner or an untracked successful call"
        );
        Ok(())
    }
}
