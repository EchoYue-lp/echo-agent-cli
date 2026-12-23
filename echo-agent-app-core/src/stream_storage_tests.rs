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
                    phase,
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
            let mut stmt=c.prepare("SELECT name FROM sqlite_schema WHERE type='table' AND (name GLOB 'echo_agent_*' OR name GLOB 'echo_product_*' OR name GLOB 'echo_exec_*')")?;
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

// ───────────────────────────────────────────────────────────────────────────
// 04d：真实 chat_driver 路径的调用链重启和交错（Q1 追加；现有 4 项不改）
//
// 复用同父模块 `chat_driver::tests` 的 `OrdinaryDriverFixture`、`MockChatSink`、
// `ordinary_arrangement_and_discovery`、`make_turn` 与 `drive_chat`；这里的
// `agent_invocation` 由真实 `drive_chat_inner` → `FrozenInvocation::capture_primary`
// → `AppDelegationScope::admit` → `record_call` 链路写出。
// ───────────────────────────────────────────────────────────────────────────

fn fourd_sql_count(
    store: &crate::tasks::task_runtime::TaskRuntimeStore,
    sql: &str,
    param: &str,
) -> anyhow::Result<i64> {
    let database = store
        .sqlite_database()
        .ok_or_else(|| anyhow::anyhow!("04d: sqlite owner missing"))?;
    database
        .read_blocking(None, |connection| {
            connection
                .query_row(sql, [param], |row| row.get::<_, i64>(0))
                .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))
        })
        .map_err(|error| anyhow::anyhow!("04d sql count: {error}"))
}

fn fourd_reopen_store(
    path: &std::path::Path,
) -> anyhow::Result<crate::tasks::task_runtime::TaskRuntimeStore> {
    let database = crate::state::sqlite::open_workspace_database(path, "ordinary-driver", "global")
        .map_err(|error| anyhow::anyhow!("04d: reopen workspace database: {error}"))?;
    crate::tasks::task_runtime::TaskRuntimeStore::open_for_workspace_sqlite(database, "global")
        .map_err(|error| anyhow::anyhow!("04d: reopen TaskRuntimeStore: {error:#}"))
}

/// E1：子调用在模型请求内阻塞 → 取消请求后仍 `Running` → 真实取消返回后恰一次
/// `Settled/Cancelled`，重开后不重放。真实 driver + 04c 冻结路径。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_child_invocation_stays_unsettled_until_original_model_returns_then_reopens_once()
-> anyhow::Result<()> {
    use crate::tasks::task_runtime::agent_invocation_store::{
        AgentInvocationOutcome, AgentInvocationStatus, AgentInvocationStore,
    };
    use echo_agent::subagent::SubagentDefinition;

    let llm = Arc::new(
        echo_agent::testing::MockLlmClient::new()
            .with_model_name("task-path")
            .then_tool_calls(ordinary_arrangement_and_discovery(
                "Inspect runtime evidence",
            ))
            .then_tool_call(
                "delegate-work",
                "agent_tool",
                r#"{"agent_name":"explorer","task":"Inspect runtime evidence"}"#,
            )
            .with_response("cancelled child did not stop the parent answer"),
    );
    let fixture = Arc::new(
        OrdinaryDriverFixture::with_transcript(llm.clone(), true)
            .await
            .map_err(anyhow::Error::msg)?,
    );
    let child = echo_agent::testing::MockAgent::new("explorer")
        .with_response("should not be returned after cancellation")
        .with_delay_ms(60_000);
    let registered = child.clone();
    fixture
        .agent
        .write(move |agent| {
            agent.register_subagent_with_definition(
                SubagentDefinition::new("explorer", "Inspect runtime evidence"),
                Box::new(registered),
            )
        })
        .await;

    let sink = Arc::new(MockChatSink::default());
    let resources = fixture
        .resources("04d-cancel-conversation", "04d-cancel-turn", sink)
        .map_err(|error| anyhow::anyhow!("04d[E1] resources: {error}"))?;
    let cancel = resources.cancel.clone();
    let driver_fixture = fixture.clone();
    let driver = tokio::spawn(async move {
        drive_chat(
            &driver_fixture.agent,
            &make_turn("arrange and inspect the runtime"),
            resources,
        )
        .await
    });

    let run_id = crate::tasks::task_runtime::task_tools::formal_run_id_for_turn("04d-cancel-turn");
    // 轮询期间 run 可能尚未被 driver 创建：`read_page` 在 run 缺失时返回
    // `ordinary work read has no original Run`，属正常启动窗口，必须忽略并重试。
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let (observed_running, last_page_error) = loop {
        let page_error = match fixture.store.agent_invocation_page(&run_id, None, 10) {
            Ok(page) => {
                if page
                    .items
                    .iter()
                    .any(|call| call.invocation.status == AgentInvocationStatus::Running)
                {
                    break (true, None);
                }
                None
            }
            Err(error) => Some(error.to_string()),
        };
        if tokio::time::Instant::now() >= deadline {
            break (false, page_error);
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    if !observed_running {
        cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(5), driver).await;
        return Err(anyhow::anyhow!(
            "04d[E1] child invocation never reached Running before cancellation (last page error: {last_page_error:?})"
        ));
    }

    // 取消请求发出之前，原调用仍是 Running：取消不是落库终态。
    let before_cancel = fixture
        .store
        .agent_invocation_page(&run_id, None, 10)
        .map_err(|error| anyhow::anyhow!("04d[E1] page before cancel: {error}"))?;
    anyhow::ensure!(
        before_cancel.items.len() == 1
            && before_cancel.items[0].invocation.status == AgentInvocationStatus::Running,
        "04d[E1] expected exactly one Running child invocation before cancel, got {:?}",
        before_cancel
            .items
            .iter()
            .map(|call| call.invocation.status)
            .collect::<Vec<_>>()
    );
    cancel.cancel();

    let joined = tokio::time::timeout(Duration::from_secs(30), driver)
        .await
        .map_err(|_| anyhow::anyhow!("04d[E1] driver did not return after cancellation"))?;
    if let Err(join_error) = joined {
        return Err(anyhow::anyhow!(
            "04d[E1] driver task panicked: {join_error}"
        ));
    }
    fixture.store.wait_for_run_driver_idle(&run_id).await;

    let mut settled = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let page = fixture
            .store
            .agent_invocation_page(&run_id, None, 10)
            .map_err(|error| anyhow::anyhow!("04d[E1] page after cancel: {error}"))?;
        if let Some(call) = page.items.first()
            && call.invocation.status == AgentInvocationStatus::Settled
        {
            settled = Some(call.clone());
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let settled = settled.ok_or_else(|| {
        anyhow::anyhow!("04d[E1] child invocation did not settle after cancellation")
    })?;
    anyhow::ensure!(
        settled.invocation.outcome == Some(AgentInvocationOutcome::Cancelled),
        "04d[E1] cancelled child settled as {:?}",
        settled.invocation.outcome
    );
    anyhow::ensure!(
        child.call_count() == 1,
        "04d[E1] cancelled child model executed {} times, expected 1",
        child.call_count()
    );
    anyhow::ensure!(
        llm.call_count() >= 2,
        "04d[E1] parent model executed only {} times; cancellation ran before the delegated tool call",
        llm.call_count()
    );
    let (reopened_call, reopened_value) = AgentInvocationStore::read_execution_result(
        &fixture.store,
        &settled.invocation.execution_id,
    )
    .map_err(|error| anyhow::anyhow!("04d[E1] read result: {error}"))?
    .ok_or_else(|| anyhow::anyhow!("04d[E1] cancelled invocation result missing"))?;
    anyhow::ensure!(
        reopened_call.invocation.outcome == Some(AgentInvocationOutcome::Cancelled)
            && reopened_value.is_some(),
        "04d[E1] cancelled invocation lost its real outcome or result after settle"
    );

    // 重开：读取不变、无未结可恢复、真实调用不重放。
    let path = fixture.root.path().join("state.sqlite");
    let before_reopen = serde_json::to_value(
        fixture
            .store
            .agent_invocation_page(&run_id, None, 10)
            .map_err(|error| anyhow::anyhow!("04d[E1] page before reopen: {error}"))?,
    )?;
    let llm_calls = llm.call_count();
    let child_calls = child.call_count();
    fixture.shutdown().await.map_err(anyhow::Error::msg)?;
    let OrdinaryDriverFixture {
        root,
        store,
        agent,
        pool,
        cells,
        log,
        lifecycle,
    } = Arc::try_unwrap(fixture)
        .map_err(|_| anyhow::anyhow!("04d[E1] fixture still shared before reopen"))?;
    drop((store, agent, pool, cells, log, lifecycle));
    let reopened = fourd_reopen_store(&path)?;
    let after_reopen = serde_json::to_value(
        reopened
            .agent_invocation_page(&run_id, None, 10)
            .map_err(|error| anyhow::anyhow!("04d[E1] page after reopen: {error}"))?,
    )?;
    anyhow::ensure!(
        before_reopen == after_reopen,
        "04d[E1] invocation page changed after reopen:\nbefore={before_reopen}\nafter={after_reopen}"
    );
    anyhow::ensure!(
        AgentInvocationStore::recover_interrupted_calls(&reopened)
            .map_err(|error| anyhow::anyhow!("04d[E1] recover calls: {error}"))?
            == 0,
        "04d[E1] completed cancellation was recovered as interrupted work"
    );
    anyhow::ensure!(
        reopened
            .recover_incomplete()
            .map_err(|error| anyhow::anyhow!("04d[E1] recover incomplete: {error}"))?
            == 0,
        "04d[E1] completion after cancellation left recoverable run state"
    );
    anyhow::ensure!(
        child.call_count() == child_calls && llm.call_count() == llm_calls,
        "04d[E1] reopen/recovery re-ran a real model or child call"
    );
    let inventory = crate::state::inspect_run_component_file(&path)
        .map_err(|error| anyhow::anyhow!("04d[E1] inspect: {error:#}"))?;
    anyhow::ensure!(
        inventory.validated_records.get("agent_invocation").copied() == Some(1),
        "04d[E1] inspect: agent_invocation count = {:?}, expected 1",
        inventory.validated_records.get("agent_invocation")
    );
    drop((reopened, root));
    Ok(())
}

/// E2：真实 driver 的子会话继续（同 session 新父 Run）+ 迟到结算被拒；重开不重放。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn late_child_settlement_and_session_reentry_after_real_driver_keep_original_result()
-> anyhow::Result<()> {
    use crate::tasks::task_runtime::agent_invocation_store::{
        AgentInvocationInput, AgentInvocationOutcome, AgentInvocationResultInput,
        AgentInvocationStatus, AgentInvocationStore,
    };
    use echo_agent::subagent::SubagentDefinition;

    let llm1 = Arc::new(
        echo_agent::testing::MockLlmClient::new()
            .with_model_name("task-path")
            .then_tool_calls(ordinary_arrangement_and_discovery(
                "Inspect runtime evidence",
            ))
            .then_tool_call(
                "delegate-work",
                "agent_tool",
                r#"{"agent_name":"explorer","task":"Inspect runtime evidence"}"#,
            )
            .with_response("first ordinary work finished"),
    );
    let fixture = OrdinaryDriverFixture::with_transcript(llm1.clone(), true)
        .await
        .map_err(anyhow::Error::msg)?;
    // 两条脚本响应：第一回合一子调用、第二回合继续同一子会话（共享同一 MockAgent 队列）。
    let child = echo_agent::testing::MockAgent::new("explorer")
        .with_responses(["inspected once", "inspected twice"]);
    let registered = child.clone();
    fixture
        .agent
        .write(move |agent| {
            agent.register_subagent_with_definition(
                SubagentDefinition::new("explorer", "Inspect runtime evidence"),
                Box::new(registered),
            )
        })
        .await;

    let sink1 = Arc::new(MockChatSink::default());
    let resources1 = fixture
        .resources("04d-reentry-conversation", "04d-reentry-turn-1", sink1)
        .map_err(|error| anyhow::anyhow!("04d[E2] resources 1: {error}"))?;
    let outcome1 = drive_chat(
        &fixture.agent,
        &make_turn("arrange and inspect the runtime"),
        resources1,
    )
    .await
    .map_err(|error| anyhow::anyhow!("04d[E2] first drive: {error}"))?;
    anyhow::ensure!(
        outcome1 == TurnOutcome::Completed,
        "04d[E2] first turn did not complete: {outcome1:?}"
    );
    let run1 = crate::tasks::task_runtime::task_tools::formal_run_id_for_turn("04d-reentry-turn-1");
    fixture.store.wait_for_run_driver_idle(&run1).await;
    let page1 = fixture
        .store
        .agent_invocation_page(&run1, None, 10)
        .map_err(|error| anyhow::anyhow!("04d[E2] page 1: {error}"))?;
    anyhow::ensure!(
        page1.items.len() == 1,
        "04d[E2] first turn has {} child invocations, expected 1",
        page1.items.len()
    );
    let call1 = page1.items[0].clone();
    anyhow::ensure!(
        call1.invocation.status == AgentInvocationStatus::Settled
            && call1.invocation.outcome == Some(AgentInvocationOutcome::Completed),
        "04d[E2] first child invocation = {:?}/{:?}",
        call1.invocation.status,
        call1.invocation.outcome
    );
    let session_id = call1.invocation.session_id.clone();
    anyhow::ensure!(
        session_id.starts_with("agent_session-"),
        "04d[E2] unexpected child session id: {session_id}"
    );
    anyhow::ensure!(
        call1.owner.owner_run_id == run1,
        "04d[E2] first call owner = {}, expected {run1}",
        call1.owner.owner_run_id
    );

    // 第二回合：同 session（agent_session_resume=true）的新父 Run。
    let args = serde_json::json!({
        "agent_name": "explorer",
        "task": "Inspect runtime evidence again",
        "session_id": session_id.clone(),
    })
    .to_string();
    let llm2 = Arc::new(
        echo_agent::testing::MockLlmClient::new()
            .with_model_name("task-path")
            .then_tool_call(
                "discover-delegate-2",
                "tool_search",
                r#"{"query":"agent_tool"}"#,
            )
            .then_tool_call("delegate-work-2", "agent_tool", args)
            .with_response("second ordinary work finished"),
    );
    fixture
        .agent
        .write({
            let llm2 = llm2.clone();
            move |agent| agent.set_llm_client(llm2)
        })
        .await;
    let sink2 = Arc::new(MockChatSink::default());
    let resources2 = fixture
        .resources("04d-reentry-conversation", "04d-reentry-turn-2", sink2)
        .map_err(|error| anyhow::anyhow!("04d[E2] resources 2: {error}"))?;
    let outcome2 = drive_chat(
        &fixture.agent,
        &make_turn("arrange and inspect again"),
        resources2,
    )
    .await
    .map_err(|error| anyhow::anyhow!("04d[E2] second drive: {error}"))?;
    anyhow::ensure!(
        outcome2 == TurnOutcome::Completed,
        "04d[E2] second turn did not complete: {outcome2:?}"
    );
    let run2 = crate::tasks::task_runtime::task_tools::formal_run_id_for_turn("04d-reentry-turn-2");
    fixture.store.wait_for_run_driver_idle(&run2).await;
    let page2 = fixture
        .store
        .agent_invocation_page(&run2, None, 10)
        .map_err(|error| anyhow::anyhow!("04d[E2] page 2: {error}"))?;
    anyhow::ensure!(
        page2.items.len() == 1,
        "04d[E2] second turn has {} child invocations, expected 1",
        page2.items.len()
    );
    let call2 = page2.items[0].clone();
    anyhow::ensure!(
        call2.invocation.session_id == session_id,
        "04d[E2] second turn did not resume the same child session: {:?}",
        call2.invocation.session_id
    );
    anyhow::ensure!(
        call2.invocation.parent_run_id == run2,
        "04d[E2] second call parent = {}, expected {run2}",
        call2.invocation.parent_run_id
    );
    anyhow::ensure!(
        call2.owner.owner_run_id == run1,
        "04d[E2] child session owner drifted: {} vs {run1}",
        call2.owner.owner_run_id
    );
    anyhow::ensure!(
        call2.invocation.status == AgentInvocationStatus::Settled
            && call2.invocation.outcome == Some(AgentInvocationOutcome::Completed),
        "04d[E2] second child invocation = {:?}/{:?}",
        call2.invocation.status,
        call2.invocation.outcome
    );
    anyhow::ensure!(
        child.call_count() == 2,
        "04d[E2] child model executed {} times, expected 2",
        child.call_count()
    );
    let owner_page = AgentInvocationStore::read_page(&fixture.store, &run1, None, 10)
        .map_err(|error| anyhow::anyhow!("04d[E2] owner page: {error}"))?;
    anyhow::ensure!(
        owner_page.items.len() == 2,
        "04d[E2] stable-owner page has {} calls, expected 2",
        owner_page.items.len()
    );
    let parent2 = AgentInvocationStore::read_parent_page(&fixture.store, &run2, None, 10)
        .map_err(|error| anyhow::anyhow!("04d[E2] run-2 parent page: {error}"))?;
    anyhow::ensure!(
        parent2.items.len() == 1 && parent2.items[0].owner.owner_run_id == run1,
        "04d[E2] run-2 parent page disagrees on the original owner"
    );
    anyhow::ensure!(
        fourd_sql_count(
            &fixture.store,
            "SELECT COUNT(*) FROM echo_product_task_record WHERE run_id=?1 AND record_kind='agent_session'",
            &run1,
        )? == 1,
        "04d[E2] child session was duplicated instead of resumed"
    );

    // 迟到结算：对已 Settled 的 exe-2 写不同 outcome → Err，原结果不变。
    let database = fixture
        .store
        .sqlite_database()
        .ok_or_else(|| anyhow::anyhow!("04d[E2] sqlite owner missing"))?;
    let generation = database.product_data_generation().to_owned();
    let owner =
        AgentInvocationStore::locate_session(fixture.store.clone(), &session_id, &generation)
            .map_err(|error| anyhow::anyhow!("04d[E2] locate session: {error}"))?
            .ok_or_else(|| anyhow::anyhow!("04d[E2] resumed session has no owner"))?;
    let execution2 = call2.invocation.execution_id.clone();
    let before_late = serde_json::to_value(
        AgentInvocationStore::read_execution_result(&fixture.store, &execution2)
            .map_err(|error| anyhow::anyhow!("04d[E2] read result before late: {error}"))?,
    )?;
    let late = AgentInvocationInput {
        execution_id: execution2.clone(),
        session_id: call2.invocation.session_id.clone(),
        parent_run_id: call2.invocation.parent_run_id.clone(),
        parent_execution_id: call2.invocation.parent_execution_id.clone(),
        turn_id: call2.invocation.turn_id.clone(),
        status: AgentInvocationStatus::Settled,
        outcome: Some(AgentInvocationOutcome::Failed),
        result: Some(AgentInvocationResultInput {
            source_execution_id: execution2.clone(),
            source_event_id: None,
            value: serde_json::json!({"status": "failed", "late": true}),
        }),
    };
    anyhow::ensure!(
        owner.record_call(late, call2.revision).is_err(),
        "04d[E2] late child settlement was accepted after Completed"
    );
    let after_late = serde_json::to_value(
        AgentInvocationStore::read_execution_result(&fixture.store, &execution2)
            .map_err(|error| anyhow::anyhow!("04d[E2] read result after late: {error}"))?,
    )?;
    anyhow::ensure!(
        before_late == after_late,
        "04d[E2] late settlement attempt changed the original child result"
    );

    // 重开：读取不变、无未结、真实调用不重放、生产恢复校验通过。
    let path = fixture.root.path().join("state.sqlite");
    let before_reopen_owner = serde_json::to_value(
        AgentInvocationStore::read_page(&fixture.store, &run1, None, 10)
            .map_err(|error| anyhow::anyhow!("04d[E2] owner page before reopen: {error}"))?,
    )?;
    let before_reopen_result = serde_json::to_value(
        AgentInvocationStore::read_execution_result(&fixture.store, &execution2)
            .map_err(|error| anyhow::anyhow!("04d[E2] result before reopen: {error}"))?,
    )?;
    let llm_calls = llm1.call_count() + llm2.call_count();
    let child_calls = child.call_count();
    fixture.shutdown().await.map_err(anyhow::Error::msg)?;
    let OrdinaryDriverFixture {
        root,
        store,
        agent,
        pool,
        cells,
        log,
        lifecycle,
    } = fixture;
    drop((store, agent, pool, cells, log, lifecycle));
    let reopened = fourd_reopen_store(&path)?;
    let after_reopen_owner = serde_json::to_value(
        AgentInvocationStore::read_page(&reopened, &run1, None, 10)
            .map_err(|error| anyhow::anyhow!("04d[E2] owner page after reopen: {error}"))?,
    )?;
    let after_reopen_result = serde_json::to_value(
        AgentInvocationStore::read_execution_result(&reopened, &execution2)
            .map_err(|error| anyhow::anyhow!("04d[E2] result after reopen: {error}"))?,
    )?;
    anyhow::ensure!(
        before_reopen_owner == after_reopen_owner,
        "04d[E2] invocation page changed after reopen"
    );
    anyhow::ensure!(
        before_reopen_result == after_reopen_result,
        "04d[E2] child result changed after reopen"
    );
    anyhow::ensure!(
        AgentInvocationStore::recover_interrupted_calls(&reopened)
            .map_err(|error| anyhow::anyhow!("04d[E2] recover calls: {error}"))?
            == 0,
        "04d[E2] completed re-entry chain was reported interrupted"
    );
    anyhow::ensure!(
        reopened
            .recover_incomplete()
            .map_err(|error| anyhow::anyhow!("04d[E2] recover incomplete: {error}"))?
            == 0,
        "04d[E2] completed re-entry chain left recoverable run state"
    );
    anyhow::ensure!(
        child.call_count() == child_calls && llm1.call_count() + llm2.call_count() == llm_calls,
        "04d[E2] reopen/recovery re-ran a real model or child call"
    );
    let inventory = crate::state::inspect_run_component_file(&path)
        .map_err(|error| anyhow::anyhow!("04d[E2] inspect: {error:#}"))?;
    anyhow::ensure!(
        inventory.validated_records.get("agent_invocation").copied() == Some(2),
        "04d[E2] inspect: agent_invocation count = {:?}, expected 2",
        inventory.validated_records.get("agent_invocation")
    );
    anyhow::ensure!(
        inventory
            .validated_records
            .get("agent_invocation_link")
            .copied()
            == Some(2),
        "04d[E2] inspect: agent_invocation_link count = {:?}, expected 2",
        inventory.validated_records.get("agent_invocation_link")
    );
    drop((reopened, root));
    Ok(())
}

/// E3：跨两个工作区共享同一进程静态 write governor；取得正数峰值后归零。
/// 必须在单 selector 一进程下运行（静态计数会被同进程其他测试污染）。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cross_workspace_write_admission_shares_the_process_governor_peak_and_returns_to_zero()
-> anyhow::Result<()> {
    use crate::chat_resources::{ChatResources, ChatToolExecutionScope};
    use crate::tasks::task_runtime::process_execution_resource_snapshot;
    use crate::workspace::{WorkspaceExecutionScope, WorkspaceId};
    use echo_agent::agent::{CancellationToken, EventIdentity};
    use echo_agent::tools::permission::ToolPermission;
    use echo_agent::tools::{ToolCapabilities, ToolContext, ToolRiskLevel};

    fn governor_scope(
        suffix: &str,
        root: &std::path::Path,
    ) -> anyhow::Result<(
        Arc<dyn echo_agent::tools::ToolExecutionScope>,
        echo_agent::tools::ToolContext,
    )> {
        let scope_name = format!("04d-governor-scope-{suffix}");
        let generation = format!("04d-governor-generation-{suffix}");
        let database = echo_agent::sqlite::SqliteDatabase::open_in_memory_core(
            echo_agent::sqlite::DatabaseKind::Workspace,
            generation,
            Some(scope_name.as_str()),
        )
        .map_err(|error| anyhow::anyhow!("04d[E3] open workspace {suffix}: {error}"))?;
        let store = Arc::new(
            crate::tasks::task_runtime::TaskRuntimeStore::open_for_workspace_sqlite(
                database,
                scope_name.clone(),
            )
            .map_err(|error| anyhow::anyhow!("04d[E3] open store {suffix}: {error:#}"))?,
        );
        let conversation = format!("04d-governor-conversation-{suffix}");
        let message = format!("04d-governor-message-{suffix}");
        let resources = Arc::new(ChatResources {
            notification_source: None,
            execution_scope: WorkspaceExecutionScope::workspace(
                &WorkspaceId::from_name(&scope_name),
                root.to_path_buf(),
            ),
            workspace_io_receipt: None,
            pool: None,
            store: Some(store),
            sink: Arc::new(MockChatSink::default()),
            webhook_emitter: None,
            conv_id: Some(conversation.clone()),
            root_message_id: message.clone(),
            attachments: Vec::new(),
            cancel: CancellationToken::new(),
            review_integration: None,
            memory_generation: None,
            human_loop_provider: None,
        });
        let identity = EventIdentity::for_chat(
            Some(conversation.clone()),
            format!("04d-governor-turn-{suffix}"),
            message.clone(),
            None,
        )
        .map_err(|error| anyhow::anyhow!("04d[E3] identity {suffix}: {error}"))?
        .with_execution_id(format!("04d-governor-execution-{suffix}"))
        .map_err(|error| anyhow::anyhow!("04d[E3] identity execution {suffix}: {error}"))?;
        let scope = ChatToolExecutionScope::capture_root(resources, identity.clone())
            .map_err(|error| anyhow::anyhow!("04d[E3] capture_root {suffix}: {error}"))?;
        let context = ToolContext {
            conversation_id: Some(conversation),
            turn_id: Some(identity.turn_id.as_str().to_owned()),
            message_id: Some(message),
            execution_id: identity
                .execution_id
                .as_ref()
                .map(|value| value.as_str().to_owned()),
            ..Default::default()
        };
        Ok((scope, context))
    }

    let before = process_execution_resource_snapshot();
    anyhow::ensure!(
        before.write_active <= before.write_limit && before.within_limits(),
        "04d[E3] baseline governor snapshot is invalid: {before:?}"
    );
    anyhow::ensure!(
        before.write_limit > 0,
        "04d[E3] the real write governor has no positive limit: {before:?}"
    );
    let limit = before.write_limit;
    let available = limit - before.write_active;
    anyhow::ensure!(
        available > 0,
        "04d[E3] no free write permit at baseline: {before:?}"
    );

    let root_a = tempfile::tempdir()?;
    let root_b = tempfile::tempdir()?;
    let (scope_a, context_a) = governor_scope("a", root_a.path())?;
    let (scope_b, context_b) = governor_scope("b", root_b.path())?;
    let invocation = echo_agent::agent::ToolInvocation {
        requested_name: "04d-governor-write".into(),
        requested_args: serde_json::json!({"probe": true}),
        name: "04d-governor-write".into(),
        args: serde_json::json!({"probe": true}),
        rewrites: Vec::new(),
    };
    let capabilities =
        ToolCapabilities::mutating(ToolRiskLevel::Standard, vec![ToolPermission::Write]);

    // 跨 A/B 共享同一进程 write 上限：合计取满，而不是每库各取一份。
    let mut guards = Vec::new();
    for index in 0..available {
        let (scope, context) = if index % 2 == 0 {
            (&scope_a, &context_a)
        } else {
            (&scope_b, &context_b)
        };
        let guard = scope
            .acquire_effect(context, &invocation, 0, capabilities.clone())
            .await
            .map_err(|error| anyhow::anyhow!("04d[E3] acquire {index}: {error}"))?
            .ok_or_else(|| anyhow::anyhow!("04d[E3] write capability returned no permit"))?;
        guards.push(guard);
    }
    let saturated = process_execution_resource_snapshot();
    anyhow::ensure!(
        saturated.write_active == limit,
        "04d[E3] cross-workspace peak write_active = {}, expected limit {limit}",
        saturated.write_active
    );
    anyhow::ensure!(
        saturated.within_limits(),
        "04d[E3] saturated snapshot violates limits: {saturated:?}"
    );

    // 第 limit+1 路（B 侧）等待许可；取消后无 effect，也不改变活跃数。
    let cancel = CancellationToken::new();
    let waiter_cancel = cancel.clone();
    let waiter_scope = scope_b.clone();
    let mut waiter_context = context_b.clone();
    waiter_context.cancel = Some(Arc::new(waiter_cancel));
    let waiter_invocation = invocation.clone();
    let waiter_capabilities = capabilities.clone();
    let waiter = tokio::spawn(async move {
        waiter_scope
            .acquire_effect(&waiter_context, &waiter_invocation, 1, waiter_capabilities)
            .await
    });
    tokio::task::yield_now().await;
    cancel.cancel();
    let waiter_outcome = tokio::time::timeout(Duration::from_secs(10), waiter)
        .await
        .map_err(|_| anyhow::anyhow!("04d[E3] cancelled waiter did not return"))??;
    anyhow::ensure!(
        matches!(waiter_outcome, Err(echo_agent::error::ReactError::Agent(ref error))
            if matches!(error.as_ref(), echo_agent::error::AgentError::Cancelled(_))),
        "04d[E3] cancelled waiter was not rejected as Cancelled: {waiter_outcome:?}"
    );
    anyhow::ensure!(
        process_execution_resource_snapshot().write_active == limit,
        "04d[E3] a cancelled waiter released or duplicated a write permit"
    );

    drop(guards);
    let drained = process_execution_resource_snapshot();
    anyhow::ensure!(
        drained.write_active == before.write_active,
        "04d[E3] write_active after drop = {}, expected baseline {}",
        drained.write_active,
        before.write_active
    );
    anyhow::ensure!(
        drained.within_limits(),
        "04d[E3] drained snapshot violates limits: {drained:?}"
    );
    Ok(())
}
