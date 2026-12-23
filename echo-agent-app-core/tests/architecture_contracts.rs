//! 04d：04b（Agent 会话与调用身份）× 04c（冻结调用与资源结算）的联合输入契约。
//!
//! 只走 `echo_agent_app_core::api::*` 的公开面；夹具在
//! `tests/support/architecture_fixtures.rs`。覆盖：提交前错误整笔回滚、提交后重放、
//! 迟到输出/父墓碑/删事件、子会话重入、跨进程独占与重开、冷进程旧 epoch 恢复。
//! 不运行真实模型/账号/GUI；每个用例各自一个 `TempDir` 应用格式文件库。

#[path = "support/architecture_fixtures.rs"]
mod architecture_fixtures;

use anyhow::{Result, anyhow, ensure};
use architecture_fixtures::*;
use echo_agent_app_core::api::tasks::task_runtime::agent_invocation_store::{
    AgentInvocationCommandPhase, AgentInvocationOutcome, AgentInvocationStatus,
    AgentInvocationStore,
};
use serde_json::json;

const C5_SELECTOR: &str =
    "second_process_cannot_join_live_owner_and_reopens_without_a_second_start";
const C6_SELECTOR: &str =
    "cold_process_recovery_interrupts_old_epoch_calls_and_never_reaches_a_new_call";

fn page_ids(
    page: &echo_agent_app_core::api::tasks::task_runtime::agent_invocation_store::AgentInvocationPage,
) -> Vec<String> {
    page.items
        .iter()
        .map(|call| call.invocation.execution_id.clone())
        .collect()
}

// ── C1 提交前错误（pre-commit）：同一事务整笔回滚，重试只提交一次 ──────────

#[test]
fn pre_commit_record_errors_roll_back_the_whole_call_and_retry_commits_once() -> Result<()> {
    let f = Joint04d::new()?;
    let first = f.bind(RUN_FIRST)?;
    let before_accept = DbSnapshot::capture(&f.database)?;

    install_record_trigger(
        &f.database,
        "04d_precommit_link",
        "agent_invocation_link",
        "04d injected pre-commit failure: agent_invocation_link",
    )?;
    let error = first
        .record_call(accepted(EXE_FIRST, RUN_FIRST, SESSION), 0)
        .expect_err("04d[C1] op=accept: link trigger did not fail the accept transaction");
    ensure!(
        error
            .to_string()
            .contains("04d injected pre-commit failure: agent_invocation_link"),
        "04d[C1] op=accept link failure lost its operation marker: {error}"
    );
    DbSnapshot::capture(&f.database)?.assert_same(&before_accept, "C1 link rollback")?;
    ensure!(
        first.call(EXE_FIRST)?.is_none(),
        "04d[C1] op=accept rollback left a current invocation row"
    );
    ensure!(
        AgentInvocationStore::read_page(&f.runtime, RUN_FIRST, None, 10)?
            .items
            .is_empty(),
        "04d[C1] op=accept rollback left a call page row"
    );
    drop_record_trigger(&f.database, "04d_precommit_link")?;

    let accepted_call = first.record_call(accepted(EXE_FIRST, RUN_FIRST, SESSION), 0)?;
    ensure!(
        accepted_call.invocation.status == AgentInvocationStatus::Accepted,
        "04d[C1] op=accept retry did not persist Accepted: {:?}",
        accepted_call.invocation.status
    );
    let running_call = first.record_call(
        running(EXE_FIRST, RUN_FIRST, SESSION),
        accepted_call.revision,
    )?;
    let before_settle = DbSnapshot::capture(&f.database)?;

    install_record_trigger(
        &f.database,
        "04d_precommit_result",
        "agent_invocation_result",
        "04d injected pre-commit failure: agent_invocation_result",
    )?;
    let error = first
        .record_call(
            settled(
                EXE_FIRST,
                RUN_FIRST,
                SESSION,
                AgentInvocationOutcome::Completed,
            ),
            running_call.revision,
        )
        .expect_err("04d[C1] op=settle: result trigger did not fail the settle transaction");
    ensure!(
        error
            .to_string()
            .contains("04d injected pre-commit failure: agent_invocation_result"),
        "04d[C1] op=settle result failure lost its operation marker: {error}"
    );
    DbSnapshot::capture(&f.database)?.assert_same(&before_settle, "C1 result rollback")?;
    let after_failure = first
        .call(EXE_FIRST)?
        .ok_or_else(|| anyhow!("04d[C1] op=settle rollback lost the running call"))?;
    ensure!(
        after_failure.invocation.status == AgentInvocationStatus::Running,
        "04d[C1] op=settle rollback changed the call status to {:?}",
        after_failure.invocation.status
    );
    ensure!(
        after_failure.invocation.result.is_none(),
        "04d[C1] op=settle rollback left a result reference"
    );
    ensure!(
        AgentInvocationStore::read_execution_result(&f.runtime, EXE_FIRST)?
            .is_some_and(|(_, value)| value.is_none()),
        "04d[C1] op=settle rollback left a readable result value"
    );
    drop_record_trigger(&f.database, "04d_precommit_result")?;

    let settled_call = first.record_call(
        settled(
            EXE_FIRST,
            RUN_FIRST,
            SESSION,
            AgentInvocationOutcome::Completed,
        ),
        running_call.revision,
    )?;
    ensure!(
        settled_call.invocation.status == AgentInvocationStatus::Settled
            && settled_call.invocation.outcome == Some(AgentInvocationOutcome::Completed),
        "04d[C1] op=settle retry did not settle Completed: {:?}",
        settled_call.invocation
    );
    let (_, value) = AgentInvocationStore::read_execution_result(&f.runtime, EXE_FIRST)?
        .ok_or_else(|| anyhow!("04d[C1] op=read: original result missing after settle retry"))?;
    ensure!(
        value == Some(result_value()),
        "04d[C1] op=read: result value changed: {value:?}"
    );
    let result_ref = settled_call
        .invocation
        .result
        .as_ref()
        .ok_or_else(|| anyhow!("04d[C1] op=read: settled call has no result pin"))?;
    let content_sha = content_sha_hex(&f.database, &result_ref.content_id)?;
    ensure!(
        result_ref.sha256.eq_ignore_ascii_case(&content_sha),
        "04d[C1] op=read: result pin sha {} differs from content blob {content_sha}",
        result_ref.sha256
    );

    let inventory = f.inspect()?;
    ensure!(
        inventory.runs == 3,
        "04d[C1] inspect: expected 3 runs, got {}",
        inventory.runs
    );
    for (kind, expected) in [
        ("agent_invocation", 1_u64),
        ("agent_invocation_link", 1_u64),
        ("agent_invocation_result", 1_u64),
        ("session_active_invocation", 1_u64),
        ("agent_session", 1_u64),
    ] {
        ensure!(
            inventory.validated_records.get(kind).copied() == Some(expected),
            "04d[C1] inspect: {kind} count = {:?}, expected {expected}",
            inventory.validated_records.get(kind)
        );
    }
    Ok(())
}

// ── C2 提交后错误 / 回执丢失：duplicate 拒绝 + 读回 / 非 Accepted 同值重放 ─────

#[test]
fn post_commit_duplicate_retry_replays_original_revision_without_a_second_start() -> Result<()> {
    let f = Joint04d::new()?;
    let first = f.bind(RUN_FIRST)?;

    let accepted_call = first.record_call(accepted(EXE_FIRST, RUN_FIRST, SESSION), 0)?;
    let accepted_revision = accepted_call.revision;
    let after_accept = DbSnapshot::capture(&f.database)?;

    // 1) 回执丢失后的同 execution Accepted 重试：04b 写入口先走同 scope duplicate 检查 → Err；
    //    调用方只读回原记录（04c save_call 的 CallReadback::Duplicate）→ 不再启动第二个 producer。
    //    注意：Accepted 不进入「同值重放」分支（duplicate ensure 在其之前，见 agent_invocation_store.rs:533-535）。
    let duplicate_error = first
        .record_call(accepted(EXE_FIRST, RUN_FIRST, SESSION), 0)
        .expect_err(
            "04d[C2] op=duplicate-accepted: a second Accepted for the same execution was admitted",
        );
    ensure!(
        duplicate_error
            .to_string()
            .contains("agent execution already has its original current owner"),
        "04d[C2] op=duplicate-accepted: error is not the duplicate-owner guard: {duplicate_error}"
    );
    ensure!(
        first
            .record_call(accepted(EXE_FIRST, RUN_FIRST, SESSION), accepted_revision)
            .is_err(),
        "04d[C2] op=duplicate-accepted: current-revision retry was admitted"
    );
    DbSnapshot::capture(&f.database)?.assert_same(&after_accept, "C2 duplicate accepted")?;
    let readback = first
        .call(EXE_FIRST)?
        .ok_or_else(|| anyhow!("04d[C2] op=readback: original call missing after duplicate Err"))?;
    ensure!(
        readback.revision == accepted_revision
            && readback.invocation.status == AgentInvocationStatus::Accepted,
        "04d[C2] op=readback: duplicate retry changed the accepted call: {:?}",
        readback
    );

    // 2) 同 session 未结时开新 execution → Err（same-session occupancy），零写。
    ensure!(
        first
            .record_call(accepted(EXE_CONTROL, RUN_FIRST, SESSION), 0)
            .is_err(),
        "04d[C2] op=occupied: a second execution was accepted while the session has an active call"
    );
    DbSnapshot::capture(&f.database)?.assert_same(&after_accept, "C2 occupied session")?;

    // 3) Running：同值重放（old/current revision 均可）→ Ok 原 revision、零新写。
    let running_call =
        first.record_call(running(EXE_FIRST, RUN_FIRST, SESSION), accepted_revision)?;
    let after_running = DbSnapshot::capture(&f.database)?;
    let replay_running_old =
        first.record_call(running(EXE_FIRST, RUN_FIRST, SESSION), accepted_revision)?;
    ensure!(
        replay_running_old.revision == running_call.revision,
        "04d[C2] op=replay-running-old: replay rewrote the running call"
    );
    let replay_running_current = first.record_call(
        running(EXE_FIRST, RUN_FIRST, SESSION),
        running_call.revision,
    )?;
    ensure!(
        replay_running_current.revision == running_call.revision,
        "04d[C2] op=replay-running-current: replay rewrote the running call"
    );
    DbSnapshot::capture(&f.database)?.assert_same(&after_running, "C2 running replay")?;

    // 4) 同 revision 改 identity 的 Running → Err（validate_original_call），零写。
    let mut changed = running(EXE_FIRST, RUN_FIRST, SESSION);
    changed.turn_id = "turn-changed".into();
    ensure!(
        first.record_call(changed, running_call.revision).is_err(),
        "04d[C2] op=changed-identity: same revision with a changed identity was accepted"
    );
    DbSnapshot::capture(&f.database)?.assert_same(&after_running, "C2 changed identity")?;

    // 5) Settled；同值重放 Ok；不同 outcome 的迟到写入 Err。
    let settled_call = first.record_call(
        settled(
            EXE_FIRST,
            RUN_FIRST,
            SESSION,
            AgentInvocationOutcome::Completed,
        ),
        running_call.revision,
    )?;
    let after_settled = DbSnapshot::capture(&f.database)?;
    let replay_settled = first.record_call(
        settled(
            EXE_FIRST,
            RUN_FIRST,
            SESSION,
            AgentInvocationOutcome::Completed,
        ),
        settled_call.revision,
    )?;
    ensure!(
        replay_settled.revision == settled_call.revision,
        "04d[C2] op=settled-replay: replay rewrote the settled call"
    );
    let replay_settled_old = first.record_call(
        settled(
            EXE_FIRST,
            RUN_FIRST,
            SESSION,
            AgentInvocationOutcome::Completed,
        ),
        settled_call.revision.saturating_sub(1),
    )?;
    ensure!(
        replay_settled_old.revision == settled_call.revision,
        "04d[C2] op=settled-replay-old: old-revision replay rewrote the settled call"
    );
    DbSnapshot::capture(&f.database)?.assert_same(&after_settled, "C2 settled replay")?;

    let late_error = first
        .record_call(
            settled(
                EXE_FIRST,
                RUN_FIRST,
                SESSION,
                AgentInvocationOutcome::Failed,
            ),
            settled_call.revision,
        )
        .expect_err("04d[C2] op=late-outcome: a settled call was overwritten by a late outcome");
    ensure!(
        !late_error.to_string().is_empty(),
        "04d[C2] op=late-outcome: empty late error"
    );
    DbSnapshot::capture(&f.database)?.assert_same(&after_settled, "C2 late outcome")?;
    let current = first
        .call(EXE_FIRST)?
        .ok_or_else(|| anyhow!("04d[C2] op=read: settled call disappeared"))?;
    ensure!(
        current.invocation.outcome == Some(AgentInvocationOutcome::Completed)
            && current.revision == settled_call.revision,
        "04d[C2] op=read: late outcome changed the original call"
    );

    // 6) 另一 owner 的 store 对同一 execution 再 Accepted → Err，零写。
    let other = f.bind(RUN_LATER)?;
    ensure!(
        other
            .record_call(accepted(EXE_FIRST, RUN_LATER, SESSION), 0)
            .is_err(),
        "04d[C2] op=foreign-owner: a second owner admitted the same execution"
    );
    DbSnapshot::capture(&f.database)?.assert_same(&after_settled, "C2 foreign owner")?;

    // 7) 已结后可继续：同 session、新 execution（正例）。
    let continued = first.record_call(accepted(EXE_CONTROL, RUN_FIRST, SESSION), 0)?;
    ensure!(
        continued.invocation.parent_run_id == RUN_FIRST
            && continued.invocation.session_id == SESSION
            && continued.owner.owner_run_id == RUN_FIRST,
        "04d[C2] op=continue: continuation lost the original parent/session/owner"
    );
    Ok(())
}

// ── C3 迟到输出 + 父墓碑 + 删事件 ───────────────────────────────────────────

#[test]
fn late_result_after_settlement_tombstone_and_event_deletion_keeps_original_result() -> Result<()> {
    let f = Joint04d::new()?;
    let first = f.bind(RUN_FIRST)?;

    let accepted1 = first.record_call(accepted(EXE_FIRST, RUN_FIRST, SESSION), 0)?;
    let running1 = first.record_call(running(EXE_FIRST, RUN_FIRST, SESSION), accepted1.revision)?;
    let settled1 = first.record_call(
        settled(
            EXE_FIRST,
            RUN_FIRST,
            SESSION,
            AgentInvocationOutcome::Completed,
        ),
        running1.revision,
    )?;
    let cmd1_input = command_input("cmd-1", EXE_FIRST, SESSION);
    let cmd1 = first.record_command(cmd1_input.clone(), 0)?;

    // exe-2 的父 Run 是 run-2（将被墓碑）；先 Accepted → Running 并建 cmd-2。
    let mut accepted2_input = accepted(EXE_LATER, RUN_LATER, SESSION);
    accepted2_input.parent_execution_id = Some(EXE_FIRST.to_string());
    let mut running2_input = running(EXE_LATER, RUN_LATER, SESSION);
    running2_input.parent_execution_id = Some(EXE_FIRST.to_string());
    let accepted2 = first.record_call(accepted2_input.clone(), 0)?;
    let running2 = first.record_call(running2_input.clone(), accepted2.revision)?;
    let cmd2_input = command_input("cmd-2", EXE_LATER, SESSION);
    let cmd2 = first.record_command(cmd2_input.clone(), 0)?;
    ensure!(
        cmd2.command.execution_id == EXE_LATER,
        "04d[C3] op=command: cmd-2 bound the wrong execution"
    );

    // 已结算后迟到输出：Err 且原 call/result pin 不变。
    let before_late = DbSnapshot::capture(&f.database)?;
    let late_error = first
        .record_call(
            settled(
                EXE_FIRST,
                RUN_FIRST,
                SESSION,
                AgentInvocationOutcome::Failed,
            ),
            settled1.revision,
        )
        .expect_err("04d[C3] op=late-outcome: settled call accepted a late outcome");
    ensure!(
        late_error.to_string().contains("settled"),
        "04d[C3] op=late-outcome: error is not the settled guard: {late_error}"
    );
    DbSnapshot::capture(&f.database)?.assert_same(&before_late, "C3 late outcome")?;

    // 删事件（V05）：原 result 仍可读；生产恢复校验仍通过。
    let events_before = f.event_count(RUN_FIRST)?;
    ensure!(
        events_before > 0,
        "04d[C3] op=event-delete: fixture expected run-1 events, got {events_before}"
    );
    let deleted = f.delete_events(RUN_FIRST)?;
    ensure!(
        deleted >= events_before && f.event_count(RUN_FIRST)? == 0,
        "04d[C3] op=event-delete: deleted {deleted} raw event rows while list_events reported {events_before}, remaining {}",
        f.event_count(RUN_FIRST)?
    );
    let (_, value_after_delete) =
        AgentInvocationStore::read_execution_result(&f.runtime, EXE_FIRST)?
            .ok_or_else(|| anyhow!("04d[C3] op=read: exe-1 did not survive event deletion"))?;
    ensure!(
        value_after_delete == Some(result_value()),
        "04d[C3] op=read: result changed after event deletion"
    );
    let _ = f.inspect()?;

    // 父 Run 墓碑（run-2 的会话 conv-2）：实现用公开 remove_conversation。
    f.runtime
        .remove_conversation(CONV_LATER)
        .map_err(|error| anyhow!("04d[C3] op=tombstone: remove_conversation(conv-2): {error}"))?;
    let deletion_records = scalar_i64(
        &f.database,
        "SELECT COUNT(*) FROM echo_product_task_record WHERE run_id=?1 AND record_kind='deletion'",
        RUN_LATER,
    )?;
    ensure!(
        deletion_records == 1,
        "04d[C3] op=tombstone: run-2 deletion record count = {deletion_records}, expected 1"
    );

    // 墓碑后的晚到结算被拒，且不写任何行。
    let before_tombstoned_writes = DbSnapshot::capture(&f.database)?;
    let late_settle = first
        .record_call(
            settled(
                EXE_LATER,
                RUN_LATER,
                SESSION,
                AgentInvocationOutcome::Completed,
            ),
            running2.revision,
        )
        .expect_err("04d[C3] op=tombstoned-settle: tombstoned parent accepted a late settlement");
    ensure!(
        !late_settle.to_string().is_empty(),
        "04d[C3] op=tombstoned-settle: empty error"
    );
    DbSnapshot::capture(&f.database)?
        .assert_same(&before_tombstoned_writes, "C3 tombstoned settle")?;

    // cmd-2：exact replay 只读 Ok；任何 phase 推进被拒（G2）；原命令仍可读。
    let replay = first.record_command(cmd2_input.clone(), cmd2.revision)?;
    ensure!(
        replay.replayed,
        "04d[C3] op=command: exact replay after tombstone must report replayed=true"
    );
    let mut advanced = cmd2_input.clone();
    advanced.phase = AgentInvocationCommandPhase::MailboxAccepted;
    ensure!(
        first.record_command(advanced, cmd2.revision).is_err(),
        "04d[C3] op=command: command phase advanced after parent tombstone"
    );
    ensure!(
        first.command("cmd-2")?.map(|command| command.command.phase)
            == Some(AgentInvocationCommandPhase::Persisted),
        "04d[C3] op=command: cmd-2 phase changed after refused advance"
    );

    // 原事实仍可读；未墓碑的 exe-1/cmd-1 仍可正常推进（正对照）。
    let (_, original_after) =
        AgentInvocationStore::read_execution_result(&f.runtime, EXE_FIRST)?
            .ok_or_else(|| anyhow!("04d[C3] op=read: exe-1 unreadable after tombstone"))?;
    ensure!(
        original_after == Some(result_value()),
        "04d[C3] op=read: exe-1 result changed after tombstone"
    );
    ensure!(
        first.command("cmd-1")?.is_some(),
        "04d[C3] op=read: cmd-1 unreadable after tombstone"
    );
    let mut cmd1_advance = cmd1_input.clone();
    cmd1_advance.phase = AgentInvocationCommandPhase::MailboxAccepted;
    let cmd1_advanced = first.record_command(cmd1_advance, cmd1.revision)?;
    ensure!(
        !cmd1_advanced.replayed
            && cmd1_advanced.command.phase == AgentInvocationCommandPhase::MailboxAccepted,
        "04d[C3] op=command: live-parent cmd-1 could not advance"
    );

    // 失败尝试之后原 call/pin 逐字段不变。
    let final_call = first
        .call(EXE_FIRST)?
        .ok_or_else(|| anyhow!("04d[C3] op=read: exe-1 disappeared"))?;
    ensure!(
        final_call.revision == settled1.revision
            && final_call.invocation.outcome == Some(AgentInvocationOutcome::Completed)
            && final_call.invocation.result == settled1.invocation.result,
        "04d[C3] op=read: late/tombstone attempts changed exe-1's original settlement"
    );
    let exe2 = first
        .call(EXE_LATER)?
        .ok_or_else(|| anyhow!("04d[C3] op=read: exe-2 disappeared"))?;
    ensure!(
        exe2.invocation.status == AgentInvocationStatus::Running
            && exe2.revision == running2.revision,
        "04d[C3] op=read: tombstoned exe-2 state changed: {:?}",
        exe2.invocation.status
    );
    Ok(())
}

// ── C4 子会话重入：稳定 owner、新父 link、execution 不可复用 ─────────────────

#[test]
fn child_session_reentry_keeps_original_owner_link_and_execution_uniqueness() -> Result<()> {
    let f = Joint04d::new()?;
    let first = f.bind(RUN_FIRST)?;

    let accepted1 = first.record_call(accepted(EXE_FIRST, RUN_FIRST, SESSION), 0)?;
    let running1 = first.record_call(running(EXE_FIRST, RUN_FIRST, SESSION), accepted1.revision)?;
    let settled1 = first.record_call(
        settled(
            EXE_FIRST,
            RUN_FIRST,
            SESSION,
            AgentInvocationOutcome::Completed,
        ),
        running1.revision,
    )?;
    ensure!(
        settled1.owner.owner_run_id == RUN_FIRST,
        "04d[C4] op=accept: first call owner = {}, expected {RUN_FIRST}",
        settled1.owner.owner_run_id
    );

    let located = AgentInvocationStore::locate_session(f.runtime.clone(), SESSION, &f.generation)?
        .ok_or_else(|| anyhow!("04d[C4] op=locate: child-A has no original owner"))?;

    // 同一 session 在 run-2（新父）下继续：新 execution，owner 仍是 run-1。
    let mut accepted2_input = accepted(EXE_LATER, RUN_LATER, SESSION);
    accepted2_input.parent_execution_id = Some(EXE_FIRST.to_string());
    let mut running2_input = running(EXE_LATER, RUN_LATER, SESSION);
    running2_input.parent_execution_id = Some(EXE_FIRST.to_string());
    let mut settled2_input = settled(
        EXE_LATER,
        RUN_LATER,
        SESSION,
        AgentInvocationOutcome::Completed,
    );
    settled2_input.parent_execution_id = Some(EXE_FIRST.to_string());

    let accepted2 = located.record_call(accepted2_input.clone(), 0)?;
    ensure!(
        accepted2.owner.owner_run_id == RUN_FIRST,
        "04d[C4] op=reenter: re-entered call owner = {}, expected {RUN_FIRST}",
        accepted2.owner.owner_run_id
    );
    ensure!(
        accepted2.invocation.parent_run_id == RUN_LATER,
        "04d[C4] op=reenter: re-entered call parent = {}, expected {RUN_LATER}",
        accepted2.invocation.parent_run_id
    );
    let running2 = located.record_call(running2_input.clone(), accepted2.revision)?;
    let settled2 = located.record_call(settled2_input.clone(), running2.revision)?;
    ensure!(
        settled2.owner.owner_run_id == RUN_FIRST && settled2.invocation.parent_run_id == RUN_LATER,
        "04d[C4] op=reenter: continuation lost the original owner or new parent"
    );
    let _ = settled2_input;

    // 第三次继续（exe-x），仍同 owner/session。
    let accepted_x = located.record_call(accepted(EXE_CONTROL, RUN_LATER, SESSION), 0)?;
    let running_x = located.record_call(
        running(EXE_CONTROL, RUN_LATER, SESSION),
        accepted_x.revision,
    )?;
    let settled_x = located.record_call(
        settled(
            EXE_CONTROL,
            RUN_LATER,
            SESSION,
            AgentInvocationOutcome::Completed,
        ),
        running_x.revision,
    )?;
    ensure!(
        settled_x.owner.owner_run_id == RUN_FIRST,
        "04d[C4] op=reenter-x: third continuation lost the original owner"
    );

    // 读：owner page 3 条；run-2 父页仅 exe-2/exe-x；session page 3 条。
    let owner_page = AgentInvocationStore::read_page(&f.runtime, RUN_FIRST, None, 10)?;
    ensure!(
        page_ids(&owner_page) == vec![EXE_FIRST, EXE_LATER, EXE_CONTROL],
        "04d[C4] op=read: owner page ids = {:?}",
        page_ids(&owner_page)
    );
    let parent_page = AgentInvocationStore::read_parent_page(&f.runtime, RUN_LATER, None, 10)?;
    ensure!(
        page_ids(&parent_page) == vec![EXE_LATER, EXE_CONTROL],
        "04d[C4] op=read: run-2 parent page ids = {:?}",
        page_ids(&parent_page)
    );
    ensure!(
        parent_page
            .items
            .iter()
            .all(|call| call.owner.owner_run_id == RUN_FIRST
                && call.invocation.parent_run_id == RUN_LATER),
        "04d[C4] op=read: run-2 parent page disagrees on owner/parent"
    );
    let session_page = located.list_calls(Some(SESSION), None, 10)?;
    ensure!(
        session_page.items.len() == 3,
        "04d[C4] op=read: session page count = {}, expected 3",
        session_page.items.len()
    );

    // 重复执行/旧 execution 不可复用；错误后原记录不变。
    let before_duplicates = DbSnapshot::capture(&f.database)?;
    ensure!(
        located.record_call(accepted2_input, 0).is_err(),
        "04d[C4] op=duplicate: same execution accepted twice"
    );
    ensure!(
        located
            .record_call(accepted(EXE_FIRST, RUN_FIRST, SESSION), 0)
            .is_err(),
        "04d[C4] op=reuse-old: a settled execution was accepted again"
    );
    DbSnapshot::capture(&f.database)?.assert_same(&before_duplicates, "C4 duplicate/reuse")?;

    // 同 session 改身份/角色 → Err。
    let mut changed_role = session_input(SESSION);
    changed_role.agent_role = "writer".into();
    ensure!(
        first.register_session(changed_role).is_err(),
        "04d[C4] op=session-identity: register_session replaced the original role"
    );

    // 重开：原 owner/link/page 保持；无未结调用可恢复；生产恢复校验通过。
    drop((first, located));
    let f = f.reopen()?;
    let reopened_owner_page = AgentInvocationStore::read_page(&f.runtime, RUN_FIRST, None, 10)?;
    ensure!(
        page_ids(&reopened_owner_page) == vec![EXE_FIRST, EXE_LATER, EXE_CONTROL],
        "04d[C4] op=reopen: owner page changed after reopen: {:?}",
        page_ids(&reopened_owner_page)
    );
    let reopened_parent_page =
        AgentInvocationStore::read_parent_page(&f.runtime, RUN_LATER, None, 10)?;
    ensure!(
        page_ids(&reopened_parent_page) == vec![EXE_LATER, EXE_CONTROL],
        "04d[C4] op=reopen: parent page changed after reopen"
    );
    ensure!(
        AgentInvocationStore::recover_interrupted_calls(&f.runtime)? == 0,
        "04d[C4] op=reopen: settled continuation was reported as interrupted"
    );
    let _ = f.inspect()?;
    Ok(())
}

// ── C5 跨进程独占 + 重开（真进程；接替不双写、不重放） ─────────────────────

fn c5_excluded_child(root: &std::path::Path) -> Result<()> {
    let report = match Joint04d::open_existing(root.to_path_buf()) {
        Ok(_fixture) => json!({"opened": true}),
        Err(error) => json!({"opened": false, "error": format!("{error:#}")}),
    };
    std::fs::write(root.join("excluded.json"), serde_json::to_vec(&report)?)?;
    Ok(())
}

fn c5_continue_child(root: &std::path::Path) -> Result<()> {
    let f = Joint04d::open_existing(root.to_path_buf())?;
    let first = f.bind(RUN_FIRST)?;
    let original = AgentInvocationStore::read_execution(&f.runtime, EXE_FIRST)?
        .ok_or_else(|| anyhow!("04d[C5] child: exe-1 missing after owner release"))?;
    ensure!(
        original.invocation.status == AgentInvocationStatus::Accepted,
        "04d[C5] child: exe-1 status = {:?}, expected Accepted after owner release",
        original.invocation.status
    );
    let old_epoch = original.invocation.producer_epoch.clone();
    let original_revision = original.revision;

    // 1) 已提交的 Accepted 重新发起 → duplicate 写入口 Err；只读回原记录/原 revision，page 仍 1 条。
    let duplicate = first
        .record_call(accepted(EXE_FIRST, RUN_FIRST, SESSION), 0)
        .expect_err("04d[C5] child: duplicate Accepted was admitted after reopen");
    ensure!(
        duplicate
            .to_string()
            .contains("agent execution already has its original current owner"),
        "04d[C5] child: duplicate error is not the duplicate-owner guard: {duplicate}"
    );
    let readback = first
        .call(EXE_FIRST)?
        .ok_or_else(|| anyhow!("04d[C5] child: exe-1 missing after duplicate Err"))?;
    ensure!(
        readback.revision == original_revision
            && readback.invocation.status == AgentInvocationStatus::Accepted,
        "04d[C5] child: duplicate retry changed the original call: {:?}",
        readback
    );
    let after_replay = AgentInvocationStore::read_page(&f.runtime, RUN_FIRST, None, 10)?;
    ensure!(
        after_replay.items.len() == 1,
        "04d[C5] child: duplicate retry produced {} rows, expected 1",
        after_replay.items.len()
    );

    // 2) 新 epoch 不能直接推进旧 producer 的 call：必须走显式 owner recovery。
    let before_stale = DbSnapshot::capture(&f.database)?;
    let stale = first
        .record_call(running(EXE_FIRST, RUN_FIRST, SESSION), original_revision)
        .expect_err("04d[C5] child: new epoch progressed an old producer call without recovery");
    ensure!(
        stale
            .to_string()
            .contains("producer belongs to an earlier process"),
        "04d[C5] child: direct old-epoch write failed for another reason: {stale}"
    );
    DbSnapshot::capture(&f.database)?.assert_same(&before_stale, "C5 stale epoch write")?;

    // 3) 显式 owner recovery：旧 epoch 的 Accepted → Settled/Interrupted（不重跑、不造 result、不换签），
    //    原会话 head 清空；原 execution 不可再 Accepted。
    let recovered = AgentInvocationStore::recover_interrupted_calls(&f.runtime)?;
    ensure!(
        recovered == 1,
        "04d[C5] child: recover_interrupted_calls returned {recovered}, expected 1"
    );
    let recovered_call = first
        .call(EXE_FIRST)?
        .ok_or_else(|| anyhow!("04d[C5] child: exe-1 missing after owner recovery"))?;
    ensure!(
        recovered_call.invocation.status == AgentInvocationStatus::Settled
            && recovered_call.invocation.outcome == Some(AgentInvocationOutcome::Interrupted)
            && recovered_call.invocation.result.is_none(),
        "04d[C5] child: old call after recovery = {:?}/{:?}/result={}",
        recovered_call.invocation.status,
        recovered_call.invocation.outcome,
        recovered_call.invocation.result.is_some()
    );
    ensure!(
        recovered_call.invocation.producer_epoch == old_epoch,
        "04d[C5] child: recovery re-signed the old producer epoch"
    );
    ensure!(
        recovered_call.revision == original_revision + 1,
        "04d[C5] child: recovery revision = {}, expected original {original_revision} + 1",
        recovered_call.revision
    );
    ensure!(
        recovered_call.invocation.execution_id == original.invocation.execution_id
            && recovered_call.invocation.session_id == original.invocation.session_id
            && recovered_call.invocation.parent_run_id == original.invocation.parent_run_id,
        "04d[C5] child: recovery changed the original call identity"
    );
    ensure!(
        first
            .record_call(accepted(EXE_FIRST, RUN_FIRST, SESSION), 0)
            .is_err(),
        "04d[C5] child: recovered old execution was accepted (started) again"
    );
    let after_recovery = AgentInvocationStore::read_page(&f.runtime, RUN_FIRST, None, 10)?;
    ensure!(
        page_ids(&after_recovery) == vec![EXE_FIRST.to_string()],
        "04d[C5] child: recovery changed the owner page: {:?}",
        page_ids(&after_recovery)
    );

    // 4) 同 session 的新 execution（新 epoch）获准；owner 仍是首个父 Run，link 在 run-2。
    let continued = first.record_call(accepted(EXE_LATER, RUN_LATER, SESSION), 0)?;
    ensure!(
        continued.owner.owner_run_id == RUN_FIRST,
        "04d[C5] child: new execution owner = {}, expected {RUN_FIRST}",
        continued.owner.owner_run_id
    );
    ensure!(
        continued.invocation.parent_run_id == RUN_LATER
            && continued.invocation.session_id == SESSION,
        "04d[C5] child: new execution lost its parent/session"
    );
    let new_epoch = continued.invocation.producer_epoch.clone();
    ensure!(
        new_epoch != old_epoch,
        "04d[C5] child: new execution kept the old producer epoch"
    );
    let running_call =
        first.record_call(running(EXE_LATER, RUN_LATER, SESSION), continued.revision)?;
    let settled_call = first.record_call(
        settled(
            EXE_LATER,
            RUN_LATER,
            SESSION,
            AgentInvocationOutcome::Completed,
        ),
        running_call.revision,
    )?;
    ensure!(
        settled_call.invocation.outcome == Some(AgentInvocationOutcome::Completed),
        "04d[C5] child: new execution did not settle Completed: {:?}",
        settled_call.invocation.outcome
    );
    let owner_page = AgentInvocationStore::read_page(&f.runtime, RUN_FIRST, None, 10)?;
    let owner_ids = page_ids(&owner_page);
    ensure!(
        owner_ids == vec![EXE_FIRST.to_string(), EXE_LATER.to_string()],
        "04d[C5] child: owner page after continuation = {owner_ids:?}"
    );
    let parent_page = AgentInvocationStore::read_parent_page(&f.runtime, RUN_LATER, None, 10)?;
    let parent_ids = page_ids(&parent_page);
    ensure!(
        parent_ids == vec![EXE_LATER.to_string()]
            && parent_page
                .items
                .iter()
                .all(|call| call.owner.owner_run_id == RUN_FIRST),
        "04d[C5] child: run-2 parent page after continuation = {parent_ids:?}"
    );

    let report = json!({
        "pid": std::process::id(),
        "old_epoch": old_epoch,
        "new_epoch": new_epoch,
        "original_revision": original_revision,
        "replay_revision": readback.revision,
        "duplicate_rejected": true,
        "page_after_replay": after_replay.items.len(),
        "stale_epoch_rejected": true,
        "recovered": recovered,
        "recovered_revision": recovered_call.revision,
        "recovered_outcome": "interrupted",
        "new_execution": continued.invocation.execution_id,
        "new_owner": continued.owner.owner_run_id,
        "new_parent": continued.invocation.parent_run_id,
        "owner_page": owner_ids,
        "parent_page": parent_ids,
    });
    std::fs::write(root.join("continue.json"), serde_json::to_vec(&report)?)?;
    Ok(())
}

#[test]
fn second_process_cannot_join_live_owner_and_reopens_without_a_second_start() -> Result<()> {
    if let Some((role, root, nonce)) = child_role() {
        verify_invocation_manifest(&root, C5_SELECTOR, &nonce)?;
        return match role.as_str() {
            "excluded" => c5_excluded_child(&root),
            "continue" => c5_continue_child(&root),
            other => Err(anyhow!("04d[C5] unknown child role {other}")),
        };
    }

    let nonce = uuid::Uuid::new_v4().to_string();
    let f = Joint04d::new()?;
    let first = f.bind(RUN_FIRST)?;
    let accepted_call = first.record_call(accepted(EXE_FIRST, RUN_FIRST, SESSION), 0)?;
    let original_epoch = accepted_call.invocation.producer_epoch.clone();
    write_invocation_manifest(&f.root_path, C5_SELECTOR, std::process::id(), &nonce)?;

    // 1) 父进程持有 owner 时，第二个真实进程不能加入（业务 runtime 独占锁，fail closed）。
    run_role(C5_SELECTOR, "excluded", &f.root_path, &nonce)?;
    let excluded = read_json(&f.root_path.join("excluded.json"))?;
    ensure!(
        excluded.get("opened") == Some(&json!(false)),
        "04d[C5] op=join-while-owned: second process opened the live owner: {excluded}"
    );
    let excluded_error = excluded
        .get("error")
        .and_then(|value| value.as_str())
        .unwrap_or_default();
    ensure!(
        excluded_error.contains("already owned")
            || excluded_error.contains("owned by another process"),
        "04d[C5] op=join-while-owned: exclusion error lost its ownership marker: {excluded_error}"
    );
    ensure!(
        first
            .call(EXE_FIRST)?
            .is_some_and(|call| call.revision == accepted_call.revision),
        "04d[C5] op=join-while-owned: excluded process changed the original call"
    );

    // 必须先 drop 父进程的 store 句柄，业务 runtime 的独占 lease 才会释放给子进程。
    drop(first);

    // 2) 父进程释放 owner 后，第二个真实进程重开、同值重放不写第二次、继续一次。
    let (root, _owner) = f.detach()?;
    run_role(C5_SELECTOR, "continue", &root, &nonce)?;
    let continued = read_json(&root.join("continue.json"))?;
    ensure!(
        continued.get("duplicate_rejected") == Some(&json!(true)),
        "04d[C5] op=reopen: duplicate Accepted was not rejected after reopen: {continued}"
    );
    ensure!(
        continued.get("page_after_replay") == Some(&json!(1)),
        "04d[C5] op=reopen: duplicate retry produced a second row: {continued}"
    );
    ensure!(
        continued.get("replay_revision") == continued.get("original_revision"),
        "04d[C5] op=reopen: replay rewrote the original revision: {continued}"
    );
    ensure!(
        continued.get("duplicate_rejected") == Some(&json!(true))
            && continued.get("stale_epoch_rejected") == Some(&json!(true)),
        "04d[C5] op=reopen: duplicate/stale-epoch rejection proof missing: {continued}"
    );
    ensure!(
        continued.get("recovered") == Some(&json!(1))
            && continued
                .get("recovered_outcome")
                .and_then(|value| value.as_str())
                == Some("interrupted"),
        "04d[C5] op=reopen: old epoch call was not explicitly recovered to Interrupted: {continued}"
    );
    ensure!(
        continued.get("old_epoch").and_then(|value| value.as_str())
            != continued.get("new_epoch").and_then(|value| value.as_str()),
        "04d[C5] op=reopen: new execution reused the old producer epoch: {continued}"
    );
    ensure!(
        continued.get("new_owner").and_then(|value| value.as_str()) == Some(RUN_FIRST)
            && continued.get("new_parent").and_then(|value| value.as_str()) == Some(RUN_LATER),
        "04d[C5] op=reopen: continuation lost the stable owner link: {continued}"
    );

    // 3) 父进程再重开核对（只读；不再 recover）。旧 call 已由 continue 子进程显式恢复为
    //    Settled/Interrupted（producer_epoch 保持原值、无 result），新 execution 在 run-2 下 Completed。
    let f = Joint04d::open_existing(root)?;
    let original = AgentInvocationStore::read_execution(&f.runtime, EXE_FIRST)?
        .ok_or_else(|| anyhow!("04d[C5] op=read: exe-1 missing after reopen"))?;
    ensure!(
        original.invocation.status == AgentInvocationStatus::Settled
            && original.invocation.outcome == Some(AgentInvocationOutcome::Interrupted)
            && original.invocation.result.is_none(),
        "04d[C5] op=read: exe-1 after handoff = {:?}/{:?}",
        original.invocation.status,
        original.invocation.outcome
    );
    ensure!(
        original.invocation.producer_epoch == original_epoch,
        "04d[C5] op=read: recovered call producer epoch was re-signed"
    );
    let continued_call = AgentInvocationStore::read_execution(&f.runtime, EXE_LATER)?
        .ok_or_else(|| anyhow!("04d[C5] op=read: exe-2 missing after reopen"))?;
    ensure!(
        continued_call.invocation.status == AgentInvocationStatus::Settled
            && continued_call.invocation.outcome == Some(AgentInvocationOutcome::Completed)
            && continued_call.owner.owner_run_id == RUN_FIRST
            && continued_call.invocation.parent_run_id == RUN_LATER,
        "04d[C5] op=read: new execution after recovery = {:?}/{:?}",
        continued_call.invocation.status,
        continued_call.invocation.outcome
    );
    let page = AgentInvocationStore::read_page(&f.runtime, RUN_FIRST, None, 10)?;
    ensure!(
        page_ids(&page) == vec![EXE_FIRST, EXE_LATER],
        "04d[C5] op=read: owner page after handoff = {:?}",
        page_ids(&page)
    );
    let parent_page = AgentInvocationStore::read_parent_page(&f.runtime, RUN_LATER, None, 10)?;
    ensure!(
        page_ids(&parent_page) == vec![EXE_LATER],
        "04d[C5] op=read: run-2 parent page after handoff = {:?}",
        page_ids(&parent_page)
    );
    let _ = f.inspect()?;
    Ok(())
}

// ── C6 冷进程旧 epoch 恢复：只中断原记录，不重放、不造结果 ───────────────────

const C6_SEED_SESSIONS: [&str; 4] = [
    "child-accepted",
    "child-running",
    "child-paused",
    "child-unknown",
];

fn c6_seed_child(root: &std::path::Path) -> Result<()> {
    let f = Joint04d::open_existing(root.to_path_buf())?;
    let first = f.bind(RUN_FIRST)?;
    // 每类状态一个独立 session：同 session 不能同时有两条未结调用。
    let a = first.record_call(accepted(EXE_FIRST, RUN_FIRST, "child-accepted"), 0)?;
    let b = first.record_call(accepted("exe-2", RUN_FIRST, "child-running"), 0)?;
    first.record_call(running("exe-2", RUN_FIRST, "child-running"), b.revision)?;
    let c = first.record_call(accepted("exe-3", RUN_FIRST, "child-paused"), 0)?;
    let c_running = first.record_call(running("exe-3", RUN_FIRST, "child-paused"), c.revision)?;
    let mut paused = running("exe-3", RUN_FIRST, "child-paused");
    paused.status = AgentInvocationStatus::Paused;
    first.record_call(paused, c_running.revision)?;
    let d = first.record_call(accepted("exe-u", RUN_FIRST, "child-unknown"), 0)?;
    let d_running = first.record_call(running("exe-u", RUN_FIRST, "child-unknown"), d.revision)?;
    first.record_call(
        settled(
            "exe-u",
            RUN_FIRST,
            "child-unknown",
            AgentInvocationOutcome::Unknown,
        ),
        d_running.revision,
    )?;
    let epoch = first
        .call(EXE_FIRST)?
        .ok_or_else(|| anyhow!("04d[C6] seed: exe-1 missing"))?
        .invocation
        .producer_epoch;
    let report = json!({
        "pid": std::process::id(),
        "producer_epoch": epoch,
        "accepted_revision": a.revision,
    });
    std::fs::write(root.join("seed.json"), serde_json::to_vec(&report)?)?;
    Ok(())
}

fn c6_recover_child(root: &std::path::Path) -> Result<()> {
    let seed = read_json(&root.join("seed.json"))?;
    let old_epoch = seed
        .get("producer_epoch")
        .and_then(|value| value.as_str())
        .ok_or_else(|| anyhow!("04d[C6] recover: seed epoch missing"))?
        .to_string();
    let f = Joint04d::open_existing(root.to_path_buf())?;
    let first = f.bind(RUN_FIRST)?;

    // 只读构造不改写旧 epoch 状态。
    let before = first
        .call(EXE_FIRST)?
        .ok_or_else(|| anyhow!("04d[C6] recover: exe-1 missing before recovery"))?;
    ensure!(
        before.invocation.status == AgentInvocationStatus::Accepted
            && before.invocation.producer_epoch == old_epoch,
        "04d[C6] recover: readonly construction rewrote the old-epoch call"
    );

    let recovered = AgentInvocationStore::recover_interrupted_calls(&f.runtime)?;
    // 3 个未结调用 → Settled/Interrupted；另有 1 个旧 epoch Unknown 的 head 被清。
    ensure!(
        recovered == 4,
        "04d[C6] recover: recover_interrupted_calls returned {recovered}, expected 4 (3 interrupted + 1 unknown head)"
    );
    for execution in ["exe-1", "exe-2", "exe-3"] {
        let call = first
            .call(execution)?
            .ok_or_else(|| anyhow!("04d[C6] recover: {execution} missing after recovery"))?;
        ensure!(
            call.invocation.status == AgentInvocationStatus::Settled
                && call.invocation.outcome == Some(AgentInvocationOutcome::Interrupted),
            "04d[C6] recover: {execution} = {:?}/{:?}, expected Settled/Interrupted",
            call.invocation.status,
            call.invocation.outcome
        );
        ensure!(
            call.invocation.producer_epoch == old_epoch,
            "04d[C6] recover: {execution} producer epoch was re-signed"
        );
        ensure!(
            call.invocation.result.is_none(),
            "04d[C6] recover: {execution} invented a result during recovery"
        );
    }
    let unknown = first
        .call("exe-u")?
        .ok_or_else(|| anyhow!("04d[C6] recover: exe-u missing after recovery"))?;
    ensure!(
        unknown.invocation.status == AgentInvocationStatus::Settled
            && unknown.invocation.outcome == Some(AgentInvocationOutcome::Unknown),
        "04d[C6] recover: unknown effect was promoted to {:?}",
        unknown.invocation.outcome
    );

    // 旧 execution 不可再接纳；同 session 新 execution 在当前 epoch 可继续。
    ensure!(
        first
            .record_call(accepted(EXE_FIRST, RUN_FIRST, "child-accepted"), 0)
            .is_err(),
        "04d[C6] recover: recovered old execution was accepted again"
    );
    let new_call = first.record_call(accepted("exe-new", RUN_FIRST, "child-accepted"), 0)?;
    ensure!(
        new_call.invocation.producer_epoch != old_epoch,
        "04d[C6] recover: new continuation reused the old producer epoch"
    );
    ensure!(
        AgentInvocationStore::recover_interrupted_calls(&f.runtime)? == 0,
        "04d[C6] recover: repeated recovery found new work"
    );
    let inventory = f.inspect()?;
    ensure!(
        inventory.runs == 3,
        "04d[C6] recover: inspect runs = {}, expected 3",
        inventory.runs
    );
    let report = json!({
        "pid": std::process::id(),
        "old_epoch": old_epoch,
        "new_epoch": new_call.invocation.producer_epoch,
        "recovered": recovered,
        "new_execution": new_call.invocation.execution_id,
        "inspect_runs": inventory.runs,
    });
    std::fs::write(root.join("recover.json"), serde_json::to_vec(&report)?)?;
    Ok(())
}

#[test]
fn cold_process_recovery_interrupts_old_epoch_calls_and_never_reaches_a_new_call() -> Result<()> {
    if let Some((role, root, nonce)) = child_role() {
        verify_invocation_manifest(&root, C6_SELECTOR, &nonce)?;
        return match role.as_str() {
            "seed" => c6_seed_child(&root),
            "recover" => c6_recover_child(&root),
            other => Err(anyhow!("04d[C6] unknown child role {other}")),
        };
    }

    let nonce = uuid::Uuid::new_v4().to_string();
    let f = Joint04d::new()?;
    for session in C6_SEED_SESSIONS {
        f.register_session(RUN_FIRST, session)?;
    }
    write_invocation_manifest(&f.root_path, C6_SELECTOR, std::process::id(), &nonce)?;
    let (root, _owner) = f.detach()?;

    run_role(C6_SELECTOR, "seed", &root, &nonce)?;
    run_role(C6_SELECTOR, "recover", &root, &nonce)?;
    let seed = read_json(&root.join("seed.json"))?;
    let recover = read_json(&root.join("recover.json"))?;
    ensure!(
        seed.get("pid") != recover.get("pid"),
        "04d[C6] op=process: seed and recover must be independent processes"
    );
    ensure!(
        recover.get("old_epoch") == seed.get("producer_epoch"),
        "04d[C6] op=recover: recover child saw a different old epoch: {recover}"
    );
    ensure!(
        recover.get("new_epoch").and_then(|value| value.as_str())
            != seed.get("producer_epoch").and_then(|value| value.as_str()),
        "04d[C6] op=recover: new continuation kept the old producer epoch: {recover}"
    );
    ensure!(
        recover.get("recovered") == Some(&json!(4)),
        "04d[C6] op=recover: recovered count = {:?}, expected 4",
        recover.get("recovered")
    );

    // 父进程只读重开核对；不再 recover（当前 epoch 已新于 recover 子进程的 epoch）。
    let f = Joint04d::open_existing(root)?;
    let first = f.bind(RUN_FIRST)?;
    for execution in ["exe-1", "exe-2", "exe-3"] {
        let call = first
            .call(execution)?
            .ok_or_else(|| anyhow!("04d[C6] op=read: {execution} missing after recovery"))?;
        ensure!(
            call.invocation.status == AgentInvocationStatus::Settled
                && call.invocation.outcome == Some(AgentInvocationOutcome::Interrupted)
                && call.invocation.result.is_none(),
            "04d[C6] op=read: {execution} state changed after reopen"
        );
    }
    let unknown = first
        .call("exe-u")?
        .ok_or_else(|| anyhow!("04d[C6] op=read: exe-u missing after recovery"))?;
    ensure!(
        unknown.invocation.outcome == Some(AgentInvocationOutcome::Unknown),
        "04d[C6] op=read: unknown outcome did not survive reopen"
    );
    let new_call = first
        .call("exe-new")?
        .ok_or_else(|| anyhow!("04d[C6] op=read: exe-new missing after recovery"))?;
    ensure!(
        new_call.invocation.status == AgentInvocationStatus::Accepted,
        "04d[C6] op=read: continuation after recovery = {:?}",
        new_call.invocation.status
    );
    let _ = f.inspect()?;
    Ok(())
}
