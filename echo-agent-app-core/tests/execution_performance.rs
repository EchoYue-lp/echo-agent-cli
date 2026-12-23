//! R04 执行规模验证。使用隔离应用库、真实读写和真实子进程。
//! 通过 --exact --ignored 独立运行，外层同时记录已编译二进制的最大 RSS。
#[path = "support/execution_fixture.rs"]
mod execution_fixture;

use anyhow::{Context, Result, ensure};
use echo_agent::{
    agent::ToolInvocation,
    error::ReactError,
    execution::{ExecutionStatus, ExecutionStore, TerminalStatus},
    sqlite::{SqliteDatabase, SqliteExecutionStore},
    tools::{
        ToolResult,
        cell::{CommandCellOwner, CommandCellPhase, CommandCellRequest},
    },
};
use echo_agent_app_core::api::{
    state::TranscriptStore,
    tasks::task_runtime::process_execution_resource_snapshot,
    tool_execution::{DEFAULT_DETAIL_PAGE_BYTES, ToolExecutionOwner, ToolExecutionRepository},
};
use execution_fixture::{ExecutionFixture, SHELL};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    path::Path,
    sync::Barrier,
    time::{Duration, Instant},
};

fn totals(db: &SqliteDatabase) -> Result<(u64, i64, i64)> {
    Ok(db.read_blocking(None,|c|{
        let (bytes,chunks)=c.query_row("SELECT (SELECT COALESCE(SUM(byte_length),0) FROM echo_agent_content_blob),(SELECT COUNT(*) FROM echo_exec_output_chunk)",[],|row|Ok((row.get(0)?,row.get(1)?))).map_err(|e|ReactError::Other(e.to_string()))?;
        Ok((c.total_changes(),bytes,chunks))
    })?)
}

fn tool_history(path: &Path, scope: &str, barrier: &Barrier) -> Result<Vec<Value>> {
    barrier.wait();
    let mut rows = Vec::new();
    let sizes = [1024usize, 64 * 1024, 1024 * 1024, 10 * 1024 * 1024];
    let mut originals = Vec::new();
    {
        let transcript = TranscriptStore::open(path, "measurement", scope)?;
        let db = transcript.database();
        let tools = ToolExecutionRepository::from_database(db.clone())?;
        let owner = ToolExecutionOwner::Chat {
            message_id: "same-turn".into(),
        };
        for bytes in sizes {
            let mut body = String::with_capacity(bytes + 96);
            let mut line = 0u64;
            while body.len() < bytes {
                use std::fmt::Write;
                writeln!(
                    &mut body,
                    "{scope}: {bytes} {line:010} 原始输出行 with text and controls\t{line:08x}"
                )?;
                line += 1;
            }
            let end = body.floor_char_boundary(bytes);
            body.truncate(end);
            body.extend(std::iter::repeat_n('x', bytes - end));
            let expected = Sha256::digest(body.as_bytes());
            let result = ToolResult::success(body);
            let call = format!("same-{bytes}");
            let invocation = ToolInvocation {
                name: "read_file".into(),
                requested_name: "read_file".into(),
                args: json!({"bytes":bytes}),
                requested_args: json!({"bytes":bytes}),
                rewrites: Vec::new(),
            };
            let before = totals(db)?;
            let initial = db.committed_row_transactions();
            let start = Instant::now();
            let id = tools
                .project_start(
                    scope,
                    owner.clone(),
                    Some("same-conversation"),
                    None,
                    &call,
                    &invocation,
                )?
                .summary
                .detail_ref;
            let committed = tools.project_finish(scope, &owner, &call, &result)?;
            assert!(committed.changed);
            let elapsed = start.elapsed();
            let writes = db.committed_row_transactions() - initial;
            let after = totals(db)?;
            ensure!(writes >= 2 && after.2 > before.2 && after.1 - before.1 >= bytes as i64);
            let duplicate = tools.project_finish(scope, &owner, &call, &result)?;
            ensure!(!duplicate.changed && totals(db)? == after);
            originals.push((id, bytes, expected));
            rows.push(json!({"workspace":scope,"body_bytes":bytes,"commit_ms":elapsed.as_secs_f64()*1000.0,
                "write_transactions":writes,"row_changes":after.0-before.0,"content_bytes":after.1-before.1,
                "content_to_body_ratio":(after.1-before.1) as f64 /bytes as f64,"chunks":after.2-before.2}));
        }
    }
    let restart = Instant::now();
    let reopened = TranscriptStore::open(path, "measurement", scope)?;
    let tools = ToolExecutionRepository::from_database(reopened.database().clone())?;
    let reopen_ms = restart.elapsed().as_secs_f64() * 1000.0;
    let before = totals(reopened.database())?;
    for ((id, bytes, expected), row) in originals.into_iter().zip(&mut rows) {
        let start = Instant::now();
        ensure!(
            tools
                .read_output("foreign", &id, None, DEFAULT_DETAIL_PAGE_BYTES)
                .is_err()
        );
        let mut cursor = None;
        let mut digest = Sha256::new();
        let mut pages = 0;
        let mut consumed = 0;
        loop {
            let page =
                tools.read_output(scope, &id, cursor.as_deref(), DEFAULT_DETAIL_PAGE_BYTES)?;
            let size: usize = page.chunks.iter().map(|chunk| chunk.text.len()).sum();
            ensure!(size > 0 && size <= DEFAULT_DETAIL_PAGE_BYTES);
            for chunk in page.chunks {
                digest.update(chunk.text.as_bytes());
            }
            consumed += size;
            pages += 1;
            if page.complete {
                ensure!(page.next_cursor.is_none());
                break;
            }
            ensure!(page.next_cursor.is_some() && page.next_cursor != cursor);
            cursor = page.next_cursor;
        }
        ensure!(consumed == bytes && digest.finalize() == expected);
        row["reopen_ms"] = json!(reopen_ms);
        row["pages"] = json!(pages);
        row["read_ms"] = json!(start.elapsed().as_secs_f64() * 1000.0);
        row["sha256"] = json!(format!("{expected:x}"));
    }
    ensure!(totals(reopened.database())? == before);
    Ok(rows)
}

#[test]
#[ignore = "R04 多工作区并发，独立进程测量"]
fn concurrent_tool_sizes_and_reopened_reads() -> Result<()> {
    let root = tempfile::tempdir()?;
    let barrier = Barrier::new(3);
    let groups = std::thread::scope(|scope| {
        let mut workers = Vec::new();
        for owner in ["first", "second", "third"] {
            let path = root.path().join(format!("{owner}.sqlite"));
            let barrier = &barrier;
            workers.push(scope.spawn(move || tool_history(&path, owner, barrier)));
        }
        workers
            .into_iter()
            .map(|job| {
                job.join()
                    .map_err(|_| anyhow::anyhow!("tool worker failed"))?
            })
            .collect::<Result<Vec<_>>>()
    })?;
    assert_eq!(groups.len(), 3);
    assert!(groups.iter().all(|rows| rows.len() == 4));
    println!("r04_tool_measurements={}", serde_json::to_string(&groups)?);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "R04 独立长命令与原资源释放测量"]
async fn long_command_keeps_the_only_slot_until_eof() -> Result<()> {
    let _shell = SHELL.lock().await;
    let root = tempfile::tempdir()?;
    let first = ExecutionFixture::open(&root.path().join("a"), "a")?;
    let second = ExecutionFixture::open(&root.path().join("b"), "b")?;
    let db = first
        .store
        .sqlite_database()
        .context("command database missing")?;
    let kernel = SqliteExecutionStore::new(db.clone());
    let start_writes = db.committed_row_transactions();
    let before = totals(&db)?;
    let make = |command: &str| CommandCellRequest {
        command: command.to_owned(),
        timeout_secs: Some(90),
        owner: CommandCellOwner {
            conversation_id: Some("same-chat".into()),
            turn_id: Some("same-turn".into()),
            message_id: Some("same-turn".into()),
            execution_id: Some("same-agent".into()),
            call_id: Some("same-tool".into()),
            run_id: None,
        },
        ..Default::default()
    };
    let start = Instant::now();
    let id = first
        .registry
        .launch(make("printf 'ready\n'; sleep 30; printf '结束\n' >&2"))
        .await?
        .cell_id;
    let initial = first.wait_for(&id, CommandCellPhase::Running).await?;
    assert!(initial.new_output.contains("ready"));
    let other = second
        .registry
        .launch(make("printf 'other\n'"))
        .await?
        .cell_id;
    assert_ne!(id, other);
    assert!(!second.registry.stop(&id));
    let mut cursor = initial.next_cursor;
    let mut actual = initial.new_output;
    let mut waits = 0;
    let terminal = tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let delta = first.registry.wait(&id, cursor, 1000).await?;
            waits += 1;
            assert!(delta.next_cursor >= cursor);
            cursor = delta.next_cursor;
            actual.push_str(&delta.new_output);
            if delta.is_drained() {
                break Ok::<_, anyhow::Error>(delta.snapshot);
            }
            if start.elapsed() < Duration::from_secs(25) {
                assert_eq!(
                    second.registry.wait(&other, 0, 0).await?.snapshot.phase,
                    CommandCellPhase::Queued
                );
                let usage = process_execution_resource_snapshot();
                assert!(usage.within_limits());
                assert_eq!(usage.shell_active, 1);
                assert_eq!(
                    kernel.receipt(&id)?.map(|r| r.status),
                    Some(ExecutionStatus::Running)
                );
            }
        }
    })
    .await??;
    let elapsed = start.elapsed();
    assert!(elapsed >= Duration::from_secs(30));
    assert_eq!(actual, "ready\n结束\n");
    assert_eq!(terminal.total_output_bytes, actual.len() as u64);
    assert_eq!(terminal.exit_code, Some(0));
    assert_eq!(terminal.phase, CommandCellPhase::Succeeded);
    assert_eq!(
        kernel.receipt(&id)?.map(|r| r.status),
        Some(ExecutionStatus::Terminal(TerminalStatus::Settled))
    );
    second.wait_for(&other, CommandCellPhase::Succeeded).await?;
    first.shutdown().await?;
    second.shutdown().await?;
    assert_eq!(process_execution_resource_snapshot().shell_active, 0);
    let after = totals(&db)?;
    println!(
        "r04_command_measurements={}",
        json!({"elapsed_ms":elapsed.as_millis(),"waits":waits,
       "write_transactions":db.committed_row_transactions()-start_writes,"row_changes":after.0-before.0,"content_bytes":after.1-before.1,
       "total_output_bytes":terminal.total_output_bytes,"workspaces":2,"shells_at_end":0})
    );
    Ok(())
}
