//! Echo's frozen cron destination on the framework delivery contract.
//!
//! The framework owns delivery transitions; the host owns the authority. The
//! notification inbox is now the framework's [`DeliveryStore`] business
//! contract (`echo_product_notification_obligation*` rows on the same workspace database) instead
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
use echo_agent::delivery::{DeliveryRecord, DeliveryRoute, DeliveryStore, SqliteDeliveryStore};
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
/// The rows live in `echo_product_notification_obligation` / `echo_product_notification_attempt` next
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
        crate::scheduler::schedule_sqlite::NOTIFICATION_TABLES
            .ensure(&database)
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
        .with_tables(crate::scheduler::schedule_sqlite::NOTIFICATION_TABLES)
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
        let admission = self.repository.frozen_weixin_admission(run_id)?;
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
        let Some(admission) = self.repository.frozen_weixin_admission(run_id)? else {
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
                |store| {
                    store
                        .repository
                        .pending_notification_runs()
                        .map_err(Into::into)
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
        let root = self.repository.root();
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
mod tests;
