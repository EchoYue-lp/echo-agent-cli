//! 06c：`channel_runtime::original_composition_tests` 原样搬移（3 个测试；`channel_session_config` 在 root）。

use super::*;
use anyhow::Result;
use std::sync::atomic::{AtomicUsize, Ordering};
#[cfg(feature = "channels")]
struct ResetProbe {
    calls: Arc<AtomicUsize>,
}

#[cfg(feature = "channels")]
struct SenderSessionProbe {
    generation: usize,
}

#[cfg(feature = "channels")]
#[async_trait::async_trait]
impl echo_agent::channels::MessageHandler for ResetProbe {
    async fn handle(
        &self,
        message: echo_agent::channels::InboundMessage,
    ) -> echo_agent::error::Result<echo_agent::channels::OutboundMessage> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(echo_agent::channels::OutboundMessage::new(
            message.channel_id,
            message.chat_id,
            message.chat_type,
            "app-owned-reset",
        ))
    }

    async fn reply(
        &self,
        _message: echo_agent::channels::OutboundMessage,
    ) -> echo_agent::error::Result<()> {
        Ok(())
    }
}

#[cfg(feature = "channels")]
#[async_trait::async_trait]
impl echo_agent::channels::MessageHandler for SenderSessionProbe {
    async fn handle(
        &self,
        message: echo_agent::channels::InboundMessage,
    ) -> echo_agent::error::Result<echo_agent::channels::OutboundMessage> {
        Ok(echo_agent::channels::OutboundMessage::new(
            &message.channel_id,
            message.reply_target(),
            message.chat_type,
            self.generation.to_string(),
        ))
    }

    async fn reply(
        &self,
        _message: echo_agent::channels::OutboundMessage,
    ) -> echo_agent::error::Result<()> {
        Ok(())
    }
}

#[cfg(feature = "channels")]
#[tokio::test]
async fn production_session_config_forwards_reset_to_app_handler() -> Result<()> {
    use echo_agent::channels::{ChatType, InboundMessage, MessageHandler, SessionHandler};
    use futures::StreamExt;

    let calls = Arc::new(AtomicUsize::new(0));
    let factory_calls = Arc::clone(&calls);
    let handler = SessionHandler::new(
        channel_session_config(30),
        move |_instance: &echo_agent::channels::ChannelSessionInstance| {
            Box::new(ResetProbe {
                calls: Arc::clone(&factory_calls),
            }) as Box<dyn MessageHandler>
        },
    );
    let mut stream = handler
        .handle_stream(InboundMessage::new(
            "test-channel",
            "sender",
            "conversation",
            ChatType::Direct,
            "/reset",
            "message",
        ))
        .await?;
    let response = stream
        .next()
        .await
        .ok_or_else(|| anyhow::anyhow!("session handler returned an empty reset stream"))??;

    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(response.text, "app-owned-reset");
    Ok(())
}

#[cfg(feature = "channels")]
#[tokio::test]
async fn production_session_config_isolates_group_senders_and_reuses_each_sender() -> Result<()> {
    use echo_agent::channels::{ChatType, InboundMessage, MessageHandler, SessionHandler};

    let created = Arc::new(AtomicUsize::new(0));
    let factory_created = Arc::clone(&created);
    let handler = SessionHandler::new(
        channel_session_config(30),
        move |_instance: &echo_agent::channels::ChannelSessionInstance| {
            let generation = factory_created
                .fetch_add(1, Ordering::SeqCst)
                .saturating_add(1);
            Box::new(SenderSessionProbe { generation }) as Box<dyn MessageHandler>
        },
    );
    let message = |sender_id: &str, message_id: &str| {
        InboundMessage::new(
            "test-channel",
            sender_id,
            "shared-group",
            ChatType::Group,
            "hello",
            message_id,
        )
    };

    let alice_first = handler.handle(message("alice", "m1")).await?;
    let bob = handler.handle(message("bob", "m2")).await?;
    let alice_second = handler.handle(message("alice", "m3")).await?;
    assert_eq!(alice_first.text, "1");
    assert_eq!(bob.text, "2");
    assert_eq!(alice_second.text, "1");
    assert_eq!(handler.active_sessions(), 2);
    assert_eq!(created.load(Ordering::SeqCst), 2);
    Ok(())
}

#[cfg(feature = "channels")]
struct LifecycleProbeChannel {
    id: &'static str,
    fail_start: bool,
    fail_stop: bool,
    stops: Arc<AtomicUsize>,
}

#[cfg(feature = "channels")]
fn channel_test_error(message: impl Into<String>) -> echo_agent::error::ReactError {
    echo_agent::error::ReactError::Channel(Box::new(echo_agent::error::ChannelError::Other(
        message.into(),
    )))
}

#[cfg(feature = "channels")]
static LIFECYCLE_PROBE_CAPABILITIES: echo_agent::channels::ChannelCapabilities =
    echo_agent::channels::ChannelCapabilities {
        chat_types: &[echo_agent::channels::ChatType::Direct],
        supports_media: false,
        supports_threads: false,
    };

#[cfg(feature = "channels")]
#[async_trait::async_trait]
impl echo_agent::channels::ChannelPlugin for LifecycleProbeChannel {
    fn id(&self) -> &str {
        self.id
    }

    fn capabilities(&self) -> &echo_agent::channels::ChannelCapabilities {
        &LIFECYCLE_PROBE_CAPABILITIES
    }

    async fn start(
        &mut self,
        _handler: Arc<dyn echo_agent::channels::MessageHandler>,
    ) -> echo_agent::error::Result<()> {
        if self.fail_start {
            Err(channel_test_error(format!("{} start failure", self.id)))
        } else {
            Ok(())
        }
    }

    async fn stop(&mut self) -> echo_agent::error::Result<()> {
        self.stops.fetch_add(1, Ordering::SeqCst);
        if self.fail_stop {
            Err(channel_test_error(format!("{} stop failure", self.id)))
        } else {
            Ok(())
        }
    }

    async fn send(
        &self,
        _message: echo_agent::channels::OutboundMessage,
    ) -> echo_agent::error::Result<()> {
        Ok(())
    }
}

#[cfg(feature = "channels")]
#[tokio::test]
async fn real_channel_manager_drains_and_aggregates_start_and_stop_failures() -> Result<()> {
    use echo_agent::channels::{ChannelManager, MessageHandler};

    let start_stops = Arc::new(AtomicUsize::new(0));
    let stop_stops = Arc::new(AtomicUsize::new(0));
    let mut manager = ChannelManager::new();
    manager.register(Box::new(LifecycleProbeChannel {
        id: "start-fails",
        fail_start: true,
        fail_stop: false,
        stops: Arc::clone(&start_stops),
    }))?;
    manager.register(Box::new(LifecycleProbeChannel {
        id: "stop-fails",
        fail_start: false,
        fail_stop: true,
        stops: Arc::clone(&stop_stops),
    }))?;

    let starts = manager
        .start_all(|_| {
            Arc::new(ResetProbe {
                calls: Arc::new(AtomicUsize::new(0)),
            }) as Arc<dyn MessageHandler>
        })
        .await;
    let start_failures = starts
        .into_iter()
        .filter_map(|result| {
            result
                .result
                .err()
                .map(|error| format!("{}: {error}", result.channel_id))
        })
        .collect::<Vec<_>>();
    let stop_result = manager.stop_all().await.map_err(anyhow::Error::from);
    assert!(
        start_failures
            .iter()
            .any(|message| message.contains("start-fails"))
    );
    let error = stop_result
        .err()
        .ok_or_else(|| anyhow::anyhow!("stop failure was not reported"))?;

    assert_eq!(start_stops.load(Ordering::SeqCst), 1);
    assert_eq!(stop_stops.load(Ordering::SeqCst), 1);
    assert!(error.to_string().contains("stop-fails"));
    Ok(())
}
