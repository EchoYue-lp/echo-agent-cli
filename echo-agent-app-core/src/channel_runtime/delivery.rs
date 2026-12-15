use crate::channel_delivery::{ChannelDeliveryFact as Fact, ChannelDeliveryPhase as Phase};
use crate::chat_event_log::ChatEventLog;
use echo_agent::channels::{OutboundMessage, OutboundSendObserver, OutboundSendOutcome};
use futures::StreamExt;
use std::sync::Arc;

#[derive(Clone)]
pub(super) struct DeliveryScope {
    pub log: Arc<ChatEventLog>,
    pub workspace_io: crate::state::ScopedWorkspaceIoReceipt,
    pub origin: Arc<std::sync::OnceLock<crate::chat_event_log::ChannelEventOrigin>>,
    pub workspace: String,
    pub conversation: String,
    pub root: String,
    pub owner: Option<Arc<dyn DeliveryTaskOwner>>,
    pub service_cancel: tokio_util::sync::CancellationToken,
}

#[derive(Default)]
pub(super) struct SendSchedule {
    clock: Option<(usize, tokio::time::Instant)>,
}
type SendPermit = tokio::sync::OwnedMutexGuard<SendSchedule>;

pub(super) trait DeliveryTaskOwner: Send + Sync {
    fn register_scope(&self, workspace: &str, conversation: &str) -> Result<(), String>;
    fn admission_open(&self) -> bool;
    fn report(&self, error: String);
    fn send_gate(&self) -> Option<Arc<tokio::sync::Mutex<SendSchedule>>>;
    fn subscribe(&self) -> Option<tokio::sync::watch::Receiver<u64>>;
    fn notify(&self);
    fn spawn(
        &self,
        future: futures::future::BoxFuture<'static, Result<(), String>>,
    ) -> Result<(), String>;
    fn retain(&self) -> Option<Box<dyn Send + Sync>>;
}
struct OriginalService {
    root: String,
    coordinator: std::sync::Weak<super::ChannelSessionCoordinator>,
    slot: std::sync::Weak<
        super::input_pump::ChannelInputPumpSlot<
            crate::conversation_input::ConversationInputIdentity,
        >,
    >,
}
impl DeliveryTaskOwner for OriginalService {
    fn register_scope(&self, workspace: &str, conversation: &str) -> Result<(), String> {
        self.slot
            .upgrade()
            .ok_or("Original output slot unavailable")?
            .register_output_scope(workspace, conversation)
    }
    fn admission_open(&self) -> bool {
        self.slot
            .upgrade()
            .is_some_and(|slot| slot.output_admission_open())
    }
    fn report(&self, error: String) {
        if let Some(owner) = self.coordinator.upgrade()
            && let Ok(tasks) = owner.input_pump_tasks.lock()
            && let Ok(mut failures) = tasks.joined_failures.lock()
        {
            failures.push(error);
        }
    }
    fn send_gate(&self) -> Option<Arc<tokio::sync::Mutex<SendSchedule>>> {
        self.slot.upgrade().map(|slot| slot.output_gate.clone())
    }
    fn subscribe(&self) -> Option<tokio::sync::watch::Receiver<u64>> {
        self.slot
            .upgrade()
            .map(|slot| slot.output_changed.subscribe())
    }
    fn notify(&self) {
        if let Some(slot) = self.slot.upgrade() {
            slot.output_changed
                .send_modify(|version| *version = version.wrapping_add(1));
        }
    }

    fn spawn(
        &self,
        future: futures::future::BoxFuture<'static, Result<(), String>>,
    ) -> Result<(), String> {
        let owner = self
            .coordinator
            .upgrade()
            .ok_or("original IM service owner unavailable")?;
        owner
            .input_pump_tasks
            .lock()
            .map_err(|_| "IM task owner unavailable")?
            .tasks
            .lock()
            .map_err(|_| "IM task registry unavailable")?
            .spawn(future);
        Ok(())
    }
    fn retain(&self) -> Option<Box<dyn Send + Sync>> {
        self.slot
            .upgrade()
            .map(|slot| Box::new(slot.retain_delivery_for(&self.root)) as Box<dyn Send + Sync>)
    }
}
pub(super) fn original_service(
    coordinator: std::sync::Weak<super::ChannelSessionCoordinator>,
    slot: std::sync::Weak<
        super::input_pump::ChannelInputPumpSlot<
            crate::conversation_input::ConversationInputIdentity,
        >,
    >,
    root: String,
) -> Arc<dyn DeliveryTaskOwner> {
    Arc::new(OriginalService {
        coordinator,
        slot,
        root,
    })
}

impl DeliveryScope {
    pub fn register(&self) -> Result<(), String> {
        match self.owner.as_ref() {
            Some(owner) => owner.register_scope(&self.workspace, &self.conversation),
            None => Ok(()),
        }
    }
    pub async fn phase(&self, id: String) -> echo_agent::error::Result<Option<Phase>> {
        let scope = self.clone();
        crate::chat_event_log::channel_io(move || {
            scope.log.channel_delivery_phase_at(
                &scope.workspace,
                &scope.conversation,
                &scope.root,
                &id,
                Some(
                    scope.origin.get().ok_or(
                        crate::chat_event_log::ChatEventLogError::NativeHistoryReadChanged,
                    )?,
                ),
            )
        })
        .await
        .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?
        .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))
    }
    pub async fn record(&self, fact: Fact) -> echo_agent::error::Result<()> {
        let scope = self.clone();
        let result =
            crate::chat_event_log::channel_io(move || {
                scope.log.record_channel_delivery_at(
                    &scope.workspace,
                    &scope.conversation,
                    &scope.root,
                    fact,
                    Some(scope.origin.get().ok_or(
                        crate::chat_event_log::ChatEventLogError::NativeHistoryReadChanged,
                    )?),
                )
            })
            .await
            .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?
            .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()));
        if result.is_ok()
            && let Some(owner) = self.owner.as_ref()
        {
            owner.notify();
        }
        result
    }
}

async fn select_pending(
    scope: &DeliveryScope,
    channel: &str,
) -> echo_agent::error::Result<(Option<Fact>, Option<SendPermit>, bool)> {
    let mut permit = match scope.owner.as_ref().and_then(|owner| owner.send_gate()) {
        Some(gate) => Some(
            tokio::select! { _=scope.service_cancel.cancelled()=>return Ok((None,None,false)), permit=gate.lock_owned()=>permit },
        ),
        None => None,
    };
    let read = scope.clone();
    let pending = crate::chat_event_log::channel_io(move || {
        read.log.next_channel_delivery_at(
            &read.workspace,
            &read.conversation,
            &read.root,
            Some(
                read.origin
                    .get()
                    .ok_or(crate::chat_event_log::ChatEventLogError::NativeHistoryReadChanged)?,
            ),
        )
    })
    .await
    .map_err(echo_agent::error::ReactError::Other)?
    .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
    if pending.is_none() {
        return Ok((None, None, false));
    }
    let policy = super::outbound::channel_rate_policy(channel);
    let mut fallback = SendSchedule::default();
    let clock = permit.as_deref_mut().unwrap_or(&mut fallback);
    let old = clock.clock;
    let (mut burst, mut next) = old.unwrap_or((
        policy.burst,
        tokio::time::Instant::now() + policy.sustained_interval,
    ));
    super::outbound::await_channel_rate(&mut burst, &mut next, policy, Some(&scope.service_cancel))
        .await;
    if scope.service_cancel.is_cancelled() {
        return Ok((None, None, false));
    }
    // Rate waits can publish a new HITL: select from the journal again after waiting.
    let read = scope.clone();
    let candidate =
        crate::chat_event_log::channel_io(move || {
            let candidate =
                read.log.next_channel_delivery_at(
                    &read.workspace,
                    &read.conversation,
                    &read.root,
                    Some(read.origin.get().ok_or(
                        crate::chat_event_log::ChatEventLogError::NativeHistoryReadChanged,
                    )?),
                )?;
            if let Some(candidate) = candidate.as_ref()
                && !read.log.channel_delivery_is_next(
                    &read.workspace,
                    &read.conversation,
                    &read.root,
                    candidate.id(),
                    Some(read.origin.get().ok_or(
                        crate::chat_event_log::ChatEventLogError::NativeHistoryReadChanged,
                    )?),
                )?
            {
                return Ok(None);
            }
            Ok::<_, crate::chat_event_log::ChatEventLogError>(candidate)
        })
        .await
        .map_err(echo_agent::error::ReactError::Other)?
        .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
    if candidate.is_some() {
        clock.clock = Some((burst, next));
    }
    // An unselected message consumes no rate quota.
    Ok((candidate, permit, pending.is_some()))
}
async fn wait_shared(
    scope: &DeliveryScope,
    changed: &mut Option<tokio::sync::watch::Receiver<u64>>,
) {
    if let Some(changed) = changed.as_mut() {
        tokio::select! { _=scope.service_cancel.cancelled()=>{}, _=changed.changed()=>{} }
    } else {
        tokio::select! { _=scope.service_cancel.cancelled()=>{}, _=tokio::time::sleep(std::time::Duration::from_millis(100))=>{} }
    }
}

pub(super) fn recovered_stream(
    scope: DeliveryScope,
    template: OutboundMessage,
) -> futures::stream::BoxStream<'static, echo_agent::error::Result<OutboundMessage>> {
    async_stream::try_stream! {
        let recover=scope.clone();
        crate::chat_event_log::channel_io(move || recover.log.recover_channel_delivery_attempts_at(&recover.workspace,&recover.conversation,&recover.root,Some(recover.origin.get().ok_or(crate::chat_event_log::ChatEventLogError::NativeHistoryReadChanged)?)))
            .await.map_err(echo_agent::error::ReactError::Other)?.map_err(|error|echo_agent::error::ReactError::Other(error.to_string()))?;
        let mut shared=scope.owner.as_ref().and_then(|owner|owner.subscribe());
        while !scope.service_cancel.is_cancelled() {
            let (next,permit,pending)=select_pending(&scope,&template.channel_id).await?;
            let Some(Fact::Prepared {delivery_id,text,destination,is_hitl})=next else {
                drop(permit);
                if !pending {break;}
                wait_shared(&scope,&mut shared).await;continue;
            };
            if is_hitl {scope.record(Fact::Suppressed {delivery_id}).await?;drop(permit);continue;}
            if destination != template.to {Err(echo_agent::error::ReactError::Other("recovered IM destination mismatch".into()))?;}
            let mut output=template.clone();output.text=text;
            let receipt=Arc::new(SendReceipt {scope:scope.clone(),id:delivery_id.clone(),inner:None,permit:std::sync::Mutex::new(permit),reselect:std::sync::atomic::AtomicBool::new(false)});
            output.send_observer=Some(receipt.clone());
            yield output;
            if scope.phase(delivery_id).await?==Some(Phase::Prepared) && !receipt.reselect.load(std::sync::atomic::Ordering::Acquire) {break;}
        }
    }.boxed()
}

pub(super) fn restore_then_send(
    scope: DeliveryScope,
    template: OutboundMessage,
    projection: Option<
        futures::stream::BoxStream<'static, echo_agent::error::Result<OutboundMessage>>,
    >,
) -> futures::stream::BoxStream<'static, echo_agent::error::Result<OutboundMessage>> {
    async_stream::try_stream! {
        let projection_error = if let Some(projection) = projection {
            let controls = Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
            let (notification, _) = tokio::sync::watch::channel((false, None::<String>));
            prepare_messages(projection, scope.clone(), controls, &notification).await.err()
        } else { None };
        let mut messages = recovered_stream(scope, template);
        while let Some(message) = messages.next().await { yield message?; }
        if let Some(error) = projection_error { Err::<(), _>(error)?; }
    }
    .boxed()
}

struct SendReceipt {
    scope: DeliveryScope,
    id: String,
    inner: Option<Arc<dyn OutboundSendObserver>>,
    permit: std::sync::Mutex<Option<SendPermit>>,
    reselect: std::sync::atomic::AtomicBool,
}

struct MessageIdentity {
    key: String,
    inner: Option<Arc<dyn OutboundSendObserver>>,
}
impl std::fmt::Debug for MessageIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ImMessageIdentity")
    }
}
#[async_trait::async_trait]
impl OutboundSendObserver for MessageIdentity {
    fn delivery_key(&self) -> Option<&str> {
        Some(&self.key)
    }
    fn is_control(&self) -> bool {
        self.inner.as_ref().is_some_and(|inner| inner.is_control())
    }
    async fn started(&self) -> echo_agent::error::Result<bool> {
        match self.inner.as_ref() {
            Some(inner) => inner.started().await,
            None => Ok(true),
        }
    }
    async fn before_network(&self) -> echo_agent::error::Result<bool> {
        match self.inner.as_ref() {
            Some(inner) => inner.before_network().await,
            None => Ok(true),
        }
    }
    async fn finished(&self, outcome: OutboundSendOutcome) -> echo_agent::error::Result<()> {
        if let Some(inner) = self.inner.as_ref() {
            inner.finished(outcome).await?;
        }
        Ok(())
    }
}
pub(super) fn message_identity(
    key: String,
    inner: Option<Arc<dyn OutboundSendObserver>>,
) -> Arc<dyn OutboundSendObserver> {
    Arc::new(MessageIdentity { key, inner })
}

impl std::fmt::Debug for SendReceipt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ImSendReceipt")
            .field("id", &self.id)
            .finish()
    }
}

#[async_trait::async_trait]
impl OutboundSendObserver for SendReceipt {
    fn is_control(&self) -> bool {
        self.inner.as_ref().is_some_and(|inner| inner.is_control())
    }
    fn delivery_key(&self) -> Option<&str> {
        Some(&self.id)
    }
    async fn started(&self) -> echo_agent::error::Result<bool> {
        if self.scope.service_cancel.is_cancelled()
            || self
                .scope
                .owner
                .as_ref()
                .is_some_and(|owner| !owner.admission_open())
        {
            self.permit
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .take();
            return Ok(false);
        }
        if self.scope.phase(self.id.clone()).await? != Some(Phase::Prepared) {
            self.permit
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .take();
            return Ok(false);
        }
        if let Some(inner) = self.inner.as_ref()
            && !inner.started().await?
        {
            self.scope
                .record(Fact::Suppressed {
                    delivery_id: self.id.clone(),
                })
                .await?;
            return Ok(false);
        }
        self.scope
            .record(Fact::Started {
                delivery_id: self.id.clone(),
            })
            .await?;
        Ok(true)
    }

    async fn before_network(&self) -> echo_agent::error::Result<bool> {
        // The receipt pins the original workspace, independent of GUI focus.
        if self.scope.workspace_io.workspace_id() != self.scope.workspace
            || self.scope.phase(self.id.clone()).await? != Some(Phase::Started)
        {
            return Ok(false);
        }
        if self.scope.service_cancel.is_cancelled()
            || self
                .scope
                .owner
                .as_ref()
                .is_some_and(|owner| !owner.admission_open())
        {
            return Ok(false);
        }
        let valid = match self.inner.as_ref() {
            Some(inner) => inner.started().await?,
            None => true,
        };
        if !valid {
            self.scope
                .record(Fact::SuppressedBeforeSend {
                    delivery_id: self.id.clone(),
                })
                .await?;
        }
        if !valid {
            return Ok(false);
        }
        let scope = self.scope.clone();
        let id = self.id.clone();
        let selected =
            crate::chat_event_log::channel_io(move || {
                scope.log.channel_delivery_is_next(
                    &scope.workspace,
                    &scope.conversation,
                    &scope.root,
                    &id,
                    Some(scope.origin.get().ok_or(
                        crate::chat_event_log::ChatEventLogError::NativeHistoryReadChanged,
                    )?),
                )
            })
            .await
            .map_err(echo_agent::error::ReactError::Other)?
            .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
        if !selected {
            self.reselect
                .store(true, std::sync::atomic::Ordering::Release);
        }
        Ok(selected)
    }
    async fn finished(&self, outcome: OutboundSendOutcome) -> echo_agent::error::Result<()> {
        if outcome == OutboundSendOutcome::NotSent {
            // Proven no network effect: preserve the original payload for restart.
            // Explicit Stop withdraws it only after every original sender joins.
            let result = match self.scope.phase(self.id.clone()).await {
                Ok(Some(Phase::Started)) => {
                    self.scope
                        .record(Fact::DeferredBeforeSend {
                            delivery_id: self.id.clone(),
                        })
                        .await
                }
                Ok(_) => Ok(()),
                Err(error) => Err(error),
            };
            self.permit
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .take();
            if let Err(error) = result {
                if let Some(owner) = self.scope.owner.as_ref() {
                    owner.report(format!("IM no-effect receipt journal: {error}"));
                }
                return Err(error);
            }
            return Ok(());
        }
        let delivery_id = self.id.clone();
        let result = self
            .scope
            .record(match outcome {
                OutboundSendOutcome::NotSent => return Ok(()),
                OutboundSendOutcome::Accepted => Fact::Accepted { delivery_id },
                OutboundSendOutcome::Rejected => Fact::Rejected { delivery_id },
                OutboundSendOutcome::Unknown => Fact::Unknown { delivery_id },
            })
            .await;
        self.permit
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        if let Err(error) = result {
            if let Some(owner) = self.scope.owner.as_ref() {
                owner.report(format!("IM receipt journal: {error}"));
            }
            return Err(error);
        }
        if let Some(inner) = self.inner.as_ref() {
            inner.finished(outcome).await?;
        }
        Ok(())
    }
}

pub(super) fn observe_stream(
    mut stream: futures::stream::BoxStream<'static, echo_agent::error::Result<OutboundMessage>>,
    scope: Arc<std::sync::Mutex<Option<DeliveryScope>>>,
) -> futures::stream::BoxStream<'static, echo_agent::error::Result<OutboundMessage>> {
    async_stream::try_stream! {
        let Some(first) = stream.next().await else {
            let current = scope.lock().unwrap_or_else(|error| error.into_inner()).clone();
            if let Some(current) = current { current.record(Fact::ProjectionSettled { delivery_id: format!("echo-projection:{}", current.root) }).await?; }
            return;
        };
        let first = first?;
        let current = scope.lock().unwrap_or_else(|error| error.into_inner()).clone();
        let Some(current) = current else {
            yield first;
            while let Some(item) = stream.next().await { yield item?; }
            return;
        };
        let Some(owner) = current.owner.clone() else {
            // 只有隔离适配器夹具没有原服务；仍保存事实，但不能创建无主后台任务。
            yield first;
            while let Some(item) = stream.next().await { yield item?; }
            return;
        };
        let controls = Arc::new(std::sync::Mutex::new(std::collections::HashMap::<String, Arc<dyn OutboundSendObserver>>::new()));
        let (notification, mut changed) = tokio::sync::watch::channel((false, None::<String>));
        let projection_scope = current.clone();
        let projection_controls = controls.clone();
        let mut template = first.clone();
        template.send_observer = None;
        let source = futures::stream::once(async { Ok(first) }).chain(stream).boxed();
        let retained = owner.retain();
        owner.spawn(Box::pin(async move {
                let _retained = retained;
                let result = prepare_messages(source, projection_scope, projection_controls, &notification).await;
                let error = result.err().map(|error| error.to_string());
                notification.send_replace((true, error.clone()));
                error.map_or(Ok(()), Err)
            })).map_err(echo_agent::error::ReactError::Other)?;
        let _retained = owner.retain();
        let mut shared=current.owner.as_ref().and_then(|owner|owner.subscribe());
        let mut local_open=true;
        loop {
            let state=changed.borrow_and_update().clone();
            if current.service_cancel.is_cancelled() {break;}
            let (next,permit,pending)=select_pending(&current,&template.channel_id).await?;
            if let Some(Fact::Prepared {delivery_id,text,destination,is_hitl})=next {
                if destination!=template.to {Err(echo_agent::error::ReactError::Other("IM frozen destination changed".into()))?;}
                let guard=controls.lock().unwrap_or_else(|error|error.into_inner()).get(&delivery_id).cloned();
                if is_hitl && guard.is_none() {current.record(Fact::Suppressed {delivery_id}).await?;drop(permit);continue;}
                let mut output=template.clone();output.text=text;
                let receipt=Arc::new(SendReceipt {scope:current.clone(),id:delivery_id.clone(),inner:guard,permit:std::sync::Mutex::new(permit),reselect:std::sync::atomic::AtomicBool::new(false)});
                output.send_observer=Some(receipt.clone());
                yield output;
                if current.phase(delivery_id.clone()).await?==Some(Phase::Prepared) {
                    if !receipt.reselect.load(std::sync::atomic::Ordering::Acquire) {break;}
                } else {
                    controls.lock().unwrap_or_else(|error|error.into_inner()).remove(&delivery_id);
                }
                continue;
            }
            drop(permit);
            if state.0 && !pending {if let Some(error)=state.1 {Err(echo_agent::error::ReactError::Other(error))?;}break;}
            tokio::select! {
                _=current.service_cancel.cancelled()=>break,
                result=changed.changed(), if local_open => if result.is_err() {local_open=false;},
                _=wait_shared(&current,&mut shared)=>{},
            }
        }
    }.boxed()
}

pub(super) fn output_id(root: &str, key: &str) -> String {
    use sha2::{Digest, Sha256};
    format!(
        "echo-output:{}:{}",
        root,
        hex::encode(Sha256::digest(key.as_bytes()))
    )
}

async fn prepare_messages(
    mut source: futures::stream::BoxStream<'static, echo_agent::error::Result<OutboundMessage>>,
    scope: DeliveryScope,
    controls: Arc<
        std::sync::Mutex<std::collections::HashMap<String, Arc<dyn OutboundSendObserver>>>,
    >,
    notification: &tokio::sync::watch::Sender<(bool, Option<String>)>,
) -> echo_agent::error::Result<()> {
    let mut ordinal = 0_u64;
    while let Some(item) = source.next().await {
        let mut output = item?;
        ordinal = ordinal.checked_add(1).ok_or_else(|| {
            echo_agent::error::ReactError::Other("IM output ordinal exhausted".into())
        })?;
        let key = output
            .send_observer
            .as_ref()
            .and_then(|observer| observer.delivery_key())
            .map(ToString::to_string)
            .unwrap_or_else(|| format!("notice:{ordinal:020}"));
        let id = output_id(&scope.root, &key);
        let is_hitl = output
            .send_observer
            .as_ref()
            .is_some_and(|observer| observer.is_control());
        if let Some(observer) = output.send_observer.take().filter(|_| is_hitl) {
            controls
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .insert(id.clone(), observer);
        }
        let result = scope
            .record(Fact::Prepared {
                delivery_id: id.clone(),
                text: output.text,
                destination: output.to,
                is_hitl,
            })
            .await;
        if let Err(error) = result {
            controls
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .remove(&id);
            return Err(error);
        }
        notification.send_modify(|_| {});
    }
    scope
        .record(Fact::ProjectionSettled {
            delivery_id: format!("echo-projection:{}", scope.root),
        })
        .await?;
    Ok(())
}

#[cfg(test)]
mod network_admission_tests {
    use super::*;
    #[tokio::test]
    async fn selected_body_yields_before_network_and_remains_resumable_after_hitl()
    -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let log = Arc::new(ChatEventLog::open(
            temp.path().join("events"),
            Default::default(),
        )?);
        let reader = log.channel_reader("global", Some("conversation"), "root")?;
        let origin = Arc::new(std::sync::OnceLock::new());
        origin
            .set(reader.origin()?)
            .map_err(|_| anyhow::anyhow!("origin already set"))?;
        let scope = DeliveryScope {
            log,
            workspace_io: crate::state::ScopedWorkspaceIoReceipt::global_for_test(temp.path()),
            origin,
            workspace: "global".into(),
            conversation: "conversation".into(),
            root: "root".into(),
            owner: None,
            service_cancel: tokio_util::sync::CancellationToken::new(),
        };
        scope
            .record(Fact::ProjectionStarted {
                delivery_id: "echo-projection:root".into(),
                source_after: 0,
                input_identity: None,
                source_epoch: Some("original".into()),
            })
            .await?;
        let prepared = |id: &str, hitl| Fact::Prepared {
            delivery_id: id.into(),
            text: id.into(),
            destination: "peer".into(),
            is_hitl: hitl,
        };
        let receipt = |id: &str| SendReceipt {
            scope: scope.clone(),
            id: id.into(),
            inner: None,
            permit: std::sync::Mutex::new(None),
            reselect: std::sync::atomic::AtomicBool::new(false),
        };
        scope.record(prepared("body", false)).await?;
        let body = receipt("body");
        assert!(body.started().await?);
        scope.record(prepared("question", true)).await?;
        assert!(!body.before_network().await?);
        body.finished(OutboundSendOutcome::NotSent).await?;
        assert_eq!(scope.phase("body".into()).await?, Some(Phase::Prepared));
        assert!(body.reselect.load(std::sync::atomic::Ordering::Acquire));
        let question = receipt("question");
        assert!(question.started().await?);
        assert!(question.before_network().await?);
        question.finished(OutboundSendOutcome::Accepted).await?;
        assert!(body.started().await?);
        assert!(body.before_network().await?);
        body.finished(OutboundSendOutcome::Accepted).await?;
        assert_eq!(scope.phase("body".into()).await?, Some(Phase::Accepted));
        Ok(())
    }
}

#[cfg(test)]
mod observation_recovery_tests {
    use super::*;
    use crate::chat_driver::{ChatDriverEvent, TurnOutcome};
    use crate::conversation_input::{
        ConversationInputAddress, ConversationInputOutcome, ConversationInputService,
    };
    use echo_agent::agent::{
        AgentEvent, AssistantMessageBlock, AssistantPhase, EventEnvelope, EventIdentity,
    };

    fn scope(
        log: Arc<ChatEventLog>,
        origin: crate::chat_event_log::ChannelEventOrigin,
        path: &std::path::Path,
    ) -> anyhow::Result<DeliveryScope> {
        let captured = Arc::new(std::sync::OnceLock::new());
        captured
            .set(origin)
            .map_err(|_| anyhow::anyhow!("original origin already set"))?;
        Ok(DeliveryScope {
            log,
            origin: captured,
            workspace_io: crate::state::ScopedWorkspaceIoReceipt::global_for_test(path),
            workspace: "global".into(),
            conversation: "conversation".into(),
            root: "root".into(),
            owner: None,
            service_cancel: tokio_util::sync::CancellationToken::new(),
        })
    }

    #[tokio::test]
    async fn observation_loss_keeps_original_debt_and_cold_replay_only_prepares_unsent_body()
    -> anyhow::Result<()> {
        for first_complete in [true, false] {
            let temp = tempfile::tempdir()?;
            let path = temp.path().join("events");
            let address = ConversationInputAddress {
                workspace_id: "global".into(),
                conversation_id: "conversation".into(),
            };
            let identity = EventIdentity::new("original-stream", "root")?
                .with_conversation_id("conversation")?;
            let packet = |sequence,
                          text: &str,
                          complete,
                          block_id: &str|
             -> anyhow::Result<ChatDriverEvent> {
                Ok(ChatDriverEvent::Agent(Box::new(EventEnvelope::new(
                    &identity,
                    sequence,
                    None,
                    AgentEvent::AssistantMessage {
                        block: AssistantMessageBlock {
                            provider_source: None,
                            block_id: block_id.into(),
                            request_id: "original-request".into(),
                            sequence,
                            phase: AssistantPhase::Commentary,
                            delta: text.into(),
                            complete,
                            provider: None,
                            reasoning: None,
                        },
                    },
                )?)))
            };
            let (after, original_input, accepted_ids) = {
                let log = Arc::new(ChatEventLog::open(&path, Default::default())?);
                let service = ConversationInputService::new(log.clone());
                let saved = service
                    .submit(
                        address.clone(),
                        "transport-original".into(),
                        "original user request".into(),
                        Vec::new(),
                    )
                    .await?;
                let claimed = service
                    .dispatch_next(&address, "root".into())
                    .await?
                    .ok_or_else(|| anyhow::anyhow!("original input not dispatched"))?;
                let attempt =
                    super::super::channel_input_attempt(&claimed).map_err(anyhow::Error::msg)?;
                service.mailbox_accepted(attempt.clone()).await?;
                service.drained(attempt.clone()).await?;
                let reader = log.channel_reader("global", Some("conversation"), "root")?;
                let after = reader.position();
                let original_origin = reader.origin()?;
                let bound = scope(log.clone(), original_origin.clone(), temp.path())?;
                bound
                    .record(Fact::ProjectionStarted {
                        delivery_id: "echo-projection:root".into(),
                        source_after: after,
                        input_identity: Some(saved.identity.clone()),
                        source_epoch: Some("original".into()),
                    })
                    .await?;
                let first = log.append(
                    "global",
                    Some("conversation"),
                    "root",
                    packet(1, "公开前缀", first_complete, "first")?,
                )?;
                let events = futures::stream::iter(vec![
                    Ok(super::super::ChannelRenderEvent::Origin(original_origin)),
                    Ok(super::super::ChannelRenderEvent::Journaled(Box::new(first))),
                    Ok(super::super::ChannelRenderEvent::ObservationFailed(
                        echo_agent::error::ReactError::ExecutionNotSettled {
                            run_id: "original-run".into(),
                            execution_id: Some("original-execution".into()),
                        },
                    )),
                ])
                .boxed();
                let output = super::super::aggregate_by_sentence(
                    events,
                    "qqbot".into(),
                    "peer".into(),
                    echo_agent::channels::ChatType::Direct,
                )
                .await;
                let (notification, _) = tokio::sync::watch::channel((false, None));
                let failed =
                    prepare_messages(output, bound.clone(), Arc::default(), &notification).await;
                assert!(
                    matches!(failed, Err(echo_agent::error::ReactError::ExecutionNotSettled { run_id, .. }) if run_id == "original-run")
                );
                assert_eq!(
                    log.channel_projection_after("global", "conversation", "root")?,
                    Some(after)
                );
                let mut accepted = Vec::new();
                let mut prefix = Vec::new();
                while let Some(Fact::Prepared {
                    delivery_id, text, ..
                }) = log.next_channel_delivery("global", "conversation", "root")?
                {
                    prefix.push(text);
                    bound
                        .record(Fact::Started {
                            delivery_id: delivery_id.clone(),
                        })
                        .await?;
                    bound
                        .record(Fact::Accepted {
                            delivery_id: delivery_id.clone(),
                        })
                        .await?;
                    accepted.push(delivery_id);
                }
                assert_eq!(
                    prefix
                        .iter()
                        .filter(|text| text.as_str() == "公开前缀")
                        .count(),
                    usize::from(first_complete)
                );
                assert_eq!(
                    prefix.len(),
                    1 + usize::from(first_complete),
                    "an unfinished block was published or the notice was lost"
                );
                bound
                    .record(Fact::Prepared {
                        delivery_id: "unconfirmed-effect".into(),
                        text: "unknown original effect".into(),
                        destination: "peer".into(),
                        is_hitl: false,
                    })
                    .await?;
                bound
                    .record(Fact::Started {
                        delivery_id: "unconfirmed-effect".into(),
                    })
                    .await?;
                bound
                    .record(Fact::Prepared {
                        delivery_id: "safe-undelivered".into(),
                        text: "已确定待发正文".into(),
                        destination: "peer".into(),
                        is_hitl: false,
                    })
                    .await?;
                let unknown = super::super::journal_stream::recovered_source(
                    log.clone(),
                    "global".into(),
                    "conversation".into(),
                    "root".into(),
                    after,
                    None,
                    true,
                );
                let output = super::super::aggregate_by_sentence(
                    unknown,
                    "qqbot".into(),
                    "peer".into(),
                    echo_agent::channels::ChatType::Direct,
                )
                .await;
                let template = OutboundMessage::new(
                    "qqbot",
                    "peer",
                    echo_agent::channels::ChatType::Direct,
                    "",
                );
                let mut restored = restore_then_send(bound.clone(), template, Some(output));
                let delivered = restored.next().await.ok_or_else(|| {
                    anyhow::anyhow!("prepared prefix lost before projection error")
                })??;
                assert_eq!(delivered.text, "已确定待发正文");
                let observer = delivered
                    .send_observer
                    .ok_or_else(|| anyhow::anyhow!("original send receipt missing"))?;
                assert!(observer.started().await?);
                assert!(observer.before_network().await?);
                observer.finished(OutboundSendOutcome::Accepted).await?;
                accepted.push("safe-undelivered".into());
                assert!(
                    matches!(restored.next().await, Some(Err(_))),
                    "finite snapshot was mistaken for physical completion"
                );
                assert!(restored.next().await.is_none());
                assert_eq!(
                    bound.phase("unconfirmed-effect".into()).await?,
                    Some(Phase::Unknown),
                    "original Started did not settle as Unknown before sending prepared work"
                );
                assert_eq!(
                    log.channel_projection_after("global", "conversation", "root")?,
                    Some(after)
                );
                assert!(
                    log.next_channel_delivery("global", "conversation", "root")?
                        .is_none(),
                    "snapshot recovery reopened an accepted prefix"
                );
                log.append(
                    "global",
                    Some("conversation"),
                    "root",
                    packet(
                        2,
                        "后续正文",
                        true,
                        if first_complete { "later" } else { "first" },
                    )?,
                )?;
                service
                    .settle_attempt(&attempt, &TurnOutcome::Completed)
                    .await?;
                (after, saved.identity, accepted)
            };
            let log = Arc::new(ChatEventLog::open(&path, Default::default())?);
            assert_eq!(
                log.channel_projection_after("global", "conversation", "root")?,
                Some(after)
            );
            let original = log.observed_channel_input(original_input.clone()).await?;
            assert_eq!(
                original.receipt.outcome,
                Some(ConversationInputOutcome::Completed)
            );
            assert_eq!(original.receipt.attempt, Some(1));
            let bound = scope(
                log.clone(),
                log.channel_existing_origin("global", "conversation", "root")?,
                temp.path(),
            )?;
            let source = super::super::journal_stream::recovered_source(
                log.clone(),
                "global".into(),
                "conversation".into(),
                "root".into(),
                after,
                original.receipt.outcome.map(|_| TurnOutcome::Completed),
                true,
            );
            let output = super::super::aggregate_by_sentence(
                source,
                "qqbot".into(),
                "peer".into(),
                echo_agent::channels::ChatType::Direct,
            )
            .await;
            let (notification, _) = tokio::sync::watch::channel((false, None));
            prepare_messages(output, bound.clone(), Arc::default(), &notification).await?;
            for id in accepted_ids {
                assert_eq!(
                    bound.phase(id).await?,
                    Some(Phase::Accepted),
                    "replay reopened an accepted effect"
                );
            }
            let Some(Fact::Prepared {
                delivery_id, text, ..
            }) = log.next_channel_delivery("global", "conversation", "root")?
            else {
                return Err(anyhow::anyhow!("late original body was lost"));
            };
            assert_eq!(
                text,
                if first_complete {
                    "后续正文"
                } else {
                    "公开前缀后续正文"
                }
            );
            bound
                .record(Fact::Started {
                    delivery_id: delivery_id.clone(),
                })
                .await?;
            bound.record(Fact::Accepted { delivery_id }).await?;
            assert!(
                log.next_channel_delivery("global", "conversation", "root")?
                    .is_none()
            );
            assert!(
                log.channel_projection_after("global", "conversation", "root")?
                    .is_none()
            );
            let replay = log.replay("global", Some("conversation"), "root", 0)?;
            assert_eq!(
                replay
                    .events
                    .iter()
                    .filter(|event| matches!(event.payload, ChatDriverEvent::Agent(_)))
                    .count(),
                2,
                "output recovery duplicated original execution facts"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn known_failed_or_cancelled_recovery_keeps_original_terminal_payload()
    -> anyhow::Result<()> {
        for cancelled in [true, false] {
            for already_accepted in [true, false] {
                let temp = tempfile::tempdir()?;
                let log = Arc::new(ChatEventLog::open(
                    temp.path().join("events"),
                    Default::default(),
                )?);
                let address = ConversationInputAddress {
                    workspace_id: "global".into(),
                    conversation_id: "conversation".into(),
                };
                let service = ConversationInputService::new(log.clone());
                let saved = service
                    .submit(
                        address.clone(),
                        "original-transport".into(),
                        "original input".into(),
                        Vec::new(),
                    )
                    .await?;
                let claimed = service
                    .dispatch_next(&address, "root".into())
                    .await?
                    .ok_or_else(|| anyhow::anyhow!("original claim missing"))?;
                let attempt =
                    super::super::channel_input_attempt(&claimed).map_err(anyhow::Error::msg)?;
                service.mailbox_accepted(attempt.clone()).await?;
                service.drained(attempt.clone()).await?;
                let reader = log.channel_reader("global", Some("conversation"), "root")?;
                let after = reader.position();
                let bound = scope(log.clone(), reader.origin()?, temp.path())?;
                bound
                    .record(Fact::ProjectionStarted {
                        delivery_id: "echo-projection:root".into(),
                        source_after: after,
                        input_identity: Some(saved.identity.clone()),
                        source_epoch: Some("original".into()),
                    })
                    .await?;
                let identity = EventIdentity::new("original-stream", "root")?
                    .with_conversation_id("conversation")?;
                log.append(
                    "global",
                    Some("conversation"),
                    "root",
                    ChatDriverEvent::Agent(Box::new(EventEnvelope::new(
                        &identity,
                        1,
                        None,
                        AgentEvent::AssistantMessage {
                            block: AssistantMessageBlock {
                                provider_source: None,
                                block_id: "original-public".into(),
                                request_id: "request".into(),
                                sequence: 1,
                                phase: AssistantPhase::Commentary,
                                delta: "原公开正文".into(),
                                complete: true,
                                provider: None,
                                reasoning: None,
                            },
                        },
                    )?)),
                )?;
                let terminal_key = if cancelled {
                    "terminal:cancelled:part:0"
                } else {
                    "terminal:failed:part:0"
                };
                let terminal_id = output_id("root", terminal_key);
                bound
                    .record(Fact::Prepared {
                        delivery_id: terminal_id.clone(),
                        text: "原先已准备的终态正文".into(),
                        destination: "peer".into(),
                        is_hitl: false,
                    })
                    .await?;
                if already_accepted {
                    bound
                        .record(Fact::Started {
                            delivery_id: terminal_id.clone(),
                        })
                        .await?;
                    bound
                        .record(Fact::Accepted {
                            delivery_id: terminal_id.clone(),
                        })
                        .await?;
                }
                let physical = if cancelled {
                    TurnOutcome::Cancelled
                } else {
                    TurnOutcome::Failed(echo_agent::error::AgentFailure::message(
                        "original",
                        "original physical failure",
                    ))
                };
                service.settle_attempt(&attempt, &physical).await?;
                let original = log.observed_channel_input(saved.identity.clone()).await?;
                let restored_outcome = match original.receipt.outcome {
                    Some(ConversationInputOutcome::Cancelled) => TurnOutcome::Cancelled,
                    Some(ConversationInputOutcome::Failed) => {
                        TurnOutcome::Failed(echo_agent::error::AgentFailure::message(
                            "recovered",
                            "different reconstructed failure",
                        ))
                    }
                    _ => return Err(anyhow::anyhow!("original physical outcome changed")),
                };
                let existing = bound.phase(terminal_id).await?.is_some();
                assert!(existing);
                let events = super::super::journal_stream::recovered_source(
                    log.clone(),
                    "global".into(),
                    "conversation".into(),
                    "root".into(),
                    after,
                    Some(restored_outcome),
                    !existing,
                );
                let output = super::super::aggregate_by_sentence(
                    events,
                    "qqbot".into(),
                    "peer".into(),
                    echo_agent::channels::ChatType::Direct,
                )
                .await;
                let template = OutboundMessage::new(
                    "qqbot",
                    "peer",
                    echo_agent::channels::ChatType::Direct,
                    "",
                );
                let mut recovered = restore_then_send(bound.clone(), template, Some(output));
                let mut sent = Vec::new();
                while let Some(message) = recovered.next().await {
                    let message = message?;
                    sent.push(message.text);
                    let observer = message
                        .send_observer
                        .ok_or_else(|| anyhow::anyhow!("original observer missing"))?;
                    assert!(observer.started().await?);
                    assert!(observer.before_network().await?);
                    observer.finished(OutboundSendOutcome::Accepted).await?;
                }
                assert_eq!(
                    sent.iter()
                        .filter(|text| text.as_str() == "原公开正文")
                        .count(),
                    1
                );
                assert_eq!(
                    sent.iter()
                        .filter(|text| text.as_str() == "原先已准备的终态正文")
                        .count(),
                    usize::from(!already_accepted)
                );
                assert!(
                    sent.iter()
                        .all(|text| !text.contains("different reconstructed failure")
                            && !text.contains("无法确认"))
                );
                assert!(
                    log.channel_projection_after("global", "conversation", "root")?
                        .is_none()
                );
                let same = log.observed_channel_input(saved.identity.clone()).await?;
                assert_eq!(same.receipt.attempt, Some(1));
                assert_eq!(same.receipt.outcome, original.receipt.outcome);
            }
        }
        Ok(())
    }
}
