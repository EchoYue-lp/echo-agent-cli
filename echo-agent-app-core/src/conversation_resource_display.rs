//! Bounded original user/tool resources. These are input/history values, never
//! assistant publication approval and never protocol inference in JavaScript.
use super::*;
use crate::chat_event_log::NativeHistoryManifestScope;
use echo_agent::agent::CancellationToken;
use echo_agent::memory::{
    ConversationStore, PersistenceCallContext, StoreHistoryContentRef, StoreHistoryField,
    StoreHistoryMetadataKind, StoreHistoryMetadataNode, StoreHistoryMetadataNodesRequest,
    StoreHistoryMetadataPageRequest, StoreHistoryMetadataSelector, StoredMessage,
};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceDisplayPartKind {
    Text,
    Image,
    File,
    ResourceLink,
    AgentInput,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResourceDisplayPart {
    pub position: String,
    pub kind: ResourceDisplayPartKind,
    pub original_node: StoreHistoryMetadataNode,
    /// Exact original scalar fields, including explicit null/deferred values.
    pub fields: BTreeMap<String, StoreHistoryField<serde_json::Value>>,
    pub owned_resource: bool,
    pub complete: bool,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResourceDisplayAttachment {
    pub position: String,
    pub original_node: StoreHistoryMetadataNode,
    pub fields: BTreeMap<String, StoreHistoryField<serde_json::Value>>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceDisplayContentKind {
    Authoritative,
    Parts,
    Absent,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResourceDisplayPage {
    pub display_content_kind: ResourceDisplayContentKind,
    pub scope: NativeHistoryManifestScope,
    pub history_message_id: String,
    pub version_id: String,
    pub display_content: Option<String>,
    /// Original Rust display separator between distinct loaded part contributions.
    pub text_joiner: String,
    pub content_ref: Option<StoreHistoryContentRef>,
    pub parts: Vec<ResourceDisplayPart>,
    pub attachments: Vec<ResourceDisplayAttachment>,
    pub has_more: bool,
    pub next_after: Option<String>,
    pub complete: bool,
    pub pending_detail_count: usize,
}
#[derive(Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Cursor {
    snapshot: String,
    message: String,
    version: String,
    parts: Option<String>,
    attachments: Option<String>,
    parts_done: bool,
    attachments_done: bool,
}
fn invalid(message: impl Into<String>) -> echo_agent::error::ReactError {
    echo_agent::error::ReactError::Other(message.into())
}
fn loaded(node: Option<&StoreHistoryMetadataNode>) -> Option<&serde_json::Value> {
    match node.and_then(|node| node.value.as_ref()) {
        Some(StoreHistoryField::Loaded { value, .. }) => Some(value),
        _ => None,
    }
}
fn scalar(node: Option<&StoreHistoryMetadataNode>) -> Option<StoreHistoryField<serde_json::Value>> {
    node.and_then(|node| node.value.clone())
}
async fn nodes(
    store: &dyn ConversationStore,
    context: PersistenceCallContext,
    scope: &NativeHistoryManifestScope,
    id: &str,
    paths: Vec<String>,
    budget: usize,
    cancel: &CancellationToken,
) -> echo_agent::error::Result<(String, BTreeMap<String, Option<StoreHistoryMetadataNode>>)> {
    let mut result = BTreeMap::new();
    let mut version = None;
    for paths in paths.chunks(100) {
        if cancel.is_cancelled() {
            return Err(invalid("resource history read cancelled"));
        }
        let response = store
            .get_history_metadata_nodes(
                context,
                StoreHistoryMetadataNodesRequest {
                    conversation_id: scope.store_snapshot.conversation_id.clone(),
                    snapshot: scope.store_snapshot.snapshot_id.clone(),
                    selectors: paths
                        .iter()
                        .map(|path| StoreHistoryMetadataSelector {
                            message_id: id.into(),
                            path: path.clone(),
                        })
                        .collect(),
                    byte_budget: budget,
                },
            )
            .await?;
        if response.snapshot.snapshot_id != scope.store_snapshot.snapshot_id {
            return Err(invalid("resource history snapshot changed"));
        }
        for item in response.items {
            if item.message_id != id
                || version
                    .as_ref()
                    .is_some_and(|version| version != &item.version_id)
            {
                return Err(invalid("resource history original identity changed"));
            }
            version = Some(item.version_id);
            result.insert(item.path, item.node);
        }
    }
    Ok((
        version.ok_or_else(|| invalid("resource history metadata identity missing"))?,
        result,
    ))
}
fn field_names(kind: &str) -> &'static [&'static str] {
    match kind {
        "text" => &["text"],
        "image_url" => &["image_url/url", "image_url/detail"],
        "file" => &["name", "content"],
        "resource_link" => &[
            "resource/uri",
            "resource/name",
            "resource/title",
            "resource/mime_type",
            "resource/description",
            "resource/size",
            "resource/annotations",
            "resource/meta",
            "resource/meta/eko_input_resource",
            "resource/meta/echo_tool_output_artifact",
            "resource/meta/eko_agent_communication",
        ],
        _ => &[],
    }
}
/// Caller supplies the original Store page row, not a client role hint. Only
/// user/tool rows may use this path; assistant values retain publication checks.
#[allow(clippy::too_many_arguments)]
pub async fn read_non_assistant_history_display_page(
    store: &dyn ConversationStore,
    context: PersistenceCallContext,
    scope: &NativeHistoryManifestScope,
    original: &StoredMessage,
    info: &echo_agent::memory::StoreHistoryMessageInfo,
    after: Option<String>,
    limit: usize,
    byte_budget: usize,
    cancel: &CancellationToken,
) -> echo_agent::error::Result<ResourceDisplayPage> {
    if !matches!(original.role.as_str(), "user" | "tool")
        || original.conversation_id != scope.store_snapshot.conversation_id
        || !(1..=20).contains(&limit)
        || !(4096..=1024 * 1024).contains(&byte_budget)
    {
        return Err(invalid("invalid original resource display request"));
    }
    let id = original
        .id
        .filter(|id| *id > 0)
        .ok_or_else(|| invalid("resource history row has no stable identity"))?
        .to_string();
    let verified = store
        .validate_history_snapshot(
            context,
            &scope.store_snapshot.conversation_id,
            &scope.store_snapshot.snapshot_id,
        )
        .await?;
    if verified.database_id != scope.store_snapshot.database_id
        || verified.transcript_generation != scope.store_snapshot.transcript_generation
    {
        return Err(invalid("resource source changed"));
    }
    let (version, roots) = nodes(
        store,
        context,
        scope,
        &id,
        vec![
            "/content".into(),
            "/display_content".into(),
            "/attachments".into(),
        ],
        byte_budget,
        cancel,
    )
    .await?;
    if info
        .native_manifest
        .as_ref()
        .is_none_or(|manifest| manifest.version_id != version)
    {
        return Err(invalid(
            "resource original version differs from page metadata",
        ));
    }
    let first_page = after.is_none();
    let mut cursor = match after {
        Some(value) => {
            if value.len() > 32768 {
                return Err(invalid("resource history cursor exceeds bound"));
            }
            serde_json::from_str::<Cursor>(
                value
                    .strip_prefix("resource-page-v1:")
                    .ok_or_else(|| invalid("invalid resource history cursor"))?,
            )?
        }
        None => Cursor {
            snapshot: scope.store_snapshot.snapshot_id.clone(),
            message: id.clone(),
            version: version.clone(),
            ..Cursor::default()
        },
    };
    if cursor.snapshot != scope.store_snapshot.snapshot_id
        || cursor.message != id
        || cursor.version != version
    {
        return Err(invalid(
            "resource history cursor belongs to another original source",
        ));
    }
    let root = |path: &str| roots.get(path).and_then(|node| node.as_ref());
    let mut result = ResourceDisplayPage {
        display_content_kind: ResourceDisplayContentKind::Absent,
        scope: scope.clone(),
        history_message_id: id.clone(),
        version_id: version,
        display_content: None,
        text_joiner: String::new(),
        content_ref: None,
        parts: Vec::new(),
        attachments: Vec::new(),
        has_more: false,
        next_after: None,
        complete: true,
        pending_detail_count: 0,
    };
    let parts_present =
        root("/content").is_some_and(|node| node.kind == StoreHistoryMetadataKind::Array);
    let has_owned = if !parts_present {
        false
    } else if let Some(compact) = crate::state::transcript::TranscriptStore::for_store(store) {
        compact
            .history_has_owned_resource(
                context,
                &scope.store_snapshot.conversation_id,
                &scope.store_snapshot.snapshot_id,
                &id,
            )
            .await?
    } else {
        let sqlite = store
            .transaction_participant()
            .and_then(|store| store.downcast_ref::<echo_agent::memory::SqliteConversationStore>())
            .ok_or_else(|| {
                invalid("bounded resource presence requires the injected SQLite adapter")
            })?;
        sqlite
            .bounded_history_metadata_path_exists(
                context,
                &scope.store_snapshot.conversation_id,
                &scope.store_snapshot.snapshot_id,
                &id,
                vec![
                    "/content/*/resource/meta/eko_input_resource".into(),
                    "/content/*/resource/meta/echo_tool_output_artifact".into(),
                ],
            )
            .await?
    };
    let display = root("/display_content");
    let primary = match display.and_then(|node| node.value.as_ref()) {
        Some(StoreHistoryField::Loaded { value, .. }) if value.is_string() => {
            Some((value.as_str().map(str::to_owned), None))
        }
        Some(StoreHistoryField::Deferred { reference })
            if display.is_some_and(|node| node.kind == StoreHistoryMetadataKind::Text) =>
        {
            Some((None, Some(reference.clone())))
        }
        _ => {
            if !has_owned && original.content.is_some() {
                Some((original.content.clone(), None))
            } else if !parts_present {
                info.native_manifest
                    .as_ref()
                    .and_then(|manifest| manifest.candidate_content.clone())
                    .map(|reference| (None, Some(reference)))
            } else {
                None
            }
        }
    };
    let primary_present = primary.is_some();
    if first_page && let Some((content, reference)) = primary {
        result.display_content = content;
        result.content_ref = reference;
        result.display_content_kind = ResourceDisplayContentKind::Authoritative;
    }
    if !primary_present && has_owned {
        result.text_joiner = "\n".into();
    }
    // A resource body may require its own continuation; one part per Core
    // page prevents a later large body from hiding an earlier loaded text part.
    let take = limit.min((byte_budget / 32768).max(1)).min(1);
    let mut loaded_parts = Vec::new();
    if !cursor.parts_done {
        if let Some(root) =
            root("/content").filter(|node| node.kind == StoreHistoryMetadataKind::Array)
        {
            let page = store
                .get_history_metadata_page(
                    context,
                    StoreHistoryMetadataPageRequest {
                        conversation_id: scope.store_snapshot.conversation_id.clone(),
                        snapshot: scope.store_snapshot.snapshot_id.clone(),
                        reference: root.reference.clone(),
                        after: cursor.parts.clone(),
                        limit: take,
                        byte_budget,
                    },
                )
                .await?;
            let paths = page
                .items
                .iter()
                .map(|part| format!("{}/type", part.path))
                .collect();
            let types = if page.items.is_empty() {
                BTreeMap::new()
            } else {
                nodes(store, context, scope, &id, paths, byte_budget, cancel)
                    .await?
                    .1
            };
            let mut requests = Vec::new();
            for part in &page.items {
                let kind = loaded(
                    types
                        .get(&format!("{}/type", part.path))
                        .and_then(|node| node.as_ref()),
                )
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| invalid("resource content part has no original kind"))?;
                for name in field_names(kind) {
                    requests.push(format!("{}/{name}", part.path));
                }
            }
            let fields = if requests.is_empty() {
                BTreeMap::new()
            } else {
                nodes(store, context, scope, &id, requests, byte_budget, cancel)
                    .await?
                    .1
            };
            for part in page.items {
                let kind = loaded(
                    types
                        .get(&format!("{}/type", part.path))
                        .and_then(|node| node.as_ref()),
                )
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| invalid("resource part kind missing"))?;
                let mut values = BTreeMap::new();
                for name in field_names(kind) {
                    if let Some(value) = scalar(
                        fields
                            .get(&format!("{}/{name}", part.path))
                            .and_then(|node| node.as_ref()),
                    ) {
                        values.insert((*name).into(), value);
                    }
                }
                let present = |name: &str| {
                    fields
                        .get(&format!("{}/{name}", part.path))
                        .is_some_and(|node| node.is_some())
                };
                let owned = kind == "resource_link"
                    && (present("resource/meta/eko_input_resource")
                        || present("resource/meta/echo_tool_output_artifact"));
                let mut complete = values
                    .values()
                    .all(|field| matches!(field, StoreHistoryField::Loaded { .. }));
                let typed = match kind {
                    "text" => {
                        if let Some(serde_json::Value::String(text)) = loaded(
                            fields
                                .get(&format!("{}/text", part.path))
                                .and_then(|node| node.as_ref()),
                        ) {
                            loaded_parts.push(echo_agent::llm::types::ContentPart::Text {
                                text: text.clone(),
                            });
                        }
                        if !primary_present
                            && result.content_ref.is_none()
                            && let Some(StoreHistoryField::Deferred { reference }) =
                                values.get("text")
                        {
                            result.content_ref = Some(reference.clone());
                        }
                        ResourceDisplayPartKind::Text
                    }
                    "image_url" => ResourceDisplayPartKind::Image,
                    "file" => ResourceDisplayPartKind::File,
                    "resource_link" if present("resource/meta/eko_agent_communication") => {
                        complete = false;
                        ResourceDisplayPartKind::AgentInput
                    }
                    "resource_link" => {
                        if !owned {
                            complete = false;
                        }
                        ResourceDisplayPartKind::ResourceLink
                    }
                    _ => return Err(invalid("unsupported original resource part kind")),
                };
                if !complete {
                    result.pending_detail_count += 1;
                }
                result.parts.push(ResourceDisplayPart {
                    position: part.position.clone(),
                    kind: typed,
                    original_node: part,
                    fields: values,
                    owned_resource: owned,
                    complete,
                });
            }
            cursor.parts = page.next_after;
            cursor.parts_done = !page.has_more;
        } else {
            cursor.parts_done = true;
        }
    }
    if !cursor.attachments_done {
        if let Some(root) =
            root("/attachments").filter(|node| node.kind == StoreHistoryMetadataKind::Array)
        {
            let page = store
                .get_history_metadata_page(
                    context,
                    StoreHistoryMetadataPageRequest {
                        conversation_id: scope.store_snapshot.conversation_id.clone(),
                        snapshot: scope.store_snapshot.snapshot_id.clone(),
                        reference: root.reference.clone(),
                        after: cursor.attachments.clone(),
                        limit: take,
                        byte_budget,
                    },
                )
                .await?;
            let names = ["id", "name", "type", "mime_type", "size", "source", "url"];
            let paths = page
                .items
                .iter()
                .flat_map(|item| {
                    names
                        .iter()
                        .map(move |name| format!("{}/{name}", item.path))
                })
                .collect();
            let fields = if page.items.is_empty() {
                BTreeMap::new()
            } else {
                nodes(store, context, scope, &id, paths, byte_budget, cancel)
                    .await?
                    .1
            };
            for item in page.items {
                let mut values = BTreeMap::new();
                for name in names {
                    if let Some(value) = scalar(
                        fields
                            .get(&format!("{}/{name}", item.path))
                            .and_then(|node| node.as_ref()),
                    ) {
                        values.insert(name.into(), value);
                    }
                }
                if values
                    .values()
                    .any(|value| matches!(value, StoreHistoryField::Deferred { .. }))
                {
                    result.pending_detail_count += 1;
                }
                result.attachments.push(ResourceDisplayAttachment {
                    position: item.position.clone(),
                    original_node: item,
                    fields: values,
                });
            }
            cursor.attachments = page.next_after;
            cursor.attachments_done = !page.has_more;
        } else {
            cursor.attachments_done = true;
        }
    }
    if !primary_present && result.content_ref.is_none() {
        result.display_content =
            crate::prepared_turn::resource_history_display_parts(&loaded_parts, has_owned);
    }
    if !primary_present && (result.display_content.is_some() || result.content_ref.is_some()) {
        result.display_content_kind = ResourceDisplayContentKind::Parts;
    }
    result.has_more = !cursor.parts_done || !cursor.attachments_done;
    result.next_after = if result.has_more {
        Some(format!(
            "resource-page-v1:{}",
            serde_json::to_string(&cursor)?
        ))
    } else {
        None
    };
    result.complete =
        !result.has_more && result.pending_detail_count == 0 && result.content_ref.is_none();
    if cancel.is_cancelled() {
        return Err(invalid("resource display read cancelled"));
    }
    let verified = store
        .validate_history_snapshot(
            context,
            &scope.store_snapshot.conversation_id,
            &scope.store_snapshot.snapshot_id,
        )
        .await?;
    if verified.database_id != scope.store_snapshot.database_id
        || verified.transcript_generation != scope.store_snapshot.transcript_generation
    {
        return Err(invalid("resource source changed during bounded display"));
    }
    if serde_json::to_vec(&result)?.len() > byte_budget {
        return Err(invalid("resource display page exceeds byte budget"));
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use echo_agent::llm::types::{ContentPart, ImageUrl, LinkedResource, Message};
    use echo_agent::memory::{
        NewConversation, SqliteConversationStore, StoreHistoryPageRequest, project_message,
    };
    use echo_agent::sqlite::{DatabaseKind, SqliteDatabase};
    fn context() -> anyhow::Result<PersistenceCallContext> {
        Ok(PersistenceCallContext::with_timeout(
            std::time::Duration::from_secs(30),
        )?)
    }
    async fn setup(
        message: &Message,
        extra: Option<serde_json::Value>,
    ) -> anyhow::Result<(
        SqliteConversationStore,
        echo_agent::memory::StoreHistoryPage,
        NativeHistoryManifestScope,
    )> {
        let database = SqliteDatabase::open_in_memory_core(
            DatabaseKind::Workspace,
            "resource-generation",
            Some("resource-workspace"),
        )?;
        let store = SqliteConversationStore::from_database(database)?;
        store
            .create_conversation(NewConversation {
                conversation_id: "resource-conversation".into(),
                user_id: "test".into(),
                agent_type: None,
                title: None,
            })
            .await?;
        let mut row = project_message("resource-conversation", message)?;
        row.id = Some(1);
        if let Some(extra) = extra {
            let mut value: serde_json::Value = serde_json::from_str(
                row.attachments_json
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("metadata missing"))?,
            )?;
            for (key, entry) in extra
                .as_object()
                .ok_or_else(|| anyhow::anyhow!("extra metadata must be object"))?
            {
                value
                    .as_object_mut()
                    .ok_or_else(|| anyhow::anyhow!("metadata must be object"))?
                    .insert(key.clone(), entry.clone());
            }
            row.attachments_json = Some(serde_json::to_string(&value)?);
        }
        store.save_messages("resource-conversation", &[row]).await?;
        let page = store
            .get_history_page(
                context()?,
                StoreHistoryPageRequest {
                    conversation_id: "resource-conversation".into(),
                    snapshot: None,
                    before: None,
                    limit: 1,
                    byte_budget: 64 * 1024,
                },
            )
            .await?;
        let scope = NativeHistoryManifestScope {
            workspace_id: "resource-workspace".into(),
            workspace_generation: "resource-generation".into(),
            store_snapshot: page.snapshot.clone(),
        };
        Ok((store, page, scope))
    }
    #[tokio::test]
    async fn small_user_text_and_attachment_card_do_not_hydrate_five_mb_image() -> anyhow::Result<()>
    {
        let url = format!("data:image/png;base64,{}", "A".repeat(5 * 1024 * 1024));
        let message = Message::user_multimodal(vec![
            ContentPart::Text {
                text: "可立即读取的小用户文字🙂".into(),
            },
            ContentPart::ImageUrl {
                image_url: ImageUrl {
                    url: url.clone(),
                    detail: None,
                },
            },
        ]);
        let extra = serde_json::json!({"display_content":"原GUI文字🙂","attachments":[{"id":"image","name":"原图片.png","mime_type":"image/png","size":5242880,"url":url}]});
        let (store, page, scope) = setup(&message, Some(extra)).await?;
        let row = page
            .messages
            .first()
            .ok_or_else(|| anyhow::anyhow!("page row missing"))?;
        let info = page
            .message_info
            .get("1")
            .ok_or_else(|| anyhow::anyhow!("info missing"))?;
        assert!(!info.metadata_complete);
        assert!(
            info.native_manifest
                .as_ref()
                .is_some_and(|manifest| manifest.candidate_content.is_none()),
            "Parts manifest is not a text candidate"
        );
        let first = read_non_assistant_history_display_page(
            &store,
            context()?,
            &scope,
            row,
            info,
            None,
            1,
            64 * 1024,
            &CancellationToken::new(),
        )
        .await?;
        assert_eq!(first.display_content.as_deref(), Some("原GUI文字🙂"));
        assert!(matches!(
            first.display_content_kind,
            ResourceDisplayContentKind::Authoritative
        ));
        assert_eq!(first.attachments.len(), 1);
        assert!(matches!(
            first
                .attachments
                .first()
                .and_then(|attachment| attachment.fields.get("url")),
            Some(StoreHistoryField::Deferred { .. })
        ));
        let encoded = serde_json::to_vec(&first)?;
        assert!(encoded.len() < 64 * 1024);
        assert!(!String::from_utf8(encoded)?.contains("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"));
        let second = read_non_assistant_history_display_page(
            &store,
            context()?,
            &scope,
            row,
            info,
            first.next_after,
            1,
            64 * 1024,
            &CancellationToken::new(),
        )
        .await?;
        assert!(
            second.display_content.is_none(),
            "authoritative GUI override must not be appended again on another resource page"
        );
        assert!(matches!(
            second.parts.first().map(|part| &part.kind),
            Some(ResourceDisplayPartKind::Image)
        ));
        assert!(matches!(
            second
                .parts
                .first()
                .and_then(|part| part.fields.get("image_url/url")),
            Some(StoreHistoryField::Deferred { .. })
        ));
        let copies:i64=store.database().read_blocking(None,|connection|connection.query_row("SELECT COUNT(*) FROM echo_agent_content_blob WHERE codec='text/utf-8' AND byte_length>5000000",[],|row|row.get(0)).map_err(|error|echo_agent::error::ReactError::Other(error.to_string())))?;
        assert_eq!(
            copies, 1,
            "canonical image and attachment URL reuse the same exact text leaf"
        );
        Ok(())
    }
    #[tokio::test]
    async fn owned_resource_hide_policy_and_text_joining_match_the_original_rust_helper()
    -> anyhow::Result<()> {
        let parts = vec![
            ContentPart::Text { text: "A".into() },
            ContentPart::ResourceLink {
                resource: Box::new(LinkedResource {
                    annotations: None,
                    description: Some("不得作为用户原文显示的fallback".into()),
                    mime_type: Some("text/plain".into()),
                    name: "artifact".into(),
                    size: Some(1),
                    title: None,
                    uri: "eko-input-artifact:original".into(),
                    meta: Some(serde_json::json!({"eko_input_resource":null})),
                }),
            },
            ContentPart::Text { text: "B".into() },
        ];
        let message = Message::user_multimodal(parts.clone());
        let (store, page, scope) = setup(&message, None).await?;
        let row = page
            .messages
            .first()
            .ok_or_else(|| anyhow::anyhow!("row missing"))?;
        let info = page
            .message_info
            .get("1")
            .ok_or_else(|| anyhow::anyhow!("info missing"))?;
        let mut after = None;
        let mut texts = Vec::new();
        let mut saw_owned = false;
        loop {
            let result = read_non_assistant_history_display_page(
                &store,
                context()?,
                &scope,
                row,
                info,
                after,
                1,
                64 * 1024,
                &CancellationToken::new(),
            )
            .await?;
            if let Some(text) = result.display_content {
                assert!(matches!(
                    result.display_content_kind,
                    ResourceDisplayContentKind::Parts
                ));
                assert_eq!(result.text_joiner, "\n");
                texts.push(text);
            }
            saw_owned |= result.parts.iter().any(|part| part.owned_resource);
            if !result.has_more {
                break;
            }
            after = result.next_after;
        }
        assert!(saw_owned);
        assert_eq!(
            texts.join("\n"),
            crate::prepared_turn::resource_history_display_parts(&parts, true).unwrap_or_default()
        );
        assert_eq!(texts.join("\n"), "A\nB");
        Ok(())
    }
}
