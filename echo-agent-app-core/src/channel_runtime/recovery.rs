//! 06c：渠道输入发现、盘点与启动恢复（从 `channel_runtime.rs` 原样搬移）。
//!
//! 原 `channel_input_scopes` / `channel_input_inventory` / `channel_provider_input`、
//! coordinator 的 recovery 两段与 `ChannelSessionWake::start_after_abandon`。

#[allow(unused_imports)]
use super::*;

#[allow(unused_imports)]
use super::commands::*;

#[allow(unused_imports)]
use super::execution::*;

#[allow(unused_imports)]
use super::ingress::*;

#[allow(unused_imports)]
use super::session::*;

impl ChannelSessionCoordinator {
    pub(super) fn claim_recovery_identity(
        claims: &std::sync::Mutex<ChannelRecoveryClaims>,
        transport_epoch: u64,
        identity: &crate::conversation_input::ConversationInputIdentity,
    ) -> Result<bool, String> {
        let mut claims = claims
            .lock()
            .map_err(|_| "original recovery claim owner unavailable".to_string())?;
        if claims.transport_epoch != Some(transport_epoch) {
            claims.transport_epoch = Some(transport_epoch);
            claims.identities.clear();
        }
        Ok(claims.identities.insert(identity.clone()))
    }

    pub(super) fn start_channel_recovery_initialization(
        &self,
        state: Arc<crate::state::AppState>,
        runtime: crate::state::ScopedChatRuntime,
        handler: Arc<dyn echo_agent::channels::MessageHandler>,
        handle: echo_agent::channels::ChannelHandle,
        account_id: String,
        generation: String,
    ) -> Result<(), String> {
        let cancel = self
            .ingress_service_cancel
            .lock()
            .map_err(|_| "channel service token unavailable".to_string())?
            .clone()
            .ok_or_else(|| "channel service did not bind before recovery".to_string())?;
        let tasks = self
            .input_pump_tasks
            .lock()
            .map_err(|_| "original channel task owner unavailable".to_string())?;
        if tasks.shutting_down || cancel.is_cancelled() {
            return Err("channel service closed before recovery".to_string());
        }
        let recovery_claims = Arc::clone(&self.recovery_claims);
        tasks.tasks.lock().map_err(|_| "original channel JoinSet unavailable".to_string())?.spawn(async move {
            #[cfg(test)]
            trace_channel_boundary("recovery-init.enter");
            let observation = handle.transport_status().await;
            let epoch = observation.mutation_epoch;
            let mut observed = observation.receiver.ok_or_else(|| "original Weixin Ready observation unavailable".to_string())?;
            loop {
                let ready = {
                    let snapshot = observed.borrow_and_update();
                    snapshot.phase == echo_agent::channels::ChannelTransportPhase::Ready
                        && snapshot.evidence == Some(echo_agent::channels::ChannelTransportEvidence::WeixinAuthenticatedPoll)
                };
                if ready { break; }
                tokio::select! {
                    _ = cancel.cancelled() => return Ok(()),
                    changed = observed.changed() => changed.map_err(|_| "original Weixin Ready source closed".to_string())?,
                }
            }
            if cancel.is_cancelled() || handle.management_snapshot().await.mutation_epoch != epoch { return Ok(()); }
            let (candidates, inventory_complete) = channel_input_inventory(&state,&runtime,true).await?;
            for (runtime,input) in candidates {
                if cancel.is_cancelled() { return Ok(()); }
                let Some(binding) = input.payload.channel_binding.as_ref() else { continue; };
                if binding.account_id != account_id || binding.credential_generation != generation { continue; }
                let owns_recovery_claim = Self::claim_recovery_identity(
                    &recovery_claims,
                    epoch,
                    &input.receipt.identity,
                )?;
                if !owns_recovery_claim { continue; }
                // Retained terminal DATA exists for provider deduplication, not
                // another recovery attempt. Preserve its original outcome.
                if channel_input_has_terminal_fact(&input.receipt) {
                    let Some(root) = input.receipt.turn_id.as_deref() else { continue; };
                    let log = runtime.chat_events();
                    let workspace = input.receipt.identity.address.workspace_id.clone();
                    let conversation = input.receipt.identity.address.conversation_id.clone();
                    let root = root.to_string();
                    let debt = tokio::task::spawn_blocking(move || log.channel_delivery_debt(&workspace, &conversation, &root))
                        .await.map_err(|error| error.to_string())?.map_err(|error| error.to_string())?;
                    if !debt { continue; }
                }
                // The SAME private admission path distinguishes a current live
                // route from lost RAM and performs the original journal proof.
                // A separate precheck here could mark a freshly started live
                // owner uncertain while the first authenticated poll admits it.
                let target = echo_agent::channels::weixin::encode_target(&binding.account_id, &binding.peer_id).map_err(|error| error.to_string())?;
                let inbound = echo_agent::channels::InboundMessage::new("weixin", target.clone(), &target,
                    echo_agent::channels::ChatType::Direct, input.payload.text.clone(), binding.provider_message_id.clone());
                let (receipt, observed_receipt) = echo_agent::channels::channel_ingress_receipt();
                // The same SessionHandler creates the fresh incarnation/fence.
                // This local observation never advances a provider cursor.
                if let Err(error) = handler.admit_with_ingress(inbound, cancel.child_token(), receipt).await {
                    if cancel.is_cancelled() { return Ok(()); }
                    if channel_input_has_terminal_fact(&input.receipt) {
                        tracing::warn!(%error,"original terminal reply recovery remains unconfirmed; business receipt retained");
                        continue;
                    }
                    runtime.chat_events().mark_channel_input_uncertain_checked(input.receipt.identity.clone(), Some(input.receipt.queue_revision),
                        format!("original channel recovery route was not admitted: {error}")).await.map_err(|error| error.to_string())?;
                }
                drop(observed_receipt);
            }
            if !inventory_complete { return Err("original channel stream discovery isolated uncertain history".to_string()); }
            #[cfg(test)]
            trace_channel_boundary("recovery-init.return-ok");
            Ok(())
        });
        Ok(())
    }
}

#[cfg(feature = "channels")]
pub(super) async fn channel_input_scopes(
    state: &crate::state::AppState,
    default: &crate::state::ScopedChatRuntime,
) -> Result<(Vec<ChannelInputScope>, bool), String> {
    let mut scopes = std::collections::BTreeMap::new();
    let global = state.workspace_access().global_chat_runtime();
    let global = if default.execution_scope().workspace_id() == "global" {
        default
    } else {
        &global
    };
    scopes.insert("global".into(), ChannelInputScope::captured(global));
    let registry = state.workspace.registry.clone();
    let (listed, registry_complete) = state
        .session
        .product_data_io
        .run("discover original channel storage scopes", move || {
            registry.list_with_completeness()
        })
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())?;
    let registered = listed
        .iter()
        .map(|workspace| workspace.id.to_string())
        .collect::<std::collections::HashSet<_>>();
    let mut complete = registry_complete;
    for workspace in listed {
        if scopes.contains_key(workspace.id.as_str()) {
            continue;
        }
        let generation = workspace.opaque_product_data_generation();
        match state
            .workspace_access()
            .channel_chat_events_for_generation(workspace.id.as_str(), &generation)
            .await
        {
            Ok(Some(log)) => {
                scopes.insert(
                    workspace.id.to_string(),
                    ChannelInputScope {
                        workspace_id: workspace.id.to_string(),
                        workspace_generation: generation,
                        log,
                    },
                );
            }
            Ok(None) => {}
            Err(error) => {
                complete = false;
                tracing::warn!(%error,"original channel local storage discovery remains incomplete");
            }
        }
    }
    // Registry list isolates missing/bad manifests. Include every already
    // loaded basic Host to avoid mistaking its saved provider identity as new.
    // This capability is readable, but a missing registration never grants a
    // claim; the original registered generation is still required at execution.
    for activity in state
        .workspace
        .runtimes
        .activity_snapshot()
        .await
        .map_err(|error| error.to_string())?
    {
        if !registered.contains(activity.workspace_id.as_str()) {
            complete = false;
        }
        if scopes.contains_key(activity.workspace_id.as_str()) {
            continue;
        }
        if let Some(host) = state
            .workspace
            .runtimes
            .loaded_host(&activity.workspace_id)
            .await
        {
            match state
                .workspace
                .runtimes
                .acquire_control_for_host(&host)
                .await
            {
                Ok(lease) => {
                    let workspace = host.workspace().await;
                    let log = Arc::new(
                        host.resources()
                            .chat_events()
                            .retaining(lease.io_lifetime()),
                    );
                    scopes.insert(
                        activity.workspace_id.to_string(),
                        ChannelInputScope {
                            workspace_id: activity.workspace_id.to_string(),
                            workspace_generation: workspace.opaque_product_data_generation(),
                            log,
                        },
                    );
                }
                Err(error) => {
                    complete = false;
                    tracing::warn!(%error,"original loaded channel storage could not be retained");
                }
            }
        } else {
            complete = false;
        }
    }
    Ok((scopes.into_values().collect(), complete))
}

/// Full operator/test inventory is explicit. Startup/pump/Stop use only the
/// original current recovery rows, never all retained settled input bodies.
#[cfg(feature = "channels")]
pub(super) async fn channel_input_inventory(
    state: &crate::state::AppState,
    default: &crate::state::ScopedChatRuntime,
    recovery_only: bool,
) -> Result<
    (
        Vec<(
            ChannelInputScope,
            crate::conversation_input::ConversationInputProjection,
        )>,
        bool,
    ),
    String,
> {
    let (scopes, mut complete) = channel_input_scopes(state, default).await?;
    let mut inputs = Vec::new();
    for scope in scopes {
        let read = if recovery_only {
            scope.log.channel_recovery_input_bindings().await
        } else {
            scope.log.channel_input_bindings().await
        };
        match read {
            Ok((rows, scope_complete)) => {
                complete &= scope_complete;
                for row in rows {
                    if row.receipt.identity.address.workspace_id == scope.workspace_id {
                        inputs.push((scope.clone(), row));
                    } else {
                        complete = false;
                    }
                }
            }
            Err(error) => {
                complete = false;
                tracing::warn!(%error,"original channel current input discovery remains incomplete");
            }
        }
    }
    Ok((inputs, complete))
}

/// Provider dedup checks only the original stable ID in each current physical
/// namespace. Neither a SQL failure nor a missing manifest is proof of absence.
#[cfg(feature = "channels")]
pub(super) async fn channel_provider_input(
    state: &crate::state::AppState,
    default: &crate::state::ScopedChatRuntime,
    conversation: &str,
    account: &str,
    generation: &str,
    peer: &str,
    provider: &str,
) -> Result<
    (
        Option<crate::conversation_input::ConversationInputProjection>,
        bool,
    ),
    String,
> {
    let (scopes, mut complete) = channel_input_scopes(state, default).await?;
    let provider_identity = serde_json::to_string(&("weixin", account, generation, peer, provider))
        .map_err(|error| error.to_string())?;
    let mut selected = None;
    for scope in scopes {
        let address = channel_input_address(&scope.workspace_id, conversation);
        let input_id = crate::conversation_input::stable_scoped_input_id(
            &address,
            crate::conversation_input::ConversationInputSource::Channel,
            &provider_identity,
        )
        .map_err(|error| error.to_string())?;
        match scope.log.channel_input_by_id(&address, &input_id).await {
            Ok(Some(input)) => {
                let binding = input.payload.channel_binding.as_ref().ok_or_else(|| {
                    "saved provider input has no original channel binding".to_string()
                })?;
                if binding.channel_id != "weixin"
                    || binding.account_id != account
                    || binding.credential_generation != generation
                    || binding.peer_id != peer
                    || binding.provider_message_id != provider
                {
                    return Err(
                        "saved provider input binding conflicts with its original stable ID".into(),
                    );
                }
                input
                    .payload
                    .validate_channel_digest(&address)
                    .map_err(|error| error.to_string())?;
                if selected.is_some() {
                    return Err("provider message has ambiguous original input identities".into());
                }
                selected = Some(input);
            }
            Ok(None) => {}
            Err(error) => {
                complete = false;
                tracing::warn!(%error,"original provider current point lookup remains incomplete");
            }
        }
    }
    Ok((selected, complete))
}

#[cfg(feature = "channels")]
impl ChannelSessionWake {
    /// Wake the original pump after an operator abandoned one pending input.
    /// Deriving the address from the retained instance keeps this action on
    /// the original conversation instead of the current GUI selection.
    pub(super) async fn start_after_abandon(&self) -> Result<&'static str, String> {
        let instance = self
            .wiring
            .session_instance
            .as_ref()
            .ok_or_else(|| "original channel session instance unavailable".to_string())?;
        let slot = self
            .wiring
            .reply_slot
            .clone()
            .ok_or_else(|| "original channel pump slot unavailable".to_string())?;
        let workspace_id = self
            .wiring
            .bound_control_runtime
            .as_ref()
            .map(|runtime| runtime.execution_scope().workspace_id().to_string())
            .ok_or_else(|| "original channel workspace is unavailable".to_string())?;
        let conversation = AppChannelMessageHandler::conversation_id(
            instance.channel_id(),
            instance.conversation_id(),
            instance.sender_id(),
        );
        let agent_conversation = AppChannelMessageHandler::agent_conversation_id(
            &conversation,
            &instance.incarnation_id(),
        );
        let cache_id =
            AppChannelMessageHandler::cache_user_id(&conversation, &instance.incarnation_id());
        let coordinator = self
            .wiring
            .coordinator
            .upgrade()
            .ok_or_else(|| "original channel session coordinator unavailable".to_string())?;
        start_channel_input_pump_with(
            &coordinator,
            slot,
            &self.wiring,
            crate::conversation_input::ConversationInputAddress {
                workspace_id,
                conversation_id: conversation,
            },
            agent_conversation,
            cache_id,
        )
        .await
    }
}
