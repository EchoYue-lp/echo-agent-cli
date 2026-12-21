//! 05e：终态结算的通知义务资格（`echo_agent_task_record.record_kind='result_notice_v1'`）。
//!
//! 在工作区 Run 终态结算的**同一个** SQLite 事务里写一行
//! `(run_id, 'result_notice_v1', notification_id)`：
//!
//! - `notification_id = notification_id(run_id, 冻结通知目标)`，与 `admission` 行的
//!   `record_id` 以及 `echo_agent_delivery.delivery_id` 是同一个接纳身份；
//! - payload 只记原始结果类型（completed/failed）、原目标引用、记录时 revision/head；
//! - 它只表示「本次终态明确取得的待登记义务」：**不**表示已发送，也**不**存回执。
//!   发送阶段与回执仍唯一归 `echo_agent_delivery*` / DeliveryStore。
//!
//! 恢复（`unsettled_weixin_notification_runs`）只对「有这份资格」或「已有投递行」的
//! failed 运行补登记原义务；05e 之前的历史 failed 没有资格行，不会被补发。
//! 旧格式 11 的读者不读这个 `record_kind`（当前态只读 fold_residual/deletion），
//! 旧恢复 SQL 也不认它，因此旧程序对含此行的库 fail-closed：不误发、不拒绝、不损坏。

use echo_agent::sqlite::rusqlite::{Connection, OptionalExtension, params};
use echo_agent::sqlite::{CODEC_JSON, decode_sequence, get_content, put_json};

use super::super::file_shadow::ShadowError;
use super::state::{TaskRecordKind, TaskRuntimeCurrentState};

/// 义务行初始状态。资格判定不读这一列；对账以投递行是否存在为准。
pub(crate) const RESULT_NOTICE_PENDING: &str = "pending";

/// 终态通知义务资格 v1（schema-free，仅 JSON payload）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ResultNoticeObligationV1 {
    /// 契约版本；当前唯一值为 1。
    pub(crate) v: u8,
    pub(crate) run_id: String,
    /// 冻结通知 ID：`record_id` == `notification_id(run_id, frozen target)`。
    pub(crate) notification_id: String,
    /// 原目标引用（同一 identity；目标本体仍在 `admission` 行，不复制）。
    pub(crate) admission_record_id: String,
    /// 原始结果类型：`completed` | `failed`。
    pub(crate) outcome: ResultNoticeOutcome,
    pub(crate) recorded_revision: u64,
    pub(crate) recorded_head_sequence: u64,
    pub(crate) recorded_at: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ResultNoticeOutcome {
    Completed,
    Failed,
}

impl ResultNoticeOutcome {
    fn from_run_status(status: &str) -> Option<Self> {
        match status {
            "completed" => Some(Self::Completed),
            "failed" => Some(Self::Failed),
            _ => None,
        }
    }

    pub(crate) fn run_status(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Failed => "failed",
        }
    }
}

fn sql_error(context: &str, error: echo_agent::sqlite::rusqlite::Error) -> ShadowError {
    ShadowError::Io(format!("{context}: {error}"))
}

fn is_terminal_status(status: &str) -> bool {
    matches!(status, "completed" | "failed" | "cancelled" | "interrupted")
}

fn read_admission_identity(
    connection: &Connection,
    run_id: &str,
) -> Result<Option<(String, Option<String>)>, ShadowError> {
    let mut statement = connection
        .prepare(
            "SELECT record_id,status FROM echo_agent_task_record \
             WHERE run_id=?1 AND record_kind='admission' ORDER BY record_id LIMIT 2",
        )
        .map_err(|error| sql_error("prepare frozen admission identity", error))?;
    let mut rows = statement
        .query([run_id])
        .map_err(|error| sql_error("read frozen admission identity", error))?;
    let Some(row) = rows
        .next()
        .map_err(|error| sql_error("read frozen admission identity row", error))?
    else {
        return Ok(None);
    };
    let record_id: String = row
        .get(0)
        .map_err(|error| sql_error("read frozen admission identity", error))?;
    let status: Option<String> = row
        .get(1)
        .map_err(|error| sql_error("read frozen admission status", error))?;
    if rows
        .next()
        .map_err(|error| sql_error("read frozen admission cardinality", error))?
        .is_some()
    {
        return Err(ShadowError::Decode(
            "TaskRuntime has conflicting frozen admission identities".into(),
        ));
    }
    Ok(Some((record_id, status)))
}

fn decode_obligation(
    connection: &Connection,
    content_id: &str,
) -> Result<ResultNoticeObligationV1, ShadowError> {
    let (codec, bytes) = get_content(connection, content_id)
        .map_err(|error| ShadowError::Decode(error.to_string()))?
        .ok_or_else(|| {
            ShadowError::Decode(format!(
                "result notice payload {content_id} is missing from this database"
            ))
        })?;
    if codec != CODEC_JSON {
        return Err(ShadowError::Decode(format!(
            "result notice payload {content_id} has codec '{codec}', expected '{CODEC_JSON}'"
        )));
    }
    serde_json::from_slice(&bytes).map_err(|error| {
        ShadowError::Decode(format!(
            "result notice payload {content_id} is invalid: {error}"
        ))
    })
}

/// 终态结算事务内写「本次新通知义务」。只在首次进入 `completed`/`failed` 终态、
/// 且该 Run 的 `admission.status='notification'` 时写；否则是纯读 no-op。
///
/// 调用方：`business_tables::store::persist_state`（与 Run 头/事件/回执同一事务）。
/// 幂等：同一身份同内容不产生新写；内容不一致拒绝而非静默改写。
pub(super) fn record_terminal_obligation(
    connection: &Connection,
    run_id: &str,
    previous_status: Option<&str>,
    next: &TaskRuntimeCurrentState,
) -> Result<(), ShadowError> {
    let Some(run) = next.run() else {
        return Ok(());
    };
    let Some(outcome) = ResultNoticeOutcome::from_run_status(run.status.as_str()) else {
        return Ok(());
    };
    // 只有首次进入终态的那次结算才授予资格；重复/迟到终态写入不再新增或改写。
    if previous_status.is_some_and(is_terminal_status) {
        return Ok(());
    }
    let Some((notification_id, admission_status)) = read_admission_identity(connection, run_id)?
    else {
        return Ok(());
    };
    if admission_status.as_deref() != Some("notification") {
        return Ok(());
    }
    if notification_id.trim().is_empty() {
        return Err(ShadowError::Decode(
            "result notice admission has no notification identity".into(),
        ));
    }
    let obligation = ResultNoticeObligationV1 {
        v: 1,
        run_id: run_id.to_string(),
        notification_id: notification_id.clone(),
        admission_record_id: notification_id.clone(),
        outcome,
        recorded_revision: next.revision,
        recorded_head_sequence: next.head_sequence,
        recorded_at: run
            .updated_at
            .to_rfc3339_opts(chrono::SecondsFormat::Nanos, true),
    };
    let existing: Option<String> = connection
        .query_row(
            "SELECT payload_content_id FROM echo_agent_task_record \
             WHERE run_id=?1 AND record_kind=?2 AND record_id=?3",
            params![
                run_id,
                TaskRecordKind::ResultNotice.as_str(),
                notification_id.as_str()
            ],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| sql_error("read existing result notice obligation", error))?;
    if let Some(existing_id) = existing {
        let prior = decode_obligation(connection, &existing_id)?;
        if prior != obligation {
            return Err(ShadowError::Decode(
                "result notice obligation changed after its terminal settlement".into(),
            ));
        }
        return Ok(());
    }
    let content_id = put_json(connection, CODEC_JSON, &obligation)
        .map_err(|error| ShadowError::Encode(format!("result notice obligation: {error}")))?;
    super::store::insert_record(
        connection,
        run_id,
        TaskRecordKind::ResultNotice,
        &notification_id,
        Some(RESULT_NOTICE_PENDING),
        next.head_sequence,
        &content_id,
    )?;
    Ok(())
}

/// 只读一条 Run 的终态通知义务资格；没有资格行返回 `None`。
///
/// 恢复路径的准入判断用它（`weixin_delivery.rs` 的 guard 与 Failed gate）。
#[cfg(any(feature = "channels", test))]
pub(crate) fn read_result_notice_obligation(
    connection: &Connection,
    run_id: &str,
) -> Result<Option<ResultNoticeObligationV1>, ShadowError> {
    let mut statement = connection
        .prepare(
            "SELECT record_id,payload_content_id FROM echo_agent_task_record \
             WHERE run_id=?1 AND record_kind=?2 ORDER BY record_id LIMIT 2",
        )
        .map_err(|error| sql_error("prepare result notice obligation", error))?;
    let mut rows = statement
        .query(params![run_id, TaskRecordKind::ResultNotice.as_str()])
        .map_err(|error| sql_error("read result notice obligation", error))?;
    let Some(row) = rows
        .next()
        .map_err(|error| sql_error("read result notice obligation row", error))?
    else {
        return Ok(None);
    };
    let record_id: String = row
        .get(0)
        .map_err(|error| sql_error("read result notice obligation identity", error))?;
    let content_id: String = row
        .get(1)
        .map_err(|error| sql_error("read result notice obligation content", error))?;
    if rows
        .next()
        .map_err(|error| sql_error("read result notice obligation cardinality", error))?
        .is_some()
    {
        return Err(ShadowError::Decode(
            "TaskRuntime has conflicting result notice obligations".into(),
        ));
    }
    let obligation = decode_obligation(connection, &content_id)?;
    if obligation.v != 1
        || obligation.run_id != run_id
        || obligation.notification_id != record_id
        || obligation.admission_record_id != obligation.notification_id
    {
        return Err(ShadowError::Decode(
            "result notice obligation disagrees with its original row identity".into(),
        ));
    }
    Ok(Some(obligation))
}

/// 只读恢复校验：合法快照接受，错身份/错结果/缺 admission/非法状态拒绝。
/// 由 `restore_validation::validate_current_records` 调用；不改任何行。
pub(crate) fn validate_result_notice_records(connection: &Connection) -> anyhow::Result<u64> {
    use anyhow::{Context, ensure};
    let mut statement = connection.prepare(
        "SELECT run_id,record_id,status,position,payload_content_id \
         FROM echo_agent_task_record WHERE record_kind=?1 ORDER BY run_id,record_id",
    )?;
    let rows = statement
        .query_map([TaskRecordKind::ResultNotice.as_str()], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Vec<u8>>(3)?,
                row.get::<_, String>(4)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let mut validated = 0_u64;
    for (run_id, notification_id, status, position, payload_content_id) in rows {
        ensure!(
            matches!(status.as_deref(), Some("pending") | Some("reconciled")),
            "restored result notice {run_id}/{notification_id} has an unknown obligation state"
        );
        let (codec, bytes) = get_content(connection, &payload_content_id)
            .context("read restored result notice payload")?
            .context("restored result notice payload is missing")?;
        ensure!(
            codec == CODEC_JSON,
            "restored result notice {run_id}/{notification_id} uses an unsupported codec"
        );
        let obligation: ResultNoticeObligationV1 =
            serde_json::from_slice(&bytes).with_context(|| {
                format!("restored result notice {run_id}/{notification_id} payload")
            })?;
        ensure!(
            obligation.v == 1,
            "restored result notice {run_id}/{notification_id} has an unsupported version"
        );
        ensure!(
            obligation.run_id == run_id && obligation.notification_id == notification_id,
            "restored result notice changed its original run/notification identity"
        );
        ensure!(
            obligation.admission_record_id == notification_id,
            "restored result notice lost its original frozen admission reference"
        );
        let position = decode_sequence(&position)?;
        ensure!(
            position > 0 && position == obligation.recorded_head_sequence,
            "restored result notice changed its original head position"
        );
        let run_status: Option<String> = connection
            .query_row(
                "SELECT status FROM echo_agent_task_run WHERE run_id=?1",
                [run_id.as_str()],
                |row| row.get(0),
            )
            .optional()?;
        // 终态可被后来的取消覆盖（request_cancel 允许 Failed → Cancelled）：
        // 原失败资格保留为审计事实但已无发送资格（恢复 SQL 要求 r.status='failed'）。
        let outcome_matches = run_status.as_deref() == Some(obligation.outcome.run_status());
        let superseded_by_cancel = run_status.as_deref() == Some("cancelled")
            && obligation.outcome == ResultNoticeOutcome::Failed;
        ensure!(
            outcome_matches || superseded_by_cancel,
            "restored result notice outcome disagrees with its original Run terminal state"
        );
        let revision: Option<Vec<u8>> = connection
            .query_row(
                "SELECT revision FROM echo_agent_task_run WHERE run_id=?1",
                [run_id.as_str()],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(revision) = revision {
            let revision = decode_sequence(&revision)?;
            ensure!(
                obligation.recorded_revision > 0 && obligation.recorded_revision <= revision,
                "restored result notice recorded revision is outside its original Run"
            );
        }
        let admission_status: Option<Option<String>> = connection
            .query_row(
                "SELECT status FROM echo_agent_task_record \
                 WHERE run_id=?1 AND record_kind='admission' AND record_id=?2",
                params![run_id.as_str(), notification_id.as_str()],
                |row| row.get(0),
            )
            .optional()?;
        ensure!(
            admission_status.flatten().as_deref() == Some("notification"),
            "restored result notice lost its original frozen notification admission"
        );
        let head: Option<Vec<u8>> = connection
            .query_row(
                "SELECT position FROM echo_agent_task_record \
                 WHERE run_id=?1 AND record_kind='authority' AND record_id='current'",
                [run_id.as_str()],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(head) = head {
            ensure!(
                position <= decode_sequence(&head)?,
                "restored result notice position is beyond its original current head"
            );
        }
        validated = validated
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("restored result notice count overflow"))?;
    }
    Ok(validated)
}

#[cfg(all(test, feature = "channels"))]
mod tests {
    use super::*;
    use crate::tasks::task_runtime::weixin_delivery::{
        WeixinDeliveryTarget, completed_notification_pair, notification_id,
    };
    use crate::tasks::task_runtime::{
        AttendedMode, DomainProfile, OccurrenceIdentity, OccurrenceRunRequest,
        TaskRunExecutionProfile, TaskRunStatus, TaskRuntimeStore,
    };
    use echo_agent::sqlite::{DatabaseKind, SqliteDatabase};
    use std::sync::Arc;

    const SCOPE: &str = "test";

    fn error(error: impl std::fmt::Display) -> echo_agent::error::ReactError {
        echo_agent::error::ReactError::Other(error.to_string())
    }

    fn database() -> anyhow::Result<SqliteDatabase> {
        Ok(SqliteDatabase::open_in_memory_core(
            DatabaseKind::Workspace,
            "result-notice-tests",
            Some(SCOPE),
        )?)
    }

    fn store(database: &SqliteDatabase) -> anyhow::Result<Arc<TaskRuntimeStore>> {
        Ok(Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
            database.clone(),
            SCOPE,
        )?))
    }

    fn target() -> WeixinDeliveryTarget {
        WeixinDeliveryTarget {
            source_im: None,
            wecom: None,
            account_id: "original-account".to_string(),
            credential_generation: "generation-uuid".to_string(),
            peer_id: "original-peer".to_string(),
            context_ref: "opaque-original-context-reference".to_string(),
            workspace_id: SCOPE.to_string(),
            channel_conversation: "original-conversation".to_string(),
            definition_id: "original-definition".to_string(),
        }
    }

    fn request(occurrence_id: &str) -> OccurrenceRunRequest {
        OccurrenceRunRequest {
            identity: OccurrenceIdentity {
                workspace_id: SCOPE.to_string(),
                occurrence_id: occurrence_id.to_string(),
                scheduler_task_id: "cron-notice".to_string(),
                scheduled_at: chrono::Utc::now(),
            },
            conversation_id: format!("cron-notice-{occurrence_id}"),
            root_message_id: String::new(),
            domain_profile: DomainProfile::General,
            goal: "verify result notice obligation".to_string(),
            route: "cron".to_string(),
            attended_mode: AttendedMode::Unattended,
            execution_profile: TaskRunExecutionProfile::long_running(),
        }
    }

    fn notice_row_count(database: &SqliteDatabase) -> anyhow::Result<i64> {
        database
            .read_blocking(None, |connection| {
                connection
                    .query_row(
                        "SELECT count(*) FROM echo_agent_task_record WHERE record_kind='result_notice_v1'",
                        [],
                        |row| row.get(0),
                    )
                    .map_err(error)
            })
            .map_err(|error| anyhow::anyhow!("{error}"))
    }

    fn record_failed_run(
        store: &Arc<TaskRuntimeStore>,
        occurrence_id: &str,
    ) -> anyhow::Result<String> {
        let request = request(occurrence_id);
        let run_id = request.run_id();
        store.get_or_create_occurrence_run_with_weixin(&request, Some(&target()))?;
        store.transition_run(&run_id, TaskRunStatus::Running)?;
        store.transition_run(&run_id, TaskRunStatus::Failed)?;
        Ok(run_id)
    }

    #[test]
    fn terminal_settlement_writes_one_result_notice_for_completed_and_failed() -> anyhow::Result<()>
    {
        let target = target();
        let (completed_store, identities) = completed_notification_pair(&target)?;
        for identity in &identities {
            let run_id = identity.run_id();
            let obligation = completed_store
                .shadow
                .result_notice_obligation(&run_id)?
                .ok_or_else(|| anyhow::anyhow!("completed terminal wrote no result notice"))?;
            assert_eq!(obligation.v, 1);
            assert_eq!(obligation.outcome, ResultNoticeOutcome::Completed);
            assert_eq!(
                obligation.notification_id,
                notification_id(&run_id, &target)?
            );
            assert_eq!(obligation.admission_record_id, obligation.notification_id);
            let state = completed_store
                .get_run_state(&run_id)?
                .ok_or_else(|| anyhow::anyhow!("completed run state missing"))?;
            assert_eq!(obligation.recorded_head_sequence, state.journal_sequence);
        }

        let database = database()?;
        let store = store(&database)?;
        let run_id = record_failed_run(&store, "scheduled:failed-obligation")?;
        let obligation = store
            .shadow
            .result_notice_obligation(&run_id)?
            .ok_or_else(|| anyhow::anyhow!("failed terminal wrote no result notice"))?;
        assert_eq!(obligation.outcome, ResultNoticeOutcome::Failed);
        assert_eq!(
            obligation.notification_id,
            notification_id(&run_id, &target)?
        );
        assert_eq!(obligation.run_id, run_id);
        assert_eq!(notice_row_count(&database)?, 1);
        Ok(())
    }

    #[test]
    fn cancelled_terminal_and_plain_runs_record_no_result_notice() -> anyhow::Result<()> {
        let database = database()?;
        let store = store(&database)?;
        let request = request("scheduled:cancelled-notice");
        let run_id = request.run_id();
        store.get_or_create_occurrence_run_with_weixin(&request, Some(&target()))?;
        store.transition_run(&run_id, TaskRunStatus::Running)?;
        store.transition_run(&run_id, TaskRunStatus::Cancelled)?;
        assert!(
            store.shadow.result_notice_obligation(&run_id)?.is_none(),
            "a cancelled terminal must not grant a notification obligation"
        );

        store.create_run(
            "plain-failed-run",
            SCOPE,
            "plain-conversation",
            "root",
            DomainProfile::General,
            "plain task without notification admission",
            "chat",
            AttendedMode::Attended,
        )?;
        store.transition_run("plain-failed-run", TaskRunStatus::Running)?;
        store.transition_run("plain-failed-run", TaskRunStatus::Failed)?;
        assert!(
            store
                .shadow
                .result_notice_obligation("plain-failed-run")?
                .is_none(),
            "a run without frozen notification admission grants no obligation"
        );
        assert_eq!(notice_row_count(&database)?, 0);
        Ok(())
    }

    #[test]
    fn legacy_failed_run_without_result_notice_is_not_in_inventory() -> anyhow::Result<()> {
        let database = database()?;
        let store = store(&database)?;
        let run_id = record_failed_run(&store, "scheduled:legacy-failed")?;
        let before = store
            .shadow
            .unsettled_weixin_notification_runs()?
            .ok_or_else(|| anyhow::anyhow!("SQL notification inventory unavailable"))?;
        assert!(before.iter().any(|run| run.run_id == run_id));

        // 05e 之前写入的失败 run：只有 admission 与终态事件，没有资格行。
        database.transaction_blocking(None, |transaction| {
            transaction
                .execute(
                    "DELETE FROM echo_agent_task_record WHERE run_id=?1 AND record_kind='result_notice_v1'",
                    [run_id.as_str()],
                )
                .map(|_| ())
                .map_err(error)
        })?;
        assert!(store.shadow.result_notice_obligation(&run_id)?.is_none());
        let after = store
            .shadow
            .unsettled_weixin_notification_runs()?
            .ok_or_else(|| anyhow::anyhow!("SQL notification inventory unavailable"))?;
        assert!(
            !after.iter().any(|run| run.run_id == run_id),
            "a legacy failed run without result_notice_v1 must not be backfilled"
        );
        Ok(())
    }

    #[test]
    fn result_notice_reuses_delivery_identity_with_the_frozen_target() -> anyhow::Result<()> {
        let database = database()?;
        let store = store(&database)?;
        let request = request("scheduled:identity-reuse");
        let run_id = request.run_id();
        store.get_or_create_occurrence_run_with_weixin(&request, Some(&target()))?;
        store.transition_run(&run_id, TaskRunStatus::Running)?;
        store.transition_run(&run_id, TaskRunStatus::Failed)?;
        let obligation = store
            .shadow
            .result_notice_obligation(&run_id)?
            .ok_or_else(|| anyhow::anyhow!("failed obligation missing"))?;
        let claim = store
            .claim_weixin_completion(&run_id, &request.identity)?
            .ok_or_else(|| anyhow::anyhow!("failed notification claim missing"))?;
        assert_eq!(
            claim.message_id, obligation.notification_id,
            "delivery admission must reuse the result notice identity"
        );
        assert_eq!(claim.route, target());
        let status = store
            .weixin_notification_status(&run_id)?
            .ok_or_else(|| anyhow::anyhow!("delivery record missing"))?;
        assert_eq!(status.message_id, obligation.notification_id);
        assert!(status.effect_started_at.is_some());
        Ok(())
    }

    #[test]
    fn result_notice_restore_validation_accepts_consistent_and_rejects_tampered()
    -> anyhow::Result<()> {
        let database = database()?;
        let store = store(&database)?;
        let _run_id = record_failed_run(&store, "scheduled:notice-validation")?;
        let valid = database.read_blocking(None, |connection| {
            super::validate_result_notice_records(connection).map_err(error)
        })?;
        assert_eq!(valid, 1);

        database.transaction_blocking(None, |transaction| {
            transaction
                .execute(
                    "UPDATE echo_agent_task_record SET status='forged' WHERE record_kind='result_notice_v1'",
                    [],
                )
                .map(|_| ())
                .map_err(error)
        })?;
        let invalid = database.read_blocking(None, |connection| {
            super::validate_result_notice_records(connection).map_err(error)
        });
        assert!(
            invalid.is_err(),
            "a tampered result notice obligation state was accepted"
        );
        Ok(())
    }
}

#[cfg(any(feature = "channels", test))]
impl crate::tasks::task_runtime::TaskRuntimeStore {
    /// 05e：只读该 Run 的终态通知义务资格（`result_notice_v1`）；无则 `None`。
    ///
    /// 供恢复 guard、`prepare_frozen_completion` 的失败资格 gate 与测试使用。
    pub(crate) fn result_notice_obligation(
        &self,
        run_id: &str,
    ) -> Result<Option<ResultNoticeObligationV1>, crate::tasks::task_runtime::store::StoreError>
    {
        self.shadow
            .result_notice_obligation(run_id)
            .map_err(crate::tasks::task_runtime::store::StoreError::from)
    }
}
