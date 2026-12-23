use std::collections::BTreeSet;

use anyhow::Result;
use echo_agent::{
    agent::{AgentPhase, ExecutionStatus, ExecutionStatusKind},
    llm::types::{ContentPart, ImageUrl, LinkedResource, Message},
    memory::project_message,
};

use super::*;

async fn create_chat(store: &TranscriptStore, id: &str, title: Option<&str>) -> Result<()> {
    ConversationStore::create_conversation(
        store,
        NewConversation {
            conversation_id: id.into(),
            user_id: "local".into(),
            agent_type: None,
            title: title.map(str::to_owned),
        },
    )
    .await?;
    Ok(())
}

async fn matching_ids(store: &TranscriptStore, query: &str) -> Result<Vec<String>> {
    Ok(store
        .search_conversation_summaries(query, 20)
        .await?
        .into_iter()
        .map(|meta| meta.conversation_id)
        .collect())
}

#[tokio::test]
async fn compact_search_orders_real_matches_and_preserves_structured_like_semantics() -> Result<()>
{
    let root = tempfile::tempdir()?;
    let store = TranscriptStore::open(&root.path().join("state.sqlite"), "product", "workspace")?;
    for id in [
        "parts",
        "native-parts",
        "overflow",
        "override",
        "no-projection",
    ] {
        create_chat(&store, id, None).await?;
    }
    let mut parts = Message::user("unused".into());
    parts.content = MessageContent::Parts(vec![
        ContentPart::Text {
            text: "hello".into(),
        },
        ContentPart::ImageUrl {
            image_url: ImageUrl {
                url: "image-only-secret".into(),
                detail: None,
            },
        },
        ContentPart::Text {
            text: "world".into(),
        },
        ContentPart::ResourceLink {
            resource: Box::new(LinkedResource {
                annotations: None,
                description: None,
                mime_type: None,
                name: "resource searchable".into(),
                size: Some(i64::MAX),
                title: None,
                uri: "resource://example".into(),
                meta: None,
            }),
        },
    ]);
    store
        .save_messages("parts", &[project_message("parts", &parts)?])
        .await?;
    store.append("native-parts", 1, "native", parts.clone())?;
    let large = format!("{}helloworld", "x".repeat(70_000));
    store.append("overflow", 1, "overflow", Message::user(large))?;
    let mut overridden = project_message("override", &parts)?;
    overridden.content = Some("override-text".into());
    store.save_messages("override", &[overridden]).await?;
    let mut absent = project_message("no-projection", &parts)?;
    absent.content = None;
    store.save_messages("no-projection", &[absent]).await?;

    store.database().transaction_blocking(None, |transaction| {
        transaction
            .execute_batch(
                "UPDATE echo_product_conversation SET updated_at = CASE conversation_id
                    WHEN 'parts' THEN '2000-01-03'
                    WHEN 'native-parts' THEN '2000-01-02'
                    ELSE '2000-01-01' END;
                 WITH RECURSIVE recent(n) AS (
                     VALUES(1) UNION ALL SELECT n + 1 FROM recent WHERE n < 105
                 )
                 INSERT INTO echo_product_conversation (conversation_id, epoch, updated_at)
                 SELECT 'recent-' || n, 1, '2000-01-04' FROM recent;",
            )
            .map_err(sql_error)?;
        Ok(())
    })?;
    assert_eq!(
        matching_ids(&store, "HELLO%WORLD").await?,
        ["parts", "native-parts", "overflow"]
    );
    assert_eq!(
        matching_ids(&store, "world[Linked resource]").await?,
        ["parts", "native-parts"]
    );
    assert_eq!(matching_ids(&store, "override-text").await?, ["override"]);
    assert!(matching_ids(&store, "image-only-secret").await?.is_empty());
    assert_eq!(store.search_conversations("HELLO_WORLD", 1).await?.len(), 0);
    let first = store.search_conversations("helloworld", 1).await?;
    assert_eq!(first[0].conversation_id, "parts");
    assert_eq!(first[0].message_count, 1);
    assert_eq!(
        store.search_conversation_summaries("helloworld", 1).await?[0].message_count,
        0
    );
    assert!(
        store
            .search_conversation_summaries("helloworld", 0)
            .await?
            .is_empty()
    );
    Ok(())
}

#[tokio::test]
async fn compact_search_masks_pending_and_hidden_bodies_in_the_original_epoch() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = TranscriptStore::open(&root.path().join("state.sqlite"), "product", "workspace")?;
    create_chat(&store, "chat", Some("independent-title")).await?;
    let private = "internal-instruction";
    let id = store.append("chat", 1, "private", Message::user(private.into()))?;
    store.append("chat", 1, "public", Message::user("public-message".into()))?;
    let mut candidate = Message::assistant("candidate-answer".into());
    candidate.execution_status = Some(ExecutionStatus {
        adapter_generated: false,
        execution_id: "execution".into(),
        request_id: None,
        sequence: 1,
        phase: AgentPhase::Terminal,
        status: ExecutionStatusKind::Candidate,
        reason: None,
    });
    store.append("chat", 1, "candidate", candidate)?;
    assert!(matching_ids(&store, "candidate-answer").await?.is_empty());
    assert_eq!(matching_ids(&store, private).await?, ["chat"]);

    let archive = crate::conversation_archive::ConversationArchiveStore::from_database(
        store.database().clone(),
    )
    .map_err(anyhow::Error::msg)?;
    archive
        .prepare_internal_turn("workspace", "chat", 1, "delivery", 0, private)
        .await
        .map_err(anyhow::Error::msg)?;
    assert!(matching_ids(&store, private).await?.is_empty());
    assert!(matching_ids(&store, "public-message").await?.is_empty());
    assert_eq!(matching_ids(&store, "independent-title").await?, ["chat"]);
    archive
        .settle_internal_turn("workspace", "chat", "delivery", BTreeSet::from([id]))
        .await
        .map_err(anyhow::Error::msg)?;
    assert!(matching_ids(&store, private).await?.is_empty());
    assert_eq!(matching_ids(&store, "public-message").await?, ["chat"]);
    archive
        .prepare_internal_turn("workspace", "chat", 1, "old-intent", 3, "old")
        .await
        .map_err(anyhow::Error::msg)?;
    assert!(store.retire_conversation("chat", 1)?);
    store.create_conversation("chat", 2)?;
    store.append("chat", 2, "current", Message::user("current-body".into()))?;
    assert_eq!(matching_ids(&store, "current-body").await?, ["chat"]);
    assert!(matching_ids(&store, "public-message").await?.is_empty());
    Ok(())
}
