use super::*;
use crate::chat_driver::ChatSink;
use echo_agent::agent::{AssistantPreviewEvent, AssistantPreviewRequest, AssistantPreviewSink};

#[test]
fn journaled_preview_is_owned_and_never_uses_durable_or_deferred_paths() -> anyhow::Result<()> {
    struct PreviewSurface {
        callback: AssistantPreviewSink,
        identities: Arc<Mutex<Vec<echo_agent::agent::EventIdentity>>>,
    }

    impl ChatSink for PreviewSurface {
        fn on_event(&self, _event: ChatDriverEvent) -> bool {
            panic!("preview must not enter the durable event path")
        }

        fn preview_sink(
            &self,
            identity: &echo_agent::agent::EventIdentity,
        ) -> Option<AssistantPreviewSink> {
            self.identities.lock().unwrap().push(identity.clone());
            Some(self.callback.clone())
        }
    }

    let temporary = tempfile::tempdir()?;
    let blocked_tool_root = temporary.path().join("not-a-directory");
    std::fs::write(&blocked_tool_root, b"no database can be opened here")?;
    let repository = Arc::new(ToolExecutionRepository::without_initialization(
        blocked_tool_root,
    ));
    assert!(repository.database_id().is_err());
    let repository_weak = Arc::downgrade(&repository);
    let log = Arc::new(ChatEventLog::unavailable(ChatEventLogError::Storage(
        "preview has no SQL authority".into(),
    )));
    let log_weak = Arc::downgrade(&log);
    let identities = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::new(Mutex::new(Vec::new()));
    let captured = observed.clone();
    let callback: AssistantPreviewSink = Arc::new(move |event| {
        captured.lock().unwrap().push(event);
    });
    let sink = JournaledChatSink::wrap_bound(
        Arc::new(PreviewSurface {
            callback: callback.clone(),
            identities: identities.clone(),
        }),
        log,
        Arc::new(ToolExecutionProjector::new(repository, None)),
        ChatSurface::Gui,
        JournaledChatProducer {
            workspace_id: "workspace".into(),
            conversation_id: Some("conversation".into()),
            turn_id: "root".into(),
            generation: Err("preview has no canonical generation".into()),
        },
        None,
    );
    let identity = echo_agent::agent::EventIdentity::for_chat(
        Some("conversation".into()),
        "turn",
        "root",
        None,
    )?;
    let forwarded = sink
        .preview_sink(&identity)
        .ok_or_else(|| anyhow::anyhow!("live preview callback was not forwarded"))?;
    assert!(Arc::ptr_eq(&callback, &forwarded));
    assert_eq!(*identities.lock().unwrap(), vec![identity.clone()]);
    assert!(sink.rejection_failure().is_none());
    let deferred = sink
        .deferred_continuation_sink()
        .ok_or_else(|| anyhow::anyhow!("durable deferred sink was not retained"))?;
    assert!(deferred.preview_sink(&identity).is_none());
    assert!(JournalOnlySink.preview_sink(&identity).is_none());
    drop(deferred);
    drop(sink);
    drop(callback);
    assert!(log_weak.upgrade().is_none());
    assert!(repository_weak.upgrade().is_none());

    let event = AssistantPreviewEvent::Text {
        request: AssistantPreviewRequest {
            request_id: "model-request".into(),
            request_index: 1,
        },
        source_request_id: "provider-request".into(),
        block_id: "plaintext-block".into(),
        piece_index: 0,
        delta: "临时正文🙂".into(),
    };
    forwarded(event.clone());
    assert_eq!(*observed.lock().unwrap(), vec![event]);
    Ok(())
}
