//! Real process qualification for the SQL producer lease. The child probe is
//! inert unless the parent sets its task-owned environment explicitly.

use super::*;
use echo_agent::sqlite::SqliteDatabase;
use std::path::Path;
use std::process::{Child, Command, Stdio};

const PROBE: &str = "tasks::task_runtime::store::sqlite_authority_process_tests::sqlite_runtime_owner_process_probe";
const MODE_ENV: &str = "ECHO_SQL_OWNER_PROBE_MODE";
const ROOT_ENV: &str = "ECHO_SQL_OWNER_PROBE_ROOT";
const RUN: &str = "sql-owner-original-run";

fn database(root: &Path) -> anyhow::Result<SqliteDatabase> {
    crate::state::sqlite::open_global_database_in(root)
}

fn row_state(database: &SqliteDatabase) -> anyhow::Result<(String, String, i64)> {
    database.read_blocking(None, |connection| {
        let (status, content): (String, String) = connection.query_row(
            "SELECT status,payload_content_id FROM echo_agent_task_run WHERE workspace_id='global' AND run_id=?1",
            [RUN], |row| Ok((row.get(0)?, row.get(1)?)),
        ).map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
        let count: i64 = connection.query_row(
            "SELECT count(*) FROM echo_agent_task_record WHERE run_id=?1", [RUN], |row| row.get(0),
        ).map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
        Ok((status, content, count))
    }).map_err(anyhow::Error::new)
}

#[tokio::test]
async fn sqlite_runtime_owner_process_probe() -> anyhow::Result<()> {
    let Some(mode) = std::env::var_os(MODE_ENV) else {
        return Ok(());
    };
    let root = std::env::var_os(ROOT_ENV)
        .map(std::path::PathBuf::from)
        .ok_or_else(|| anyhow::anyhow!("SQL owner probe root is absent"))?;
    let database = database(&root)?;
    match mode.to_str() {
        Some("holder") => {
            let store = TaskRuntimeStore::open_for_workspace_sqlite(database, "global")?;
            store.create_run(
                RUN,
                "global",
                "original-conversation",
                "original-message",
                DomainProfile::General,
                "retain the original unknown physical effect",
                "task",
                AttendedMode::Attended,
            )?;
            store.transition_run(RUN, TaskRunStatus::Running)?;
            let mut intent = PhysicalOwnerIntent {
                run_id: RUN.to_string(),
                owner_id: "original-physical-owner".to_string(),
                execution_id: None,
                workspace_id: "global".to_string(),
                process_epoch: None,
                physical_terminal_observed: false,
            };
            store.begin_physical_owner_intent(&mut intent)?;
            assert_eq!(
                store.recover_incomplete()?,
                0,
                "a live owner must not recover its own active intent"
            );
            echo_agent::utils::fs::atomic_write(
                &root.join("holder.ready"),
                &serde_json::to_vec(&intent)?,
            )?;
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            while std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(anyhow::anyhow!(
                "parent did not terminate the explicitly crash-tested holder"
            ))
        }
        Some("blocked") => {
            let before = row_state(&database)?;
            let error = TaskRuntimeStore::open_for_workspace_sqlite(database.clone(), "global")
                .err()
                .ok_or_else(|| anyhow::anyhow!("second producer opened a live authority"))?;
            assert!(
                error.to_string().contains("already owned"),
                "unexpected producer refusal: {error}"
            );
            let tools =
                crate::tool_execution::ToolExecutionRepository::from_database(database.clone())?;
            let error = tools
                .recover_running_after_owner_admission()
                .err()
                .ok_or_else(|| {
                    anyhow::anyhow!("tool recovery bypassed the live producer admission")
                })?;
            assert!(
                error.to_string().contains("already owned"),
                "unexpected tool recovery refusal: {error}"
            );
            let conversation_store: Arc<dyn echo_agent::memory::ConversationStore> = Arc::new(
                echo_agent::memory::SqliteConversationStore::from_database(database.clone())?,
            );
            let agent = crate::agent_handle::AgentHandle::new(
                echo_agent::agent::ReactAgentBuilder::new()
                    .model("owner-admission-probe")
                    .build()?,
            );
            let state = crate::state::AppState::from_shared(
                agent,
                None,
                Arc::new(crate::hitl::HitlDispatcher::new()),
                Some(conversation_store),
                None,
                Default::default(),
                Arc::new(crate::mcp_config_runtime::McpConfigRuntime::new(
                    root.join("mcp.json"),
                    Default::default(),
                )),
                crate::product_data_io::ProductDataIoService::new(),
            );
            let error = state.err().ok_or_else(|| {
                anyhow::anyhow!("AppState recovered business rows before producer admission")
            })?;
            assert!(
                error.to_string().contains("already owned"),
                "unexpected AppState refusal: {error}"
            );
            let bootstrap = crate::runtime::AgentRuntime::bootstrap(
                &Default::default(),
                Default::default(),
                root.join("missing-mcp.json"),
            )
            .await;
            let error = bootstrap.err().ok_or_else(|| {
                anyhow::anyhow!("bootstrap recovered review state before producer admission")
            })?;
            assert!(
                error.to_string().contains("already owned"),
                "unexpected bootstrap refusal: {error}"
            );
            assert_eq!(
                row_state(&database)?,
                before,
                "refused process changed the live current run/fence history"
            );
            println!(
                "SQL producer, tool recovery, AppState, and bootstrap refused the still-live original owner before recovery"
            );
            Ok(())
        }
        Some("recover") => {
            let store = TaskRuntimeStore::open_for_workspace_sqlite(database, "global")?;
            assert_eq!(
                store.get_run(RUN)?.map(|run| run.status),
                Some(TaskRunStatus::Running)
            );
            assert_eq!(store.unresolved_physical_owner_intents(RUN)?.len(), 1);
            assert_eq!(store.recover_incomplete()?, 1);
            assert_eq!(
                store.get_run(RUN)?.map(|run| run.status),
                Some(TaskRunStatus::Interrupted)
            );
            assert!(store.unresolved_physical_owner_intents(RUN)?.is_empty());
            assert_eq!(
                store.recover_incomplete()?,
                0,
                "the old Run is interrupted only once"
            );
            assert!(
                store.resume_task_run(RUN).is_err(),
                "an interrupted Run cannot restart its unknown effect"
            );
            let events = store.list_events(RUN, 0)?;
            assert!(
                events
                    .iter()
                    .any(|event| event.event_type == RuntimeEventKind::RecoveryResolved)
            );
            assert!(
                !events.iter().any(|event| matches!(
                    event.event_type,
                    RuntimeEventKind::ToolStarted
                        | RuntimeEventKind::SubagentAssigned
                        | RuntimeEventKind::Started
                )),
                "cold recovery must not replay the original unknown physical effect"
            );
            let next = store.create_run(
                "sql-owner-next-run",
                "global",
                "original-conversation",
                "new-user-message",
                DomainProfile::General,
                "continue separately from the interrupted record",
                "task",
                AttendedMode::Attended,
            )?;
            assert_ne!(next.run_id, RUN);
            assert_eq!(next.conversation_id, "original-conversation");
            assert_eq!(
                store.get_run(RUN)?.map(|run| run.status),
                Some(TaskRunStatus::Interrupted)
            );
            println!(
                "cold recovery acquired the released OS authority and interrupted the original unknown effect without replay; continuation has a new Run"
            );
            Ok(())
        }
        other => Err(anyhow::anyhow!("unknown SQL owner probe mode: {other:?}")),
    }
}

struct HeldChild(Option<Child>);
impl Drop for HeldChild {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            if let Err(error) = child.kill() {
                eprintln!("SQL owner child cleanup kill: {error}");
            }
            if let Err(error) = child.wait() {
                eprintln!("SQL owner child cleanup wait: {error}");
            }
        }
    }
}

fn command(root: &Path, mode: &str) -> anyhow::Result<Command> {
    let mut command = Command::new(std::env::current_exe()?);
    command
        .args(["--exact", PROBE, "--nocapture", "--test-threads=1"])
        .env(MODE_ENV, mode)
        .env(ROOT_ENV, root)
        .env("EKO_DATA_DIR", root);
    Ok(command)
}

#[test]
fn live_sql_runtime_owner_blocks_second_process_until_real_exit() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let stdout_path = root.path().join("holder.stdout");
    let stderr_path = root.path().join("holder.stderr");
    let mut holder_command = command(root.path(), "holder")?;
    holder_command
        .stdout(Stdio::from(std::fs::File::create(&stdout_path)?))
        .stderr(Stdio::from(std::fs::File::create(&stderr_path)?));
    let mut holder = HeldChild(Some(holder_command.spawn()?));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while !root.path().join("holder.ready").is_file() {
        if let Some(status) = holder
            .0
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("holder vanished"))?
            .try_wait()?
        {
            return Err(anyhow::anyhow!(
                "holder exited before ready: {status}; {}",
                std::fs::read_to_string(&stderr_path)?
            ));
        }
        anyhow::ensure!(
            std::time::Instant::now() < deadline,
            "holder did not publish complete ready state"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let reader = database(root.path())?;
    let before = row_state(&reader)?;
    let blocked = command(root.path(), "blocked")?.output()?;
    println!(
        "blocked contender stdout: {}",
        String::from_utf8_lossy(&blocked.stdout)
    );
    assert!(
        blocked.status.success(),
        "blocked contender {}: {}",
        blocked.status,
        String::from_utf8_lossy(&blocked.stderr)
    );
    anyhow::ensure!(
        String::from_utf8_lossy(&blocked.stdout)
            .contains("test result: ok. 1 passed; 0 failed; 0 ignored;"),
        "blocked owner probe did not execute the original nonzero selector"
    );
    assert_eq!(row_state(&reader)?, before);
    // A plain database reader/online backup is independent of producer admission.
    let backup = reader.backup_to(root.path().join("read-only-backup.sqlite"))?;
    assert_eq!(backup.database_id, reader.database_id());
    let original_intent: PhysicalOwnerIntent =
        serde_json::from_slice(&std::fs::read(root.path().join("holder.ready"))?)?;
    assert!(!original_intent.physical_terminal_observed);
    let child = holder
        .0
        .as_mut()
        .ok_or_else(|| anyhow::anyhow!("holder vanished before crash control"))?;
    child.kill()?;
    let exit = child.wait()?;
    holder.0.take();
    assert!(
        !exit.success(),
        "fault control did not terminate the physical owner"
    );
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(exit.signal(), Some(9));
    }
    println!(
        "original holder deliberately crashed: {exit}; its terminal effect was not synthesized"
    );
    println!("holder stdout: {}", std::fs::read_to_string(&stdout_path)?);
    println!("holder stderr: {}", std::fs::read_to_string(&stderr_path)?);
    let recovered = command(root.path(), "recover")?.output()?;
    println!(
        "cold recovery stdout: {}",
        String::from_utf8_lossy(&recovered.stdout)
    );
    assert!(
        recovered.status.success(),
        "cold recovery {}: {}",
        recovered.status,
        String::from_utf8_lossy(&recovered.stderr)
    );
    anyhow::ensure!(
        String::from_utf8_lossy(&recovered.stdout)
            .contains("test result: ok. 1 passed; 0 failed; 0 ignored;"),
        "cold recovery probe did not execute the original nonzero selector"
    );
    assert_eq!(row_state(&reader)?.0, "interrupted");
    Ok(())
}

#[test]
fn sql_runtime_handles_share_the_original_process_owner_epoch() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let database = database(root.path())?;
    let first = TaskRuntimeStore::open_for_workspace_sqlite(database.clone(), "global")?;
    let second = TaskRuntimeStore::open_for_workspace_sqlite(database.clone(), "global")?;
    assert_eq!(
        first.shadow.owner_process_epoch()?,
        second.shadow.owner_process_epoch()?
    );
    let reader = crate::state::sqlite::open_workspace_database(
        database.path(),
        database.product_data_generation(),
        "global",
    )?;
    assert_eq!(reader.database_id(), database.database_id());
    Ok(())
}

#[test]
fn notification_inventory_isolated_for_two_logical_namespaces_on_one_database() -> anyhow::Result<()>
{
    use crate::tasks::task_runtime::weixin_delivery::WeixinDeliveryTarget;
    use crate::tasks::task_runtime::{OccurrenceRunRequest, TaskRunExecutionProfile};
    let database = SqliteDatabase::open_in_memory_core(
        echo_agent::sqlite::DatabaseKind::Workspace,
        "notification-logical-namespaces",
        Some("physical-business-scope"),
    )?;
    let first = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
        database.clone(),
        "namespace-a",
    )?);
    let second = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
        database.clone(),
        "namespace-b",
    )?);
    // Different logical inventories still share the physical business producer
    // lease. The query boundary must not change the lease's metadata identity.
    assert_eq!(
        first.shadow.owner_process_epoch()?,
        second.shadow.owner_process_epoch()?
    );
    let seed = |store: &Arc<TaskRuntimeStore>, scope: &str| -> anyhow::Result<String> {
        let request = OccurrenceRunRequest {
            identity: super::super::occurrence::OccurrenceIdentity {
                workspace_id: scope.to_string(),
                occurrence_id: format!("scheduled:{scope}"),
                scheduler_task_id: format!("scheduler-{scope}"),
                scheduled_at: chrono::Utc::now(),
            },
            conversation_id: format!("conversation-{scope}"),
            root_message_id: String::new(),
            domain_profile: DomainProfile::General,
            goal: format!("notify only {scope}"),
            route: "cron".to_string(),
            attended_mode: AttendedMode::Unattended,
            execution_profile: TaskRunExecutionProfile::long_running(),
        };
        let target = WeixinDeliveryTarget {
            source_im: None,
            wecom: None,
            account_id: format!("account-{scope}"),
            credential_generation: format!("credentials-{scope}"),
            peer_id: format!("peer-{scope}"),
            context_ref: format!("context-{scope}"),
            workspace_id: scope.to_string(),
            channel_conversation: format!("original-{scope}"),
            definition_id: format!("definition-{scope}"),
        };
        store.get_or_create_occurrence_run_with_weixin(&request, Some(&target))?;
        let run_id = request.run_id();
        store.transition_run(&run_id, TaskRunStatus::Running)?;
        super::tests::complete_with_original_receipt(store, &run_id)?;
        assert!(
            store
                .get_run(&run_id)?
                .ok_or_else(|| anyhow::anyhow!("original cron run missing"))?
                .root_message_id
                .is_empty()
        );
        assert!(
            store
                .direct_run_result(&run_id)?
                .ok_or_else(|| anyhow::anyhow!("original cron result missing"))?
                .final_message_id
                .is_none(),
            "cron fixture must preserve the absent triggering message"
        );
        Ok(run_id)
    };
    let first_id = seed(&first, "namespace-a")?;
    let second_id = seed(&second, "namespace-b")?;
    let inventory = |store: &TaskRuntimeStore| -> anyhow::Result<Vec<String>> {
        Ok(store
            .shadow
            .unsettled_weixin_notification_runs()?
            .ok_or_else(|| anyhow::anyhow!("SQL notification inventory unavailable"))?
            .into_iter()
            .map(|run| run.run_id)
            .collect())
    };
    assert_eq!(inventory(&first)?, vec![first_id.clone()]);
    assert_eq!(inventory(&second)?, vec![second_id.clone()]);
    // A valid content blob with bad foreign domain data proves that filtering
    // happens in SQL before hydration, rather than after decoding both scopes.
    database.transaction_blocking(None, |transaction| {
        let bad = echo_agent::sqlite::put_json(
            transaction,
            echo_agent::sqlite::CODEC_JSON,
            &serde_json::json!({}),
        )?;
        transaction
            .execute(
                "UPDATE echo_agent_task_run SET payload_content_id=?1 WHERE run_id=?2",
                echo_agent::sqlite::rusqlite::params![bad, second_id],
            )
            .map(|_| ())
            .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))
    })?;
    assert_eq!(inventory(&first)?, vec![first_id]);
    assert!(
        inventory(&second).is_err(),
        "the selected scope's authority corruption must remain visible"
    );
    Ok(())
}
