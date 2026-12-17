use super::*;

#[tokio::test]
async fn idle_policy_preserves_duration_across_disable_and_rejects_stale_revision()
-> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let state = super::tests::state(root.path()).await?;
    let runtime = ChannelRuntime::new(&state);
    let rev = state.config.configuration_revision();
    let before = runtime.configuration().await.map_err(anyhow::Error::msg)?;
    assert_eq!(before["session"]["auto_reset"], true);
    assert!(
        runtime
            .save_session_settings(rev.clone(), true, 0)
            .await
            .is_err()
    );
    let next = runtime
        .save_session_settings(rev.clone(), false, 35)
        .await
        .map_err(anyhow::Error::msg)?;
    assert_eq!(
        next["session"],
        json!({"timeout_minutes":35,"auto_reset":false})
    );
    assert!(runtime.save_session_settings(rev, true, 60).await.is_err());
    let cfg = crate::config::load_config_file(&root.path().join("eko.yaml"))
        .map_err(anyhow::Error::msg)?;
    assert!(!cfg.channels.session.auto_reset);
    assert_eq!(cfg.channels.session.timeout_minutes, 35);
    assert_eq!(
        session_for_channel(&cfg.channels.session).timeout,
        std::time::Duration::MAX
    );
    let revision = state.config.configuration_revision();
    runtime
        .save_session_settings(revision, true, 35)
        .await
        .map_err(anyhow::Error::msg)?;
    let cfg = state.config.configuration_snapshot().await.0;
    assert_eq!(
        session_for_channel(&cfg.channels.session).timeout,
        std::time::Duration::from_secs(2100)
    );
    Ok(())
}

#[tokio::test]
async fn callbacks_only_report_listener_and_stop_closes_original_socket() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let state = super::tests::state(root.path()).await?;
    let mut runtime = ChannelRuntime::new(&state);
    let token_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    runtime.feishu_fixture_address = Some(token_listener.local_addr()?);
    let shutdown = tokio_util::sync::CancellationToken::new();
    let close = shutdown.clone();
    let calls = Arc::new(std::sync::atomic::AtomicUsize::default());
    let counter = calls.clone();
    let token_server = tokio::spawn(async move {
        let api = axum::Router::new().fallback(move || async move {
            counter.fetch_add(1, Ordering::SeqCst);
            axum::Json(json!({"code":0,"tenant_access_token":"local-token","expire":7200}))
        });
        axum::serve(token_listener, api)
            .with_graceful_shutdown(close.cancelled_owned())
            .await
    });
    for channel in [
        ManagedChannel::Feishu,
        ManagedChannel::Qqbot,
        ManagedChannel::Dingtalk,
    ] {
        let id = channel.id();
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = socket.local_addr()?;
        let mut patch = json!({"channel":id,"expected_revision":state.config.configuration_revision(),"enabled":true,"app_id":"12345","secret":{"action":"set","value":"hidden-app-secret"},"mode":"webhook","webhook_bind":addr.to_string(),"webhook_path":"/events"});
        let key = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        if id != "qqbot" {
            patch["verification_token"] = json!({"action":"set","value":"callback-token"});
            patch["encrypt_key"] = json!({"action":"set","value":key});
        }
        let saved = runtime
            .save_configuration(serde_json::from_value(patch)?)
            .await
            .map_err(anyhow::Error::msg)?;
        let section = if id == "qqbot" { "qq" } else { id };
        assert_eq!(saved[section]["mode"], "webhook");
        for hidden in ["hidden-app-secret", "callback-token", key] {
            assert!(!saved.to_string().contains(hidden));
        }
        assert!(runtime.handle(id).map_err(anyhow::Error::msg)?.is_none());
        let rev = state.config.configuration_revision();
        drop(socket);
        runtime
            .control(
                channel,
                rev.clone(),
                None,
                None,
                ChannelControlAction::Start,
            )
            .await
            .map_err(anyhow::Error::msg)?;
        let handle = runtime
            .handle(id)
            .map_err(anyhow::Error::msg)?
            .ok_or_else(|| anyhow::anyhow!("missing handle"))?;
        let epoch = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let snapshot = handle.management_snapshot().await;
                if snapshot.transport.phase == ChannelTransportPhase::Ready {
                    assert_eq!(
                        snapshot.transport.evidence,
                        Some(ChannelTransportEvidence::LocalWebhookListener)
                    );
                    break snapshot.mutation_epoch.to_string();
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await?;
        let reply = reqwest::Client::builder()
            .no_proxy()
            .build()?
            .post(format!("http://{addr}/events"))
            .json(&json!({"op":0,"header":{"token":"wrong"}}))
            .send()
            .await?;
        assert!(reply.status().is_client_error());
        runtime
            .control(
                channel,
                rev.clone(),
                Some(epoch),
                Some(rev),
                ChannelControlAction::Stop,
            )
            .await
            .map_err(anyhow::Error::msg)?;
        assert!(handle.management_snapshot().await.shutdown_settled);
        assert!(tokio::net::TcpStream::connect(addr).await.is_err());
    }
    shutdown.cancel();
    token_server.await??;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    runtime
        .shutdown_and_wait()
        .await
        .map_err(anyhow::Error::msg)?;
    Ok(())
}
