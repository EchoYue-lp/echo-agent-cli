//! 无状态的分片进度适配；同一合法请求可重试，不缓存正文或持有数据库事务。

use super::{
    IpcError, ScopedContentRef, ScopedSnapshot, decode_token, encode_token, ensure_response_budget,
    read_context,
};
use sha2::{Digest, Sha256};
const CHUNK_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadProgress {
    reference_sha256: String,
    backend_cursor: String,
    bytes_read: u64,
    total_bytes: u64,
}

fn advance(
    reference: &str,
    previous: Option<&ReadProgress>,
    expected_bytes: Option<u64>,
    chunk: &echo_agent::memory::StoreHistoryContentChunk,
) -> Result<Option<String>, IpcError> {
    let consumed = previous.map_or(0, |progress| progress.bytes_read);
    let total = previous
        .map(|progress| progress.total_bytes)
        .or(expected_bytes);
    // len 只计UTF-8字节，不用于字符串切片。
    let count = u64::try_from(chunk.content.len())
        .map_err(|_| IpcError::Validation("正文长度越界".into()))?;
    let end = consumed
        .checked_add(count)
        .ok_or_else(|| IpcError::Validation("正文长度溢出".into()))?;
    if total.is_some_and(|total| total != chunk.bytes)
        || end > chunk.bytes
        || (count == 0 && !(chunk.complete && chunk.bytes == 0))
        || chunk.complete != (end == chunk.bytes)
        || chunk.complete != chunk.next_cursor.is_none()
        || (!chunk.complete
            && chunk.next_cursor.as_ref().is_none_or(|next| {
                next.is_empty() || previous.is_some_and(|previous| previous.backend_cursor == *next)
            }))
    {
        return Err(IpcError::Validation(
            "正文分片越界、重复游标、零进度或完整性不闭合".into(),
        ));
    }
    chunk
        .next_cursor
        .as_ref()
        .map(|next| {
            encode_token(&ReadProgress {
                reference_sha256: hex::encode(Sha256::digest(reference.as_bytes())),
                backend_cursor: next.clone(),
                bytes_read: end,
                total_bytes: chunk.bytes,
            })
        })
        .transpose()
}

pub(crate) async fn read_content(
    state: &echo_agent_app_core::api::AppState,
    workspace_id: &str,
    generation: &str,
    conversation_id: &str,
    reference: &str,
    cursor: Option<String>,
) -> Result<serde_json::Value, IpcError> {
    read_content_bounded(
        state,
        workspace_id,
        generation,
        conversation_id,
        reference,
        cursor,
        CHUNK_BYTES,
    )
    .await
}

pub(super) async fn read_content_bounded(
    state: &echo_agent_app_core::api::AppState,
    workspace_id: &str,
    generation: &str,
    conversation_id: &str,
    reference: &str,
    cursor: Option<String>,
    chunk_bytes: usize,
) -> Result<serde_json::Value, IpcError> {
    if !(1024..=CHUNK_BYTES).contains(&chunk_bytes) {
        return Err(IpcError::Validation("正文分片预算无效".into()));
    }
    let descriptor: ScopedContentRef = decode_token(reference)?;
    let snapshot: ScopedSnapshot = decode_token(&descriptor.snapshot_id)?;
    snapshot.validate_scope(workspace_id, generation, conversation_id)?;
    let format = super::native::content_format(&descriptor.field)?;
    let expected_bytes = super::native::decimal(&descriptor.bytes)?;
    let progress = cursor
        .as_deref()
        .map(decode_token::<ReadProgress>)
        .transpose()?;
    if progress.as_ref().is_some_and(|value| {
        value.reference_sha256 != hex::encode(Sha256::digest(reference.as_bytes()))
            || value.bytes_read >= value.total_bytes
            || value.backend_cursor.is_empty()
    }) {
        return Err(IpcError::Validation(
            "正文游标不属于当前引用或范围无效".into(),
        ));
    }
    let control = state
        .workspace_access()
        .workspace_control_for_generation(workspace_id, generation)
        .await
        .map_err(|error| IpcError::Validation(error.to_string()))?;
    let store = control
        .runtime()
        .conversation_store()
        .ok_or_else(|| IpcError::Internal("Conversation store not available".into()))?;
    let context = read_context()?;
    let cancel = &state.tasks.cancel_token;
    if cancel.is_cancelled() {
        return Err(IpcError::Validation("正文读取已取消".into()));
    }
    let chunk = store
        .read_history_content(
            context,
            echo_agent::memory::StoreHistoryContentRequest {
                conversation_id: conversation_id.into(),
                snapshot: snapshot.store_snapshot.clone(),
                reference: descriptor.reference.clone(),
                cursor: progress.as_ref().map(|value| value.backend_cursor.clone()),
                limit: chunk_bytes,
            },
        )
        .await
        .map_err(|error| IpcError::Validation(error.to_string()))?;
    if chunk.reference != descriptor.reference {
        return Err(IpcError::Validation("正文分片引用不匹配".into()));
    }
    let next_cursor = advance(reference, progress.as_ref(), Some(expected_bytes), &chunk)?;
    store
        .validate_history_snapshot(context, conversation_id, &snapshot.store_snapshot)
        .await
        .map_err(|error| IpcError::Validation(error.to_string()))?;
    state
        .workspace_access()
        .workspace_control_for_generation(workspace_id, generation)
        .await
        .map_err(|error| IpcError::Validation(error.to_string()))?;
    if cancel.is_cancelled() {
        return Err(IpcError::Validation("正文读取已取消".into()));
    }
    let response = serde_json::json!({"ref":reference,"field":descriptor.field,"format":format,"content":chunk.content,"bytes":chunk.bytes.to_string(),"complete":chunk.complete,"next_cursor":next_cursor});
    ensure_response_budget(&response)?;
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn chunk(
        text: &str,
        bytes: u64,
        complete: bool,
        next: Option<&str>,
    ) -> echo_agent::memory::StoreHistoryContentChunk {
        echo_agent::memory::StoreHistoryContentChunk {
            reference: "store-ref".into(),
            content: text.into(),
            bytes,
            complete,
            next_cursor: next.map(str::to_owned),
        }
    }
    #[test]
    fn unicode_body_closes_exact_bytes_and_safe_retry_is_deterministic() -> anyhow::Result<()> {
        let first = chunk("中", 7, false, Some("backend-3"));
        let cursor = advance("reference", None, Some(7), &first)?
            .ok_or_else(|| anyhow::anyhow!("missing cursor"))?;
        assert_eq!(
            Some(cursor.clone()),
            advance("reference", None, Some(7), &first)?
        );
        let progress: ReadProgress = decode_token(&cursor)?;
        assert!(
            advance(
                "reference",
                Some(&progress),
                Some(7),
                &chunk("🙂", 7, true, None)
            )?
            .is_none()
        );
        assert!(
            advance(
                "reference",
                Some(&progress),
                Some(7),
                &chunk("中", 7, false, Some("backend-3"))
            )
            .is_err()
        );
        Ok(())
    }
    #[test]
    fn zero_progress_overflow_wrong_total_and_false_complete_are_rejected() {
        for value in [
            chunk("", 7, false, Some("same")),
            chunk("中🙂x", 7, true, None),
            chunk("中", 7, true, None),
            chunk("中🙂", 7, false, Some("next")),
            chunk("中", 9, false, Some("next")),
        ] {
            assert!(advance("ref", None, Some(7), &value).is_err());
        }
    }
}
