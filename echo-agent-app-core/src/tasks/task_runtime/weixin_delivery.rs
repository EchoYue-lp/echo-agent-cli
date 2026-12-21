//! Echo's frozen cron destination on the framework delivery contract.
//!
//! The framework owns delivery transitions; the host owns the authority. The
//! notification inbox is now the framework's [`DeliveryStore`] business
//! contract (`echo_agent_delivery*` rows on the same workspace database) instead
//! of a typed segment of the TaskRun event journal: admission is idempotent per
//! notification identity, a claim is conditional on the exact attempt, and an
//! attempt whose external effect started stays unconfirmed and is never resent.
//!
//! # Why the journal adapter is gone
//!
//! The retired adapter replayed `events.jsonl` and appended
//! `WeixinDeliveryRecorded` frames into the TaskRun journal, which meant an
//! IM notification could only work while a file authority was open. Delivery is
//! a business fact of its own: it has its own current rows, its own idempotency
//! identity and its own recovery rule, so the notification no longer multiplexes
//! into the run's event stream. TaskRun recovery, scheduling and the event
//! stream therefore stay untouched by delivery traffic.
//!
//! # Injection
//!
//! A host supplies the inboxes through [`WeixinDeliveryInboxes`]. The SQLite
//! authority constructs [`SqliteWeixinDeliveryInboxes`] itself when a workspace
//! store is opened on the business database, so the production path needs no
//! extra wiring; tests and embedding hosts inject their own provider with
//! [`super::TaskRuntimeStore::with_weixin_delivery_inboxes`].

use std::sync::Arc;

#[cfg(any(test, feature = "channels"))]
use echo_agent::delivery::{
    DeliveryClaim, DeliveryEnvelope, DeliveryOutcome, DeliverySettlement, DeliveryTransition,
};
use echo_agent::delivery::{
    DeliveryRecord, DeliveryRoute, DeliveryStore, SqliteDeliveryStore, ensure_delivery_schema,
};
use echo_agent::sqlite::SqliteDatabase;
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::occurrence::OccurrenceIdentity;
use super::store::{StoreError, TaskRuntimeStore};
#[cfg(test)]
use super::types::RuntimeEventKind;
use super::types::TaskRunStatus;
#[cfg(feature = "channels")]
pub use crate::notifications::delivery::{AttemptReceipt, AttemptResult, SendEvidence};

/// 企微无需个人微信的 context token。后台 Run 绑定自身 ID，不伪造定时触发身份。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WecomRoute {
    pub group: bool,
    pub background_run: Option<String>,
}

/// A reference to the exact account/context selected at occurrence admission.
/// `context_ref` is an opaque serialized provider reference, never a token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WeixinDeliveryTarget {
    /// 原 IM 的渠道和会话类型。省略空值以保持原微信投递 ID。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_im: Option<crate::scheduler::notifications::SourceRoute>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wecom: Option<WecomRoute>,
    pub account_id: String,
    pub credential_generation: String,
    pub peer_id: String,
    pub context_ref: String,
    pub workspace_id: String,
    pub channel_conversation: String,
    pub definition_id: String,
}

impl WeixinDeliveryTarget {
    pub fn channel(&self) -> &'static str {
        if let Some(route) = &self.source_im {
            route.channel.id()
        } else if self.wecom.is_some() {
            "wecom"
        } else {
            "weixin"
        }
    }
    pub fn validate_for_occurrence(&self, identity: &OccurrenceIdentity) -> Result<(), StoreError> {
        self.validate()
            .map_err(|error| StoreError::InvalidPlan(error.to_string()))?;
        if self.workspace_id != identity.workspace_id
            || self
                .wecom
                .as_ref()
                .is_some_and(|r| r.background_run.is_some())
        {
            return Err(StoreError::InvalidPlan(
                "Weixin destination belongs to another occurrence workspace".to_string(),
            ));
        }
        Ok(())
    }
}

impl DeliveryRoute for WeixinDeliveryTarget {
    fn validate(&self) -> echo_agent::error::Result<()> {
        if [
            &self.account_id,
            &self.credential_generation,
            &self.peer_id,
            &self.workspace_id,
            &self.channel_conversation,
            &self.definition_id,
        ]
        .iter()
        .any(|field| field.trim().is_empty())
            || (self.wecom.is_none()
                && self.source_im.is_none()
                && self.context_ref.trim().is_empty())
            || self.source_im.as_ref().is_some_and(|route| {
                self.wecom.is_some()
                    || !self.context_ref.is_empty()
                    || route.conversation(&self.account_id, &self.peer_id)
                        != self.channel_conversation
            })
            || (self.wecom.is_some() && !self.context_ref.is_empty())
        {
            return Err(echo_agent::error::ReactError::Other(
                "Weixin notification destination is incomplete".to_string(),
            ));
        }
        Ok(())
    }
}

/// ChannelRuntime supplies account/context ownership; it must not look up a
/// newer context or credential when sending an already-frozen destination.
pub trait WeixinCronDelivery: Send + Sync {
    fn freeze_target<'a>(
        &'a self,
        invocation: &'a echo_agent::scheduler::SchedulerInvocation,
        workspace_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<WeixinDeliveryTarget>, String>>;

    /// Err is an authoritative, sanitized local refusal BEFORE HTTP-effect
    /// admission (validation or queue admission). Once the producer accepts
    /// the effect, every ambiguous observation MUST be Ok(Unknown), including
    /// lost receipts, cancellation, timeout and transport failure.
    #[cfg(feature = "channels")]
    fn send<'a>(
        &'a self,
        target: &'a WeixinDeliveryTarget,
        message_id: &'a str,
        text: &'a str,
    ) -> BoxFuture<'a, Result<echo_agent::channels::weixin::WeixinSendOutcome, String>>;

    /// 旧宿主保持原发送合同。应用按同一 claim 观察平台拒绝和发送前暂忙。
    /// 默认适配把旧 `WeixinSendOutcome` 转成统一证据；真正五渠道实现在
    /// `WeixinCronBinding::send_attempt`。
    #[cfg(feature = "channels")]
    fn send_attempt<'a>(
        &'a self,
        claim: &'a DeliveryClaim<WeixinDeliveryTarget, WeixinCompletionPayload>,
    ) -> BoxFuture<'a, Result<AttemptResult, String>> {
        Box::pin(async move {
            self.send(&claim.route, &claim.message_id, &claim.payload.text)
                .await
                .map(|outcome| {
                    AttemptResult::Receipt(AttemptReceipt::for_claim(
                        claim,
                        SendEvidence::from_weixin(outcome),
                    ))
                })
        })
    }

    /// 仅在 Busy 已持久化为 Deferred 后等待原渠道控制操作结束。
    /// 旧宿主不提供唤醒时，保留原义务供同目标后继投递或启动恢复。
    #[cfg(feature = "channels")]
    fn wait_after_busy<'a>(&'a self, _target: &'a WeixinDeliveryTarget) -> BoxFuture<'a, bool> {
        Box::pin(async { false })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WeixinCompletionPayload {
    pub run_id: String,
    pub occurrence_id: String,
    /// Complete durable result values and artifact references, never the
    /// scheduler's bounded last_result or the webhook's finished label.
    pub text: String,
}

pub type WeixinNotificationRecord = DeliveryRecord<WeixinDeliveryTarget, WeixinCompletionPayload>;

/// Original immutable notification admission stored with RunCreated in the
/// same current-state transaction. It is not a replay/cache of event history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FrozenWeixinAdmission {
    pub(crate) notification: Option<WeixinDeliveryTarget>,
    pub(crate) occurrence: Option<OccurrenceIdentity>,
}

impl FrozenWeixinAdmission {
    pub(crate) fn from_run_created(
        run_id: &str,
        payload: &serde_json::Value,
    ) -> Result<Self, StoreError> {
        let notification: Option<WeixinDeliveryTarget> = payload
            .get("weixin_notification")
            .cloned()
            .map(serde_json::from_value)
            .transpose()?
            .flatten();
        let occurrence: Option<OccurrenceIdentity> = payload
            .get("weixin_occurrence")
            .cloned()
            .map(serde_json::from_value)
            .transpose()?
            .flatten();
        let admission = Self {
            notification,
            occurrence,
        };
        admission.validate(run_id)?;
        Ok(admission)
    }

    pub(crate) fn validate(&self, run_id: &str) -> Result<(), StoreError> {
        if let Some(target) = self.notification.as_ref() {
            if let Some(original) = target
                .wecom
                .as_ref()
                .and_then(|r| r.background_run.as_deref())
            {
                target.validate().map_err(store_error)?;
                if original != run_id || self.occurrence.is_some() || target.definition_id != run_id
                {
                    return Err(store_error(
                        "background notification belongs to a different run",
                    ));
                }
                return Ok(());
            }
            let occurrence = self.occurrence.as_ref().ok_or_else(|| {
                store_error("frozen notification has no original occurrence identity")
            })?;
            occurrence.validate()?;
            target.validate_for_occurrence(occurrence)?;
            if occurrence.run_id() != run_id {
                return Err(store_error("frozen occurrence belongs to another TaskRun"));
            }
        }
        Ok(())
    }
}

/// One notification inbox per frozen Weixin destination.
///
/// The store is scoped to exactly one route, so the host hands out the inbox of
/// the destination that this run froze at admission. The SQLite authority
/// returns a [`SqliteDeliveryStore`] on the workspace database; a test or an
/// embedding host can return any [`DeliveryStore`] implementation.
pub trait WeixinDeliveryInboxes: Send + Sync {
    /// Durable inbox of one frozen destination.
    fn inbox(
        &self,
        target: &WeixinDeliveryTarget,
    ) -> Arc<dyn DeliveryStore<WeixinDeliveryTarget, WeixinCompletionPayload>>;

    /// 同一物理库、同一目标只由一个调用推进已接纳的队首。自定义宿主保留原单条模式。
    #[cfg(feature = "channels")]
    fn delivery_lane(&self, _target: &WeixinDeliveryTarget) -> Option<Arc<tokio::sync::Mutex<()>>> {
        None
    }

    /// 非 SQLite 宿主兼容原入口。领取前检查队首，领取后再检查原消息和正文。
    #[cfg(any(test, feature = "channels"))]
    fn claim_original(
        &self,
        record: &WeixinNotificationRecord,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<Option<DeliveryClaim<WeixinDeliveryTarget, WeixinCompletionPayload>>, StoreError>
    {
        let inbox = self.inbox(&record.route);
        if inbox.pending().map_err(store_error)?.first() != Some(record) {
            return Ok(None);
        }
        let Some(claim) = inbox.claim_next(now).map_err(store_error)? else {
            return Ok(None);
        };
        let start = original_effect(record, &claim).map_err(store_error)?;
        inbox.transition(&claim, start, now).map_err(store_error)?;
        Ok(Some(claim))
    }
}

#[cfg(any(test, feature = "channels"))]
fn is_unstarted_claim(record: &WeixinNotificationRecord) -> bool {
    record.phase == echo_agent::delivery::DeliveryPhase::Claimed
        && record
            .attempt_id
            .as_ref()
            .is_some_and(|id| !id.trim().is_empty())
        && record.attempt > 0
        && record.claimed_at.is_some()
        && record.effect_started_at.is_none()
        && record.turn_id.is_none()
        && record.mailbox_accepted_at.is_none()
        && record.drained_at.is_none()
        && !record.drained
        && record.outcome.is_none()
        && record.turn_settled_at.is_none()
        && !record.terminal
}

#[cfg(any(test, feature = "channels"))]
fn verify_original_message(
    record: &WeixinNotificationRecord,
    claim: &DeliveryClaim<WeixinDeliveryTarget, WeixinCompletionPayload>,
) -> echo_agent::error::Result<()> {
    if claim.message_id != record.message_id
        || claim.route != record.route
        || claim.payload != record.payload
    {
        return Err(echo_agent::error::ReactError::Other(
            "notification queue head belongs to another frozen delivery".into(),
        ));
    }
    Ok(())
}

#[cfg(any(test, feature = "channels"))]
fn original_effect(
    record: &WeixinNotificationRecord,
    claim: &DeliveryClaim<WeixinDeliveryTarget, WeixinCompletionPayload>,
) -> echo_agent::error::Result<DeliveryTransition> {
    verify_original_message(record, claim)?;
    Ok(DeliveryTransition::effect_started(format!(
        "weixin:{}",
        claim.message_id
    )))
}

/// Delivery inboxes on the workspace business database.
///
/// The rows live in `echo_agent_delivery` / `echo_agent_delivery_attempt` next
/// to the TaskRun business rows, so one workspace transaction owns both and a
/// delivery fact can never be durable while its run identity is not.
pub(crate) struct SqliteWeixinDeliveryInboxes {
    database: SqliteDatabase,
    scope_id: String,
    #[cfg(feature = "channels")]
    lanes: std::sync::Mutex<
        std::collections::HashMap<String, std::sync::Weak<tokio::sync::Mutex<()>>>,
    >,
}

impl SqliteWeixinDeliveryInboxes {
    /// Bind the inboxes to one business scope, creating the delivery tables.
    pub(crate) fn new(
        database: SqliteDatabase,
        scope_id: impl Into<String>,
    ) -> Result<Self, StoreError> {
        let scope_id = scope_id.into();
        if scope_id.trim().is_empty() {
            return Err(store_error(
                "Weixin delivery inbox requires a workspace scope",
            ));
        }
        ensure_delivery_schema(&database)
            .map_err(|error| store_error(format!("create delivery tables: {error}")))?;
        Ok(Self {
            database,
            scope_id,
            #[cfg(feature = "channels")]
            lanes: Default::default(),
        })
    }

    /// Stable inbox key of one frozen destination.
    ///
    /// The key is bounded and filename/`TEXT` safe: account, peer and context
    /// are the destination identities that must never be shared with another
    /// inbox, and the conversation is folded in so a re-bound definition ends up
    /// in its own inbox instead of inheriting another destination's attempts.
    fn target_key(target: &WeixinDeliveryTarget) -> String {
        if target.wecom.is_some() || target.source_im.is_some() {
            let mut hash = Sha256::new();
            for part in [
                &target.channel_conversation,
                &target.credential_generation,
                &target.definition_id,
            ] {
                hash.update(part.len().to_le_bytes());
                hash.update(part.as_bytes());
            }
            return format!("{}:{:x}", target.channel(), hash.finalize());
        }
        let bounded = |value: &str| -> String {
            value
                .chars()
                .map(|character| {
                    if character.is_ascii_alphanumeric() || character == '-' || character == '_' {
                        character
                    } else {
                        '-'
                    }
                })
                .take(64)
                .collect()
        };
        format!(
            "weixin:{}:{}:{}",
            bounded(&target.account_id),
            bounded(&target.peer_id),
            bounded(&target.channel_conversation)
        )
    }
    fn store(
        &self,
        target: &WeixinDeliveryTarget,
    ) -> SqliteDeliveryStore<WeixinDeliveryTarget, WeixinCompletionPayload> {
        SqliteDeliveryStore::new(
            self.database.clone(),
            self.scope_id.clone(),
            target.clone(),
            Self::target_key(target),
        )
    }
}

impl WeixinDeliveryInboxes for SqliteWeixinDeliveryInboxes {
    fn inbox(
        &self,
        target: &WeixinDeliveryTarget,
    ) -> Arc<dyn DeliveryStore<WeixinDeliveryTarget, WeixinCompletionPayload>> {
        Arc::new(self.store(target))
    }

    #[cfg(feature = "channels")]
    fn delivery_lane(&self, target: &WeixinDeliveryTarget) -> Option<Arc<tokio::sync::Mutex<()>>> {
        let mut lanes = self.lanes.lock().unwrap_or_else(|error| error.into_inner());
        lanes.retain(|_, lane| lane.strong_count() != 0);
        let current = lanes.entry(Self::target_key(target)).or_default();
        let lane = current.upgrade().unwrap_or_default();
        *current = Arc::downgrade(&lane);
        Some(lane)
    }

    #[cfg(any(test, feature = "channels"))]
    fn claim_original(
        &self,
        record: &WeixinNotificationRecord,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<Option<DeliveryClaim<WeixinDeliveryTarget, WeixinCompletionPayload>>, StoreError>
    {
        // 领取与开始分别提交。开始失败时必须保留已领取且尚未外发的原尝试。
        let Some(claim) = self.claim_matching_head(record, now)? else {
            return Ok(None);
        };
        self.start_claimed_effect(&claim, now)?;
        Ok(Some(claim))
    }
}

#[cfg(any(test, feature = "channels"))]
impl SqliteWeixinDeliveryInboxes {
    fn claim_matching_head(
        &self,
        record: &WeixinNotificationRecord,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<Option<DeliveryClaim<WeixinDeliveryTarget, WeixinCompletionPayload>>, StoreError>
    {
        // claim_next 按目标领取。必须在领取事务内核对实际队首，错领回滚整个 attempt。
        let inbox = self.store(&record.route);
        let failure = |error: echo_agent::delivery::DeliveryStoreError| {
            echo_agent::error::ReactError::Other(error.to_string())
        };
        self.database
            .transaction_blocking(None, |tx| {
                if inbox
                    .record_in_transaction(tx, &record.message_id)
                    .map_err(failure)?
                    .as_ref()
                    != Some(record)
                {
                    return Ok(None);
                }
                let Some(claim) = inbox.claim_next_in_transaction(tx, now).map_err(failure)? else {
                    return Ok(None);
                };
                verify_original_message(record, &claim)?;
                Ok(Some(claim))
            })
            .map_err(store_error)
    }

    fn start_claimed_effect(
        &self,
        claim: &DeliveryClaim<WeixinDeliveryTarget, WeixinCompletionPayload>,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), StoreError> {
        use echo_agent::error::ReactError;
        let inbox = self.store(&claim.route);
        self.database
            .transaction_blocking(None, |tx| {
                // 两次提交之间可能发生恢复重领。复核当前不可变信封和原尝试，
                // 再由框架按同一 attempt、阶段和行修订条件写入。
                let current = inbox
                    .record_in_transaction(tx, &claim.message_id)
                    .map_err(|error| ReactError::Other(error.to_string()))?
                    .ok_or_else(|| ReactError::Other("notification claim disappeared".into()))?;
                if !is_unstarted_claim(&current)
                    || current.attempt_id.as_deref() != Some(claim.attempt_id.as_str())
                    || current.attempt != claim.attempt
                    || current.claimed_at != Some(claim.claimed_at)
                {
                    return Err(ReactError::Other(
                        "notification claim is no longer current".into(),
                    ));
                }
                let start = original_effect(&current, claim)?;
                inbox
                    .transition_in_transaction(tx, claim, start, now)
                    .map_err(|error| ReactError::Other(error.to_string()))?;
                Ok(())
            })
            .map_err(store_error)
    }
}

fn store_error(error: impl std::fmt::Display) -> StoreError {
    StoreError::InvalidPlan(format!("Weixin notification delivery: {error}"))
}

pub(crate) fn notification_id(
    run_id: &str,
    target: &WeixinDeliveryTarget,
) -> Result<String, StoreError> {
    let canonical = serde_json::to_vec(&(1_u8, run_id, target, "completed"))?;
    let prefix = if let Some(route) = &target.source_im {
        route.channel.id()
    } else if target.wecom.is_some() {
        "wecom"
    } else {
        "weixin-cron"
    };
    Ok(format!("{prefix}-{:x}", Sha256::digest(canonical)))
}

/// Read-only recovery accounting. Pending entries remain backed by current
/// frozen admission and delivery records, including when a new SQL phase fails.
#[derive(Debug, Default)]
pub struct WeixinNotificationRecoveryReport {
    pub scanned: usize,
    pub recovered: usize,
    pub settled: usize,
    pub pending: Vec<String>,
}

impl WeixinNotificationRecoveryReport {
    #[cfg(feature = "channels")]
    pub(crate) fn merge(&mut self, other: Self) {
        self.scanned = self.scanned.saturating_add(other.scanned);
        self.recovered = self.recovered.saturating_add(other.recovered);
        self.settled = self.settled.saturating_add(other.settled);
        self.pending.extend(other.pending);
    }
}

#[cfg(feature = "channels")]
struct WeixinRecoveryWorkspaceReceipt {
    _lifetime: crate::workspace::runtime::WorkspaceIoLease,
}

#[cfg(feature = "channels")]
impl super::store::RunDriverExecutionReceipt for WeixinRecoveryWorkspaceReceipt {
    fn release(self: Box<Self>) -> BoxFuture<'static, ()> {
        Box::pin(async move {
            drop(self);
        })
    }
}

impl TaskRuntimeStore {
    /// Read only the original admission. Missing historical bindings remain
    /// None; callers must never fill them from today's GUI configuration.
    pub fn frozen_weixin_notification(
        &self,
        run_id: &str,
    ) -> Result<Option<WeixinDeliveryTarget>, StoreError> {
        let admission = self.shadow.frozen_weixin_admission(run_id)?;
        if let Some(admission) = admission.as_ref() {
            admission.validate(run_id)?;
        }
        Ok(admission.and_then(|admission| admission.notification))
    }

    /// Original durable occurrence identity lives beside its frozen target in
    /// the current admission row. Trimming display history cannot remove it.
    pub fn frozen_weixin_occurrence(
        &self,
        run_id: &str,
    ) -> Result<Option<OccurrenceIdentity>, StoreError> {
        let Some(admission) = self.shadow.frozen_weixin_admission(run_id)? else {
            return Ok(None);
        };
        admission.validate(run_id)?;
        if admission.notification.is_none() {
            return Ok(None);
        }
        Ok(admission.occurrence)
    }

    /// Reconcile the original completed-run obligations independently of
    /// scheduler occurrence completion. A SQL refusal before enqueue, claim
    /// or EffectStarted leaves the same current admission as durable debt.
    /// This path never launches an Agent or changes a completed run's status.
    #[cfg(feature = "channels")]
    pub async fn recover_weixin_notifications(
        self: &Arc<Self>,
        sender: Arc<dyn WeixinCronDelivery>,
        cancel: &echo_agent::agent::CancellationToken,
    ) -> WeixinNotificationRecoveryReport {
        self.recover_weixin_notifications_with_workspace(sender, cancel, None)
            .await
    }

    #[cfg(feature = "channels")]
    pub(crate) async fn recover_weixin_notifications_with_workspace(
        self: &Arc<Self>,
        sender: Arc<dyn WeixinCronDelivery>,
        cancel: &echo_agent::agent::CancellationToken,
        workspace_lifetime: Option<crate::workspace::runtime::WorkspaceIoLease>,
    ) -> WeixinNotificationRecoveryReport {
        let mut report = WeixinNotificationRecoveryReport::default();
        let runs = match super::TaskRuntimeOperation::new(self.clone())
            .run_store(
                "list original terminal Weixin notification obligations",
                |store| match store.shadow.unsettled_weixin_notification_runs()? {
                    Some(runs) => Ok(runs),
                    None => store.list_runs_in(&[TaskRunStatus::Completed, TaskRunStatus::Failed]),
                },
            )
            .await
        {
            Ok(runs) => runs,
            Err(error) => {
                report.pending.push(error.to_string());
                return report;
            }
        };
        for run in runs {
            if cancel.is_cancelled() {
                report.pending.push(
                    "original notification recovery cancelled; durable admissions remain pending"
                        .to_string(),
                );
                break;
            }
            let current_run_id = run.run_id.clone();
            let current = super::TaskRuntimeOperation::new(self.clone())
                .run_store(
                    "read frozen Weixin notification recovery state",
                    move |store| {
                        let Some(target) = store.frozen_weixin_notification(&current_run_id)?
                        else {
                            return Ok(None);
                        };
                        let identity = store.frozen_weixin_occurrence(&current_run_id)?;
                        let status = store.weixin_notification_status(&current_run_id)?;
                        // 05e: 终态结算同事务写下的显式通知义务资格。
                        let result_notice =
                            store.result_notice_obligation(&current_run_id)?.is_some();
                        Ok(Some((
                            identity,
                            status,
                            store.active_workspace_id(),
                            target.workspace_id,
                            result_notice,
                        )))
                    },
                )
                .await;
            let (identity, status, workspace_id, target_workspace, result_notice) = match current {
                Ok(Some(binding)) => binding,
                Ok(None) => continue,
                Err(error) => {
                    report.pending.push(format!("{}: {error}", run.run_id));
                    continue;
                }
            };
            report.scanned = report.scanned.saturating_add(1);
            // 05e: a failed run is eligible when its terminal settlement wrote
            // the explicit result_notice_v1 obligation, or when a delivery row
            // was already admitted for it (the SQL inventory applies the same
            // rule). Legacy failures without either are never backfilled.
            // Completed runs keep their original "enqueue on recovery"
            // obligation (plus the explicit result_notice_v1 row).
            if run.status == TaskRunStatus::Failed && status.is_none() && !result_notice {
                continue;
            }
            if target_workspace != workspace_id || target_workspace != run.workspace_id {
                report.pending.push(format!(
                    "{}: original notification workspace does not match this physical store",
                    run.run_id
                ));
                continue;
            }
            if status.is_some_and(|receipt| receipt.terminal) {
                report.settled = report.settled.saturating_add(1);
                continue;
            }
            let admission_run_id = run.run_id.clone();
            let admission_workspace = target_workspace;
            let original_id = run.run_id.clone();
            let admission_cancel = cancel.child_token();
            let registration = match super::TaskRuntimeOperation::new(self.clone())
                .run_store("admit original Weixin recovery owner", move |store| {
                    let admission =
                        store.reserve_run_driver_admission(admission_run_id, admission_cancel)?;
                    let generation = store.lease_active_workspace_generation()?;
                    if store.active_workspace_id() != admission_workspace {
                        return Err(store_error(
                            "original workspace changed before generation admission",
                        ));
                    }
                    store.register_observed_run_driver::<Result<(), String>>(admission, generation)
                })
                .await
            {
                Ok(registration) => registration,
                Err(error) => {
                    report.pending.push(format!("{}: {error}", run.run_id));
                    continue;
                }
            };
            let original = self.clone();
            let original_sender = sender.clone();
            let original_workspace = workspace_lifetime.clone();
            let waiter = registration.start(move |mut receipt_owner| async move {
                if let Some(lifetime) = original_workspace {
                    receipt_owner.retain(WeixinRecoveryWorkspaceReceipt {
                        _lifetime: lifetime,
                    })?;
                }
                // Return delivery refusal as data. The original run-driver
                // owner still joins the physical producer, but its terminal
                // settlement observes Completed and cannot fail the prompt.
                Ok::<_, super::store::RunDriverFailure>(
                    original
                        .deliver_frozen_completion(original_id, identity, original_sender.as_ref())
                        .await
                        .map_err(|error| error.to_string()),
                )
            });
            match waiter.await {
                Ok(Ok(Ok(()))) => report.recovered = report.recovered.saturating_add(1),
                Ok(Ok(Err(error))) => report.pending.push(format!("{}: {error}", run.run_id)),
                Ok(Err(error)) => report.pending.push(format!("{}: {error}", run.run_id)),
                Err(error) => report.pending.push(format!(
                    "{}: original recovery owner did not settle: {error}",
                    run.run_id
                )),
            }
        }
        report
    }

    /// 仅从已结算轻量Run的原批准结果读取完整输出。底层当前RunTurn记录
    /// 校验原run/turn、typed Native/Receipt来源、内容SHA/FK；不回扫历史、
    /// 不采纳普通Todo文字，也不从其它调用的结果猜完成证明。
    pub fn weixin_completed_output(&self, run_id: &str) -> Result<String, StoreError> {
        let run = self
            .get_run(run_id)?
            .ok_or_else(|| StoreError::RunNotFound(run_id.to_owned()))?;
        if run.status != TaskRunStatus::Completed {
            return Err(store_error("notification requires a completed TaskRun"));
        }
        let result = self
            .direct_run_result(run_id)?
            .ok_or_else(|| store_error("completed TaskRun has no durable original result"))?;
        if result.run_id != run.run_id || result.status != super::types::RunTurnStatus::Ended {
            return Err(store_error(
                "result is not the original successful RunTurn terminal",
            ));
        }
        let answer = result
            .final_answer
            .as_ref()
            .ok_or_else(|| store_error("completed TaskRun has no original final answer"))?;
        Ok(serde_json::to_string_pretty(&serde_json::json!({
            "run_id": run.run_id,
            "direct_result": {"turn_id":result.turn_id, "final_message_id":result.final_message_id, "full_output":answer},
        }))?)
    }

    /// Build the user-facing result for a failed scheduled run.
    ///
    /// Only the original `RunFailed` fact is used. The error is bounded and
    /// sanitized before it enters the durable delivery payload; the run status
    /// remains the execution fact and delivery remains a separate receipt.
    pub fn weixin_failure_output(&self, run_id: &str) -> Result<String, StoreError> {
        let run = self
            .get_run(run_id)?
            .ok_or_else(|| StoreError::RunNotFound(run_id.to_owned()))?;
        if run.status != TaskRunStatus::Failed {
            return Err(store_error(
                "notification failure requires a failed TaskRun",
            ));
        }
        let error = self
            .list_events(run_id, 0)?
            .into_iter()
            .rev()
            .find(|event| event.event_type == super::types::RuntimeEventKind::RunFailed)
            .and_then(|event| {
                event
                    .payload
                    .get("error")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| "定时任务执行失败，但未保存具体错误。".to_string());
        let sanitized = echo_agent::utils::retention::ContentRetentionPolicy {
            max_string_chars: 4_000,
            ..Default::default()
        }
        .sanitize_text(&error);
        let bounded: String = sanitized.chars().take(4_000).collect();
        Ok(format!(
            "定时任务执行失败（运行 {}）：\n{}",
            run.run_id, bounded
        ))
    }

    /// Run one delivery operation against the frozen destination's inbox.
    ///
    /// The inbox is resolved from the destination the run froze at admission, so
    /// the operation can never address another account, peer or conversation.
    /// The run lock keeps admission, claim and settlement of one run ordered;
    /// the store itself remains conditional per exact attempt, so a late fact is
    /// rejected there as well.
    fn with_weixin_inbox<R>(
        &self,
        run_id: &str,
        target: &WeixinDeliveryTarget,
        operation: impl FnOnce(
            &dyn DeliveryStore<WeixinDeliveryTarget, WeixinCompletionPayload>,
        ) -> Result<R, StoreError>,
    ) -> Result<R, StoreError> {
        self.with_weixin_delivery_lock(run_id, || operation(self.weixin_inbox(target)?.as_ref()))
    }

    /// Inbox of one frozen destination, from the injected provider.
    ///
    /// A host that does not inject one (the surviving file-authority fallback)
    /// gets a delivery database derived from its own task root, created once on
    /// first use. The production workspace host always injects the workspace
    /// database, so this fallback never runs there.
    pub(crate) fn weixin_inbox(
        &self,
        target: &WeixinDeliveryTarget,
    ) -> Result<Arc<dyn DeliveryStore<WeixinDeliveryTarget, WeixinCompletionPayload>>, StoreError>
    {
        target.validate().map_err(store_error)?;
        Ok(self.weixin_inboxes()?.inbox(target))
    }

    fn weixin_inboxes(&self) -> Result<Arc<dyn WeixinDeliveryInboxes>, StoreError> {
        if let Some(inboxes) = self
            .weixin_delivery_inboxes
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
        {
            return Ok(inboxes);
        }
        let mut guard = self
            .weixin_delivery_inboxes
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(existing) = guard.as_ref() {
            return Ok(existing.clone());
        }
        let created: Arc<dyn WeixinDeliveryInboxes> = Arc::new(SqliteWeixinDeliveryInboxes::new(
            self.fallback_delivery_database()?,
            self.active_workspace_id(),
        )?);
        *guard = Some(created.clone());
        Ok(created)
    }

    /// Delivery database of a host that has no workspace business database.
    ///
    /// The file authority keeps no business database of its own, so its delivery
    /// rows live in one SQLite file beside the task root instead of a second
    /// journal. This is the fallback for tests and embedding hosts only: the
    /// production workspace opens the notification inbox on the shared workspace
    /// database, where the delivery rows commit next to the TaskRun rows.
    fn fallback_delivery_database(&self) -> Result<SqliteDatabase, StoreError> {
        let root = self.shadow.root();
        std::fs::create_dir_all(&root).map_err(|error| {
            store_error(format!(
                "create delivery directory {}: {error}",
                root.display()
            ))
        })?;
        SqliteDatabase::open_workspace(
            root.join("delivery.sqlite"),
            "echo-delivery-fallback",
            &self.active_workspace_id(),
        )
        .map_err(|error| store_error(format!("open delivery database: {error}")))
    }

    /// Enqueue, claim and durably start at most one original completion effect.
    /// Any existing started effect is reconciled as Unknown, never re-claimed.
    #[cfg(test)]
    pub(crate) fn claim_weixin_completion(
        &self,
        run_id: &str,
        identity: &OccurrenceIdentity,
    ) -> Result<Option<DeliveryClaim<WeixinDeliveryTarget, WeixinCompletionPayload>>, StoreError>
    {
        self.claim_frozen_completion(run_id, Some(identity))
    }

    #[cfg(test)]
    fn claim_frozen_completion(
        &self,
        run_id: &str,
        identity: Option<&OccurrenceIdentity>,
    ) -> Result<Option<DeliveryClaim<WeixinDeliveryTarget, WeixinCompletionPayload>>, StoreError>
    {
        let Some(record) = self.prepare_frozen_completion(run_id, identity)? else {
            return Ok(None);
        };
        self.claim_notification_record(&record, true)
    }

    // 先独立接纳当前消息。即使队首忙或调用方退出，失败通知也留有原来的恢复依据。
    #[cfg(any(test, feature = "channels"))]
    fn prepare_frozen_completion(
        &self,
        run_id: &str,
        identity: Option<&OccurrenceIdentity>,
    ) -> Result<Option<WeixinNotificationRecord>, StoreError> {
        let run = self
            .get_run(run_id)?
            .ok_or_else(|| StoreError::RunNotFound(run_id.to_string()))?;
        if !matches!(run.status, TaskRunStatus::Completed | TaskRunStatus::Failed) {
            // A failed notification can only be admitted after the execution
            // owner finalized the run. Non-terminal runs have no result to send.
            return Ok(None);
        }
        // 资格只限制首次登记。旧版本已经接纳的原投递也要校验、恢复或结算未知。
        let may_enqueue =
            run.status != TaskRunStatus::Failed || self.result_notice_obligation(run_id)?.is_some();
        let Some(target) = self.frozen_weixin_notification(run_id)? else {
            return Ok(None);
        };
        match identity {
            Some(identity) if identity.run_id() == run_id => {
                target.validate_for_occurrence(identity)?
            }
            Some(_) => {
                return Err(store_error(
                    "notification belongs to a different occurrence",
                ));
            }
            None if target
                .wecom
                .as_ref()
                .and_then(|r| r.background_run.as_deref())
                == Some(run_id)
                && run.conversation_id.starts_with("background:")
                && target.workspace_id == run.workspace_id => {}
            None => return Err(store_error("missing original notification identity")),
        }
        let message_id = notification_id(run_id, &target)?;
        target.validate().map_err(store_error)?;
        self.with_weixin_delivery_lock(run_id, || {
            let inboxes = self.weixin_inboxes()?;
            let inbox = inboxes.inbox(&target);
            let now = chrono::Utc::now();
            let occurrence_id = identity.map_or(run_id, |id| id.occurrence_id.as_str());
            let record = if let Some(record) = inbox.record(&message_id).map_err(store_error)? {
                if record.terminal {
                    return Ok(None);
                }
                record
            } else {
                if !may_enqueue {
                    return Ok(None);
                }
                let text = match run.status {
                    TaskRunStatus::Completed => self.weixin_completed_output(run_id)?,
                    TaskRunStatus::Failed => self.weixin_failure_output(run_id)?,
                    _ => {
                        return Err(store_error(
                            "notification requires a completed or failed TaskRun",
                        ));
                    }
                };
                let payload = WeixinCompletionPayload {
                    run_id: run_id.to_string(),
                    occurrence_id: occurrence_id.to_owned(),
                    text,
                };
                // Idempotent per notification identity: a retained record is
                // reported as a duplicate instead of being overwritten.
                inbox
                    .enqueue(
                        DeliveryEnvelope::new(message_id.clone(), target.clone(), payload),
                        now,
                    )
                    .map_err(store_error)?
                    .record
            };
            if record.message_id != message_id
                || record.route != target
                || record.payload.run_id != run_id
                || record.payload.occurrence_id != occurrence_id
            {
                return Err(store_error(
                    "notification payload does not belong to the original run",
                ));
            }
            Ok(Some(record))
        })
    }

    #[cfg(any(test, feature = "channels"))]
    fn claim_notification_record(
        &self,
        record: &WeixinNotificationRecord,
        own_message: bool,
    ) -> Result<Option<DeliveryClaim<WeixinDeliveryTarget, WeixinCompletionPayload>>, StoreError>
    {
        use echo_agent::delivery::DeliveryPhase;
        let run_id = &record.payload.run_id;
        let run = self
            .get_run(run_id)?
            .ok_or_else(|| StoreError::RunNotFound(run_id.clone()))?;
        let frozen = self.frozen_weixin_notification(run_id)?;
        let occurrence = self.frozen_weixin_occurrence(run_id)?;
        if !matches!(run.status, TaskRunStatus::Completed | TaskRunStatus::Failed)
            || frozen.as_ref() != Some(&record.route)
            || run.workspace_id != record.route.workspace_id
            || run.workspace_id != self.active_workspace_id()
            || record.message_id != notification_id(run_id, &record.route)?
            || record.payload.occurrence_id
                != occurrence
                    .as_ref()
                    .map_or(run_id.as_str(), |id| id.occurrence_id.as_str())
            || (occurrence.is_none() && !run.conversation_id.starts_with("background:"))
        {
            return Err(store_error("original notification owner changed"));
        }
        if record.terminal {
            return Ok(None);
        }
        // 通用 DeliveryStore 的 retryable settlement 也能进入 Deferred 并清除
        // effect_started_at。已结算的效果不能借队首推进重新获得发送资格。
        if record.outcome.is_some() || record.turn_settled_at.is_some() {
            return Err(store_error("notification attempt already has a result"));
        }
        // 同目标的前一调用可能在领取提交后、开始提交前退出。持有目标锁的后继
        // 只能重新领取已证实未开始的记录。原尝试若迟到，开始事务会拒绝旧身份。
        if record.phase == DeliveryPhase::Claimed && !is_unstarted_claim(record) {
            return Err(store_error("incomplete notification claim"));
        }
        if !own_message
            && (!matches!(
                record.phase,
                DeliveryPhase::Persisted | DeliveryPhase::Deferred | DeliveryPhase::Claimed
            ) || record.effect_started_at.is_some())
        {
            return Err(store_error("notification head requires its original owner"));
        }
        self.with_weixin_delivery_lock(run_id, || {
            let inboxes = self.weixin_inboxes()?;
            let now = chrono::Utc::now();
            if record.effect_started_at.is_some() {
                let claim = claim_from_record(record)?;
                inboxes.inbox(&record.route).transition(
                    &claim,
                    DeliveryTransition::settled(DeliverySettlement::terminal(
                        record.turn_id.clone(), DeliveryOutcome::OutcomeUnknown, None,
                        Some("original Weixin effect started without durable terminal receipt; replay refused".into()),
                        None,
                    )),
                    now,
                ).map_err(store_error)?;
                return Ok(None);
            }
            inboxes.claim_original(record, now)
        })
    }

    /// Current notification record of this run's frozen destination.
    pub fn weixin_notification_status(
        &self,
        run_id: &str,
    ) -> Result<Option<WeixinNotificationRecord>, StoreError> {
        let Some(target) = self.frozen_weixin_notification(run_id)? else {
            return Ok(None);
        };
        let message_id = notification_id(run_id, &target)?;
        self.with_weixin_inbox(run_id, &target, |inbox| {
            inbox.record(&message_id).map_err(store_error)
        })
    }

    #[cfg(feature = "channels")]
    fn settle_weixin_completion(
        &self,
        run_id: &str,
        claim: &DeliveryClaim<WeixinDeliveryTarget, WeixinCompletionPayload>,
        outcome: Result<AttemptResult, String>,
    ) -> Result<(), StoreError> {
        if let Ok(AttemptResult::Receipt(receipt)) = &outcome
            && !receipt.matches_claim(claim)
        {
            return Err(store_error(
                "notification receipt does not belong to the original attempt",
            ));
        }
        let (outcome, reason, reply) = match outcome {
            Ok(AttemptResult::Busy) => {
                // 只有原发送者在取得许可之前拒绝，才能撤回本 attempt 的 started。
                let now = chrono::Utc::now();
                return self.with_weixin_inbox(run_id, &claim.route, |inbox| {
                    inbox
                        .transition(
                            claim,
                            DeliveryTransition::deferred("渠道正在切换，原通知尚未发送", now),
                            now,
                        )
                        .map_err(store_error)?;
                    Ok(())
                });
            }
            Ok(AttemptResult::Receipt(receipt)) => {
                let plan = receipt.evidence.settlement();
                (plan.outcome, plan.reason, plan.reply_message_id)
            }
            // EffectStarted records the durable permission boundary, not
            // proof that the HTTP producer accepted a request. The send
            // contract can still authoritatively refuse local admission.
            Err(reason) => (
                DeliveryOutcome::Failed,
                Some(format!("(local not sent) {reason}")),
                None,
            ),
        };
        self.with_weixin_inbox(run_id, &claim.route, |inbox| {
            inbox
                .transition(
                    claim,
                    DeliveryTransition::settled(DeliverySettlement::terminal(
                        Some(format!("weixin:{}", claim.message_id)),
                        outcome,
                        None,
                        reason,
                        reply,
                    )),
                    chrono::Utc::now(),
                )
                .map_err(store_error)?;
            Ok(())
        })
    }

    /// A notification failure is reported independently and cannot turn a
    /// completed TaskRun into Failed or cause its prompt to execute again.
    #[cfg(feature = "channels")]
    pub async fn deliver_weixin_completion(
        self: &Arc<Self>,
        identity: &OccurrenceIdentity,
        sender: &dyn WeixinCronDelivery,
    ) -> Result<(), StoreError> {
        self.deliver_frozen_completion(identity.run_id(), Some(identity.clone()), sender)
            .await
    }

    #[cfg(feature = "channels")]
    pub(crate) async fn deliver_frozen_completion(
        self: &Arc<Self>,
        run_id: String,
        original_identity: Option<OccurrenceIdentity>,
        sender: &dyn WeixinCronDelivery,
    ) -> Result<(), StoreError> {
        let Some((target, requested_id, lane)) = super::TaskRuntimeOperation::new(self.clone())
            .run_store("enqueue original notification", move |store| {
                let Some(record) =
                    store.prepare_frozen_completion(&run_id, original_identity.as_ref())?
                else {
                    return Ok(None);
                };
                let lane = store.weixin_inboxes()?.delivery_lane(&record.route);
                Ok(Some((record.route, record.message_id, lane)))
            })
            .await?
        else {
            return Ok(());
        };

        // 仅在当前库的同一目标内串行。其他目标、配置写者和 SQL 都不等待此锁。
        let ordered = lane.is_some();
        let _owner = if let Some(lane) = lane {
            Some(lane.lock_owned().await)
        } else {
            None
        };
        let ids = {
            let route = target.clone();
            let id = requested_id.clone();
            super::TaskRuntimeOperation::new(self.clone())
                .run_store("read original notification frontier", move |store| {
                    let inbox = store.weixin_inbox(&route)?;
                    let current = inbox
                        .record(&id)
                        .map_err(store_error)?
                        .ok_or_else(|| store_error("missing original notification"))?;
                    if current.terminal {
                        return Ok(Vec::new());
                    }
                    if !ordered || current.effect_started_at.is_some() {
                        return Ok(vec![id]);
                    }
                    // 只观察本次接纳所在的已有前缀。后续新增消息由自己的调用推进。
                    let mut ids = Vec::new();
                    for entry in inbox.pending().map_err(store_error)? {
                        if entry.route != route {
                            return Err(store_error("another route in notification frontier"));
                        }
                        let reached = entry.message_id == id;
                        ids.push(entry.message_id);
                        if reached {
                            return Ok(ids);
                        }
                    }
                    Err(store_error("original notification is not pending"))
                })
                .await?
        };

        for id in ids {
            let own_message = id == requested_id;
            let mut waited = false;
            loop {
                let route = target.clone();
                let message_id = id.clone();
                let claim = super::TaskRuntimeOperation::new(self.clone())
                    .run_store("claim original notification head", move |store| {
                        let record = store
                            .weixin_inbox(&route)?
                            .record(&message_id)
                            .map_err(store_error)?
                            .ok_or_else(|| store_error("notification head disappeared"))?;
                        if record.message_id != message_id || record.route != route {
                            return Err(store_error("notification head changed"));
                        }
                        let claim = store.claim_notification_record(&record, own_message)?;
                        if claim.is_none() && !record.terminal && record.effect_started_at.is_none()
                        {
                            return Err(store_error("original notification is still pending"));
                        }
                        Ok(claim)
                    })
                    .await?;
                let Some(claim) = claim else { break };
                let outcome = sender.send_attempt(&claim).await;
                let busy = matches!(outcome, Ok(AttemptResult::Busy));
                super::TaskRuntimeOperation::new(self.clone())
                    .run_store("settle original notification head", move |store| {
                        store.settle_weixin_completion(&claim.payload.run_id, &claim, outcome)
                    })
                    .await?;
                if !busy {
                    break;
                }
                // 只在确认未发且 Deferred 已写入后等一次原控制操作。取新 attempt 时
                // 再走原库身份、原队首、原账号与代次校验。观察错误和未知绝不重试。
                if waited || !sender.wait_after_busy(&target).await {
                    return Err(store_error("原渠道正在切换，通知已保留待处理"));
                }
                waited = true;
            }
        }
        Ok(())
    }
}

#[cfg(any(test, feature = "channels"))]
fn claim_from_record(
    record: &WeixinNotificationRecord,
) -> Result<DeliveryClaim<WeixinDeliveryTarget, WeixinCompletionPayload>, StoreError> {
    Ok(DeliveryClaim {
        message_id: record.message_id.clone(),
        route: record.route.clone(),
        payload: record.payload.clone(),
        attempt_id: record
            .attempt_id
            .clone()
            .ok_or_else(|| store_error("started notification has no attempt identity"))?,
        attempt: record.attempt,
        claimed_at: record
            .claimed_at
            .ok_or_else(|| store_error("started notification has no original claim time"))?,
    })
}

#[cfg(all(test, feature = "channels"))]
pub(crate) use tests::completed_notification_pair;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tasks::task_runtime::{
        AttendedMode, DomainProfile, OccurrenceRunRequest, TaskRunExecutionProfile,
    };
    use chrono::Utc;
    use echo_agent::sqlite::{DatabaseKind, SqliteDatabase};

    /// Delivery authority of a test host: the real SQLite delivery rows.
    ///
    /// The TaskRun keeps its own backend (file or rows) in these cases; the
    /// notification inbox is injected explicitly, which is exactly the seam a
    /// file-authority host uses in production.
    const DELIVERY_SCOPE: &str = "test";

    fn memory_inbox_database() -> Result<SqliteDatabase, Box<dyn std::error::Error>> {
        Ok(SqliteDatabase::open_in_memory(
            DatabaseKind::Workspace,
            "weixin-delivery-tests",
            Some(DELIVERY_SCOPE),
        )?)
    }

    fn file_inbox_database(
        path: &std::path::Path,
    ) -> Result<SqliteDatabase, Box<dyn std::error::Error>> {
        Ok(SqliteDatabase::open_workspace(
            path,
            "weixin-delivery-generation",
            DELIVERY_SCOPE,
        )?)
    }

    fn with_inboxes(
        store: TaskRuntimeStore,
        database: SqliteDatabase,
    ) -> Result<Arc<TaskRuntimeStore>, Box<dyn std::error::Error>> {
        Ok(Arc::new(store.with_weixin_delivery_inboxes(Arc::new(
            SqliteWeixinDeliveryInboxes::new(database, DELIVERY_SCOPE)?,
        ))))
    }

    fn memory_store() -> Result<Arc<TaskRuntimeStore>, Box<dyn std::error::Error>> {
        with_inboxes(task_runtime_store()?, memory_inbox_database()?)
    }

    fn task_runtime_store() -> anyhow::Result<TaskRuntimeStore> {
        // 原 occurrence/target/inbox 都属于 test；其 Run owner 必须使用同一 scope。
        let database = SqliteDatabase::open_in_memory_core(
            DatabaseKind::Workspace,
            "weixin-task-runtime-tests",
            Some(DELIVERY_SCOPE),
        )?;
        TaskRuntimeStore::open_for_workspace_sqlite(database, DELIVERY_SCOPE)
    }

    #[cfg(feature = "channels")]
    pub(crate) fn completed_notification_pair(
        target: &WeixinDeliveryTarget,
    ) -> anyhow::Result<(Arc<TaskRuntimeStore>, [OccurrenceIdentity; 2])> {
        let store = Arc::new(task_runtime_store()?);
        let complete = |label: &str| -> anyhow::Result<OccurrenceIdentity> {
            let mut req = request();
            req.identity.occurrence_id = format!("slot-{label}");
            req.conversation_id = format!("cron-{label}");
            let id = req.run_id();
            store.get_or_create_occurrence_run_with_weixin(&req, Some(target))?;
            store.transition_run(&id, TaskRunStatus::Running)?;
            complete_with_original_output(&store, &id, label)
                .map_err(|error| anyhow::anyhow!("{error}"))?;
            Ok(req.identity)
        };
        let pair = [complete("A1")?, complete("A2")?];
        Ok((store, pair))
    }

    fn request() -> OccurrenceRunRequest {
        OccurrenceRunRequest {
            identity: OccurrenceIdentity {
                workspace_id: "test".to_string(),
                occurrence_id: "scheduled:one".to_string(),
                scheduler_task_id: "cron-one".to_string(),
                scheduled_at: Utc::now(),
            },
            conversation_id: "cron-one-conversation".to_string(),
            root_message_id: String::new(),
            domain_profile: DomainProfile::General,
            goal: "deliver a real result".to_string(),
            route: "cron".to_string(),
            attended_mode: AttendedMode::Unattended,
            execution_profile: TaskRunExecutionProfile::long_running(),
        }
    }

    fn target() -> WeixinDeliveryTarget {
        WeixinDeliveryTarget {
            source_im: None,
            wecom: None,
            account_id: "original-account".to_string(),
            credential_generation: "generation-uuid".to_string(),
            peer_id: "original-peer".to_string(),
            context_ref: "opaque-original-context-reference".to_string(),
            workspace_id: "test".to_string(),
            channel_conversation: "original-conversation".to_string(),
            definition_id: "original-definition".to_string(),
        }
    }

    #[cfg(feature = "channels")]
    #[test]
    fn wecom_scheduled_and_background_receipts_survive_restart()
    -> Result<(), Box<dyn std::error::Error>> {
        for background in [false, true] {
            let dir = tempfile::tempdir()?;
            let path = dir.path().join("client.db");
            let open = || -> Result<Arc<TaskRuntimeStore>, Box<dyn std::error::Error>> {
                let db = SqliteDatabase::open_workspace_core(&path, "wecom-test", "test")?;
                Ok(Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
                    db, "test",
                )?))
            };
            let req = request();
            let run = if background {
                "background-run".to_string()
            } else {
                req.run_id()
            };
            let mut dest = target();
            dest.wecom = Some(WecomRoute {
                group: false,
                background_run: background.then(|| run.clone()),
            });
            dest.context_ref.clear();
            if background {
                dest.definition_id = run.clone();
            }
            let occurrence = (!background).then_some(&req.identity);
            {
                let store = open()?;
                store.create_run_with_profile_and_notification_result(
                    &run,
                    "test",
                    if background {
                        "background:ipc:test"
                    } else {
                        &req.conversation_id
                    },
                    "",
                    DomainProfile::General,
                    &req.goal,
                    &req.route,
                    AttendedMode::Unattended,
                    TaskRunExecutionProfile::long_running(),
                    Some(&dest),
                    occurrence,
                )?;
                store.transition_run(&run, TaskRunStatus::Running)?;
                complete_with_original_output(&store, &run, "企微原始答复")?;
                let claim = store
                    .claim_frozen_completion(&run, occurrence)?
                    .ok_or("missing claim")?;
                assert!(claim.payload.text.contains("企微原始答复"));
                if !background {
                    store.settle_weixin_completion(
                        &run,
                        &claim,
                        Ok(AttemptResult::Receipt(AttemptReceipt::for_claim(
                            &claim,
                            SendEvidence::from_wecom(
                                echo_agent::channels::wecom::SendResult::Accepted,
                            ),
                        ))),
                    )?;
                }
            }
            let store = open()?;
            assert_eq!(store.frozen_weixin_notification(&run)?, Some(dest));
            assert!(store.claim_frozen_completion(&run, occurrence)?.is_none());
            let status = store
                .weixin_notification_status(&run)?
                .ok_or("missing status")?;
            assert_eq!(
                status.outcome,
                Some(if background {
                    DeliveryOutcome::OutcomeUnknown
                } else {
                    DeliveryOutcome::Completed
                })
            );
            assert_eq!(
                store.get_run(&run)?.ok_or("missing run")?.status,
                TaskRunStatus::Completed
            );
        }
        Ok(())
    }

    #[test]
    fn sql_notification_admission_and_unknown_attempt_survive_event_history_removal()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("state.sqlite");
        let request = request();
        let original = target();
        let run_id = request.run_id();
        {
            let database =
                SqliteDatabase::open_workspace_core(&path, "current-admission-test", "test")?;
            let store = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
                database.clone(),
                "test",
            )?);
            enqueue_completed_fixture(&store, &request)?;
            let claim = store.claim_weixin_completion(&run_id, &request.identity)?;
            assert!(
                claim.is_some(),
                "real unstarted attempt should be admitted once"
            );
            assert_eq!(
                store
                    .weixin_notification_status(&run_id)?
                    .map(|record| record.phase),
                Some(echo_agent::delivery::DeliveryPhase::EffectStarted)
            );
            database.transaction_blocking(None, |transaction| {
                transaction
                    .execute(
                        "DELETE FROM echo_agent_task_record WHERE record_kind='event'",
                        [],
                    )
                    .map(|_| ())
                    .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))
            })?;
            assert!(store.list_events(&run_id, 0)?.is_empty());
        }
        let database =
            SqliteDatabase::open_workspace_core(&path, "current-admission-test", "test")?;
        let store = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
            database, "test",
        )?);
        assert_eq!(store.frozen_weixin_notification(&run_id)?, Some(original));
        assert_eq!(
            store.frozen_weixin_occurrence(&run_id)?,
            Some(request.identity.clone())
        );
        assert!(
            store
                .claim_weixin_completion(&run_id, &request.identity)?
                .is_none(),
            "a started external effect must never be admitted for another send"
        );
        let record = store
            .weixin_notification_status(&run_id)?
            .ok_or("unknown receipt missing")?;
        assert!(record.terminal);
        assert_eq!(
            record.outcome,
            Some(echo_agent::delivery::DeliveryOutcome::OutcomeUnknown)
        );
        assert_eq!(
            store.get_run(&run_id)?.map(|run| run.status),
            Some(TaskRunStatus::Completed)
        );
        assert!(
            store.list_events(&run_id, 0)?.is_empty(),
            "recovery may not invent or replay removed display events"
        );
        Ok(())
    }

    #[test]
    fn pending_sql_notification_inventory_ignores_unrelated_completed_payloads()
    -> Result<(), Box<dyn std::error::Error>> {
        let database = SqliteDatabase::open_in_memory_core(
            DatabaseKind::Workspace,
            "pending-notification-inventory",
            Some("test"),
        )?;
        let store = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
            database.clone(),
            "test",
        )?);
        let request = request();
        let expected_run_id = request.run_id();
        enqueue_completed_fixture(&store, &request)?;
        store.create_run(
            "unrelated-completed",
            "test",
            "other-conversation",
            "other-root",
            DomainProfile::General,
            "unrelated completed history",
            "task",
            AttendedMode::Attended,
        )?;
        store.transition_run("unrelated-completed", TaskRunStatus::Running)?;
        complete_with_original_output(&store, "unrelated-completed", "unrelated original answer")?;
        database.transaction_blocking(None, |transaction| {
            let bad = echo_agent::sqlite::put_json(transaction, echo_agent::sqlite::CODEC_JSON, &serde_json::json!({}))?;
            transaction.execute("UPDATE echo_agent_task_run SET payload_content_id=?1 WHERE run_id='unrelated-completed'",[bad])
                .map(|_| ()).map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))
        })?;
        let runs = store
            .shadow
            .unsettled_weixin_notification_runs()?
            .ok_or("SQL current pending inventory missing")?;
        assert_eq!(
            runs.iter()
                .map(|run| run.run_id.as_str())
                .collect::<Vec<_>>(),
            vec![expected_run_id.as_str()]
        );
        // Claim once, then classify the uncertain effect without another send.
        assert!(
            store
                .claim_weixin_completion(&request.run_id(), &request.identity)?
                .is_some()
        );
        assert!(
            store
                .claim_weixin_completion(&request.run_id(), &request.identity)?
                .is_none()
        );
        assert!(
            store
                .shadow
                .unsettled_weixin_notification_runs()?
                .ok_or("SQL inventory missing")?
                .is_empty()
        );
        Ok(())
    }

    #[test]
    fn missing_sql_admission_is_authority_corruption_not_a_history_fallback()
    -> Result<(), Box<dyn std::error::Error>> {
        let database = SqliteDatabase::open_in_memory_core(
            DatabaseKind::Workspace,
            "missing-admission",
            Some("test"),
        )?;
        let store = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
            database.clone(),
            "test",
        )?);
        let request = request();
        store.get_or_create_occurrence_run_with_weixin(&request, Some(&target()))?;
        assert_eq!(store.list_events(&request.run_id(), 0)?.len(), 1);
        database.transaction_blocking(None, |transaction| transaction.execute(
            "DELETE FROM echo_agent_task_record WHERE record_kind='admission' AND run_id=?1", [&request.run_id()],
        ).map(|_| ()).map_err(|error| echo_agent::error::ReactError::Other(error.to_string())))?;
        assert!(store.frozen_weixin_notification(&request.run_id()).is_err());
        assert!(store.frozen_weixin_occurrence(&request.run_id()).is_err());
        assert_eq!(
            store.list_events(&request.run_id(), 0)?.len(),
            1,
            "existing display history cannot mask missing current authority"
        );
        Ok(())
    }

    #[test]
    fn first_admission_freezes_target_and_legacy_none_is_not_backfilled()
    -> Result<(), Box<dyn std::error::Error>> {
        let store = Arc::new(task_runtime_store()?);
        let request = request();
        let original = target();
        let (_, created) =
            store.get_or_create_occurrence_run_with_weixin(&request, Some(&original))?;
        assert!(created);
        let mut changed = original.clone();
        changed.account_id = "replacement-account".to_string();
        changed.credential_generation = "replacement-generation".to_string();
        changed.peer_id = "replacement-peer".to_string();
        let (_, created) =
            store.get_or_create_occurrence_run_with_weixin(&request, Some(&changed))?;
        assert!(!created);
        assert_eq!(
            store.frozen_weixin_notification(&request.run_id())?,
            Some(original)
        );
        assert_eq!(
            store.frozen_weixin_occurrence(&request.run_id())?,
            Some(request.identity.clone())
        );
        let facts = store.list_events(&request.run_id(), 0)?;
        assert_eq!(
            facts.len(),
            1,
            "target and original admission must be one physical fact"
        );
        assert_eq!(
            facts.first().map(|event| event.event_type),
            Some(RuntimeEventKind::RunCreated)
        );

        let mut legacy = request.clone();
        legacy.identity.occurrence_id = "scheduled:legacy".to_string();
        store.get_or_create_occurrence_run(&legacy)?;
        store.get_or_create_occurrence_run_with_weixin(&legacy, Some(&changed))?;
        assert_eq!(store.frozen_weixin_notification(&legacy.run_id())?, None);
        assert_eq!(store.list_events(&legacy.run_id(), 0)?.len(), 1);
        Ok(())
    }

    fn enqueue_completed_fixture(
        store: &Arc<TaskRuntimeStore>,
        request: &OccurrenceRunRequest,
    ) -> Result<(), StoreError> {
        let target = target();
        let run_id = request.run_id();
        store.get_or_create_occurrence_run_with_weixin(request, Some(&target))?;
        store.transition_run(&run_id, TaskRunStatus::Running)?;
        complete_with_original_output(
            store,
            &run_id,
            "中文与 emoji 🌱: durable result fixture, artifact: output/report.md",
        )
        .map_err(|error| store_error(error.to_string()))?;
        let inbox = store.weixin_inbox(&target)?;
        inbox
            .enqueue(
                DeliveryEnvelope::new(
                    notification_id(&run_id, &target)?,
                    target,
                    WeixinCompletionPayload {
                        run_id: run_id.clone(),
                        occurrence_id: request.identity.occurrence_id.clone(),
                        text: "中文与 emoji 🌱: durable result fixture, artifact: output/report.md"
                            .to_string(),
                    },
                ),
                Utc::now(),
            )
            .map_err(store_error)?;
        Ok(())
    }

    #[test]
    fn same_target_wrong_head_rolls_back_before_effect() -> Result<(), Box<dyn std::error::Error>> {
        let store = memory_store()?;
        let first = request();
        let mut second = request();
        second.identity.occurrence_id = "scheduled:two".into();
        second.conversation_id = "cron-two-conversation".into();
        enqueue_completed_fixture(&store, &first)?;
        enqueue_completed_fixture(&store, &second)?;
        let inbox = store.weixin_inbox(&target())?;
        let before = inbox.pending().map_err(store_error)?;
        assert_eq!(before.len(), 2);
        let refusal = store.claim_weixin_completion(&second.run_id(), &second.identity);
        assert!(
            matches!(refusal, Err(StoreError::InvalidPlan(ref reason)) if reason.contains("another frozen delivery"))
        );
        assert_eq!(inbox.pending().map_err(store_error)?, before);
        let claim = store
            .claim_weixin_completion(&first.run_id(), &first.identity)?
            .ok_or("original head no longer available")?;
        assert_eq!(claim.payload.run_id, first.run_id());
        assert_eq!(claim.attempt, 1);
        assert!(
            store
                .weixin_notification_status(&second.run_id())?
                .is_some_and(|r| r.attempt_id.is_none() && r.effect_started_at.is_none())
        );
        Ok(())
    }

    #[cfg(feature = "channels")]
    #[test]
    fn busy_source_defers_only_original_claim_and_lost_receipt_is_not_retried()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::scheduler::notifications::{SourceChannel, SourceRoute};
        use echo_agent::channels::OutboundSendOutcome;
        let root = tempfile::tempdir()?;
        let path = root.path().join("client.db");
        let open = || -> Result<Arc<TaskRuntimeStore>, Box<dyn std::error::Error>> {
            let db = SqliteDatabase::open_workspace_core(&path, "source-attempt", DELIVERY_SCOPE)?;
            Ok(Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
                db,
                DELIVERY_SCOPE,
            )?))
        };
        let request = request();
        let id = request.run_id();
        let mut dest = target();
        let route = SourceRoute {
            channel: SourceChannel::Dingtalk,
            group: false,
        };
        dest.channel_conversation = route.conversation(&dest.account_id, &dest.peer_id);
        dest.source_im = Some(route);
        dest.context_ref.clear();
        let first = {
            let store = open()?;
            store.get_or_create_occurrence_run_with_weixin(&request, Some(&dest))?;
            store.transition_run(&id, TaskRunStatus::Running)?;
            complete_with_original_output(&store, &id, "original result")?;
            let claim = store
                .claim_weixin_completion(&id, &request.identity)?
                .ok_or("missing claim")?;
            store.settle_weixin_completion(&id, &claim, Ok(AttemptResult::Busy))?;
            let pending = store
                .weixin_notification_status(&id)?
                .ok_or("lost pending receipt")?;
            assert_eq!(pending.phase, echo_agent::delivery::DeliveryPhase::Deferred);
            assert!(
                !pending.terminal
                    && pending.effect_started_at.is_none()
                    && pending.outcome.is_none()
            );
            claim
        };
        {
            let store = open()?;
            let next = store
                .claim_weixin_completion(&id, &request.identity)?
                .ok_or("missing deferred delivery")?;
            assert_ne!(first.attempt_id, next.attempt_id);
            assert_eq!(first.message_id, next.message_id);
            assert_eq!(first.payload, next.payload);
            assert_eq!(next.route, dest);
            assert!(
                store
                    .settle_weixin_completion(&id, &first, Ok(AttemptResult::Busy))
                    .is_err()
            );
            store.settle_weixin_completion(
                &id,
                &next,
                Ok(AttemptResult::Receipt(AttemptReceipt::for_claim(
                    &next,
                    SendEvidence::from_source_observed(
                        SourceChannel::Dingtalk,
                        Some(OutboundSendOutcome::Unknown),
                    ),
                ))),
            )?;
        }
        let store = open()?;
        assert!(
            store
                .claim_weixin_completion(&id, &request.identity)?
                .is_none()
        );
        let receipt = store
            .weixin_notification_status(&id)?
            .ok_or("missing unconfirmed receipt")?;
        assert_eq!(receipt.outcome, Some(DeliveryOutcome::OutcomeUnknown));
        assert!(receipt.terminal && receipt.next_attempt_at.is_none());
        assert_eq!(
            store.get_run(&id)?.ok_or("missing original run")?.status,
            TaskRunStatus::Completed
        );
        Ok(())
    }

    #[test]
    fn started_effect_reopens_as_unknown_without_reclaiming_or_reexecuting()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let database_path = directory.path().join("delivery.sqlite");
        let request = request();
        let run_id = request.run_id();
        {
            let store = with_inboxes(
                TaskRuntimeStore::new_in_memory_with_shadow_root(directory.path())?,
                file_inbox_database(&database_path)?,
            )?;
            enqueue_completed_fixture(&store, &request)?;
            let claim = store.claim_weixin_completion(&run_id, &request.identity)?;
            assert!(claim.is_some());
            let record = store
                .weixin_notification_status(&run_id)?
                .ok_or("missing started receipt")?;
            assert!(record.effect_started_at.is_some());
            assert_eq!(record.route, target());
        }
        // A cold process re-reads the delivery rows: the started attempt is
        // unconfirmed, so it is reconciled as Unknown and never re-sent.
        let database = file_inbox_database(&database_path)?;
        let reopened = with_inboxes(
            TaskRuntimeStore::new_in_memory_with_shadow_root(directory.path())?,
            database.clone(),
        )?;
        assert!(
            reopened
                .claim_weixin_completion(&run_id, &request.identity)?
                .is_none()
        );
        let record = reopened
            .weixin_notification_status(&run_id)?
            .ok_or("missing recovery receipt")?;
        assert_eq!(record.outcome, Some(DeliveryOutcome::OutcomeUnknown));
        assert!(record.terminal);
        assert!(
            reopened
                .claim_weixin_completion(&run_id, &request.identity)?
                .is_none()
        );
        assert_eq!(
            reopened.get_run(&run_id)?.ok_or("run missing")?.status,
            TaskRunStatus::Completed
        );
        let original = reopened.list_events(&run_id, 0)?;
        assert_eq!(
            original
                .iter()
                .filter(|event| event.event_type == RuntimeEventKind::RunCreated)
                .count(),
            1
        );
        // Delivery is its own business authority: the run's event stream keeps
        // only its own facts and never multiplexes notification frames.
        assert!(
            !original
                .iter()
                .any(|event| event.event_type == RuntimeEventKind::WeixinDeliveryRecorded),
            "IM delivery must not append frames to the TaskRun journal"
        );
        // The delivery fact is one current row in the business tables, with the
        // exact terminal outcome the recovery rule produced.
        let rows = database.read_blocking(None, |connection| {
            connection
                .query_row("SELECT COUNT(*) FROM echo_agent_delivery", [], |row| {
                    row.get::<_, i64>(0)
                })
                .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))
        })?;
        assert_eq!(rows, 1, "one destination owns exactly one delivery row");
        Ok(())
    }

    #[test]
    fn sqlite_claim_commit_survives_reopen_and_fences_late_starters()
    -> Result<(), Box<dyn std::error::Error>> {
        use echo_agent::delivery::DeliveryPhase;
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("claim-boundary.sqlite");
        let open = || -> Result<SqliteWeixinDeliveryInboxes, Box<dyn std::error::Error>> {
            Ok(SqliteWeixinDeliveryInboxes::new(
                file_inbox_database(&path)?,
                DELIVERY_SCOPE,
            )?)
        };
        let route = target();
        let req = request();
        let id = notification_id(&req.run_id(), &route)?;
        let payload = WeixinCompletionPayload {
            run_id: req.run_id(),
            occurrence_id: req.identity.occurrence_id,
            text: "original result".into(),
        };
        let original = {
            let owner = open()?;
            let record = owner
                .store(&route)
                .enqueue(
                    DeliveryEnvelope::new(id.clone(), route.clone(), payload.clone()),
                    Utc::now(),
                )
                .map_err(store_error)?
                .record;
            // 与生产路径相同的第一段事务。关闭数据库，不发起外部请求。
            owner
                .claim_matching_head(&record, Utc::now())?
                .ok_or("missing original claim")?
        };
        let owner = open()?;
        let inbox = owner.store(&route);
        let read = || -> Result<WeixinNotificationRecord, Box<dyn std::error::Error>> {
            inbox
                .record(&id)
                .map_err(store_error)?
                .ok_or_else(|| "missing original notification".into())
        };
        let claimed = read()?;
        assert_eq!(claimed.phase, DeliveryPhase::Claimed);
        assert_eq!(claim_from_record(&claimed)?, original);
        assert!(claimed.effect_started_at.is_none());

        // 标识看似正确但载荷不同，拒绝开始且保留第一次领取。
        let mut altered = original.clone();
        altered.payload.text = "changed".into();
        assert!(owner.start_claimed_effect(&altered, Utc::now()).is_err());
        assert_eq!(read()?, claimed);

        let recovered = owner
            .claim_matching_head(&claimed, Utc::now())?
            .ok_or("missing replacement claim")?;
        assert_ne!(original.attempt_id, recovered.attempt_id);
        assert_eq!(Some(recovered.attempt), original.attempt.checked_add(1));
        assert_eq!(recovered.payload, payload);
        let current = read()?;
        assert_eq!(current.phase, DeliveryPhase::Claimed);
        assert_eq!(claim_from_record(&current)?, recovered);
        assert!(owner.start_claimed_effect(&original, Utc::now()).is_err());
        assert_eq!(read()?, current);
        owner.start_claimed_effect(&recovered, Utc::now())?;
        let started = read()?;
        assert_eq!(started.phase, DeliveryPhase::EffectStarted);
        assert!(started.effect_started_at.is_some());
        assert_eq!(claim_from_record(&started)?, recovered);
        assert!(owner.start_claimed_effect(&recovered, Utc::now()).is_err());
        assert!(owner.claim_matching_head(&started, Utc::now())?.is_none());
        assert_eq!(read()?, started);
        Ok(())
    }

    #[test]
    fn unstarted_claim_recovers_with_same_frozen_payload_and_new_attempt()
    -> Result<(), Box<dyn std::error::Error>> {
        let store = memory_store()?;
        let request = request();
        let run_id = request.run_id();
        enqueue_completed_fixture(&store, &request)?;
        let first = store
            .weixin_inbox(&target())?
            .claim_next(Utc::now())
            .map_err(store_error)?
            .ok_or_else(|| store_error("no claim"))?;
        let recovered = store
            .claim_weixin_completion(&run_id, &request.identity)?
            .ok_or("no recovered claim")?;
        assert_eq!(first.message_id, recovered.message_id);
        assert_eq!(first.payload, recovered.payload);
        assert_eq!(first.route, recovered.route);
        assert_eq!(recovered.attempt, first.attempt.saturating_add(1));
        assert_ne!(first.attempt_id, recovered.attempt_id);
        Ok(())
    }

    #[test]
    fn accepted_receipt_replays_without_a_second_effect() -> Result<(), Box<dyn std::error::Error>>
    {
        let store = memory_store()?;
        let request = request();
        let run_id = request.run_id();
        enqueue_completed_fixture(&store, &request)?;
        let claim = store
            .claim_weixin_completion(&run_id, &request.identity)?
            .ok_or("missing claim")?;
        // Ordinary runtime facts are a different business authority and must not
        // disturb the notification attempt between its send phases.
        store.note(
            &run_id,
            None,
            "ordinary completion bookkeeping between send phases",
        )?;
        store
            .weixin_inbox(&claim.route)?
            .transition(
                &claim,
                DeliveryTransition::settled(DeliverySettlement::terminal(
                    Some(format!("weixin:{}", claim.message_id)),
                    DeliveryOutcome::Completed,
                    None,
                    None,
                    Some("server-accepted-identity".to_string()),
                )),
                Utc::now(),
            )
            .map_err(store_error)?;
        assert!(
            store
                .claim_weixin_completion(&run_id, &request.identity)?
                .is_none()
        );
        let status = store
            .weixin_notification_status(&run_id)?
            .ok_or("missing accepted receipt")?;
        assert_eq!(
            status.reply_message_id.as_deref(),
            Some("server-accepted-identity")
        );
        assert_eq!(status.outcome, Some(DeliveryOutcome::Completed));
        assert_eq!(status.attempt, 1);
        Ok(())
    }

    #[test]
    fn a_finished_label_without_durable_result_never_creates_a_notification()
    -> Result<(), Box<dyn std::error::Error>> {
        let store = memory_store()?;
        let request = request();
        let run_id = request.run_id();
        store.get_or_create_occurrence_run_with_weixin(&request, Some(&target()))?;
        store.transition_run(&run_id, TaskRunStatus::Running)?;
        assert!(
            store
                .transition_run(&run_id, TaskRunStatus::Completed)
                .is_err()
        );
        assert!(
            store
                .claim_weixin_completion(&run_id, &request.identity)?
                .is_none()
        );
        assert!(store.weixin_notification_status(&run_id)?.is_none());
        assert_eq!(
            store.get_run(&run_id)?.ok_or("run missing")?.status,
            TaskRunStatus::Running
        );
        Ok(())
    }

    /// The delivery contract replaces the retired journal-durability test: one
    /// destination cannot start a second external effect while an attempt is
    /// unconfirmed, and a late fact about a settled attempt is rejected instead
    /// of overwriting the current record.
    #[test]
    fn conditional_claim_and_attempt_identity_reject_late_facts()
    -> Result<(), Box<dyn std::error::Error>> {
        use echo_agent::delivery::DeliveryStoreError;
        let store = memory_store()?;
        let request = request();
        let run_id = request.run_id();
        enqueue_completed_fixture(&store, &request)?;
        let inbox = store.weixin_inbox(&target())?;
        let now = Utc::now();
        let claim = inbox
            .claim_next(now)
            .map_err(store_error)?
            .ok_or("missing claim")?;
        inbox
            .transition(
                &claim,
                DeliveryTransition::effect_started("original-attempt"),
                now,
            )
            .map_err(store_error)?;
        assert!(
            inbox.claim_next(now).map_err(store_error)?.is_none(),
            "a started effect keeps the inbox head and may not be re-claimed"
        );
        inbox
            .transition(
                &claim,
                DeliveryTransition::settled(DeliverySettlement::terminal(
                    Some("original-attempt".to_string()),
                    DeliveryOutcome::OutcomeUnknown,
                    None,
                    Some("no durable terminal receipt".to_string()),
                    None,
                )),
                now,
            )
            .map_err(store_error)?;
        let late = inbox.transition(
            &claim,
            DeliveryTransition::settled(DeliverySettlement::terminal(
                Some("original-attempt".to_string()),
                DeliveryOutcome::Completed,
                None,
                None,
                Some("late-receipt".to_string()),
            )),
            now,
        );
        assert!(
            matches!(late, Err(DeliveryStoreError::StaleClaim { .. })),
            "a late settlement must not rewrite a settled attempt: {late:?}"
        );
        assert!(
            store
                .claim_weixin_completion(&run_id, &request.identity)?
                .is_none()
        );
        let receipt = store
            .weixin_notification_status(&run_id)?
            .ok_or("missing reconciled receipt")?;
        assert_eq!(receipt.outcome, Some(DeliveryOutcome::OutcomeUnknown));
        assert!(receipt.terminal);
        assert_eq!(
            store.get_run(&run_id)?.ok_or("run missing")?.status,
            TaskRunStatus::Completed
        );
        Ok(())
    }

    /// 用真实Framework driver的原receipt/Native事实完成轻量Run，不手种成功行。
    fn complete_with_original_output(
        store: &Arc<TaskRuntimeStore>,
        run_id: &str,
        answer: &str,
    ) -> Result<(), Box<dyn std::error::Error>> {
        use crate::tasks::task_runtime::store::RunTurnCompletion;
        use crate::tasks::task_runtime::{RunTurnOrigin, RunTurnStatus, TurnVisibility};
        use echo_agent::runtime::{AgentTurnDriver, EventSink, SinkControl, TurnRequest};
        struct SourceSink<'a> {
            store: &'a TaskRuntimeStore,
            run_id: &'a str,
            source: super::super::types::NativeAgentSource,
        }
        #[async_trait::async_trait]
        impl EventSink for SourceSink<'_> {
            async fn on_event(
                &self,
                envelope: echo_agent::agent::EventEnvelope,
            ) -> echo_agent::error::Result<SinkControl> {
                if matches!(
                    &envelope.payload,
                    echo_agent::agent::AgentEvent::AssistantMessage { .. }
                        | echo_agent::agent::AgentEvent::ExecutionStatus(_)
                        | echo_agent::agent::AgentEvent::FinalAnswer(_)
                        | echo_agent::agent::AgentEvent::Error { .. }
                        | echo_agent::agent::AgentEvent::Cancelled
                ) {
                    self.store.record_native_agent_event_for(self.run_id,
                        &self.source,
                        serde_json::json!({"kind":"native_agent_event", "execution_id":envelope.execution_id,"agent_envelope":envelope}))
                        .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
                }
                Ok(SinkControl::Continue)
            }
        }
        store.configure_run_continuation(run_id, true, false, None, None)?;
        let turn_id = format!("{run_id}:approved-output-turn");
        store.claim_run_turn(
            run_id,
            &turn_id,
            RunTurnOrigin::User,
            TurnVisibility::Visible,
        )?;
        let run = store.get_run(run_id)?.ok_or("output source run absent")?;
        let identity = echo_agent::agent::EventIdentity::new(run_id, &turn_id)?
            .with_conversation_id(run.conversation_id)?
            .with_run_id(run_id)?
            .with_execution_id(&turn_id)?;
        let source = store.bind_native_primary_source(run_id, &identity)?;
        let invocation = echo_agent::agent::AgentInvocationContext {
            runtime: Some(echo_agent::tools::ExternalRunContext {
                conversation_id: identity
                    .conversation_id
                    .as_ref()
                    .map(|id| id.as_str().to_string()),
                run_id: Some(run_id.to_string()),
                turn_id: Some(turn_id.clone()),
                message_id: identity
                    .message_id
                    .as_ref()
                    .map(|id| id.as_str().to_string()),
                execution_id: Some(turn_id.clone()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let receipt = std::thread::scope(|scope| {
            scope
                .spawn(|| -> echo_agent::error::Result<_> {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
                    runtime.block_on(async {
                        let agent = echo_agent::testing::MockAgent::new("weixin-original-result")
                            .with_response(answer);
                        AgentTurnDriver
                            .drive(
                                &agent,
                                TurnRequest::new(identity, "完成原交办结果").invocation(invocation),
                                &SourceSink {
                                    store,
                                    run_id,
                                    source,
                                },
                            )
                            .await
                    })
                })
                .join()
                .map_err(|_| "controlled result producer panicked")
        })??;
        assert!(matches!(
            receipt.outcome,
            echo_agent::runtime::TurnOutcome::Completed
        ));
        assert_eq!(receipt.final_answer.as_deref(), Some(answer));
        store.finish_run_turn_with_result(
            run_id,
            RunTurnCompletion {
                turn_id: &turn_id,
                status: RunTurnStatus::Ended,
                elapsed_seconds: 0,
                final_message_id: receipt.final_message_id.as_ref().map(|id| id.as_str()),
                error_fingerprint: None,
            },
            None,
            Some(receipt.final_answer.as_deref()),
        )?;
        assert!(store.complete_run_if_quiescent(run_id)?);
        Ok(())
    }

    #[test]
    fn approved_answer_uses_exact_run_turn_not_an_unrelated_late_result()
    -> Result<(), Box<dyn std::error::Error>> {
        let store = Arc::new(task_runtime_store()?);
        let request = request();
        let run_id = request.run_id();
        store.get_or_create_occurrence_run(&request)?;
        store.transition_run(&run_id, TaskRunStatus::Running)?;
        let original = format!("{}ORIGINAL-RAW-END", "中文🌱".repeat(600));
        complete_with_original_output(&store, &run_id, &original)?;
        let other = OccurrenceRunRequest {
            identity: OccurrenceIdentity {
                occurrence_id: "late-other".into(),
                ..request.identity.clone()
            },
            ..request.clone()
        };
        let wrong = other.run_id();
        store.get_or_create_occurrence_run(&other)?;
        store.transition_run(&wrong, TaskRunStatus::Running)?;
        complete_with_original_output(&store, &wrong, "late obsolete raw answer")?;
        let receipt = store
            .direct_run_result(&run_id)?
            .ok_or("original approved result absent")?;
        assert!(
            store
                .finish_run_turn_with_result(
                    &run_id,
                    super::super::store::RunTurnCompletion {
                        turn_id: &receipt.turn_id,
                        status: super::super::types::RunTurnStatus::Ended,
                        elapsed_seconds: 0,
                        final_message_id: receipt.final_message_id.as_deref(),
                        error_fingerprint: None,
                    },
                    None,
                    Some(Some("late duplicate must not rewrite original"))
                )
                .is_err()
        );
        let output: serde_json::Value =
            serde_json::from_str(&store.weixin_completed_output(&run_id)?)?;
        assert_eq!(
            output
                .pointer("/direct_result/full_output")
                .and_then(serde_json::Value::as_str),
            Some(original.as_str())
        );
        assert!(
            !store
                .weixin_completed_output(&run_id)?
                .contains("late obsolete raw answer")
        );
        Ok(())
    }

    #[test]
    fn sql_full_run_output_keeps_typed_source_after_event_pruning_and_reopen()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("state.sqlite");
        let request = request();
        let run_id = request.run_id();
        let first = format!("{}完整原始输出尾部", "大结果🌱".repeat(12_000));
        let direct = format!("{}直接原文尾部", "直接中文🙂".repeat(7_000));
        // 保原两份大正文负载，最终批准结果属于一个真实RunTurn，不再拼图节点结果。
        let original = format!("{first}\n{direct}");
        let other = OccurrenceRunRequest {
            identity: OccurrenceIdentity {
                occurrence_id: "retired-other".into(),
                ..request.identity.clone()
            },
            ..request.clone()
        };
        let wrong = other.run_id();
        let original_turn = format!("{run_id}:approved-output-turn");
        {
            let database =
                SqliteDatabase::open_workspace_core(&path, "notification-full-output", "test")?;
            let store = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
                database.clone(),
                "test",
            )?);
            store.get_or_create_occurrence_run(&request)?;
            store.transition_run(&run_id, TaskRunStatus::Running)?;
            complete_with_original_output(&store, &run_id, &original)?;
            store.get_or_create_occurrence_run(&other)?;
            store.transition_run(&wrong, TaskRunStatus::Running)?;
            complete_with_original_output(&store, &wrong, "wrong late attempt")?;
            let before: serde_json::Value =
                serde_json::from_str(&store.weixin_completed_output(&run_id)?)?;
            assert_eq!(
                before
                    .pointer("/direct_result/full_output")
                    .and_then(serde_json::Value::as_str),
                Some(original.as_str())
            );
            database.transaction_blocking(None, |tx| {
                tx.execute(
                    "DELETE FROM echo_agent_task_record WHERE record_kind='event'",
                    [],
                )
                .map(|_| ())
                .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))
            })?;
            assert!(store.list_events(&run_id, 0)?.is_empty());
        }
        let database =
            SqliteDatabase::open_workspace_core(&path, "notification-full-output", "test")?;
        let store = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
            database.clone(),
            "test",
        )?);
        let after: serde_json::Value =
            serde_json::from_str(&store.weixin_completed_output(&run_id)?)?;
        assert_eq!(
            after
                .pointer("/direct_result/full_output")
                .and_then(serde_json::Value::as_str),
            Some(original.as_str())
        );
        assert_eq!(
            store.get_run(&run_id)?.map(|run| run.status),
            Some(TaskRunStatus::Completed)
        );
        assert_eq!(
            store.recover_incomplete()?,
            0,
            "completed source must not re-execute"
        );
        // 另一实体的合法canonical/SHA/FK正文不能替换当前批准turn的来源。
        database.transaction_blocking(None,|tx|tx.execute(
            "UPDATE echo_agent_task_record SET payload_content_id=(SELECT payload_content_id FROM echo_agent_task_record WHERE run_id=?1 AND record_kind='direct_result' LIMIT 1) WHERE run_id=?2 AND record_kind='direct_result' AND record_id=?3",
            echo_agent::sqlite::rusqlite::params![wrong,run_id,original_turn]).map(|count|{
                assert_eq!(count,1,"must reach the actual current source row");
            }).map_err(|error|echo_agent::error::ReactError::Other(error.to_string())))?;
        assert!(store.weixin_completed_output(&run_id).is_err());
        Ok(())
    }

    #[cfg(feature = "channels")]
    struct DiagnosticSender {
        local_refusal: bool,
        calls: std::sync::atomic::AtomicUsize,
    }

    #[cfg(feature = "channels")]
    impl WeixinCronDelivery for DiagnosticSender {
        fn freeze_target<'a>(
            &'a self,
            _invocation: &'a echo_agent::scheduler::SchedulerInvocation,
            _workspace_id: &'a str,
        ) -> BoxFuture<'a, Result<Option<WeixinDeliveryTarget>, String>> {
            Box::pin(async { Err("fixture must use the original frozen admission".to_string()) })
        }

        fn send<'a>(
            &'a self,
            _target: &'a WeixinDeliveryTarget,
            message_id: &'a str,
            _text: &'a str,
        ) -> BoxFuture<'a, Result<echo_agent::channels::weixin::WeixinSendOutcome, String>>
        {
            Box::pin(async move {
                self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if self.local_refusal {
                    Err("frozen context is missing for the original account generation".to_string())
                } else {
                    Ok(echo_agent::channels::weixin::WeixinSendOutcome::Unknown {
                        client_id: message_id.to_string(),
                        reason: "HTTP send timed out after effect admission".to_string(),
                    })
                }
            })
        }
    }

    #[cfg(feature = "channels")]
    #[tokio::test]
    async fn later_run_resumes_unstarted_claim_once_before_its_own_notification()
    -> anyhow::Result<()> {
        use echo_agent::delivery::DeliveryPhase;
        let (store, [first, second]) = completed_notification_pair(&target())?;
        let id = first.run_id();
        let prepared = store
            .prepare_frozen_completion(&id, Some(&first))?
            .ok_or_else(|| anyhow::anyhow!("missing prepared head"))?;
        let owner = SqliteWeixinDeliveryInboxes::new(
            store
                .sqlite_database()
                .ok_or_else(|| anyhow::anyhow!("missing workspace database"))?,
            DELIVERY_SCOPE,
        )?;
        let old = owner
            .claim_matching_head(&prepared, Utc::now())?
            .ok_or_else(|| anyhow::anyhow!("missing first attempt"))?;
        anyhow::ensure!(
            store
                .weixin_notification_status(&id)?
                .is_some_and(|record| record.phase == DeliveryPhase::Claimed
                    && record.effect_started_at.is_none())
        );
        let sender = DiagnosticSender {
            local_refusal: false,
            calls: Default::default(),
        };
        // 只唤醒第二条。原队首和本条都收到未知结果，后续再观察时不能再次发送。
        store.deliver_weixin_completion(&second, &sender).await?;
        assert_eq!(sender.calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        let head = store
            .weixin_notification_status(&id)?
            .ok_or_else(|| anyhow::anyhow!("missing recovered head"))?;
        assert_eq!(head.message_id, old.message_id);
        assert_eq!(head.payload, old.payload);
        assert_eq!(Some(head.attempt), old.attempt.checked_add(1));
        assert_ne!(head.attempt_id.as_deref(), Some(old.attempt_id.as_str()));
        assert_eq!(head.outcome, Some(DeliveryOutcome::OutcomeUnknown));
        assert!(owner.start_claimed_effect(&old, Utc::now()).is_err());
        let next = store
            .weixin_notification_status(&second.run_id())?
            .ok_or_else(|| anyhow::anyhow!("missing second notification"))?;
        assert_eq!(next.attempt, 1);
        assert_eq!(next.payload.run_id, second.run_id());
        assert_eq!(next.outcome, Some(DeliveryOutcome::OutcomeUnknown));
        store.deliver_weixin_completion(&first, &sender).await?;
        store.deliver_weixin_completion(&second, &sender).await?;
        assert_eq!(sender.calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        Ok(())
    }

    #[cfg(feature = "channels")]
    #[tokio::test]
    async fn later_run_cannot_settle_or_replay_an_in_flight_head() -> anyhow::Result<()> {
        let (store, [first, second]) = completed_notification_pair(&target())?;
        let id = first.run_id();
        let claim = store
            .claim_weixin_completion(&id, &first)?
            .ok_or_else(|| anyhow::anyhow!("missing original attempt"))?;
        let before = store
            .weixin_notification_status(&id)?
            .ok_or_else(|| anyhow::anyhow!("missing started head"))?;
        anyhow::ensure!(before.effect_started_at.is_some() && !before.terminal);
        let sender = DiagnosticSender {
            local_refusal: false,
            calls: Default::default(),
        };
        let blocked = store.deliver_weixin_completion(&second, &sender).await;
        anyhow::ensure!(matches!(blocked, Err(StoreError::InvalidPlan(ref reason))
            if reason.contains("requires its original owner")));
        assert_eq!(sender.calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(store.weixin_notification_status(&id)?, Some(before));
        anyhow::ensure!(
            store
                .weixin_notification_status(&second.run_id())?
                .is_some_and(|row| row.attempt_id.is_none() && !row.terminal)
        );
        // 只有首条原 claim 可以发布失联事实。该事实不授权再发一次。
        store.settle_weixin_completion(
            &id,
            &claim,
            Ok(AttemptResult::Receipt(AttemptReceipt::for_claim(
                &claim,
                SendEvidence::from_weixin(
                    echo_agent::channels::weixin::WeixinSendOutcome::Unknown {
                        client_id: claim.message_id.clone(),
                        reason: "missing ACK".into(),
                    },
                ),
            ))),
        )?;
        store.deliver_weixin_completion(&second, &sender).await?;
        assert_eq!(sender.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        anyhow::ensure!(
            store
                .weixin_notification_status(&id)?
                .is_some_and(|r| r.outcome == Some(DeliveryOutcome::OutcomeUnknown)
                    && r.attempt_id.as_deref() == Some(claim.attempt_id.as_str()))
        );
        Ok(())
    }

    #[cfg(feature = "channels")]
    #[tokio::test]
    async fn local_not_sent_and_ambiguous_send_preserve_distinct_diagnostics_without_replay()
    -> Result<(), Box<dyn std::error::Error>> {
        for local_refusal in [true, false] {
            let store = Arc::new(memory_store()?);
            let request = request();
            let run_id = request.run_id();
            enqueue_completed_fixture(&store, &request)?;
            let sender = DiagnosticSender {
                local_refusal,
                calls: std::sync::atomic::AtomicUsize::new(0),
            };
            store
                .deliver_weixin_completion(&request.identity, &sender)
                .await?;
            let receipt = store
                .weixin_notification_status(&run_id)?
                .ok_or("diagnostic receipt missing")?;
            if local_refusal {
                assert_eq!(receipt.outcome, Some(DeliveryOutcome::Failed));
                assert_eq!(
                    receipt.reason.as_deref(),
                    Some(
                        "(local not sent) frozen context is missing for the original account generation"
                    )
                );
            } else {
                assert_eq!(receipt.outcome, Some(DeliveryOutcome::OutcomeUnknown));
                assert_eq!(
                    receipt.reason.as_deref(),
                    Some("HTTP send timed out after effect admission")
                );
            }
            assert!(receipt.terminal);
            assert!(receipt.next_attempt_at.is_none());
            assert!(
                receipt.effect_started_at.is_some(),
                "durable intent does not prove the HTTP effect was admitted"
            );
            store
                .deliver_weixin_completion(&request.identity, &sender)
                .await?;
            assert_eq!(sender.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
            assert_eq!(
                store
                    .get_run(&run_id)?
                    .ok_or("original completed run missing")?
                    .status,
                TaskRunStatus::Completed
            );
        }
        Ok(())
    }

    #[test]
    fn failed_run_notifies_with_bounded_failure_and_enters_recovery_only_after_admission()
    -> Result<(), Box<dyn std::error::Error>> {
        let store = Arc::new(task_runtime_store()?);
        let request = request();
        let target = target();
        let run_id = request.run_id();
        store.get_or_create_occurrence_run_with_weixin(&request, Some(&target))?;
        store.transition_run(&run_id, TaskRunStatus::Running)?;
        assert!(
            store
                .claim_weixin_completion(&run_id, &request.identity)?
                .is_none(),
            "a running run must not produce a result notification"
        );

        store.transition_run(&run_id, TaskRunStatus::Failed)?;
        let claim = store
            .claim_weixin_completion(&run_id, &request.identity)?
            .ok_or("failed run notification claim missing")?;
        assert!(claim.payload.text.contains("定时任务执行失败"));
        assert!(claim.payload.text.contains(run_id.as_str()));
        assert!(claim.payload.text.chars().count() <= 5_000);

        let inventory = store
            .shadow
            .unsettled_weixin_notification_runs()?
            .ok_or("SQL notification inventory unavailable")?;
        assert!(
            inventory
                .iter()
                .any(|run| run.run_id.as_str() == run_id.as_str())
        );
        assert!(
            store
                .claim_weixin_completion(&run_id, &request.identity)?
                .is_none(),
            "an admitted failure notification must not be duplicated"
        );
        Ok(())
    }

    #[cfg(feature = "channels")]
    struct FailedNoticeSender {
        freeze_calls: std::sync::atomic::AtomicUsize,
        send_calls: std::sync::atomic::AtomicUsize,
    }

    #[cfg(feature = "channels")]
    impl WeixinCronDelivery for FailedNoticeSender {
        fn freeze_target<'a>(
            &'a self,
            _invocation: &'a echo_agent::scheduler::SchedulerInvocation,
            _workspace_id: &'a str,
        ) -> BoxFuture<'a, Result<Option<WeixinDeliveryTarget>, String>> {
            self.freeze_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async { Ok(None) })
        }

        fn send<'a>(
            &'a self,
            _target: &'a WeixinDeliveryTarget,
            message_id: &'a str,
            _text: &'a str,
        ) -> BoxFuture<'a, Result<echo_agent::channels::weixin::WeixinSendOutcome, String>>
        {
            self.send_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async move {
                Ok(echo_agent::channels::weixin::WeixinSendOutcome::Accepted {
                    client_id: message_id.to_string(),
                    message_id: Some("failed-notice-server-accepted".to_string()),
                })
            })
        }
    }

    /// 05e：终态已落盘、投递行尚未建立时「崩溃」→ 重开只补登记原义务一次，
    /// 不重跑模型、不读当前配置（freeze_target 不再调用）。
    #[cfg(feature = "channels")]
    #[tokio::test]
    async fn failed_result_notice_obligation_recovers_once_after_crash_before_admission()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::atomic::Ordering;

        let root = tempfile::tempdir()?;
        let path = root.path().join("failed-obligation.sqlite");
        let request = request();
        let run_id = request.run_id();
        let expected_id = notification_id(&run_id, &target())?;
        {
            let database = SqliteDatabase::open_workspace_core(
                &path,
                "failed-notice-recovery",
                DELIVERY_SCOPE,
            )?;
            let store = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
                database,
                DELIVERY_SCOPE,
            )?);
            store.get_or_create_occurrence_run_with_weixin(&request, Some(&target()))?;
            store.transition_run(&run_id, TaskRunStatus::Running)?;
            store.transition_run(&run_id, TaskRunStatus::Failed)?;
            // 终态已提交，投递行尚未建立：就是「投递建行前中断」的状态。
            assert!(store.weixin_notification_status(&run_id)?.is_none());
            let obligation = store
                .shadow
                .result_notice_obligation(&run_id)?
                .ok_or("failed terminal must record its result notice obligation")?;
            assert_eq!(obligation.notification_id, expected_id);
            let inventory = store
                .shadow
                .unsettled_weixin_notification_runs()?
                .ok_or("SQL notification inventory unavailable")?;
            assert!(inventory.iter().any(|run| run.run_id == run_id));
        }

        // 同一文件库重开（新 store）：只补登记原义务一次。
        let database =
            SqliteDatabase::open_workspace_core(&path, "failed-notice-recovery", DELIVERY_SCOPE)?;
        let reopened = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
            database,
            DELIVERY_SCOPE,
        )?);
        // 重开的新 store 还没有生命周期资源根；恢复要登记 run driver 资源，
        // 与生产 AppState/workspace 运行时一样先绑定 resources（测试夹具）。
        let _lifecycle = reopened.test_resource_scope();
        let sender = Arc::new(FailedNoticeSender {
            freeze_calls: std::sync::atomic::AtomicUsize::new(0),
            send_calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let report = reopened
            .recover_weixin_notifications(
                sender.clone(),
                &echo_agent::agent::CancellationToken::new(),
            )
            .await;
        assert!(
            report.pending.is_empty(),
            "recovery pending: {:?}",
            report.pending
        );
        assert_eq!(report.scanned, 1);
        assert_eq!(report.recovered, 1);
        assert_eq!(sender.send_calls.load(Ordering::SeqCst), 1);
        assert_eq!(sender.freeze_calls.load(Ordering::SeqCst), 0);

        let status = reopened
            .weixin_notification_status(&run_id)?
            .ok_or("recovered delivery row missing")?;
        assert_eq!(status.message_id, expected_id);
        assert_eq!(
            status.outcome,
            Some(echo_agent::delivery::DeliveryOutcome::Completed)
        );
        assert_eq!(status.attempt, 1);
        assert_eq!(
            reopened
                .get_run(&run_id)?
                .ok_or("failed run missing")?
                .status,
            TaskRunStatus::Failed
        );

        let again = reopened
            .recover_weixin_notifications(
                sender.clone(),
                &echo_agent::agent::CancellationToken::new(),
            )
            .await;
        assert!(again.pending.is_empty());
        assert_eq!(again.scanned, 0, "a settled delivery leaves the inventory");
        assert_eq!(sender.send_calls.load(Ordering::SeqCst), 1);
        Ok(())
    }

    #[cfg(feature = "channels")]
    #[tokio::test]
    async fn previously_admitted_failure_recovers_original_delivery_without_backfill()
    -> Result<(), Box<dyn std::error::Error>> {
        use echo_agent::delivery::DeliveryOutcome;
        use std::sync::atomic::Ordering;

        for started in [false, true] {
            let root = tempfile::tempdir()?;
            let path = root.path().join("original.sqlite");
            let req = request();
            let id = req.run_id();
            let original = {
                let db = SqliteDatabase::open_workspace_core(&path, "original", DELIVERY_SCOPE)?;
                let store =
                    TaskRuntimeStore::open_for_workspace_sqlite(db.clone(), DELIVERY_SCOPE)?;
                store.get_or_create_occurrence_run_with_weixin(&req, Some(&target()))?;
                store.transition_run(&id, TaskRunStatus::Running)?;
                store.transition_run(&id, TaskRunStatus::Failed)?;
                let original = store
                    .prepare_frozen_completion(&id, Some(&req.identity))?
                    .ok_or("missing admission")?;
                if started {
                    store
                        .claim_weixin_completion(&id, &req.identity)?
                        .ok_or("missing claim")?;
                }
                db.transaction_blocking(None, |tx| {
                    let deleted=tx.execute("DELETE FROM echo_agent_task_record WHERE run_id=?1 AND record_kind='result_notice_v1'",[&id])
                        .map_err(|err|echo_agent::error::ReactError::Other(err.to_string()))?;
                    assert_eq!(deleted,1);
                    Ok(())
                })?;
                original
            };
            let db = SqliteDatabase::open_workspace_core(&path, "original", DELIVERY_SCOPE)?;
            let store = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
                db,
                DELIVERY_SCOPE,
            )?);
            let _resources = store.test_resource_scope();
            let sender = Arc::new(FailedNoticeSender {
                freeze_calls: Default::default(),
                send_calls: Default::default(),
            });
            let cancel = echo_agent::agent::CancellationToken::new();
            let report = store
                .recover_weixin_notifications(sender.clone(), &cancel)
                .await;
            assert!(report.pending.is_empty(), "{:?}", report.pending);
            assert_eq!(report.recovered, 1);
            let receipt = store
                .weixin_notification_status(&id)?
                .ok_or("lost delivery")?;
            assert!(receipt.terminal);
            assert_eq!(receipt.message_id, original.message_id);
            assert_eq!(receipt.payload, original.payload);
            assert_eq!(
                receipt.outcome,
                Some(if started {
                    DeliveryOutcome::OutcomeUnknown
                } else {
                    DeliveryOutcome::Completed
                })
            );
            assert_eq!(
                store
                    .recover_weixin_notifications(sender.clone(), &cancel)
                    .await
                    .scanned,
                0
            );
            assert_eq!(
                sender.send_calls.load(Ordering::SeqCst),
                usize::from(!started)
            );
            assert_eq!(sender.freeze_calls.load(Ordering::SeqCst), 0);
        }
        Ok(())
    }

    /// 05e：历史 failed（无 result_notice_v1 资格、无投递行）不会被恢复，
    /// 也不会被直接接纳（Failed 资格 gate）；只有本次明确取得资格的 run 补登记。
    #[cfg(feature = "channels")]
    #[tokio::test]
    async fn failed_obligation_recovery_does_not_backfill_legacy_failed_runs()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::atomic::Ordering;

        let root = tempfile::tempdir()?;
        let path = root.path().join("legacy-failed.sqlite");
        let current = request();
        let mut legacy = request();
        legacy.identity.occurrence_id = "scheduled:legacy-failed".to_string();
        legacy.conversation_id = "cron-legacy-failed-conversation".to_string();
        let current_id = current.run_id();
        let legacy_id = legacy.run_id();
        {
            let database = SqliteDatabase::open_workspace_core(
                &path,
                "legacy-failed-recovery",
                DELIVERY_SCOPE,
            )?;
            let store = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
                database.clone(),
                DELIVERY_SCOPE,
            )?);
            for pending in [&current, &legacy] {
                store.get_or_create_occurrence_run_with_weixin(pending, Some(&target()))?;
                store.transition_run(&pending.run_id(), TaskRunStatus::Running)?;
                store.transition_run(&pending.run_id(), TaskRunStatus::Failed)?;
            }
            // 旧失败：只有 admission 与终态事件，没有 05e 的资格行，也没有投递行。
            database.transaction_blocking(None, |transaction| {
                transaction
                    .execute(
                        "DELETE FROM echo_agent_task_record WHERE run_id=?1 AND record_kind='result_notice_v1'",
                        [legacy_id.as_str()],
                    )
                    .map(|_| ())
                    .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))
            })?;
            let inventory = store
                .shadow
                .unsettled_weixin_notification_runs()?
                .ok_or("SQL notification inventory unavailable")?;
            assert_eq!(
                inventory
                    .iter()
                    .map(|run| run.run_id.as_str())
                    .collect::<Vec<_>>(),
                vec![current_id.as_str()],
                "only the run with an explicit obligation is eligible"
            );
        }

        let database =
            SqliteDatabase::open_workspace_core(&path, "legacy-failed-recovery", DELIVERY_SCOPE)?;
        let reopened = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
            database,
            DELIVERY_SCOPE,
        )?);
        // 重开的新 store 还没有生命周期资源根；恢复要登记 run driver 资源，
        // 与生产 AppState/workspace 运行时一样先绑定 resources（测试夹具）。
        let _lifecycle = reopened.test_resource_scope();
        let sender = Arc::new(FailedNoticeSender {
            freeze_calls: std::sync::atomic::AtomicUsize::new(0),
            send_calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let report = reopened
            .recover_weixin_notifications(
                sender.clone(),
                &echo_agent::agent::CancellationToken::new(),
            )
            .await;
        assert!(
            report.pending.is_empty(),
            "recovery pending: {:?}",
            report.pending
        );
        assert_eq!(report.scanned, 1);
        assert_eq!(report.recovered, 1);
        assert_eq!(sender.send_calls.load(Ordering::SeqCst), 1);
        assert!(reopened.weixin_notification_status(&current_id)?.is_some());
        assert!(reopened.weixin_notification_status(&legacy_id)?.is_none());

        // 旧失败即使被直接调用也不能补登记/补发（Failed 资格 gate）。
        reopened
            .deliver_weixin_completion(&legacy.identity, sender.as_ref())
            .await?;
        assert!(reopened.weixin_notification_status(&legacy_id)?.is_none());
        assert_eq!(sender.send_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            reopened
                .get_run(&legacy_id)?
                .ok_or("legacy failed run missing")?
                .status,
            TaskRunStatus::Failed
        );
        Ok(())
    }
}
