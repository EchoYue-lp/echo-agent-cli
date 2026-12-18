//! 仅替换钉钉服务地址与模型，验证应用原配置、会话、投递和停机路径。
use super::*;
use echo_agent::channels::integration::channels::dingtalk::test_support::Fixture;
use tokio::time::{Duration, timeout};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dingtalk_managed_stream_dispatches_once_and_settles() -> anyhow::Result<()> {
    for group in [false, true] {
        // 还要覆盖初始化和等待关闭回执。未收到真实结算时明确失败，避免整批测试无限挂起。
        timeout(Duration::from_secs(90), exercise_stream(group))
            .await
            .map_err(|_| {
                anyhow::anyhow!("钉钉本地测试未在限时内完成初始化、收发及关闭，group={group}")
            })??;
    }
    Ok(())
}

async fn exercise_stream(group: bool) -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let answer = "Echo 钉钉通道测试答复";
    let llm = Arc::new(echo_agent::testing::MockLlmClient::new().with_responses([
        r#"{"intent":"FALLBACK","skill":null,"confidence":1.0}"#,
        answer,
    ]));
    let (mut lifecycle, state) =
        super::weixin_auth::a2_consumer_tests::application(temp.path(), llm.clone()).await?;
    let fixture = Fixture::start().await.map_err(anyhow::Error::msg)?;
    let mut channels = ChannelRuntime::new(&state);
    channels.dingtalk_fixture_address = Some(fixture.api_address);
    let channels = Arc::new(channels);
    lifecycle.bind_channel_runtime(channels.clone());
    let observed = timeout(Duration::from_secs(30), async {
        let revision = state.config.configuration_snapshot().await.1;
        let patch = json!({
            "channel":"dingtalk", "expected_revision":revision, "enabled":true,
            "app_id":"ding-fixture", "secret":{"action":"set","value":"local-fixture-secret"}
        });
        let saved = channels.save_configuration(serde_json::from_value(patch)?).await.map_err(anyhow::Error::msg)?;
        let revision = saved["revision"].as_str().ok_or_else(|| anyhow::anyhow!("missing revision"))?;
        channels.control(ManagedChannel::Dingtalk, revision.to_string(), None, None, ChannelControlAction::Start).await.map_err(anyhow::Error::msg)?;
        let chat = if group { "ding-group" } else { "ding-direct" };
        let mut body = json!({
            "conversationId":chat, "conversationType":if group { "2" } else { "1" },
            "senderStaffId":"user", "senderId":"opaque", "msgId":format!("message-{chat}"),
            "msgtype":"text","text":{"content":"请用中文打招呼"},
            "sessionWebhook":format!("http://{}/robot/sendBySession?session=test-only",fixture.api_address),
            "sessionWebhookExpiredTime":chrono::Utc::now().timestamp_millis() + 600_000,
        });
        for id in ["ignored", "first", "duplicate"] {
            if !group && id == "ignored" { continue; }
            body["isInAtList"] = json!(group && id != "ignored");
            fixture.send(json!({
                "type":"CALLBACK","headers":{"topic":"/v1.0/im/bot/messages/get","messageId":id},
                "data":body.to_string()
            })).map_err(anyhow::Error::msg)?;
            let ack = fixture.ack_for(id).await.map_err(anyhow::Error::msg)?;
            anyhow::ensure!(ack["code"] == 200);
            if id == "ignored" {
                anyhow::ensure!(llm.call_count() == 0 && fixture.replies().is_empty());
            }
        }
        fixture.wait_for_reply(answer).await;
        let options=channels.notification_options("global").await.map_err(anyhow::Error::msg)?;
        anyhow::ensure!(options["connections"]["dingtalk"]=="connected");
        let contact=options["contacts"].as_array().and_then(|c|c.first()).ok_or_else(||anyhow::anyhow!("缺少钉钉候选会话"))?;
        anyhow::ensure!(contact["channel"]=="dingtalk"&&contact["group"]==group);
        anyhow::ensure!(contact["peer"]==if group{chat}else{"user"});
        anyhow::ensure!(!options.to_string().contains("test-only")&&!options.to_string().contains("local-fixture-secret"));
        let choice=json!({"channel":"dingtalk","revision":options["revision"],"contact":contact["key"]});
        let selected=channels.selected_notification("task".into(),"definition".into(),"global".into(),serde_json::from_value(choice.clone())?).await.map_err(anyhow::Error::msg)?;
        anyhow::ensure!(selected.source.as_ref().is_some_and(|s|s.channel=="dingtalk"&&s.group==group));
        anyhow::ensure!(channels.selected_notification("task".into(),"definition".into(),"other".into(),serde_json::from_value(choice)?).await.is_err());
        let source=selected.source.as_ref().ok_or_else(||anyhow::anyhow!("没有钉钉通知来源"))?;
        let accepted=channels.source_notification(source,Some("通知测试")).await.map_err(anyhow::Error::msg)?;
        anyhow::ensure!(accepted);
        let notices=fixture.notifications();
        anyhow::ensure!(notices.len()==1);
        let sent=notices.first().ok_or_else(||anyhow::anyhow!("未发送到钉钉主动通知接口"))?;
        if group {anyhow::ensure!(sent["openConversationId"]==chat)}else{anyhow::ensure!(sent["userIds"]==json!(["user"]))}
        anyhow::ensure!(sent["robotCode"]=="ding-fixture");
        let status = channels.status().await.map_err(anyhow::Error::msg)?;
        anyhow::ensure!(status["channels"].as_array().is_some_and(|rows| rows.iter().any(|row| {
            row["id"] == "dingtalk" && row["transport"]["phase"] == "ready"
                && row["transport"]["evidence"] == "dingtalk_stream_connected"
        })));
        anyhow::ensure!(!status.to_string().contains("test-only"));
        Ok::<_, anyhow::Error>(())
    }).await;
    let settled = lifecycle
        .settle(crate::runtime::ApplicationLifecycleReason::Shutdown, None)
        .await
        .wait_final()
        .await;
    let replies = fixture.replies();
    fixture.shutdown().await.map_err(anyhow::Error::msg)?;
    observed??;
    anyhow::ensure!(settled.is_clean(), "{settled:?}");
    anyhow::ensure!(llm.call_count() == 2, "unexpected number of model calls");
    anyhow::ensure!(
        replies
            .iter()
            .filter(|body| body["msgtype"] == "markdown"
                && body["markdown"]["text"]
                    .as_str()
                    .is_some_and(|text| text.contains(answer)))
            .count()
            == 1
    );
    Ok(())
}
