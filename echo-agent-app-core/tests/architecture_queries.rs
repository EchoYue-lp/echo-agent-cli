//! 04d：主库当前状态、原 result、事件与重开读取的只读对照（V05/V10 子集）。
//!
//! 只走 `echo_agent_app_core::api::*` 的公开面；夹具在 `tests/support/architecture_fixtures.rs`。
//! 本文件的用例全部是「读对照 / 分页 / 事件删除 / 作用域负例」，不新增产品写路径。

#[path = "support/architecture_fixtures.rs"]
mod architecture_fixtures;

use anyhow::{Result, anyhow, ensure};
use architecture_fixtures::*;
use echo_agent_app_core::api::tasks::task_runtime::agent_invocation_store::{
    AgentInvocationCommandPhase, AgentInvocationOutcome, AgentInvocationStatus,
    AgentInvocationStore,
};
use serde_json::{Value, json};

fn page_ids(
    page: &echo_agent_app_core::api::tasks::task_runtime::agent_invocation_store::AgentInvocationPage,
) -> Vec<String> {
    page.items
        .iter()
        .map(|call| call.invocation.execution_id.clone())
        .collect()
}

/// 固定三段继续链：exe-1（run-1）→ exe-2（run-2，parent_execution=exe-1）→ exe-x（run-2）。
fn record_call_chain(
    f: &Joint04d,
    execution: &str,
    parent: &str,
    parent_execution: Option<&str>,
) -> Result<()> {
    let store = f.bind(RUN_FIRST)?;
    let mut accepted_input = accepted(execution, parent, SESSION);
    accepted_input.parent_execution_id = parent_execution.map(str::to_string);
    let mut running_input = running(execution, parent, SESSION);
    running_input.parent_execution_id = accepted_input.parent_execution_id.clone();
    let mut settled_input = settled(
        execution,
        parent,
        SESSION,
        AgentInvocationOutcome::Completed,
    );
    settled_input.parent_execution_id = accepted_input.parent_execution_id.clone();
    let accepted_call = store.record_call(accepted_input, 0)?;
    let running_call = store.record_call(running_input, accepted_call.revision)?;
    store.record_call(settled_input, running_call.revision)?;
    Ok(())
}

/// 一次采集「公开读视图」：调用、结果、分页、命令、run 头与事件。
fn call_chain_view(f: &Joint04d) -> Result<Value> {
    let owner = f.bind(RUN_FIRST)?;
    Ok(json!({
        "execution_first": AgentInvocationStore::read_execution(&f.runtime, EXE_FIRST)?,
        "execution_later": AgentInvocationStore::read_execution(&f.runtime, EXE_LATER)?,
        "result_first": AgentInvocationStore::read_execution_result(&f.runtime, EXE_FIRST)?,
        "owner_page": AgentInvocationStore::read_page(&f.runtime, RUN_FIRST, None, 10)?,
        "parent_page": AgentInvocationStore::read_parent_page(&f.runtime, RUN_LATER, None, 10)?,
        "session_page": owner.list_calls(Some(SESSION), None, 10)?,
        "command": owner.command("cmd-1")?,
        "run_first": f.runtime.get_run(RUN_FIRST)?,
        "run_later": f.runtime.get_run(RUN_LATER)?,
        "events": f.runtime.list_events(RUN_FIRST, 0)?,
    }))
}

// ── Q1 重开读取逐字段相等 ───────────────────────────────────────────────────

#[test]
fn reopened_reads_match_original_rows_results_and_events_for_the_call_chain() -> Result<()> {
    let f = Joint04d::new()?;
    record_call_chain(&f, EXE_FIRST, RUN_FIRST, None)?;
    record_call_chain(&f, EXE_LATER, RUN_LATER, Some(EXE_FIRST))?;
    record_call_chain(&f, EXE_CONTROL, RUN_LATER, None)?;

    // cmd-1：Persisted → MailboxAccepted → Drained → TurnSettled。
    let owner = f.bind(RUN_FIRST)?;
    let mut command = command_input("cmd-1", EXE_FIRST, SESSION);
    let mut command_record = owner.record_command(command.clone(), 0)?;
    for phase in [
        AgentInvocationCommandPhase::MailboxAccepted,
        AgentInvocationCommandPhase::Drained,
        AgentInvocationCommandPhase::TurnSettled,
    ] {
        command.phase = phase;
        command_record = owner.record_command(command.clone(), command_record.revision)?;
    }
    ensure!(
        command_record.command.phase == AgentInvocationCommandPhase::TurnSettled,
        "04d[Q1] setup: cmd-1 did not reach TurnSettled"
    );
    drop(owner);

    let before_snapshot = DbSnapshot::capture(&f.database)?;
    let before_view = call_chain_view(&f)?;
    let before_inventory = f.inspect()?;
    ensure!(
        before_view
            .get("execution_first")
            .is_some_and(|value| !value.is_null()),
        "04d[Q1] setup: exe-1 read view is null"
    );

    let f = f.reopen()?;
    let after_snapshot = DbSnapshot::capture(&f.database)?;
    let after_view = call_chain_view(&f)?;
    before_snapshot.assert_same(&after_snapshot, "Q1 reopen")?;
    ensure!(
        before_view == after_view,
        "04d[Q1] op=reopen: public read view changed after reopen:\nbefore={before_view}\nafter={after_view}"
    );
    ensure!(
        AgentInvocationStore::recover_interrupted_calls(&f.runtime)? == 0,
        "04d[Q1] op=reopen: completed chain reported interrupted calls"
    );
    let after_inventory = f.inspect()?;
    ensure!(
        before_inventory == after_inventory,
        "04d[Q1] op=reopen: restore inventory changed: before={before_inventory:?} after={after_inventory:?}"
    );
    ensure!(
        after_inventory.runs == 3,
        "04d[Q1] op=reopen: runs = {}, expected 3",
        after_inventory.runs
    );
    Ok(())
}

// ── Q2 分页、父 link、owner 作用域在重开后保持 ──────────────────────────────

#[test]
fn call_pages_and_parent_links_keep_owner_order_and_scope_after_reopen() -> Result<()> {
    let f = Joint04d::new()?;
    record_call_chain(&f, EXE_FIRST, RUN_FIRST, None)?;
    record_call_chain(&f, EXE_LATER, RUN_LATER, Some(EXE_FIRST))?;
    record_call_chain(&f, EXE_CONTROL, RUN_LATER, None)?;

    // read_page：按 record_id 排序的 keyset 游标（1..256 上限）。
    let page1 = AgentInvocationStore::read_page(&f.runtime, RUN_FIRST, None, 2)?;
    ensure!(
        page_ids(&page1) == vec![EXE_FIRST, EXE_LATER]
            && page1.next_after_id.as_deref() == Some(EXE_LATER),
        "04d[Q2] op=page1: ids={:?} next={:?}",
        page_ids(&page1),
        page1.next_after_id
    );
    let page2 = AgentInvocationStore::read_page(&f.runtime, RUN_FIRST, Some(EXE_LATER), 2)?;
    ensure!(
        page_ids(&page2) == vec![EXE_CONTROL] && page2.next_after_id.is_none(),
        "04d[Q2] op=page2: ids={:?} next={:?}",
        page_ids(&page2),
        page2.next_after_id
    );
    let control_page = AgentInvocationStore::read_page(&f.runtime, RUN_CONTROL, None, 10)?;
    ensure!(
        control_page.items.is_empty() && control_page.next_after_id.is_none(),
        "04d[Q2] op=unrelated: unrelated run-x returned calls"
    );

    // read_parent_page：只列本次实际父 Run 的 link；exe-1 不在 run-2。
    let parent1 = AgentInvocationStore::read_parent_page(&f.runtime, RUN_LATER, None, 1)?;
    ensure!(
        page_ids(&parent1) == vec![EXE_LATER]
            && parent1.next_after_id.as_deref() == Some(EXE_LATER),
        "04d[Q2] op=parent1: ids={:?} next={:?}",
        page_ids(&parent1),
        parent1.next_after_id
    );
    ensure!(
        parent1.items[0].owner.owner_run_id == RUN_FIRST
            && parent1.items[0].invocation.parent_run_id == RUN_LATER,
        "04d[Q2] op=parent1: parent link lost the stable owner or new parent"
    );
    let parent2 =
        AgentInvocationStore::read_parent_page(&f.runtime, RUN_LATER, Some(EXE_LATER), 10)?;
    ensure!(
        page_ids(&parent2) == vec![EXE_CONTROL] && parent2.next_after_id.is_none(),
        "04d[Q2] op=parent2: ids={:?} next={:?}",
        page_ids(&parent2),
        parent2.next_after_id
    );

    // list_calls：session 过滤后分页；未注册 session 拒绝。
    let owner = f.bind(RUN_FIRST)?;
    let session1 = owner.list_calls(Some(SESSION), None, 1)?;
    ensure!(
        page_ids(&session1) == vec![EXE_FIRST]
            && session1.next_after_id.as_deref() == Some(EXE_FIRST),
        "04d[Q2] op=session1: ids={:?} next={:?}",
        page_ids(&session1),
        session1.next_after_id
    );
    let session2 = owner.list_calls(Some(SESSION), Some(EXE_FIRST), 10)?;
    ensure!(
        page_ids(&session2) == vec![EXE_LATER, EXE_CONTROL] && session2.next_after_id.is_none(),
        "04d[Q2] op=session2: ids={:?} next={:?}",
        page_ids(&session2),
        session2.next_after_id
    );
    ensure!(
        owner.list_calls(Some("no-session"), None, 10).is_err(),
        "04d[Q2] op=session-unknown: unregistered session was accepted by list_calls"
    );
    drop(owner);

    // 重开后同样分页/排序/owner 保持。
    let f = f.reopen()?;
    let reopened_page1 = AgentInvocationStore::read_page(&f.runtime, RUN_FIRST, None, 2)?;
    ensure!(
        page_ids(&reopened_page1) == vec![EXE_FIRST, EXE_LATER]
            && reopened_page1.next_after_id.as_deref() == Some(EXE_LATER),
        "04d[Q2] op=reopen-page1: ids={:?} next={:?}",
        page_ids(&reopened_page1),
        reopened_page1.next_after_id
    );
    let reopened_parent2 =
        AgentInvocationStore::read_parent_page(&f.runtime, RUN_LATER, Some(EXE_LATER), 10)?;
    ensure!(
        page_ids(&reopened_parent2) == vec![EXE_CONTROL],
        "04d[Q2] op=reopen-parent2: ids={:?}",
        page_ids(&reopened_parent2)
    );
    let reopened_owner = f.bind(RUN_FIRST)?;
    let reopened_session1 = reopened_owner.list_calls(Some(SESSION), None, 1)?;
    ensure!(
        page_ids(&reopened_session1) == vec![EXE_FIRST]
            && reopened_session1.next_after_id.as_deref() == Some(EXE_FIRST),
        "04d[Q2] op=reopen-session1: ids={:?} next={:?}",
        page_ids(&reopened_session1),
        reopened_session1.next_after_id
    );
    let reopened_control = AgentInvocationStore::read_page(&f.runtime, RUN_CONTROL, None, 10)?;
    ensure!(
        reopened_control.items.is_empty(),
        "04d[Q2] op=reopen-unrelated: unrelated run-x returned calls"
    );
    Ok(())
}

// ── Q3 原始 SQL 快照 ↔ 公开读 ↔ 生产恢复校验：删事件 + 父墓碑后一致 ─────────

#[test]
fn raw_sql_snapshot_and_public_queries_agree_after_event_deletion_and_parent_tombstone()
-> Result<()> {
    let f = Joint04d::new()?;
    record_call_chain(&f, EXE_FIRST, RUN_FIRST, None)?;

    // exe-2 在 run-2 上 Accepted → Running；随后父 Run 墓碑。
    let owner = f.bind(RUN_FIRST)?;
    let mut accepted2 = accepted(EXE_LATER, RUN_LATER, SESSION);
    accepted2.parent_execution_id = Some(EXE_FIRST.to_string());
    let mut running2 = running(EXE_LATER, RUN_LATER, SESSION);
    running2.parent_execution_id = Some(EXE_FIRST.to_string());
    let accepted2_call = owner.record_call(accepted2, 0)?;
    let running2_call = owner.record_call(running2, accepted2_call.revision)?;
    drop(owner);

    let events_before = f.event_count(RUN_FIRST)?;
    ensure!(
        events_before > 0,
        "04d[Q3] op=event-delete: expected run-1 events, got {events_before}"
    );
    let _ = f.delete_events(RUN_FIRST)?;
    f.runtime
        .remove_conversation(CONV_LATER)
        .map_err(|error| anyhow!("04d[Q3] op=tombstone: remove_conversation(conv-2): {error}"))?;

    let check = |f: &Joint04d| -> Result<()> {
        let (call, value) = AgentInvocationStore::read_execution_result(&f.runtime, EXE_FIRST)?
            .ok_or_else(|| {
                anyhow!("04d[Q3] op=read: exe-1 result missing after event delete/tombstone")
            })?;
        ensure!(
            value == Some(result_value()),
            "04d[Q3] op=read: exe-1 result value changed: {value:?}"
        );
        let result_ref = call
            .invocation
            .result
            .as_ref()
            .ok_or_else(|| anyhow!("04d[Q3] op=read: exe-1 result pin missing"))?;
        let content_sha = content_sha_hex(&f.database, &result_ref.content_id)?;
        ensure!(
            result_ref.sha256.eq_ignore_ascii_case(&content_sha),
            "04d[Q3] op=read: result pin sha {} != content blob {content_sha}",
            result_ref.sha256
        );
        ensure!(
            call.invocation.status == AgentInvocationStatus::Settled
                && call.invocation.outcome == Some(AgentInvocationOutcome::Completed),
            "04d[Q3] op=read: exe-1 is no longer Settled/Completed"
        );
        ensure!(
            f.event_count(RUN_FIRST)? == 0,
            "04d[Q3] op=event-delete: run-1 still has runtime events"
        );
        let deletion_records = scalar_i64(
            &f.database,
            "SELECT COUNT(*) FROM echo_product_task_record WHERE run_id=?1 AND record_kind='deletion'",
            RUN_LATER,
        )?;
        ensure!(
            deletion_records == 1,
            "04d[Q3] op=read: run-2 deletion record count = {deletion_records}, expected 1"
        );
        ensure!(
            AgentInvocationStore::read_page(&f.runtime, RUN_CONTROL, None, 10)?
                .items
                .is_empty(),
            "04d[Q3] op=read: unrelated run-x returned calls"
        );
        let inventory = f.inspect()?;
        ensure!(
            inventory.runs == 3,
            "04d[Q3] op=inspect: runs = {}, expected 3",
            inventory.runs
        );
        ensure!(
            inventory.validated_records.get("deletion").copied() == Some(1),
            "04d[Q3] op=inspect: deletion count = {:?}, expected 1",
            inventory.validated_records.get("deletion")
        );
        Ok(())
    };

    check(&f)?;
    let after_ops = DbSnapshot::capture(&f.database)?;
    let f = f.reopen()?;
    DbSnapshot::capture(&f.database)?.assert_same(&after_ops, "Q3 reopen")?;
    check(&f)?;

    // 墓碑后的原 exe-2 仍按 Running 原样可查（读允许、不伪造终态）。
    let exe2 = AgentInvocationStore::read_execution(&f.runtime, EXE_LATER)?
        .ok_or_else(|| anyhow!("04d[Q3] op=read: exe-2 missing after reopen"))?;
    ensure!(
        exe2.invocation.status == AgentInvocationStatus::Running
            && exe2.revision == running2_call.revision
            && exe2.invocation.result.is_none(),
        "04d[Q3] op=read: tombstoned exe-2 state changed: {:?}",
        exe2.invocation
    );
    Ok(())
}

// ── Q4 作用域/未知 session/无关 Run 的负例：零写入、零串读 ──────────────────

#[test]
fn scope_mismatch_unknown_session_and_unrelated_run_queries_stay_zero_side_effect() -> Result<()> {
    let f = Joint04d::new()?;
    let first = f.bind(RUN_FIRST)?;
    let baseline = DbSnapshot::capture(&f.database)?;

    // 不存在的父 Run：Err，零写入。
    ensure!(
        first
            .record_call(accepted(EXE_FIRST, "no-such-run", SESSION), 0)
            .is_err(),
        "04d[Q4] op=no-parent: record_call accepted a missing parent run"
    );
    // 未注册 session：Err，零写入。
    ensure!(
        first
            .record_call(accepted(EXE_FIRST, RUN_FIRST, "no-session"), 0)
            .is_err(),
        "04d[Q4] op=no-session: record_call accepted an unregistered session"
    );
    // 新 execution 的 expected_revision 必须为 0。
    ensure!(
        first
            .record_call(accepted(EXE_FIRST, RUN_FIRST, SESSION), 7)
            .is_err(),
        "04d[Q4] op=bad-revision: new Accepted with non-zero revision was accepted"
    );
    DbSnapshot::capture(&f.database)?.assert_same(&baseline, "Q4 rejected writes")?;

    // 查询：未知 session/parent/execution 不返回无关行。
    ensure!(
        AgentInvocationStore::locate_session(f.runtime.clone(), "no-session", &f.generation)?
            .is_none(),
        "04d[Q4] op=locate: unknown session resolved to an owner"
    );
    ensure!(
        AgentInvocationStore::read_execution(&f.runtime, "exe-none")?.is_none(),
        "04d[Q4] op=read: unknown execution resolved to a call"
    );
    ensure!(
        AgentInvocationStore::read_page(&f.runtime, RUN_FIRST, None, 10)?
            .items
            .is_empty(),
        "04d[Q4] op=read: run-1 unexpectedly has calls"
    );
    ensure!(
        AgentInvocationStore::read_page(&f.runtime, RUN_CONTROL, None, 10)?
            .items
            .is_empty(),
        "04d[Q4] op=read: unrelated run-x returned calls"
    );
    ensure!(
        AgentInvocationStore::read_page(&f.runtime, "no-such-run", None, 10).is_err(),
        "04d[Q4] op=read: missing run page did not fail closed"
    );
    Ok(())
}
