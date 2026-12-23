// ── Pure-logic tests (no git subprocess needed) ──

use super::*;
use std::path::PathBuf;

fn init_named_fixture_repo(root: &Path, contents: &str) -> Result<(), String> {
    run_git(root, &["init", "-b", "main"]).map_err(|error| error.to_string())?;
    run_git(root, &["config", "user.name", "EKO routing test"])
        .map_err(|error| error.to_string())?;
    run_git(root, &["config", "user.email", "routing@local"]).map_err(|error| error.to_string())?;
    std::fs::write(root.join("shared.txt"), contents).map_err(|error| error.to_string())?;
    run_git(root, &["add", "shared.txt"]).map_err(|error| error.to_string())?;
    run_git(
        root,
        &["-c", "commit.gpgsign=false", "commit", "-m", "initial"],
    )
    .map_err(|error| error.to_string())?;
    Ok(())
}

fn commit_fixture_change(root: &Path, contents: &str) -> Result<(), String> {
    std::fs::write(root.join("shared.txt"), contents).map_err(|error| error.to_string())?;
    run_git(root, &["add", "shared.txt"]).map_err(|error| error.to_string())?;
    run_git(
        root,
        &["-c", "commit.gpgsign=false", "commit", "-m", "change"],
    )
    .map_err(|error| error.to_string())?;
    Ok(())
}

#[tokio::test]
async fn merge_abort_checks_target_marker_and_preserves_target_stat_errors() -> Result<(), String> {
    // 同步 Git 在阻塞池执行，原 current_thread 继续驱动真实 Local owner。
    tokio::task::spawn_blocking(|| -> std::result::Result<(), String> {
        let fixture = super::super::project_environment_tests::EnvironmentFixture::new()?;
        init_named_fixture_repo(&fixture.visible_root, "LOCAL\n")?;
        init_named_fixture_repo(&fixture.target_root, "BASE\n")?;
        run_git(&fixture.target_root, &["checkout", "-b", "conflict-side"])
            .map_err(|error| error.to_string())?;
        commit_fixture_change(&fixture.target_root, "SIDE\n")?;
        run_git(&fixture.target_root, &["checkout", "main"]).map_err(|error| error.to_string())?;
        commit_fixture_change(&fixture.target_root, "MAIN\n")?;
        assert!(
            run_git(
                &fixture.target_root,
                &["merge", "--no-gpg-sign", "conflict-side"]
            )
            .is_err()
        );
        let marker = fixture.visible_root.join(".git/MERGE_HEAD");
        assert!(!marker.exists());
        assert!(
            fixture
                .files
                .exists(&marker)
                .map_err(|error| error.to_string())?
        );
        let store = fixture.open("target.invalid", 1)?;
        let environment = store
            .project_environment()
            .ok_or_else(|| "project environment missing".to_string())?;
        abort_own_merge_in_environment(&fixture.visible_root, Some(&environment))
            .map_err(|error| error.to_string())?;
        assert!(
            !fixture
                .files
                .exists(&marker)
                .map_err(|error| error.to_string())?
        );
        assert_eq!(
            std::fs::read_to_string(fixture.target_root.join("shared.txt"))
                .map_err(|error| error.to_string())?,
            "MAIN\n"
        );
        // A marker on the local decoy must not trigger an abort elsewhere.
        std::fs::write(&marker, b"LOCAL MARKER").map_err(|error| error.to_string())?;
        abort_own_merge_in_environment(&fixture.visible_root, Some(&environment))
            .map_err(|error| error.to_string())?;
        assert_eq!(
            std::fs::read(&marker).map_err(|error| error.to_string())?,
            b"LOCAL MARKER"
        );
        fixture
            .fail_metadata
            .store(true, std::sync::atomic::Ordering::Release);
        let error = abort_own_merge_in_environment(&fixture.visible_root, Some(&environment))
            .err()
            .ok_or_else(|| "target metadata failure was hidden".to_string())?;
        assert!(
            error
                .to_string()
                .contains("fixture target metadata is unavailable")
        );
        Ok(())
    })
    .await
    .map_err(|error| format!("failed to join blocking Git fixture: {error}"))?
}

#[tokio::test]
async fn retained_legacy_merge_and_discard_use_the_same_target_environment() -> Result<(), String> {
    // 同步 Git 在阻塞池执行，原 current_thread 继续驱动真实 Local owner。
    tokio::task::spawn_blocking(|| -> std::result::Result<(), String> {
        let fixture = super::super::project_environment_tests::EnvironmentFixture::new()?;
        init_named_fixture_repo(&fixture.visible_root, "LOCAL\n")?;
        init_named_fixture_repo(&fixture.target_root, "TARGET\n")?;
        let local_merge =
            create_legacy_unattended_worktree(&fixture.visible_root, "local-merge-decoy")?;
        let target_merge = create_legacy_unattended_worktree(&fixture.target_root, "legacy-merge")?;
        std::fs::write(local_merge.join("merged.txt"), b"LOCAL CHANGE")
            .map_err(|error| error.to_string())?;
        std::fs::write(target_merge.join("merged.txt"), b"TARGET CHANGE")
            .map_err(|error| error.to_string())?;
        let store = fixture.open("target.invalid", 1)?;
        let outcome =
            merge_unattended_worktree(&fixture.visible_root, "legacy-merge", Some(&store))
                .map_err(|error| error.to_string())?;
        assert_eq!(outcome.status, WorktreeIntegrationStatus::Merged);
        assert_eq!(
            std::fs::read(fixture.target_root.join("merged.txt"))
                .map_err(|error| error.to_string())?,
            b"TARGET CHANGE"
        );
        assert!(!fixture.visible_root.join("merged.txt").exists());
        assert_eq!(
            std::fs::read(local_merge.join("merged.txt")).map_err(|error| error.to_string())?,
            b"LOCAL CHANGE"
        );
        let local_discard =
            create_legacy_unattended_worktree(&fixture.visible_root, "local-discard-decoy")?;
        let target_discard =
            create_legacy_unattended_worktree(&fixture.target_root, "legacy-discard")?;
        std::fs::write(local_discard.join("retain.txt"), b"KEEP LOCAL")
            .map_err(|error| error.to_string())?;
        std::fs::write(target_discard.join("discard.txt"), b"DISCARD TARGET")
            .map_err(|error| error.to_string())?;
        discard_unattended_worktree(&fixture.visible_root, "legacy-discard", Some(&store))
            .map_err(|error| error.to_string())?;
        assert!(!target_discard.exists());
        assert_eq!(
            std::fs::read(local_discard.join("retain.txt")).map_err(|error| error.to_string())?,
            b"KEEP LOCAL"
        );
        assert!(
            branch_exists_in_environment(
                &fixture.visible_root,
                &format!("{BRANCH_PREFIX}local-discard-decoy"),
                None
            )
            .map_err(|error| error.to_string())?
        );
        Ok(())
    })
    .await
    .map_err(|error| format!("failed to join blocking Git fixture: {error}"))?
}

fn init_repo() -> Result<(tempfile::TempDir, PathBuf), String> {
    let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
    let repo = temp.path().join("repo");
    std::fs::create_dir_all(&repo).map_err(|error| error.to_string())?;
    run_git(&repo, &["init", "-b", "main"]).map_err(|error| error.to_string())?;
    run_git(&repo, &["config", "user.name", "EKO Test"]).map_err(|error| error.to_string())?;
    run_git(&repo, &["config", "user.email", "eko-test@local"])
        .map_err(|error| error.to_string())?;
    std::fs::write(repo.join("shared.txt"), "base\n").map_err(|error| error.to_string())?;
    run_git(&repo, &["add", "shared.txt"]).map_err(|error| error.to_string())?;
    run_git(
        &repo,
        &["-c", "commit.gpgsign=false", "commit", "-m", "initial"],
    )
    .map_err(|error| error.to_string())?;
    Ok((temp, repo))
}

fn create_legacy_unattended_worktree(repo: &Path, run_id: &str) -> Result<PathBuf, String> {
    let branch = format!("{BRANCH_PREFIX}{run_id}");
    let path = default_worktree_path(repo, &branch).map_err(|error| error.to_string())?;
    let path_text = path
        .to_str()
        .ok_or_else(|| "legacy worktree path is not valid UTF-8".to_string())?;
    run_git(repo, &["worktree", "add", "-b", &branch, path_text, "HEAD"])
        .map_err(|error| error.to_string())?;
    run_git(
        repo,
        &[
            "worktree",
            "lock",
            path_text,
            "--reason",
            &format!("unattended run {run_id} in progress"),
        ],
    )
    .map_err(|error| error.to_string())?;
    Ok(path)
}

#[test]
fn fork_branch_identity_is_valid_and_stable() -> Result<(), String> {
    let (_temp, repo) = init_repo()?;
    let label = "implementer-task:1 with spaces";
    let first = fork_branch_name(label);
    let second = fork_branch_name(label);
    if first != second {
        return Err("fork branch identity must be stable".to_string());
    }
    validate_branch_name(&repo, &first).map_err(|error| error.to_string())
}

#[test]
fn fork_acquire_reuses_unlocked_dirty_worktree() -> Result<(), String> {
    let (_temp, repo) = init_repo()?;
    let label = "implementer-run-1:task-1";
    let first = RunWorktree::acquire_fork(label, &repo).map_err(|error| error.to_string())?;
    std::fs::write(first.path.join("retry.txt"), "first attempt\n")
        .map_err(|error| error.to_string())?;
    first.unlock().map_err(|error| error.to_string())?;

    let second = RunWorktree::acquire_fork(label, &repo).map_err(|error| error.to_string())?;
    if second.path != first.path || second.branch != first.branch {
        return Err("retry acquired a different worktree".to_string());
    }
    let contents = std::fs::read_to_string(second.path.join("retry.txt"))
        .map_err(|error| error.to_string())?;
    if contents != "first attempt\n" {
        return Err("retry did not preserve the previous attempt's changes".to_string());
    }
    second.unlock().map_err(|error| error.to_string())?;
    std::fs::remove_file(second.path.join("retry.txt")).map_err(|error| error.to_string())?;
    cleanup_managed_worktree(&repo, &second.path, &second.branch)
}

#[test]
fn managed_git_paths_use_the_original_normalizer_without_planner() {
    for (input, expected) in [
        ("src/lib.rs", "src/lib.rs"),
        ("./src//中文文件.rs", "src/中文文件.rs"),
        ("src\\lib.rs", "src/lib.rs"),
    ] {
        assert_eq!(
            normalize_managed_relative_path(input).as_deref(),
            Some(expected)
        );
    }
    for input in [
        "",
        "/foreign/root",
        "C:\\foreign",
        "../foreign",
        "src/../foreign",
        "src/*.rs",
        "src/",
        "src\\",
    ] {
        assert!(
            normalize_managed_relative_path(input).is_none(),
            "invalid managed relative path: {input}"
        );
    }
}

#[test]
fn ordinary_role_isolation_keeps_actual_project_witnesses_without_auto_integration()
-> Result<(), String> {
    let (temporary, repo) = init_repo()?;
    let factory = EkoWorktreeFactory::new(repo.clone());
    let handle = factory
        .isolate("ordinary-role-session")
        .map_err(|error| error.to_string())?;
    let path = handle.path.clone();
    let bytes = "普通角色的真实文件结果🌱\n".as_bytes();
    let original = path.join("ordinary-result.txt");
    std::fs::write(&original, bytes).map_err(|error| error.to_string())?;
    assert!(!repo.join("ordinary-result.txt").exists());
    let outcome = (handle.finalize)().map_err(|error| error.to_string())?;
    let artifact = outcome
        .artifacts
        .iter()
        .find(|artifact| artifact.path == original.to_string_lossy())
        .ok_or_else(|| "original role artifact fingerprint missing".to_string())?;
    assert_eq!(artifact.kind, "worktree_output");
    assert_eq!(
        artifact.sha256,
        Some(format!("{:x}", Sha256::digest(bytes)))
    );
    assert_eq!(artifact.bytes, Some(bytes.len() as u64));
    assert!(artifact.available);
    assert!(
        artifact.producer_execution_id.is_none(),
        "isolation owner does not invent an invocation or node claim"
    );
    assert!(
        original.exists(),
        "changed role checkout remains retained until an explicit Git decision"
    );
    assert!(
        !repo.join("ordinary-result.txt").exists(),
        "role completion does not automatically merge the project"
    );
    let foreign = temporary.path().join("foreign-result.txt");
    std::fs::write(&foreign, bytes).map_err(|error| error.to_string())?;
    assert!(
        observe_project_artifact(&repo, &foreign, "worktree_output", None, None).is_err(),
        "original project fingerprint cannot be rebound to an external file by matching its body"
    );
    Ok(())
}

#[test]
fn clean_factory_finalize_removes_checkout_and_branch() -> Result<(), String> {
    let (_temp, repo) = init_repo()?;
    let label = "implementer-run-clean:task-clean";
    let branch = fork_branch_name(label);
    let factory = EkoWorktreeFactory::new(repo.clone());
    let handle = factory.isolate(label).map_err(|error| error.to_string())?;
    let path = handle.path.clone();
    let outcome = (handle.finalize)().map_err(|error| error.to_string())?;

    if !outcome.summary.contains("clean checkout removed") {
        return Err(format!(
            "unexpected clean finalize summary: {}",
            outcome.summary
        ));
    }
    if path.exists() {
        return Err("clean worktree directory was retained".to_string());
    }
    if branch_exists(&repo, &branch).map_err(|error| error.to_string())? {
        return Err("clean worktree branch was retained".to_string());
    }
    Ok(())
}

#[test]
fn dirty_factory_finalize_retains_and_unlocks_checkout() -> Result<(), String> {
    let (_temp, repo) = init_repo()?;
    let label = "implementer-run-dirty:task-dirty";
    let factory = EkoWorktreeFactory::new(repo.clone());
    let handle = factory.isolate(label).map_err(|error| error.to_string())?;
    let path = handle.path.clone();
    let dirty_path = path.join("dirty.txt");
    std::fs::write(&dirty_path, "retain me\n").map_err(|error| error.to_string())?;
    (handle.finalize)().map_err(|error| error.to_string())?;

    let branch = fork_branch_name(label);
    let info = find_worktree_info(&repo, &branch)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "dirty worktree was removed".to_string())?;
    if info.locked {
        return Err("dirty worktree remained locked after finalize".to_string());
    }
    if !path.exists() {
        return Err("dirty worktree directory was removed".to_string());
    }
    std::fs::remove_file(dirty_path).map_err(|error| error.to_string())?;
    cleanup_managed_worktree(&repo, &path, &branch)
}

#[test]
fn automatic_cleanup_refuses_new_dirty_content() -> Result<(), String> {
    let (_temp, repo) = init_repo()?;
    let label = "implementer-cleanup-race";
    let worktree = RunWorktree::create_fork(label, &repo).map_err(|error| error.to_string())?;
    worktree.unlock().map_err(|error| error.to_string())?;
    let dirty_path = worktree.path.join("late-change.txt");
    std::fs::write(&dirty_path, "arrived after clean check\n")
        .map_err(|error| error.to_string())?;

    if cleanup_managed_worktree(&repo, &worktree.path, &worktree.branch).is_ok() {
        return Err("automatic cleanup removed a dirty worktree".to_string());
    }
    if !dirty_path.exists() {
        return Err("automatic cleanup lost newly written content".to_string());
    }
    std::fs::remove_file(dirty_path).map_err(|error| error.to_string())?;
    cleanup_managed_worktree(&repo, &worktree.path, &worktree.branch)
}

#[test]
fn automatic_cleanup_retains_new_unique_commit() -> Result<(), String> {
    let (_temp, repo) = init_repo()?;
    let label = "implementer-cleanup-commit-race";
    let worktree = RunWorktree::create_fork(label, &repo).map_err(|error| error.to_string())?;
    worktree.unlock().map_err(|error| error.to_string())?;
    std::fs::write(worktree.path.join("committed.txt"), "preserve commit\n")
        .map_err(|error| error.to_string())?;
    run_git(&worktree.path, &["add", "committed.txt"]).map_err(|error| error.to_string())?;
    run_git(
        &worktree.path,
        &["-c", "commit.gpgsign=false", "commit", "-m", "late commit"],
    )
    .map_err(|error| error.to_string())?;

    if cleanup_managed_worktree(&repo, &worktree.path, &worktree.branch).is_ok() {
        return Err("automatic cleanup deleted a branch with unique commits".to_string());
    }
    if !branch_exists(&repo, &worktree.branch).map_err(|error| error.to_string())? {
        return Err("automatic cleanup lost the unique commit branch".to_string());
    }
    if find_worktree_path(&repo, &worktree.branch)
        .map_err(|error| error.to_string())?
        .is_some()
    {
        return Err("clean committed checkout should have been released".to_string());
    }
    let outcome =
        merge_fixture_role_checkout(&repo, label, "cleanup-commit-race", "cleanup-commit-race:1")
            .map_err(|error| error.to_string())?;
    if outcome.status != WorktreeIntegrationStatus::Merged {
        return Err(format!(
            "orphan branch should integrate after materialization, got {:?}",
            outcome.status
        ));
    }
    if std::fs::read_to_string(repo.join("committed.txt")).map_err(|error| error.to_string())?
        != "preserve commit\n"
    {
        return Err("orphan branch commit was not integrated".to_string());
    }
    Ok(())
}

#[test]
fn cleaned_worktree_integrates_as_no_changes() -> Result<(), String> {
    let (_temp, repo) = init_repo()?;
    let label = "implementer-run-empty:task-empty";
    let factory = EkoWorktreeFactory::new(repo.clone());
    let handle = factory.isolate(label).map_err(|error| error.to_string())?;
    (handle.finalize)().map_err(|error| error.to_string())?;

    let outcome = merge_fixture_role_checkout(&repo, label, "task-empty", "task-empty:2")
        .map_err(|error| error.to_string())?;
    if outcome.status != WorktreeIntegrationStatus::NoChanges {
        return Err(format!(
            "cleaned worktree should integrate as no changes, got {:?}",
            outcome.status
        ));
    }
    Ok(())
}

#[test]
fn disjoint_fork_worktrees_merge_into_main() -> Result<(), String> {
    let (_temp, repo) = init_repo()?;
    let label_a = "implementer-task-a:1";
    let label_b = "implementer-task-b:1";
    let wt_a = RunWorktree::create_fork(label_a, &repo).map_err(|error| error.to_string())?;
    let wt_b = RunWorktree::create_fork(label_b, &repo).map_err(|error| error.to_string())?;
    std::fs::write(wt_a.path.join("a.txt"), "a\n").map_err(|error| error.to_string())?;
    std::fs::write(wt_b.path.join("b.txt"), "b\n").map_err(|error| error.to_string())?;

    let outcome_a = merge_fixture_role_checkout(&repo, label_a, "task-a", "task-a:1")
        .map_err(|error| error.to_string())?;
    let outcome_b = merge_fixture_role_checkout(&repo, label_b, "task-b", "task-b:1")
        .map_err(|error| error.to_string())?;

    assert_eq!(outcome_a.status, WorktreeIntegrationStatus::Merged);
    assert_eq!(outcome_b.status, WorktreeIntegrationStatus::Merged);
    assert_eq!(
        std::fs::read_to_string(repo.join("a.txt")).map_err(|error| error.to_string())?,
        "a\n"
    );
    assert_eq!(
        std::fs::read_to_string(repo.join("b.txt")).map_err(|error| error.to_string())?,
        "b\n"
    );
    Ok(())
}

#[test]
fn conflicting_worktree_fails_without_dirtying_main_index() -> Result<(), String> {
    let (_temp, repo) = init_repo()?;
    let label_a = "implementer-conflict-a:1";
    let label_b = "implementer-conflict-b:1";
    let wt_a = RunWorktree::create_fork(label_a, &repo).map_err(|error| error.to_string())?;
    let wt_b = RunWorktree::create_fork(label_b, &repo).map_err(|error| error.to_string())?;
    std::fs::write(wt_a.path.join("shared.txt"), "first\n").map_err(|error| error.to_string())?;
    std::fs::write(wt_b.path.join("shared.txt"), "second\n").map_err(|error| error.to_string())?;
    merge_fixture_role_checkout(&repo, label_a, "conflict-a", "conflict-a:1")
        .map_err(|error| error.to_string())?;
    let error = merge_fixture_role_checkout(&repo, label_b, "conflict-b", "conflict-b:1")
        .err()
        .ok_or_else(|| "second conflicting integration should fail".to_string())?;
    if !error.message.contains("merge conflict") {
        return Err(format!("unexpected conflict error: {error}"));
    }
    assert_eq!(
        std::fs::read_to_string(repo.join("shared.txt"))
            .map_err(|read_error| read_error.to_string())?,
        "first\n"
    );
    let status = run_git(&repo, &["status", "--porcelain"])
        .map_err(|status_error| status_error.to_string())?;
    if !status.is_empty() {
        return Err(format!(
            "main checkout left dirty after preflight: {status}"
        ));
    }
    if !wt_b.path.exists() {
        return Err("conflicting worktree must be preserved".to_string());
    }
    Ok(())
}

#[test]
fn local_dirty_owned_path_blocks_integration() -> Result<(), String> {
    let (_temp, repo) = init_repo()?;
    let label = "implementer-local-dirty:1";
    let wt = RunWorktree::create_fork(label, &repo).map_err(|error| error.to_string())?;
    std::fs::write(wt.path.join("shared.txt"), "subagent\n").map_err(|error| error.to_string())?;
    std::fs::write(repo.join("shared.txt"), "local\n").map_err(|error| error.to_string())?;

    let error = merge_fixture_role_checkout(&repo, label, "local-dirty", "local-dirty:1")
        .err()
        .ok_or_else(|| "local dirty ownership overlap should fail".to_string())?;
    if !error.message.contains("uncommitted changes") {
        return Err(format!("unexpected dirty-overlap error: {error}"));
    }
    assert_eq!(
        std::fs::read_to_string(repo.join("shared.txt"))
            .map_err(|read_error| read_error.to_string())?,
        "local\n"
    );
    Ok(())
}

#[test]
fn staged_user_change_is_never_captured_by_merge_commit() -> Result<(), String> {
    let (_temp, repo) = init_repo()?;
    let label = "implementer-staged-user-change:1";
    let wt = RunWorktree::create_fork(label, &repo).map_err(|error| error.to_string())?;
    std::fs::write(wt.path.join("subagent.txt"), "subagent\n")
        .map_err(|error| error.to_string())?;
    std::fs::write(repo.join("user.txt"), "user\n").map_err(|error| error.to_string())?;
    run_git(&repo, &["add", "user.txt"]).map_err(|error| error.to_string())?;

    let error =
        merge_fixture_role_checkout(&repo, label, "staged-user-change", "staged-user-change:1")
            .err()
            .ok_or_else(|| "staged user change should block integration".to_string())?;
    if !error.message.contains("index is not clean") {
        return Err(format!("unexpected staged-index error: {error}"));
    }
    let staged = run_git(&repo, &["diff", "--cached", "--name-only"])
        .map_err(|status_error| status_error.to_string())?;
    assert_eq!(staged, "user.txt");
    if repo.join("subagent.txt").exists() {
        return Err("blocked integration leaked subagent file into main".to_string());
    }
    Ok(())
}

#[test]
fn committed_subagent_diff_uses_fixed_creation_base() -> Result<(), String> {
    let (_temp, repo) = init_repo()?;
    let label = "implementer-committed:1";
    let wt = RunWorktree::create_fork(label, &repo).map_err(|error| error.to_string())?;
    std::fs::write(wt.path.join("committed.txt"), "committed\n")
        .map_err(|error| error.to_string())?;
    run_git(&wt.path, &["add", "committed.txt"]).map_err(|error| error.to_string())?;
    run_git(
        &wt.path,
        &[
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-m",
            "subagent commit",
        ],
    )
    .map_err(|error| error.to_string())?;
    let diff = wt.diff_summary().map_err(|error| error.to_string())?;
    if !diff.contains("committed.txt") {
        return Err(format!("committed diff lost its creation base: {diff}"));
    }
    let outcome = merge_fixture_role_checkout(&repo, label, "committed", "committed:1")
        .map_err(|error| error.to_string())?;
    assert_eq!(outcome.status, WorktreeIntegrationStatus::Merged);
    Ok(())
}

#[test]
fn repeated_explicit_merge_detects_the_original_operation_receipt() -> Result<(), String> {
    let (_temp, repo) = init_repo()?;
    let label = "implementer-resume:1";
    let wt = RunWorktree::create_fork(label, &repo).map_err(|error| error.to_string())?;
    std::fs::write(wt.path.join("resume.txt"), "done\n").map_err(|error| error.to_string())?;
    merge_fixture_role_checkout(&repo, label, "resume", "resume:1")
        .map_err(|error| error.to_string())?;
    let second = merge_fixture_role_checkout(&repo, label, "resume", "resume:1")
        .map_err(|error| error.to_string())?;
    assert_eq!(second.status, WorktreeIntegrationStatus::AlreadyIntegrated);
    Ok(())
}

#[test]
fn unattended_cleanup_removes_unchanged_worktree_and_orphan_branch() -> Result<(), String> {
    let (_temp, repo) = init_repo()?;
    let clean_path = create_legacy_unattended_worktree(&repo, "clean-run")?;
    let orphan_branch = format!("{BRANCH_PREFIX}orphan-run");
    run_git(&repo, &["branch", &orphan_branch, "HEAD"]).map_err(|error| error.to_string())?;

    let result = cleanup_unattended_worktrees(&repo, None).map_err(|error| error.to_string())?;
    if !result.removed.iter().any(|run_id| run_id == "clean-run")
        || !result.removed.iter().any(|run_id| run_id == "orphan-run")
    {
        return Err(format!("unexpected cleanup result: {result:?}"));
    }
    if clean_path.exists() {
        return Err("unchanged worktree directory should be removed".to_string());
    }
    let remaining = list_unattended_worktrees(&repo, None).map_err(|error| error.to_string())?;
    if !remaining.is_empty() {
        return Err(format!("unexpected remaining worktrees: {remaining:?}"));
    }
    Ok(())
}

#[test]
fn unattended_cleanup_preserves_changes_and_releases_stale_lock() -> Result<(), String> {
    let (_temp, repo) = init_repo()?;
    let path = create_legacy_unattended_worktree(&repo, "changed-run")?;
    std::fs::write(path.join("review.txt"), "keep me\n").map_err(|error| error.to_string())?;

    let result = cleanup_unattended_worktrees(&repo, None).map_err(|error| error.to_string())?;
    if !result.kept.iter().any(|run_id| run_id == "changed-run")
        || !result.unlocked.iter().any(|run_id| run_id == "changed-run")
    {
        return Err(format!("unexpected cleanup result: {result:?}"));
    }
    let listed = list_unattended_worktrees(&repo, None).map_err(|error| error.to_string())?;
    let item = listed
        .into_iter()
        .find(|item| item.run_id == "changed-run")
        .ok_or_else(|| "changed worktree should remain listed".to_string())?;
    if !item.has_changes || item.locked || item.orphan_branch {
        return Err(format!("unexpected retained worktree state: {item:?}"));
    }
    Ok(())
}

#[test]
fn unattended_cleanup_skips_active_run() -> Result<(), String> {
    let (temp, repo) = init_repo()?;
    let path = create_legacy_unattended_worktree(&repo, "active-run")?;
    let store = Arc::new(
        crate::tasks::task_runtime::TaskRuntimeStore::new_in_memory_with_shadow_root(
            temp.path().join("runtime"),
        )
        .map_err(|error| error.to_string())?,
    );
    let _registration = store
        .register_run_cancellation("active-run", echo_agent::agent::CancellationToken::new())
        .map_err(|error| error.to_string())?;

    let result = cleanup_unattended_worktrees(&repo, Some(store.as_ref()))
        .map_err(|error| error.to_string())?;
    if !result.kept.iter().any(|run_id| run_id == "active-run") || !path.exists() {
        return Err(format!("active worktree was not preserved: {result:?}"));
    }
    let listed = list_unattended_worktrees(&repo, Some(store.as_ref()))
        .map_err(|error| error.to_string())?;
    let item = listed
        .into_iter()
        .find(|item| item.run_id == "active-run")
        .ok_or_else(|| "active worktree should remain listed".to_string())?;
    if !item.active || !item.locked {
        return Err(format!("unexpected active worktree state: {item:?}"));
    }
    Ok(())
}

#[test]
fn unattended_merge_commits_untracked_work_before_integration() -> Result<(), String> {
    let (_temp, repo) = init_repo()?;
    let path = create_legacy_unattended_worktree(&repo, "merge-run")?;
    std::fs::write(path.join("merged.txt"), "merged\n").map_err(|error| error.to_string())?;

    let outcome =
        merge_unattended_worktree(&repo, "merge-run", None).map_err(|error| error.to_string())?;
    if outcome.status != WorktreeIntegrationStatus::Merged {
        return Err(format!("unexpected merge outcome: {outcome:?}"));
    }
    let merged =
        std::fs::read_to_string(repo.join("merged.txt")).map_err(|error| error.to_string())?;
    if merged != "merged\n" {
        return Err(format!("unexpected merged content: {merged}"));
    }
    if path.exists() {
        return Err("integrated unattended worktree should be removed".to_string());
    }
    Ok(())
}

#[test]
fn unattended_merge_materializes_and_integrates_orphan_branch() -> Result<(), String> {
    let (_tmp, repo) = init_repo()?;
    let path = create_legacy_unattended_worktree(&repo, "orphan-merge")?;
    std::fs::write(path.join("orphan.txt"), "orphan branch change\n")
        .map_err(|error| error.to_string())?;
    run_git(&path, &["add", "orphan.txt"]).map_err(|error| error.to_string())?;
    run_git(
        &path,
        &[
            "-c",
            "commit.gpgsign=false",
            "-c",
            "user.name=EKO Test",
            "-c",
            "user.email=eko-test@local",
            "commit",
            "-m",
            "orphan change",
        ],
    )
    .map_err(|error| error.to_string())?;
    unlock_worktree(&repo, &path).map_err(|error| error.to_string())?;
    let path_text = path.to_string_lossy().to_string();
    run_git(&repo, &["worktree", "remove", &path_text]).map_err(|error| error.to_string())?;

    let listed = list_unattended_worktrees(&repo, None).map_err(|error| error.to_string())?;
    let orphan = listed
        .iter()
        .find(|item| item.run_id == "orphan-merge")
        .ok_or_else(|| "orphan branch was not listed".to_string())?;
    assert!(orphan.orphan_branch);
    assert!(orphan.has_changes);

    let outcome = merge_unattended_worktree(&repo, "orphan-merge", None)
        .map_err(|error| error.to_string())?;
    assert_eq!(outcome.status, WorktreeIntegrationStatus::Merged);
    assert_eq!(
        std::fs::read_to_string(repo.join("orphan.txt")).map_err(|error| error.to_string())?,
        "orphan branch change\n"
    );
    assert!(
        list_unattended_worktrees(&repo, None)
            .map_err(|error| error.to_string())?
            .is_empty()
    );
    Ok(())
}

#[test]
fn eko_worktree_factory_create_fails_outside_git_repo() -> Result<(), String> {
    const NAME: &str =
        "tasks::task_runtime::worktree::tests::eko_worktree_factory_create_fails_outside_git_repo";
    let Some(nonrepo) = std::env::var_os("EKO_WORKTREE_NONREPO_FIXTURE") else {
        let fixture = tempfile::tempdir().map_err(|error| error.to_string())?;
        let nonrepo = fixture.path().join("nonrepo");
        std::fs::create_dir(&nonrepo).map_err(|error| error.to_string())?;
        let output =
            std::process::Command::new(std::env::current_exe().map_err(|error| error.to_string())?)
                .args(["--exact", NAME, "--nocapture"])
                .env("EKO_WORKTREE_NONREPO_FIXTURE", &nonrepo)
                .env("GIT_CEILING_DIRECTORIES", fixture.path())
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .output()
                .map_err(|error| error.to_string())?;
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return Ok(());
    };
    let nonrepo = std::path::PathBuf::from(nonrepo);
    let git = std::process::Command::new("git")
        .arg("-C")
        .arg(&nonrepo)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .map_err(|error| error.to_string())?;
    assert!(!git.status.success());
    assert!(String::from_utf8_lossy(&git.stderr).contains("not a git repository"));
    let factory = EkoWorktreeFactory::new(nonrepo.clone());
    assert!(
        factory.isolate("writer-run1").is_err(),
        "expected error outside a git repo"
    );
    assert!(
        std::fs::read_dir(&nonrepo)
            .map_err(|error| error.to_string())?
            .next()
            .is_none()
    );
    Ok(())
}

#[test]
fn eko_data_workspace_factory_create_and_finalize() -> Result<(), String> {
    // Sprint 10: EkoDataWorkspaceFactory creates a real tmpdir, the subagent
    // writes a file into it, and finalize lists the generated files.
    use std::io::Write;
    let factory = EkoDataWorkspaceFactory::new();
    let handle = factory
        .isolate("analyst-run1")
        .map_err(|error| error.to_string())?;
    assert!(handle.path.exists(), "workspace dir should exist");
    assert!(
        handle
            .path
            .file_name()
            .map(|n| n.to_string_lossy().starts_with("eko-data-analyst-run1-"))
            .unwrap_or(false),
        "workspace dir should carry the label-derived prefix"
    );
    // Simulate the subagent writing a disjoint output file.
    let out = handle.path.join("run_001_clean.parquet");
    std::fs::File::create(&out)
        .map_err(|error| error.to_string())?
        .write_all(b"data")
        .map_err(|error| error.to_string())?;
    // Finalize lists the generated files.
    let outcome = (handle.finalize)().map_err(|error| error.to_string())?;
    assert!(
        outcome.summary.contains("run_001_clean.parquet"),
        "got: {}",
        outcome.summary
    );
    Ok(())
}

#[test]
fn eko_data_workspace_factory_empty_finalize_reports_nothing() -> Result<(), String> {
    // No files written → finalize reports "(no output files generated)".
    let factory = EkoDataWorkspaceFactory::new();
    let handle = factory
        .isolate("empty-run")
        .map_err(|error| error.to_string())?;
    let outcome = (handle.finalize)().map_err(|error| error.to_string())?;
    assert_eq!(outcome.summary, "(no output files generated)");
    Ok(())
}

#[test]
fn parse_worktree_list_round_trips_sample_output() {
    let sample = "\
worktree /abs/repo
HEAD abcdef0123456789abcdef0123456789abcdef01
branch refs/heads/main

worktree /abs/repo-wt
HEAD 1111111111111111111111111111111111111111
branch refs/heads/feature
locked unattended run stale in progress

";
    let repo_root = PathBuf::from("/abs/repo");
    let items = parse_worktree_list(sample, &repo_root);
    assert_eq!(items.len(), 2, "expected two entries, got {items:?}");
    // First entry is the main checkout (path == repo_root) → not managed.
    assert_eq!(items[0].path, "/abs/repo");
    assert_eq!(items[0].branch, "main");
    assert_eq!(items[0].head, "abcdef012345");
    assert!(!items[0].managed);
    // Second entry is a managed worktree (path != repo_root).
    assert_eq!(items[1].path, "/abs/repo-wt");
    assert_eq!(items[1].branch, "feature");
    assert_eq!(items[1].head, "111111111111");
    assert!(items[1].managed);
    assert!(items[1].locked);
    assert_eq!(
        items[1].lock_reason.as_deref(),
        Some("unattended run stale in progress")
    );
}

#[test]
fn parse_worktree_list_handles_detached_head() {
    let sample = "\
worktree /abs/repo
HEAD abcdef0123456789abcdef0123456789abcdef01

";
    let repo_root = PathBuf::from("/abs/repo");
    let items = parse_worktree_list(sample, &repo_root);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].branch, "(detached)");
    assert_eq!(items[0].head, "abcdef012345");
}

#[test]
fn parse_worktree_list_empty_input() {
    let items = parse_worktree_list("", &PathBuf::from("/abs/repo"));
    assert!(items.is_empty());
}

// ── Tests requiring a git repo (disabled under sandbox) ──
// These are kept as documentation of expected behaviour. They can be run
// locally where `git` subprocesses are permitted.

// TODO: git-subprocess tests require `git` availability → run locally.
// Leaving assertions commented as documentation of contract.
