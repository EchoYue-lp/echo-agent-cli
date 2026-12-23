use super::*;

#[test]
fn subagent_admission_shares_five_slots_across_workspace_keys() -> anyhow::Result<()> {
    use echo_agent::agent::KeyedExecutionAdmissionError;
    const CHILD: &str = "ECHO_SUBAGENT_ADMISSION_FIXTURE";
    if std::env::var_os(CHILD).is_none() {
        let executable = std::env::current_exe()?;
        let output = std::process::Command::new(executable)
            .args([
                "subagent_admission_shares_five_slots_across_workspace_keys",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(CHILD, "1")
            .output()?;
        anyhow::ensure!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{} {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return Ok(());
    }
    let owner = process_subagent_admission();
    let peer = process_subagent_admission();
    let governor = process_execution_governor();
    let mut held = Vec::new();
    for workspace in ["global", "A", "B", "A", "B"] {
        held.push(
            owner
                .issue(format!("{workspace}/child-{}", held.len()))
                .map_err(|err| anyhow::anyhow!("{err:?}"))?,
        );
        assert_eq!(governor.snapshot().subagent_active, held.len());
    }
    assert_eq!(governor.snapshot().subagent_limit, 5);
    assert!(matches!(
        peer.issue("B/overflow"),
        Err(KeyedExecutionAdmissionError::ProcessCapacity)
    ));
    held.pop();
    let next = peer
        .issue("B/retry")
        .map_err(|err| anyhow::anyhow!("{err:?}"))?;
    assert_eq!(governor.snapshot().subagent_active, 5);
    drop((held, next));
    assert_eq!(governor.snapshot().subagent_active, 0);
    Ok(())
}

#[tokio::test]
async fn write_admission_reaches_capacity_and_returns_to_zero() -> Result<(), String> {
    let governor = ProcessExecutionGovernor::isolated_for_test();
    let cancel = CancellationToken::new();
    let mut guards = Vec::new();
    for _ in 0..EkoExecutionLimits::default().max_concurrent_writes {
        guards.push(
            governor
                .acquire_write(&cancel, None)
                .await
                .map_err(|error| error.to_string())?,
        );
    }
    assert_eq!(governor.snapshot_for_test().write_active, 4);

    let process = governor.clone();
    let waiting_cancel = CancellationToken::new();
    let waiting_cancel_for_task = waiting_cancel.clone();
    let waiting =
        tokio::spawn(async move { governor.acquire_write(&waiting_cancel_for_task, None).await });
    tokio::task::yield_now().await;
    waiting_cancel.cancel();
    assert!(matches!(
        waiting.await.map_err(|error| error.to_string())?,
        Err(echo_agent::tools::NativeExecutionAdmissionError::Cancelled)
    ));
    drop(guards);
    assert_eq!(process.snapshot_for_test().write_active, 0);
    Ok(())
}
