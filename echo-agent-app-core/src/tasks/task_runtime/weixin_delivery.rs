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
}

/// Delivery inboxes on the workspace business database.
///
/// The rows live in `echo_agent_delivery` / `echo_agent_delivery_attempt` next
/// to the TaskRun business rows, so one workspace transaction owns both and a
/// delivery fact can never be durable while its run identity is not.
pub(crate) struct SqliteWeixinDeliveryInboxes {
    database: SqliteDatabase,
    scope_id: String,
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
        Ok(Self { database, scope_id })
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
}

impl WeixinDeliveryInboxes for SqliteWeixinDeliveryInboxes {
    fn inbox(
        &self,
        target: &WeixinDeliveryTarget,
    ) -> Arc<dyn DeliveryStore<WeixinDeliveryTarget, WeixinCompletionPayload>> {
        Arc::new(SqliteDeliveryStore::new(
            self.database.clone(),
            self.scope_id.clone(),
            target.clone(),
            Self::target_key(target),
        ))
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
                        Ok(Some((
                            identity,
                            status,
                            store.active_workspace_id(),
                            target.workspace_id,
                        )))
                    },
                )
                .await;
            let (identity, status, workspace_id, target_workspace) = match current {
                Ok(Some(binding)) => binding,
                Ok(None) => continue,
                Err(error) => {
                    report.pending.push(format!("{}: {error}", run.run_id));
                    continue;
                }
            };
            report.scanned = report.scanned.saturating_add(1);
            // A failed run is recovered only after its failure delivery was
            // admitted (the SQL inventory applies the same rule). Completed
            // runs keep their original "enqueue on recovery" obligation.
            if run.status == TaskRunStatus::Failed && status.is_none() {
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
        target
            .validate()
            .map_err(|error| store_error(error.to_string()))?;
        if let Some(inboxes) = self
            .weixin_delivery_inboxes
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
        {
            return Ok(inboxes.inbox(target));
        }
        let mut guard = self
            .weixin_delivery_inboxes
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(existing) = guard.as_ref() {
            return Ok(existing.inbox(target));
        }
        let created: Arc<dyn WeixinDeliveryInboxes> = Arc::new(SqliteWeixinDeliveryInboxes::new(
            self.fallback_delivery_database()?,
            self.active_workspace_id(),
        )?);
        let inbox = created.inbox(target);
        *guard = Some(created);
        Ok(inbox)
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
    #[cfg(any(test, feature = "channels"))]
    pub(crate) fn claim_weixin_completion(
        &self,
        run_id: &str,
        identity: &OccurrenceIdentity,
    ) -> Result<Option<DeliveryClaim<WeixinDeliveryTarget, WeixinCompletionPayload>>, StoreError>
    {
        self.claim_frozen_completion(run_id, Some(identity))
    }

    #[cfg(any(test, feature = "channels"))]
    fn claim_frozen_completion(
        &self,
        run_id: &str,
        identity: Option<&OccurrenceIdentity>,
    ) -> Result<Option<DeliveryClaim<WeixinDeliveryTarget, WeixinCompletionPayload>>, StoreError>
    {
        let run = self
            .get_run(run_id)?
            .ok_or_else(|| StoreError::RunNotFound(run_id.to_string()))?;
        if !matches!(run.status, TaskRunStatus::Completed | TaskRunStatus::Failed) {
            // A failed notification can only be admitted after the execution
            // owner finalized the run. Non-terminal runs have no result to send.
            return Ok(None);
        }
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
        self.with_weixin_inbox(run_id, &target, |inbox| {
            let now = chrono::Utc::now();
            if let Some(record) = inbox.record(&message_id).map_err(store_error)? {
                if record.terminal {
                    return Ok(None);
                }
                if record.effect_started_at.is_some() {
                    // The external effect may have happened but no durable
                    // terminal receipt exists: keep the delivery unconfirmed and
                    // refuse a replay instead of sending twice.
                    let claim = claim_from_record(&record)?;
                    inbox
                        .transition(
                            &claim,
                            DeliveryTransition::settled(DeliverySettlement::terminal(
                                record.turn_id.clone(),
                                DeliveryOutcome::OutcomeUnknown,
                                None,
                                Some(
                                    "original Weixin effect started without durable terminal \
                                     receipt; replay refused"
                                        .to_string(),
                                ),
                                None,
                            )),
                            now,
                        )
                        .map_err(store_error)?;
                    return Ok(None);
                }
            } else {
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
                    occurrence_id: identity
                        .map(|id| id.occurrence_id.clone())
                        .unwrap_or_else(|| run_id.to_string()),
                    text,
                };
                // Idempotent per notification identity: a retained record is
                // reported as a duplicate instead of being overwritten.
                inbox
                    .enqueue(
                        DeliveryEnvelope::new(message_id, target.clone(), payload),
                        now,
                    )
                    .map_err(store_error)?;
            }
            let Some(claim) = inbox.claim_next(now).map_err(store_error)? else {
                return Ok(None);
            };
            inbox
                .transition(
                    &claim,
                    DeliveryTransition::effect_started(format!("weixin:{}", claim.message_id)),
                    now,
                )
                .map_err(store_error)?;
            Ok(Some(claim))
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
        outcome: Result<echo_agent::channels::weixin::WeixinSendOutcome, String>,
    ) -> Result<(), StoreError> {
        use echo_agent::channels::weixin::WeixinSendOutcome;
        let (outcome, reason, reply) = match outcome {
            Ok(WeixinSendOutcome::NotSent {
                reason: Some(reason),
                ..
            }) if claim.route.channel() == "dingtalk" => {
                (DeliveryOutcome::Failed, Some(reason), None)
            }
            Ok(WeixinSendOutcome::NotSent { .. }) => (
                DeliveryOutcome::Failed,
                Some("(local not sent) original sender confirmed no network admission".to_string()),
                None,
            ),
            Ok(WeixinSendOutcome::Accepted { message_id, .. }) => {
                (DeliveryOutcome::Completed, None, message_id)
            }
            Ok(WeixinSendOutcome::Rejected { code }) => (
                DeliveryOutcome::Failed,
                Some(format!(
                    "{} rejected send: {code}",
                    if claim.route.wecom.is_some() {
                        "WeCom"
                    } else {
                        "Weixin"
                    }
                )),
                None,
            ),
            Ok(WeixinSendOutcome::Unknown { reason, .. }) => {
                (DeliveryOutcome::OutcomeUnknown, Some(reason), None)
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
        let claim_run_id = run_id.clone();
        let claim = super::TaskRuntimeOperation::new(self.clone())
            .run_store(
                "claim original Weixin notification current result",
                move |store| match original_identity {
                    Some(id) => store.claim_weixin_completion(&claim_run_id, &id),
                    None => store.claim_frozen_completion(&claim_run_id, None),
                },
            )
            .await?;
        let Some(claim) = claim else {
            return Ok(());
        };
        // No transaction or SQL mutex is held across the real external effect.
        let outcome = sender
            .send(&claim.route, &claim.message_id, &claim.payload.text)
            .await;
        super::TaskRuntimeOperation::new(self.clone())
            .run_store(
                "settle original Weixin notification attempt",
                move |store| store.settle_weixin_completion(&run_id, &claim, outcome),
            )
            .await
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
                        Ok(echo_agent::channels::weixin::WeixinSendOutcome::Accepted {
                            client_id: claim.message_id.clone(),
                            message_id: None,
                        }),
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
}
