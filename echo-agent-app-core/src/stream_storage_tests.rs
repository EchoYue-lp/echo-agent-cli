// 在真实应用库中改变传输粒度，测量同一连接的全部行变更和 Chat 提交次数。
use super::*;
use crate::chat_event_log as chat;
use echo_agent::{
    agent::{AssistantMessageBlock, AssistantPhase},
    llm::types::DeltaMessage,
    memory::{ConversationStore, PersistenceCallContext, StoreHistoryPageRequest},
    testing::{MockLlmClient, StreamChunk},
};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

fn model(pieces: usize) -> MockLlmClient {
    let mut chunks = Vec::new();
    for (id, phase, unit) in [
        ("think", AssistantPhase::Reasoning, "思"),
        ("text", AssistantPhase::FinalAnswer, "答\n"),
    ] {
        for i in 0..pieces {
            chunks.push(StreamChunk::Delta(Box::new(DeltaMessage {
                assistant_blocks: Some(vec![AssistantMessageBlock {
                    provider_source: None,
                    block_id: id.into(),
                    request_id: "response".into(),
                    sequence: chunks.len() as u64,
                    phase: phase.clone(),
                    delta: unit.repeat(10_000 / pieces),
                    complete: i + 1 == pieces,
                    provider: None,
                    reasoning: None,
                }]),
                ..Default::default()
            })));
        }
    }
    chunks.push(StreamChunk::Terminal {
        finish_reason: Some("stop".into()),
        usage: None,
    });
    MockLlmClient::new()
        .with_model_name("task-path")
        .then_tool_call("discover", "tool_search", r#"{"query":"read_file"}"#)
        .with_stream_script(chunks)
}

fn census(db: &echo_agent::sqlite::SqliteDatabase) -> anyhow::Result<serde_json::Value> {
    db.read_blocking(None, |c| {
        let measure = || -> echo_agent::sqlite::rusqlite::Result<_> {
            let mut rows = std::collections::BTreeMap::new();
            let mut stmt=c.prepare("SELECT name FROM sqlite_schema WHERE type='table' AND name LIKE 'echo_agent_%'")?;
            for table in stmt.query_map([],|r|r.get::<_,String>(0))? {
                let table=table?;
                let count:i64=c.query_row(&format!("SELECT count(*) FROM \"{}\"",table.replace('"',"\"\"")),[],|r|r.get(0))?;
                rows.insert(table,count);
            }
            let index:i64=c.query_row("SELECT coalesce(sum(pgsize),0) FROM dbstat WHERE name IN (SELECT name FROM sqlite_schema WHERE type='index')",[],|r|r.get(0))?;
            Ok(serde_json::json!({"rows":rows,"index":index,"changes":c.total_changes()}))
        };
        measure().map_err(|err|echo_agent::error::ReactError::Other(err.to_string()))
    }).map_err(Into::into)
}

async fn sample(pieces: usize, publish: bool) -> anyhow::Result<serde_json::Value> {
    let client = Arc::new(model(pieces));
    let fixture = OrdinaryDriverFixture::with_transcript(client.clone(), true)
        .await
        .map_err(anyhow::Error::msg)?;
    let db = fixture
        .store
        .sqlite_database()
        .ok_or_else(|| anyhow::anyhow!("missing database"))?;
    let before = db.read_blocking(None, |c| Ok(c.total_changes()))?;
    let observation = fixture
        .log
        .observe_stream_writes()
        .map_err(anyhow::Error::msg)?;
    let resources = fixture
        .resources("chat", "turn", Arc::new(MockChatSink::default()))
        .map_err(anyhow::Error::msg)?;
    let start = Instant::now();
    let output = resources.sink.clone();
    let outcome = drive_chat(&fixture.agent, &make_turn("test storage"), resources)
        .await
        .map_err(|err| anyhow::anyhow!("{err}"))?;
    assert_eq!(outcome, TurnOutcome::Completed);
    assert_eq!(client.call_count(), 2);
    let run = crate::tasks::task_runtime::task_tools::formal_run_id_for_turn("turn");
    fixture.store.wait_for_run_driver_idle(&run).await;
    let drive_ms = start.elapsed().as_millis();
    if publish {
        assert!(output.on_event(ChatDriverEvent::TurnStatus {
            status: outcome.status().to_owned()
        }));
    }
    drop(output);
    fixture.shutdown().await.map_err(anyhow::Error::msg)?;
    let measured = census(&db)?;
    let metrics = observation.snapshot();
    let changes = db
        .read_blocking(None, |c| Ok(c.total_changes()))?
        .saturating_sub(before);
    let root = fixture.root;
    let path = root.path().join("state.sqlite");
    let size = |suffix: &str| {
        root.path()
            .join(format!("state.sqlite{suffix}"))
            .metadata()
            .map(|s| s.len())
            .unwrap_or_default()
    };
    println!(
        "STREAM_SETTLED {}",
        serde_json::json!({"pieces":pieces,"drive_ms":drive_ms,"changes":changes,"chat":metrics,"tables":measured,"db":size(""),"wal":size("-wal"),"shm":size("-shm")})
    );
    drop((
        db,
        fixture.store,
        fixture.log,
        fixture.pool,
        fixture.agent,
        fixture.cells,
        fixture.lifecycle,
        observation,
    ));
    let start = Instant::now();
    let store = crate::state::TranscriptStore::open(&path, "ordinary-driver", "global")?;
    let log = chat::ChatEventLog::from_database(store.database().clone())?;
    let context = PersistenceCallContext::with_timeout(Duration::from_secs(30))?;
    let reopen_us = start.elapsed().as_micros();
    let start = Instant::now();
    let mut page = store
        .get_dialogue_history_page(
            context,
            StoreHistoryPageRequest {
                conversation_id: "chat".into(),
                snapshot: None,
                before: None,
                limit: 40,
                byte_budget: 256 * 1024,
            },
            false,
        )
        .await?;
    let scope = chat::NativeHistoryManifestScope {
        workspace_id: "global".into(),
        workspace_generation: "ordinary-driver".into(),
        store_snapshot: page.snapshot.clone(),
    };
    let cancel = CancellationToken::new();
    // 与 IPC 一致，先处理已确认正文，其余助手消息才需要来源选择器。
    let mut confirmed = 0;
    page.messages.retain(|row| {
        if row.role != "assistant" {
            return false;
        }
        let Some(info) = row.id.and_then(|id| page.message_info.get(&id.to_string())) else {
            return false;
        };
        if let Some(answer) = &info.confirmed_answer {
            assert_eq!(answer.turn_id, "turn");
            confirmed += 1;
            return false;
        }
        info.native_manifest.is_some()
    });
    let manifest = chat::read_native_history_manifest_selectors(
        &store,
        context,
        &scope,
        &page,
        256 * 1024,
        &cancel,
    )
    .await?;
    for selector in manifest.selectors {
        let approval =
            chat::approve_dialogue_message(&log, &store, context, &scope, selector, &cancel)
                .await?;
        confirmed += usize::from(approval.final_answer_confirmed);
    }
    let history_us = start.elapsed().as_micros();
    let start = Instant::now();
    let page = store.read_page("chat", 1, None, 40, 256 * 1024)?;
    let mut parts = 0;
    let mut thought = String::new();
    let mut text = String::new();
    for row in &page.messages {
        let message = store
            .load("chat", 1, &row.key)?
            .ok_or_else(|| anyhow::anyhow!("missing message"))?;
        for block in message.assistant_blocks.into_iter().flatten() {
            parts += 1;
            if block.phase == AssistantPhase::Reasoning {
                thought.push_str(&block.delta);
            } else {
                text.push_str(&block.delta);
            }
        }
    }
    let load_us = start.elapsed().as_micros();
    println!(
        "STREAM_REOPEN {}",
        serde_json::json!({"pieces":pieces,"db":size(""),"reopen_us":reopen_us,"history_us":history_us,"load_us":load_us,"parts":parts,"confirmed":confirmed,"roles":page.messages.iter().map(|row|&row.role).collect::<Vec<_>>(),"tables":census(store.database())?})
    );
    assert_eq!(parts, 2);
    assert_eq!(confirmed, usize::from(publish));
    assert_eq!(
        page.messages
            .iter()
            .map(|row| row.role.as_str())
            .collect::<Vec<_>>(),
        ["user", "assistant", "tool", "assistant"]
    );
    assert_eq!(thought, "思".repeat(10_000));
    assert_eq!(text, "答\n".repeat(10_000));
    Ok(
        serde_json::json!({"changes":changes,"rows":measured["rows"],"events":metrics.committed_events,"parts":parts}),
    )
}

#[tokio::test]
async fn transport_granularity() -> anyhow::Result<()> {
    let mut samples = Vec::new();
    let mut failures = Vec::new();
    for pieces in [1, 100, 1000, 10_000] {
        match sample(pieces, false).await {
            Ok(sample) => samples.push(sample),
            Err(err) => {
                eprintln!("STREAM_ERROR {pieces} {err:#}");
                failures.push(err);
            }
        }
    }
    anyhow::ensure!(failures.is_empty(), "{failures:?}");
    for pair in samples.windows(2) {
        assert_eq!(pair.first(), pair.last());
    }
    Ok(())
}

#[tokio::test]
async fn merged_answer_visible_after_product_settlement() -> anyhow::Result<()> {
    sample(10_000, true).await?;
    Ok(())
}

// 两次模型调用使用同一个块 ID，各有自己的请求标识。工具之前的文本和最终回答各占一条助手消息。
#[tokio::test]
async fn repeated_block_ids_do_not_join_two_model_calls() -> anyhow::Result<()> {
    check_two_calls(false).await
}

#[tokio::test]
async fn conflicting_native_identity_is_still_rejected() -> anyhow::Result<()> {
    check_two_calls(true).await
}

async fn check_two_calls(conflict: bool) -> anyhow::Result<()> {
    let response = |texts: [&str; 2], tool: bool| -> anyhow::Result<Vec<StreamChunk>> {
        let mut chunks = Vec::new();
        for (i, text) in texts.into_iter().enumerate() {
            chunks.push(StreamChunk::Delta(Box::new(DeltaMessage {
                assistant_blocks: Some(vec![AssistantMessageBlock {
                    provider_source: None,
                    block_id: "same-block".into(),
                    request_id: if tool || conflict {
                        "first-request"
                    } else {
                        "second-request"
                    }
                    .into(),
                    sequence: i as u64,
                    phase: AssistantPhase::Unknown,
                    delta: text.into(),
                    complete: i == 1,
                    provider: None,
                    reasoning: None,
                }]),
                ..Default::default()
            })));
        }
        if tool {
            chunks.push(StreamChunk::Delta(Box::new(DeltaMessage {
                tool_calls: Some(vec![serde_json::from_value(serde_json::json!({
                    "index":0,"id":"discover","type":"function","function":{
                        "name":"tool_search","arguments":r#"{"query":"read_file"}"#
                    }
                }))?]),
                ..Default::default()
            })));
        }
        chunks.push(StreamChunk::Terminal {
            finish_reason: Some(if tool { "tool_calls" } else { "stop" }.into()),
            usage: None,
        });
        Ok(chunks)
    };
    let model = Arc::new(
        MockLlmClient::new()
            .with_model_name("task-path")
            .with_stream_script(response(["我先", "查一下"], true)?)
            .with_stream_script(response(["查到", "了🙂"], false)?),
    );
    let fixture = OrdinaryDriverFixture::with_transcript(model.clone(), true)
        .await
        .map_err(anyhow::Error::msg)?;
    let resources = fixture
        .resources("chat", "turn", Arc::new(MockChatSink::default()))
        .map_err(anyhow::Error::msg)?;
    let outcome = drive_chat(&fixture.agent, &make_turn("check"), resources)
        .await
        .map_err(|err| anyhow::anyhow!("{err}"))?;
    if conflict {
        assert!(
            matches!(&outcome, TurnOutcome::Failed(failure) if failure.message.contains("block observation reused with different payload"))
        );
    } else {
        assert_eq!(outcome, TurnOutcome::Completed);
    }
    assert_eq!(model.call_count(), 2);
    fixture
        .store
        .wait_for_run_driver_idle(
            &crate::tasks::task_runtime::task_tools::formal_run_id_for_turn("turn"),
        )
        .await;
    fixture.shutdown().await.map_err(anyhow::Error::msg)?;
    if conflict {
        return Ok(());
    }
    let path = fixture.root.path().join("state.sqlite");
    let root = fixture.root;
    drop((
        fixture.store,
        fixture.log,
        fixture.pool,
        fixture.agent,
        fixture.cells,
        fixture.lifecycle,
    ));
    let store = crate::state::TranscriptStore::open(&path, "ordinary-driver", "global")?;
    let mut rows = store.read_page("chat", 1, None, 40, 256 * 1024)?.messages;
    rows.sort_by_key(|row| row.ordinal);
    let mut messages = Vec::new();
    for row in rows {
        messages.push(
            store
                .load("chat", 1, &row.key)?
                .ok_or_else(|| anyhow::anyhow!("missing message"))?,
        );
    }
    let [user, first, result, last] = messages.as_slice() else {
        anyhow::bail!("expected four messages")
    };
    assert_eq!(user.role.as_str(), "user");
    assert_eq!(result.role.as_str(), "tool");
    assert_eq!(result.tool_call_id.as_deref(), Some("discover"));
    assert_eq!(
        first
            .tool_calls
            .as_ref()
            .and_then(|v| v.first())
            .map(|call| call.id.as_str()),
        Some("discover")
    );
    for (message, expected) in [(first, "我先查一下"), (last, "查到了🙂")] {
        assert_eq!(message.role.as_str(), "assistant");
        let [part] = message.assistant_blocks.as_deref().unwrap_or_default() else {
            anyhow::bail!("expected one text block per call")
        };
        assert_eq!(part.delta, expected);
        assert_eq!(part.block_id, "same-block");
        assert!(part.complete);
    }
    drop(store);
    root.close()?;
    Ok(())
}
