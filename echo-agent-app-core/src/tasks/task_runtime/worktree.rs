//! 普通角色的显式隔离，以及用户发起的Git工作树管理。
//! 保留原受控目标/文件系统与清理规则，不调度应用工作节点或自动review/integration。
//!
//! This module centralises the git-worktree operations that were previously
//! scattered across Tauri `panels.rs` commands, so both the CLI and the GUI
//! can share them. It is product-layer (app-core) because worktree isolation
//! is an EKO desktop-assistant concern, not a generic agent-framework one —
//! the framework only exposes the `working_dir` propagation that lets shell/
//! file/git tools chroot themselves into a worktree path.
//!
//! All operations are thin wrappers around `git` subprocesses; no native
//! libgit2 dependency. This matches the rest of the codebase and keeps the
//! dependency footprint minimal.
//!
//! # Naming conventions
//!
//! * Legacy branch prefix: `eko-unattended-`. New unattended runs no longer
//!   create this duplicate run-level checkout; the prefix remains so existing
//!   reviewable work can be listed, integrated, or cleaned without data loss.
//! * Path: `<repo_parent>/<repo_name>-<branch>` (matches Claude Code's
//!   `.claude/worktrees/` sibling-directory convention, and the existing
//!   `default_worktree_path` helper in `panels.rs`).

use super::store::{ProjectExecutionEnvironment, TaskRuntimeStore};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use tokio::sync::Mutex as TokioMutex;

// Pure byte fingerprint used by explicit isolation/Git artifact discovery.
fn artifact_fingerprint(reader: &mut dyn std::io::Read) -> std::io::Result<(String, u64)> {
    let mut digest = Sha256::new();
    let mut bytes = 0_u64;
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        let chunk = buffer.get(..read).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "artifact reader returned an invalid byte count",
            )
        })?;
        digest.update(chunk);
        let count =
            u64::try_from(read).map_err(|error| std::io::Error::other(error.to_string()))?;
        bytes = bytes
            .checked_add(count)
            .ok_or_else(|| std::io::Error::other("artifact byte count overflow"))?;
    }
    Ok((format!("{:x}", digest.finalize()), bytes))
}

/// Branch-name prefix reserved for unattended-run worktrees.
pub const BRANCH_PREFIX: &str = "eko-unattended-";

/// Branch-name prefix reserved for Fork-dispatched subagent worktrees (Sprint 8).
/// Distinct from [`BRANCH_PREFIX`] so list/merge/discard can tell unattended-run
/// worktrees apart from interactive Fork-subagent worktrees.
pub const FORK_BRANCH_PREFIX: &str = "eko-fork-";

type RepositoryTargetKey = (String, PathBuf);
static REPO_MERGE_LOCKS: OnceLock<Mutex<HashMap<RepositoryTargetKey, Weak<TokioMutex<()>>>>> =
    OnceLock::new();

/// Return the process-wide integration mutex for one repository.
///
/// The lock protects the shared Git index/refs when different TaskRuntime runs
/// finish isolated writers at the same time. Cross-process races still fail
/// through Git's own lock files and are surfaced as integration failures.
pub fn repo_merge_lock(repo_root: &Path) -> Arc<TokioMutex<()>> {
    repo_merge_lock_in_environment(repo_root, None)
}

pub(crate) fn repo_merge_lock_in_environment(
    repo_root: &Path,
    environment: Option<&ProjectExecutionEnvironment>,
) -> Arc<TokioMutex<()>> {
    let key = (
        environment
            .map(|environment| match &environment.location {
                crate::workspace::ProjectLocation::Local { .. } => "local".to_string(),
                crate::workspace::ProjectLocation::Ssh {
                    host, user, port, ..
                } => format!("ssh:{host:?}:{user:?}:{port:?}"),
            })
            .unwrap_or_else(|| "local".to_string()),
        repo_root.to_path_buf(),
    );
    let locks = REPO_MERGE_LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut locks = locks
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(lock) = locks.get(&key).and_then(Weak::upgrade) {
        return lock;
    }
    let lock = Arc::new(TokioMutex::new(()));
    locks.insert(key, Arc::downgrade(&lock));
    lock
}

/// Convert an arbitrary runtime identity into a legal, stable Git ref suffix.
/// A short hash prevents collisions after punctuation is normalized.
pub fn safe_branch_id(identity: &str) -> String {
    let mut normalized = String::with_capacity(identity.len().min(96));
    let mut previous_dash = false;
    for ch in identity.chars().take(96) {
        let safe = if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_') {
            ch
        } else {
            '-'
        };
        if safe == '-' {
            if previous_dash {
                continue;
            }
            previous_dash = true;
        } else {
            previous_dash = false;
        }
        normalized.push(safe);
    }
    let normalized = normalized.trim_matches('-');
    let stem = if normalized.is_empty() {
        "task"
    } else {
        normalized
    };
    let digest = hex::encode(Sha256::digest(identity.as_bytes()));
    let short_hash: String = digest.chars().take(12).collect();
    format!("{stem}-{short_hash}")
}

pub fn fork_branch_name(label: &str) -> String {
    format!("{FORK_BRANCH_PREFIX}{}", safe_branch_id(label))
}

/// A worktree descriptor as surfaced by `git worktree list --porcelain`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeInfo {
    /// Absolute path to the worktree checkout.
    pub path: String,
    /// Head ref (branch name without `refs/heads/`, or `(detached)`).
    pub branch: String,
    /// Whether this entry is a *managed* worktree — i.e. its path differs
    /// from the canonical repository root. Used to decide whether a GUI
    /// entry may be merged/discarded via the app's helpers.
    pub managed: bool,
    /// First 12 chars of HEAD commit hash (display-only).
    pub head: String,
    /// Whether Git currently protects this worktree from prune/remove.
    pub locked: bool,
    /// Optional reason recorded by `git worktree lock --reason`.
    pub lock_reason: Option<String>,
}

/// Errors returned by worktree operations. String wrapper — the underlying
/// git stderr is usually the most useful diagnostic.
#[derive(Debug)]
pub struct WorktreeError {
    pub message: String,
}

impl std::fmt::Display for WorktreeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for WorktreeError {}

impl WorktreeError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl From<std::io::Error> for WorktreeError {
    fn from(e: std::io::Error) -> Self {
        Self::new(format!("I/O error: {e}"))
    }
}

// ── Primitives (A2) ─────────────────────────────────────────────────────

/// Run `git -C <repo> <args…>` and return trimmed stdout on success, or
/// surface stderr as `WorktreeError` on failure. Uses `std::process::Command`
/// (blocking) — suitable for short-lived git ops; callers needing async may
/// wrap via `tokio::task::spawn_blocking`.
pub(crate) fn run_git_in_environment(
    repo: &Path,
    args: &[&str],
    environment: Option<&ProjectExecutionEnvironment>,
) -> Result<String, WorktreeError> {
    let output = git_output_in_environment(repo, args, environment)?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    } else {
        Err(output_error(args, &output))
    }
}

fn git_output_in_environment(
    repo: &Path,
    args: &[&str],
    environment: Option<&ProjectExecutionEnvironment>,
) -> Result<Output, WorktreeError> {
    if let Some(environment) = environment {
        let runtime = environment.runtime.as_ref().ok_or_else(|| {
            WorktreeError::new("project Git requires the original application runtime")
        })?;
        let command = echo_agent::sandbox::SandboxCommand::program(
            "git",
            args.iter()
                .map(|argument| (*argument).to_string())
                .collect(),
        )
        .with_working_dir(repo.to_path_buf());
        // IsolationProvider has a synchronous public contract. The scoped
        // bridge stays joined to that original call and never drops a remote
        // mutation future or invents a second process/settlement owner.
        let result = std::thread::scope(|scope| {
            scope
                .spawn(|| runtime.block_on(environment.executor.execute(command)))
                .join()
        })
        .map_err(|_| WorktreeError::new("project Git execution bridge failed"))?
        .map_err(|error| WorktreeError::new(error.to_string()))?;
        if result.timed_out || result.cancelled || result.output_truncated {
            return Err(WorktreeError::new(format!(
                "project Git has no complete execution receipt (timed_out={}, cancelled={}, truncated={}); work is retained for observation",
                result.timed_out, result.cancelled, result.output_truncated
            )));
        }
        #[cfg(unix)]
        let status = {
            use std::os::unix::process::ExitStatusExt;
            let code = if (0..=255).contains(&result.exit_code) {
                result.exit_code
            } else {
                1
            };
            std::process::ExitStatus::from_raw(code.saturating_mul(256))
        };
        #[cfg(windows)]
        let status = {
            use std::os::windows::process::ExitStatusExt;
            std::process::ExitStatus::from_raw(u32::try_from(result.exit_code).unwrap_or(1))
        };
        return Ok(Output {
            status,
            stdout: result.stdout.into_bytes(),
            stderr: result.stderr.into_bytes(),
        });
    }
    Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .map_err(WorktreeError::from)
}

fn canonicalize_target(
    path: &Path,
    environment: Option<&ProjectExecutionEnvironment>,
) -> Result<PathBuf, WorktreeError> {
    match environment {
        Some(environment) => environment
            .files
            .canonicalize(path)
            .map_err(|error| WorktreeError::new(error.to_string())),
        None => path.canonicalize().map_err(WorktreeError::from),
    }
}

fn target_exists(
    path: &Path,
    environment: Option<&ProjectExecutionEnvironment>,
) -> Result<bool, WorktreeError> {
    match environment {
        Some(environment) => environment
            .files
            .exists(path)
            .map_err(|error| WorktreeError::new(error.to_string())),
        None => path.try_exists().map_err(WorktreeError::from),
    }
}

fn output_error(args: &[&str], output: &Output) -> WorktreeError {
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let detail = if !stderr.is_empty() {
        stderr
    } else if !stdout.is_empty() {
        stdout
    } else {
        format!("git {args:?} failed with status {}", output.status)
    };
    WorktreeError::new(detail)
}

fn bounded_output(output: &Output, max_chars: usize) -> String {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let joined = match (stdout.trim().is_empty(), stderr.trim().is_empty()) {
        (false, false) => format!("{}\n{}", stdout.trim(), stderr.trim()),
        (false, true) => stdout.trim().to_string(),
        (true, false) => stderr.trim().to_string(),
        (true, true) => "no git diagnostic output".to_string(),
    };
    joined.chars().take(max_chars).collect()
}

/// Resolve the repository root (`git rev-parse --show-toplevel`) from any
/// path inside a git checkout. Returns the root as a `PathBuf`.
pub(crate) fn git_repo_root_in_environment(
    start: &Path,
    environment: Option<&ProjectExecutionEnvironment>,
) -> Result<PathBuf, WorktreeError> {
    let root = run_git_in_environment(start, &["rev-parse", "--show-toplevel"], environment)?;
    Ok(PathBuf::from(root))
}

/// Validate that `branch` is a legal git branch name. Delegates to
/// `git check-ref-format --branch`, with a fast reject for empty /
/// dash-prefix / whitespace inputs.
pub(crate) fn validate_branch_name_in_environment(
    repo: &Path,
    branch: &str,
    environment: Option<&ProjectExecutionEnvironment>,
) -> Result<(), WorktreeError> {
    if branch.trim().is_empty() {
        return Err(WorktreeError::new("Branch name cannot be empty"));
    }
    if branch.starts_with('-') || branch.chars().any(char::is_whitespace) {
        return Err(WorktreeError::new(
            "Branch name cannot start with '-' or contain whitespace",
        ));
    }
    run_git_in_environment(repo, &["check-ref-format", "--branch", branch], environment).map(|_| ())
}

/// Compute a sensible filesystem path for a new worktree branched from
/// `repo_root`'s parent, named `<repo_name>-<safe_branch>`. Sanitises the
/// branch portion so the result is a legal directory name.
/// Matches the convention already used by `panels.rs`.
pub fn default_worktree_path(repo_root: &Path, branch: &str) -> Result<PathBuf, WorktreeError> {
    if branch.trim().is_empty() {
        return Err(WorktreeError::new("Branch name cannot be empty"));
    }
    let parent = repo_root
        .parent()
        .ok_or_else(|| WorktreeError::new("Repository root has no parent directory"))?;
    let repo_name = repo_root
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "worktree".to_string());
    let safe_branch: String = branch
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '-'
            }
        })
        .collect();
    Ok(parent.join(format!("{repo_name}-{safe_branch}")))
}

/// Reject worktree target paths that do not live under the repository's
/// parent directory, or that already exist. Protects against worktree
/// paths escaping the repository neighborhood.
pub(crate) fn validate_worktree_target_in_environment(
    repo_root: &Path,
    target: &Path,
    environment: Option<&ProjectExecutionEnvironment>,
) -> Result<(), WorktreeError> {
    let repo_parent = canonicalize_target(
        repo_root
            .parent()
            .ok_or_else(|| WorktreeError::new("Repository root has no parent directory"))?,
        environment,
    )?;
    let target_parent = target
        .parent()
        .ok_or_else(|| WorktreeError::new("Worktree path has no parent directory"))?;
    let canonical_parent = canonicalize_target(target_parent, environment)?;
    if !canonical_parent.starts_with(&repo_parent) {
        return Err(WorktreeError::new(format!(
            "Worktree path must stay under repository parent: {}",
            repo_parent.display()
        )));
    }
    if target_exists(target, environment)? {
        return Err(WorktreeError::new(format!(
            "Worktree path already exists: {}",
            target.display()
        )));
    }
    Ok(())
}

/// Parse `git worktree list --porcelain` output into [`WorktreeInfo`] entries.
/// The parser is line-based; entries are separated by blank lines, and each
/// entry consists of `worktree <path>`, `HEAD <sha>`, `branch <ref>`.
pub(crate) fn parse_worktree_list_in_environment(
    output: &str,
    repo_root: &Path,
    environment: Option<&ProjectExecutionEnvironment>,
) -> Vec<WorktreeInfo> {
    let canonical_repo =
        canonicalize_target(repo_root, environment).unwrap_or_else(|_| repo_root.to_path_buf());
    let mut items = Vec::new();
    let mut current_path: Option<PathBuf> = None;
    let mut current_head = String::new();
    let mut current_branch = String::new();
    let mut current_locked = false;
    let mut current_lock_reason: Option<String> = None;

    let flush = |items: &mut Vec<WorktreeInfo>,
                 path: &mut Option<PathBuf>,
                 head: &mut String,
                 branch: &mut String,
                 locked: &mut bool,
                 lock_reason: &mut Option<String>| {
        let Some(path_buf) = path.take() else {
            return;
        };
        let canonical =
            canonicalize_target(&path_buf, environment).unwrap_or_else(|_| path_buf.clone());
        let display_branch = if branch.is_empty() {
            "(detached)".to_string()
        } else {
            branch
                .strip_prefix("refs/heads/")
                .unwrap_or(branch.as_str())
                .to_string()
        };
        items.push(WorktreeInfo {
            path: path_buf.to_string_lossy().to_string(),
            branch: display_branch,
            managed: canonical != canonical_repo,
            head: head.chars().take(12).collect(),
            locked: *locked,
            lock_reason: lock_reason.take(),
        });
        head.clear();
        branch.clear();
        *locked = false;
    };

    for line in output.lines() {
        if line.trim().is_empty() {
            flush(
                &mut items,
                &mut current_path,
                &mut current_head,
                &mut current_branch,
                &mut current_locked,
                &mut current_lock_reason,
            );
            continue;
        }
        if let Some(path) = line.strip_prefix("worktree ") {
            flush(
                &mut items,
                &mut current_path,
                &mut current_head,
                &mut current_branch,
                &mut current_locked,
                &mut current_lock_reason,
            );
            current_path = Some(PathBuf::from(path));
        } else if let Some(head) = line.strip_prefix("HEAD ") {
            current_head = head.to_string();
        } else if let Some(branch) = line.strip_prefix("branch ") {
            current_branch = branch.to_string();
        } else if let Some(reason) = line.strip_prefix("locked") {
            current_locked = true;
            let reason = reason.trim();
            current_lock_reason = (!reason.is_empty()).then(|| reason.to_string());
        }
    }
    flush(
        &mut items,
        &mut current_path,
        &mut current_head,
        &mut current_branch,
        &mut current_locked,
        &mut current_lock_reason,
    );
    items
}

// ── RunWorktree lifecycle (A3–A5) ──────────────────────────────────────

/// An in-progress worktree for an explicitly isolated ordinary Subagent.
///
/// Holds the identity needed to generate a diff summary, unlock, and integrate
/// the worktree after execution.
#[derive(Debug)]
pub struct RunWorktree {
    environment: Option<Arc<ProjectExecutionEnvironment>>,
    /// Canonical repository checkout used for shared Git operations.
    pub repo_root: PathBuf,
    /// Absolute path to the worktree checkout.
    pub path: PathBuf,
    /// Branch name (`eko-fork-<safe-label>`).
    pub branch: String,
    /// Merge-base commit SHA resolved when the worktree was acquired.
    pub base: String,
}

impl RunWorktree {
    /// Acquire the stable worktree for the original role isolation identity.
    ///
    /// A retained, unlocked checkout is reused across retries. An existing
    /// branch whose checkout was pruned is materialized again. A locked
    /// checkout is treated as active and is never shared concurrently.
    pub fn acquire_fork(label: &str, repo_root: &Path) -> Result<Self, WorktreeError> {
        Self::acquire_fork_in_environment(label, repo_root, None)
    }

    fn acquire_fork_in_environment(
        label: &str,
        repo_root: &Path,
        resources: Option<Arc<ProjectExecutionEnvironment>>,
    ) -> Result<Self, WorktreeError> {
        let environment = resources.as_deref();
        let branch = fork_branch_name(label);
        validate_branch_name_in_environment(repo_root, &branch, environment)?;

        if let Some(existing) = find_worktree_info_in_environment(repo_root, &branch, environment)?
        {
            if existing.locked {
                return Err(WorktreeError::new(format!(
                    "worktree for logical task {label} is already active at {}",
                    existing.path
                )));
            }
            let path = PathBuf::from(existing.path);
            if target_exists(&path, environment)? {
                let base = run_git_in_environment(
                    repo_root,
                    &["merge-base", "HEAD", &branch],
                    environment,
                )?;
                lock_worktree_in_environment(repo_root, &path, label, environment)?;
                return Ok(Self {
                    environment: resources.clone(),
                    repo_root: repo_root.to_path_buf(),
                    path,
                    branch,
                    base,
                });
            }
            run_git_in_environment(repo_root, &["worktree", "prune"], environment)?;
        }

        if branch_exists_in_environment(repo_root, &branch, environment)? {
            let path = default_worktree_path(repo_root, &branch)?;
            validate_worktree_target_in_environment(repo_root, &path, environment)?;
            let path_text = path
                .to_str()
                .ok_or_else(|| WorktreeError::new("worktree path is not valid UTF-8"))?;
            run_git_in_environment(
                repo_root,
                &["worktree", "add", path_text, &branch],
                environment,
            )?;
            let path = canonicalize_target(&path, environment)?;
            let base =
                run_git_in_environment(repo_root, &["merge-base", "HEAD", &branch], environment)?;
            lock_worktree_in_environment(repo_root, &path, label, environment)?;
            return Ok(Self {
                environment: resources.clone(),
                repo_root: repo_root.to_path_buf(),
                path,
                branch,
                base,
            });
        }

        Self::create_fork_in_environment(label, repo_root, resources)
    }

    /// Create a worktree for a Fork-dispatched subagent (Sprint 8).
    ///
    /// Uses the [`FORK_BRANCH_PREFIX`] namespace. `label` identifies the
    /// logical task (e.g. `"{agent_name}-{run_id}:{task_id}"`).
    pub fn create_fork(label: &str, repo_root: &Path) -> Result<Self, WorktreeError> {
        Self::create_fork_in_environment(label, repo_root, None)
    }

    fn create_fork_in_environment(
        label: &str,
        repo_root: &Path,
        resources: Option<Arc<ProjectExecutionEnvironment>>,
    ) -> Result<Self, WorktreeError> {
        let environment = resources.as_deref();
        let branch = fork_branch_name(label);
        validate_branch_name_in_environment(repo_root, &branch, environment)?;
        let path = default_worktree_path(repo_root, &branch)?;
        validate_worktree_target_in_environment(repo_root, &path, environment)?;
        let base = run_git_in_environment(repo_root, &["rev-parse", "HEAD"], environment)?;
        let path_str = path
            .to_str()
            .ok_or_else(|| WorktreeError::new("worktree path is not valid UTF-8"))?;

        // Create worktree + branch in one step (matches panels.rs convention).
        run_git_in_environment(
            repo_root,
            &["worktree", "add", "-b", &branch, path_str, &base],
            environment,
        )?;
        let path = canonicalize_target(&path, environment)?;

        // Lock so concurrent cleanup won't touch it (Claude Code pattern).
        lock_worktree_in_environment(repo_root, &path, label, environment)?;

        Ok(Self {
            environment: resources.clone(),
            repo_root: repo_root.to_path_buf(),
            path,
            branch,
            base,
        })
    }

    /// Generate a `git diff` summary of the worktree's changes relative to
    /// the base ref. Committed worktree changes are diffed against `base`;
    /// if there are no commits yet, working-tree changes are diffed.
    pub fn diff_summary(&self) -> Result<String, WorktreeError> {
        let environment = self.environment.as_deref();
        let committed = run_git_in_environment(
            &self.path,
            &["rev-list", "--count", &format!("{}..HEAD", self.base)],
            environment,
        )?
        .parse::<u32>()
        .map_err(|error| WorktreeError::new(format!("invalid Git revision count: {error}")))?;
        let reference = if committed > 0 {
            format!("{}..HEAD", self.base)
        } else {
            self.base.clone()
        };
        let stat =
            run_git_in_environment(&self.path, &["diff", "--stat", &reference], environment)?;
        let full = run_git_in_environment(&self.path, &["diff", &reference], environment)?;
        let untracked = run_git_in_environment(
            &self.path,
            &["ls-files", "--others", "--exclude-standard"],
            environment,
        )?;
        Ok(format!(
            "=== Stat ===\n{stat}\n\n=== Full diff ===\n{full}\n\n=== Untracked files ===\n{untracked}"
        ))
    }

    /// Whether the checkout contains uncommitted files or commits not yet
    /// reachable from the authoritative checkout.
    pub fn has_changes(&self) -> Result<bool, WorktreeError> {
        let environment = self.environment.as_deref();
        Ok(
            worktree_has_uncommitted_changes_in_environment(&self.path, environment)?
                || branch_ahead_of_head_in_environment(&self.repo_root, &self.branch, environment)?
                    > 0,
        )
    }

    /// Release the lifecycle lock after the subagent has stopped.
    pub fn unlock(&self) -> Result<(), WorktreeError> {
        let environment = self.environment.as_deref();
        let wt_path = self
            .path
            .to_str()
            .ok_or_else(|| WorktreeError::new("worktree path is not valid UTF-8"))?;
        let output = git_output_in_environment(
            &self.repo_root,
            &["worktree", "unlock", wt_path],
            environment,
        )?;
        if output.status.success() {
            return Ok(());
        }
        let diagnostic = bounded_output(&output, 2_000);
        if diagnostic.contains("not locked") {
            Ok(())
        } else {
            Err(WorktreeError::new(diagnostic))
        }
    }
}

// ── Fork worktree integration (M8) ────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorktreeIntegrationStatus {
    Merged,
    NoChanges,
    AlreadyIntegrated,
}

impl WorktreeIntegrationStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Merged => "merged",
            Self::NoChanges => "no_changes",
            Self::AlreadyIntegrated => "already_integrated",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeIntegrationOutcome {
    pub status: WorktreeIntegrationStatus,
    pub branch: String,
    pub path: Option<PathBuf>,
    pub changed_files: Vec<String>,
    pub merge_commit: Option<String>,
    pub cleanup_warning: Option<String>,
}

impl WorktreeIntegrationOutcome {
    pub fn summary(&self) -> String {
        let commit = self
            .merge_commit
            .as_deref()
            .map(|value| format!(" commit={value}"))
            .unwrap_or_default();
        format!(
            "worktree integration={} branch={} files={}{}",
            self.status.as_str(),
            self.branch,
            self.changed_files.len(),
            commit
        )
    }
}

fn integrate_existing_worktree_in_environment(
    repo_root: &Path,
    branch: String,
    path: PathBuf,
    description: &str,
    trailer: &str,
    environment: Option<&ProjectExecutionEnvironment>,
) -> Result<WorktreeIntegrationOutcome, WorktreeError> {
    let preserve_error = |message: String| {
        let _ = unlock_worktree_in_environment(repo_root, &path, environment);
        WorktreeError::new(format!(
            "{message}; isolated work preserved at {} on branch {branch}",
            path.display()
        ))
    };

    run_git_in_environment(&path, &["add", "-A"], environment)
        .map_err(|error| preserve_error(format!("failed to stage writer changes: {error}")))?;
    let merge_base =
        run_git_in_environment(repo_root, &["merge-base", "HEAD", &branch], environment)
            .map_err(|error| preserve_error(format!("failed to resolve merge base: {error}")))?;
    let changed_files = git_nul_paths_in_environment(
        &path,
        &["diff", "--cached", "--name-only", "-z", &merge_base],
        environment,
    )
    .map_err(|error| preserve_error(format!("failed to inspect writer changes: {error}")))?;

    let staged_against_head =
        git_output_in_environment(&path, &["diff", "--cached", "--quiet", "HEAD"], environment)
            .map_err(|error| {
                preserve_error(format!("failed to inspect staged changes: {error}"))
            })?;
    match staged_against_head.status.code() {
        Some(0) => {}
        Some(1) => commit_writer_changes_in_environment(&path, description, trailer, environment)
            .map_err(|error| {
            preserve_error(format!("failed to commit writer changes: {error}"))
        })?,
        _ => {
            return Err(preserve_error(format!(
                "failed to compare staged writer changes: {}",
                bounded_output(&staged_against_head, 2_000)
            )));
        }
    }

    if changed_files.is_empty() {
        let cleanup_warning =
            cleanup_managed_worktree_in_environment(repo_root, &path, &branch, environment).err();
        return Ok(WorktreeIntegrationOutcome {
            status: WorktreeIntegrationStatus::NoChanges,
            branch,
            path: Some(path),
            changed_files,
            merge_commit: None,
            cleanup_warning,
        });
    }

    let ancestor = git_output_in_environment(
        repo_root,
        &["merge-base", "--is-ancestor", &branch, "HEAD"],
        environment,
    )
    .map_err(|error| preserve_error(format!("failed to inspect ancestry: {error}")))?;
    match ancestor.status.code() {
        Some(0) => {
            let commit =
                run_git_in_environment(repo_root, &["rev-parse", "HEAD"], environment).ok();
            let cleanup_warning =
                cleanup_managed_worktree_in_environment(repo_root, &path, &branch, environment)
                    .err();
            return Ok(WorktreeIntegrationOutcome {
                status: WorktreeIntegrationStatus::AlreadyIntegrated,
                branch,
                path: Some(path),
                changed_files,
                merge_commit: commit,
                cleanup_warning,
            });
        }
        Some(1) => {}
        _ => {
            return Err(preserve_error(format!(
                "failed to inspect integration ancestry: {}",
                bounded_output(&ancestor, 2_000)
            )));
        }
    }

    reject_active_git_operation_in_environment(repo_root, environment).map_err(preserve_error)?;
    let staged = git_nul_paths_in_environment(
        repo_root,
        &["diff", "--cached", "--name-only", "-z"],
        environment,
    )
    .map_err(|error| preserve_error(format!("failed to inspect staged changes: {error}")))?;
    if !staged.is_empty() {
        return Err(preserve_error(format!(
            "local checkout index is not clean; refusing to include user-staged files in an EKO merge commit: {}",
            staged.join(", ")
        )));
    }
    let dirty = main_dirty_paths_in_environment(repo_root, environment)
        .map_err(|error| preserve_error(format!("failed to inspect local changes: {error}")))?;
    let dirty_overlap: Vec<String> = changed_files
        .iter()
        .filter(|path| dirty.contains(path.as_str()))
        .cloned()
        .collect();
    if !dirty_overlap.is_empty() {
        return Err(preserve_error(format!(
            "local checkout has uncommitted changes in writer-owned paths: {}",
            dirty_overlap.join(", ")
        )));
    }

    let preflight = git_output_in_environment(
        repo_root,
        &[
            "merge-tree",
            "--write-tree",
            "--name-only",
            "--messages",
            "HEAD",
            &branch,
        ],
        environment,
    )
    .map_err(|error| preserve_error(format!("failed to start merge preflight: {error}")))?;
    match preflight.status.code() {
        Some(0) => {}
        Some(1) => {
            return Err(preserve_error(format!(
                "worktree merge conflict: {}",
                bounded_output(&preflight, 4_000)
            )));
        }
        _ => {
            return Err(preserve_error(format!(
                "worktree merge preflight failed: {}",
                bounded_output(&preflight, 4_000)
            )));
        }
    }

    let message = format!("Merge EKO task {description}\n\n{trailer}");
    let merge = git_output_in_environment(
        repo_root,
        &[
            "-c",
            "commit.gpgsign=false",
            "-c",
            "user.name=EKO TaskRuntime",
            "-c",
            "user.email=eko@local",
            "merge",
            "--no-ff",
            "--no-edit",
            "-m",
            &message,
            &branch,
        ],
        environment,
    )
    .map_err(|error| preserve_error(format!("failed to start worktree merge: {error}")))?;
    if !merge.status.success() {
        let diagnostic = bounded_output(&merge, 4_000);
        let abort_error = abort_own_merge_in_environment(repo_root, environment).err();
        let abort_suffix = abort_error
            .map(|error| format!("; merge abort also failed: {error}"))
            .unwrap_or_default();
        return Err(preserve_error(format!(
            "worktree merge failed: {diagnostic}{abort_suffix}"
        )));
    }

    let merge_commit = run_git_in_environment(repo_root, &["rev-parse", "HEAD"], environment);
    let mut cleanup_warning =
        cleanup_managed_worktree_in_environment(repo_root, &path, &branch, environment).err();
    let merge_commit = match merge_commit {
        Ok(commit) => Some(commit),
        Err(error) => {
            let warning = format!("merge succeeded but commit id lookup failed: {error}");
            cleanup_warning = Some(match cleanup_warning {
                Some(cleanup) => format!("{warning}; {cleanup}"),
                None => warning,
            });
            None
        }
    };
    Ok(WorktreeIntegrationOutcome {
        status: WorktreeIntegrationStatus::Merged,
        branch,
        path: Some(path),
        changed_files,
        merge_commit,
        cleanup_warning,
    })
}

fn commit_writer_changes_in_environment(
    worktree: &Path,
    task_id: &str,
    trailer: &str,
    environment: Option<&ProjectExecutionEnvironment>,
) -> Result<(), WorktreeError> {
    let message = format!("EKO task {task_id}\n\n{trailer}");
    run_git_in_environment(
        worktree,
        &[
            "-c",
            "commit.gpgsign=false",
            "-c",
            "user.name=EKO TaskRuntime",
            "-c",
            "user.email=eko@local",
            "commit",
            "-m",
            &message,
        ],
        environment,
    )
    .map(|_| ())
}

// Git路径、GUI显式merge和角色isolation共用的原有相对路径校验；
// 不表达工作节点、依赖、执行者或调度权限。
fn normalize_managed_relative_path(p: &str) -> Option<String> {
    let trimmed = p.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('/')
        || trimmed.ends_with('/')
        || trimmed.ends_with('\\')
        || trimmed
            .chars()
            .any(|ch| matches!(ch, '*' | '?' | '[' | ']' | '{' | '}'))
    {
        return None;
    }
    let mut prefix = trimmed.chars();
    if prefix.next().is_some_and(|ch| ch.is_ascii_alphabetic()) && prefix.next() == Some(':') {
        return None;
    }

    let slashed: String = trimmed
        .chars()
        .map(|ch| if ch == '\\' { '/' } else { ch })
        .collect();
    let mut segments = Vec::new();
    for segment in slashed.split('/') {
        match segment {
            "" | "." => {}
            ".." => return None,
            value => segments.push(value),
        }
    }
    if segments.is_empty() {
        None
    } else {
        Some(segments.join("/"))
    }
}

fn git_nul_paths_in_environment(
    repo: &Path,
    args: &[&str],
    environment: Option<&ProjectExecutionEnvironment>,
) -> Result<Vec<String>, WorktreeError> {
    let output = git_output_in_environment(repo, args, environment)?;
    if !output.status.success() {
        return Err(output_error(args, &output));
    }
    let text = String::from_utf8(output.stdout)
        .map_err(|_| WorktreeError::new("git returned a non-UTF-8 path"))?;
    let mut paths = Vec::new();
    for raw in text.split('\0').filter(|value| !value.is_empty()) {
        let normalized = normalize_managed_relative_path(raw)
            .ok_or_else(|| WorktreeError::new(format!("git returned unsafe path: {raw}")))?;
        if !paths.contains(&normalized) {
            paths.push(normalized);
        }
    }
    paths.sort();
    Ok(paths)
}

fn main_dirty_paths_in_environment(
    repo_root: &Path,
    environment: Option<&ProjectExecutionEnvironment>,
) -> Result<std::collections::BTreeSet<String>, WorktreeError> {
    let mut dirty = std::collections::BTreeSet::new();
    for args in [
        vec!["diff", "--name-only", "-z"],
        vec!["ls-files", "--others", "--exclude-standard", "-z"],
    ] {
        dirty.extend(git_nul_paths_in_environment(repo_root, &args, environment)?);
    }
    Ok(dirty)
}

#[cfg(test)]
fn find_worktree_path_in_environment(
    repo_root: &Path,
    branch: &str,
    environment: Option<&ProjectExecutionEnvironment>,
) -> Result<Option<PathBuf>, WorktreeError> {
    Ok(
        find_worktree_info_in_environment(repo_root, branch, environment)?
            .map(|worktree| PathBuf::from(worktree.path)),
    )
}

fn find_worktree_info_in_environment(
    repo_root: &Path,
    branch: &str,
    environment: Option<&ProjectExecutionEnvironment>,
) -> Result<Option<WorktreeInfo>, WorktreeError> {
    let output =
        run_git_in_environment(repo_root, &["worktree", "list", "--porcelain"], environment)?;
    Ok(
        parse_worktree_list_in_environment(&output, repo_root, environment)
            .into_iter()
            .find(|worktree| worktree.branch == branch),
    )
}

fn branch_exists_in_environment(
    repo_root: &Path,
    branch: &str,
    environment: Option<&ProjectExecutionEnvironment>,
) -> Result<bool, WorktreeError> {
    let reference = format!("refs/heads/{branch}");
    let output = git_output_in_environment(
        repo_root,
        &["show-ref", "--verify", "--quiet", &reference],
        environment,
    )?;
    match output.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(output_error(
            &["show-ref", "--verify", "--quiet", &reference],
            &output,
        )),
    }
}

fn lock_worktree_in_environment(
    repo_root: &Path,
    path: &Path,
    label: &str,
    environment: Option<&ProjectExecutionEnvironment>,
) -> Result<(), WorktreeError> {
    let path = path
        .to_str()
        .ok_or_else(|| WorktreeError::new("worktree path is not valid UTF-8"))?;
    run_git_in_environment(
        repo_root,
        &[
            "worktree",
            "lock",
            path,
            "--reason",
            &format!("fork subagent logical task {label} in progress"),
        ],
        environment,
    )
    .map(|_| ())
}

fn find_integration_commit_in_environment(
    repo_root: &Path,
    trailer: &str,
    environment: Option<&ProjectExecutionEnvironment>,
) -> Result<Option<String>, WorktreeError> {
    let output = run_git_in_environment(
        repo_root,
        &[
            "log",
            "HEAD",
            "--format=%H",
            "--fixed-strings",
            "--grep",
            trailer,
            "-n",
            "1",
        ],
        environment,
    )?;
    let commit = output.trim();
    Ok((!commit.is_empty()).then(|| commit.to_string()))
}

fn reject_active_git_operation_in_environment(
    repo_root: &Path,
    environment: Option<&ProjectExecutionEnvironment>,
) -> Result<(), String> {
    for marker in [
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "rebase-merge",
        "rebase-apply",
    ] {
        let marker_path =
            run_git_in_environment(repo_root, &["rev-parse", "--git-path", marker], environment)
                .map_err(|error| format!("failed to inspect Git operation state: {error}"))?;
        let path = PathBuf::from(marker_path);
        let path = if path.is_absolute() {
            path
        } else {
            repo_root.join(path)
        };
        if target_exists(&path, environment).map_err(|error| error.to_string())? {
            return Err(format!(
                "repository already has an active Git operation ({marker}); integration refused"
            ));
        }
    }
    Ok(())
}

fn abort_own_merge_in_environment(
    repo_root: &Path,
    environment: Option<&ProjectExecutionEnvironment>,
) -> Result<(), WorktreeError> {
    let marker = run_git_in_environment(
        repo_root,
        &["rev-parse", "--git-path", "MERGE_HEAD"],
        environment,
    )?;
    let marker = PathBuf::from(marker);
    let marker = if marker.is_absolute() {
        marker
    } else {
        repo_root.join(marker)
    };
    if target_exists(&marker, environment)? {
        run_git_in_environment(repo_root, &["merge", "--abort"], environment).map(|_| ())
    } else {
        Ok(())
    }
}

fn unlock_worktree_in_environment(
    repo_root: &Path,
    path: &Path,
    environment: Option<&ProjectExecutionEnvironment>,
) -> Result<(), WorktreeError> {
    let path = path
        .to_str()
        .ok_or_else(|| WorktreeError::new("worktree path is not valid UTF-8"))?;
    let output = git_output_in_environment(repo_root, &["worktree", "unlock", path], environment)?;
    if output.status.success() || bounded_output(&output, 2_000).contains("not locked") {
        Ok(())
    } else {
        Err(output_error(&["worktree", "unlock", path], &output))
    }
}

fn cleanup_managed_worktree_in_environment(
    repo_root: &Path,
    path: &Path,
    branch: &str,
    environment: Option<&ProjectExecutionEnvironment>,
) -> Result<(), String> {
    let path_text = path
        .to_str()
        .ok_or_else(|| "worktree path is not valid UTF-8".to_string())?;
    let _ = unlock_worktree_in_environment(repo_root, path, environment);
    run_git_in_environment(repo_root, &["worktree", "remove", path_text], environment)
        .map_err(|error| error.to_string())?;
    let ahead = branch_ahead_of_head_in_environment(repo_root, branch, environment)
        .map_err(|error| error.to_string())?;
    if ahead > 0 {
        return Err(format!(
            "worktree removed but branch {branch} retained because it has {ahead} unique commit(s)"
        ));
    }
    run_git_in_environment(repo_root, &["branch", "-D", branch], environment)
        .map_err(|error| error.to_string())?;
    run_git_in_environment(repo_root, &["worktree", "prune"], environment)
        .map(|_| ())
        .map_err(|error| error.to_string())
}

// ── Unattended worktree management (Phase D) ──────────────────────────

/// Information about an unattended worktree, including its associated run.
#[derive(Debug, Clone)]
pub struct UnattendedWorktreeInfo {
    pub run_id: String,
    pub branch: String,
    pub path: Option<PathBuf>,
    pub head: String,
    pub status: String,
    pub active: bool,
    pub locked: bool,
    pub lock_reason: Option<String>,
    pub uncommitted_changes: bool,
    pub ahead_commits: u32,
    pub has_changes: bool,
    pub orphan_branch: bool,
}

#[derive(Debug, Clone, Default)]
pub struct UnattendedCleanupResult {
    pub removed: Vec<String>,
    pub unlocked: Vec<String>,
    pub kept: Vec<String>,
    pub errors: Vec<String>,
}

fn list_prefixed_branches_in_environment(
    repo_root: &Path,
    prefix: &str,
    environment: Option<&ProjectExecutionEnvironment>,
) -> Result<Vec<(String, String)>, WorktreeError> {
    let pattern = format!("refs/heads/{prefix}*");
    let output = run_git_in_environment(
        repo_root,
        &[
            "for-each-ref",
            "--format=%(refname:short)%00%(objectname)",
            &pattern,
        ],
        environment,
    )?;
    let mut branches = Vec::new();
    for line in output.lines().filter(|line| !line.trim().is_empty()) {
        let Some((branch, head)) = line.split_once('\0') else {
            return Err(WorktreeError::new(format!(
                "git returned malformed branch metadata: {line}"
            )));
        };
        branches.push((branch.to_string(), head.to_string()));
    }
    branches.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(branches)
}

fn worktree_has_uncommitted_changes_in_environment(
    path: &Path,
    environment: Option<&ProjectExecutionEnvironment>,
) -> Result<bool, WorktreeError> {
    let status = run_git_in_environment(
        path,
        &["status", "--porcelain=v1", "--untracked-files=all"],
        environment,
    )?;
    Ok(!status.trim().is_empty())
}

fn branch_ahead_of_head_in_environment(
    repo_root: &Path,
    branch: &str,
    environment: Option<&ProjectExecutionEnvironment>,
) -> Result<u32, WorktreeError> {
    let count = run_git_in_environment(
        repo_root,
        &["rev-list", "--count", &format!("HEAD..{branch}")],
        environment,
    )?;
    count.trim().parse::<u32>().map_err(|error| {
        WorktreeError::new(format!(
            "git returned invalid commit count for {branch}: {error}"
        ))
    })
}

/// List every legacy `eko-unattended-*` branch, including orphan branches
/// whose worktree directory is already gone. A branch is considered to hold
/// work when its checkout is dirty or it contains commits not reachable from
/// the authoritative checkout's current `HEAD`.
pub(crate) fn list_unattended_worktrees_in_environment(
    repo_root: &Path,
    store: Option<&crate::tasks::task_runtime::TaskRuntimeStore>,
    environment: Option<&ProjectExecutionEnvironment>,
) -> Result<Vec<UnattendedWorktreeInfo>, WorktreeError> {
    let output =
        run_git_in_environment(repo_root, &["worktree", "list", "--porcelain"], environment)?;
    let worktrees = parse_worktree_list_in_environment(&output, repo_root, environment)
        .into_iter()
        .map(|worktree| (worktree.branch.clone(), worktree))
        .collect::<HashMap<_, _>>();
    let mut unattended = Vec::new();
    for (branch, full_head) in
        list_prefixed_branches_in_environment(repo_root, BRANCH_PREFIX, environment)?
    {
        let run_id = branch
            .strip_prefix(BRANCH_PREFIX)
            .unwrap_or(branch.as_str())
            .to_string();
        let worktree = worktrees.get(&branch);
        let path = worktree.map(|item| PathBuf::from(&item.path));
        let uncommitted_changes = match path.as_deref() {
            Some(path) => worktree_has_uncommitted_changes_in_environment(path, environment)?,
            None => false,
        };
        let ahead_commits = branch_ahead_of_head_in_environment(repo_root, &branch, environment)?;
        let status = store
            .and_then(|store| store.get_run(&run_id).ok().flatten())
            .map(|run| run.status.as_str().to_string())
            .unwrap_or_else(|| "unknown".to_string());
        let active = store.is_some_and(|store| store.is_run_active(&run_id));
        unattended.push(UnattendedWorktreeInfo {
            run_id,
            branch,
            path: path.clone(),
            head: full_head.chars().take(12).collect(),
            status,
            active,
            locked: worktree.is_some_and(|item| item.locked),
            lock_reason: worktree.and_then(|item| item.lock_reason.clone()),
            uncommitted_changes,
            ahead_commits,
            has_changes: uncommitted_changes || ahead_commits > 0,
            orphan_branch: path.is_none(),
        });
    }
    Ok(unattended)
}

fn unattended_worktree(
    repo_root: &Path,
    run_id: &str,
    store: Option<&crate::tasks::task_runtime::TaskRuntimeStore>,
    environment: Option<&ProjectExecutionEnvironment>,
) -> Result<UnattendedWorktreeInfo, WorktreeError> {
    list_unattended_worktrees_in_environment(repo_root, store, environment)?
        .into_iter()
        .find(|worktree| worktree.run_id == run_id)
        .ok_or_else(|| {
            WorktreeError::new(format!("Unattended worktree for run {run_id} not found"))
        })
}

/// Merge a retained legacy unattended worktree through the same safe
/// 原GUI显式Git集成边界；不调度节点或审核任务。
pub(crate) fn merge_unattended_worktree_in_environment(
    repo_root: &Path,
    run_id: &str,
    store: Option<&crate::tasks::task_runtime::TaskRuntimeStore>,
    environment: Option<&ProjectExecutionEnvironment>,
) -> Result<WorktreeIntegrationOutcome, WorktreeError> {
    let worktree = unattended_worktree(repo_root, run_id, store, environment)?;
    if worktree.active {
        return Err(WorktreeError::new(format!(
            "run {run_id} is still active; refusing to integrate its worktree"
        )));
    }
    let trailer = format!("EKO-Unattended-Run: {run_id}");
    if let Some(commit) = find_integration_commit_in_environment(repo_root, &trailer, environment)?
    {
        let cleanup_warning = worktree.path.as_deref().and_then(|path| {
            cleanup_managed_worktree_in_environment(repo_root, path, &worktree.branch, environment)
                .err()
        });
        return Ok(WorktreeIntegrationOutcome {
            status: WorktreeIntegrationStatus::AlreadyIntegrated,
            branch: worktree.branch,
            path: worktree.path,
            changed_files: Vec::new(),
            merge_commit: Some(commit),
            cleanup_warning,
        });
    }
    let path = match worktree.path {
        Some(path) => path,
        None => {
            let path = default_worktree_path(repo_root, &worktree.branch)?;
            validate_worktree_target_in_environment(repo_root, &path, environment)?;
            let path_text = path
                .to_str()
                .ok_or_else(|| WorktreeError::new("worktree path is not valid UTF-8"))?;
            run_git_in_environment(
                repo_root,
                &["worktree", "add", path_text, &worktree.branch],
                environment,
            )?;
            path
        }
    };
    integrate_existing_worktree_in_environment(
        repo_root,
        worktree.branch,
        path,
        &format!("unattended run {run_id}"),
        &trailer,
        environment,
    )
}

fn remove_unattended_worktree_in_environment(
    repo_root: &Path,
    worktree: &UnattendedWorktreeInfo,
    environment: Option<&ProjectExecutionEnvironment>,
) -> Result<(), WorktreeError> {
    if let Some(path) = worktree.path.as_deref() {
        unlock_worktree_in_environment(repo_root, path, environment)?;
        let path = path
            .to_str()
            .ok_or_else(|| WorktreeError::new("worktree path is not valid UTF-8"))?;
        run_git_in_environment(
            repo_root,
            &["worktree", "remove", "--force", path],
            environment,
        )?;
    }
    run_git_in_environment(repo_root, &["branch", "-D", &worktree.branch], environment)?;
    run_git_in_environment(repo_root, &["worktree", "prune"], environment)?;
    Ok(())
}

/// Discard an unattended worktree and its branch after an explicit user
/// decision. Active runs are never removed.
pub(crate) fn discard_unattended_worktree_in_environment(
    repo_root: &Path,
    run_id: &str,
    store: Option<&crate::tasks::task_runtime::TaskRuntimeStore>,
    environment: Option<&ProjectExecutionEnvironment>,
) -> Result<(), WorktreeError> {
    let worktree = unattended_worktree(repo_root, run_id, store, environment)?;
    if worktree.active {
        return Err(WorktreeError::new(format!(
            "run {run_id} is still active; refusing to discard its worktree"
        )));
    }
    remove_unattended_worktree_in_environment(repo_root, &worktree, environment)
}

/// Unlock all inactive legacy worktrees and remove only those that provably
/// contain no uncommitted files and no commits ahead of the authoritative
/// checkout. Changed worktrees remain available for review.
pub(crate) fn cleanup_unattended_worktrees_in_environment(
    repo_root: &Path,
    store: Option<&crate::tasks::task_runtime::TaskRuntimeStore>,
    environment: Option<&ProjectExecutionEnvironment>,
) -> Result<UnattendedCleanupResult, WorktreeError> {
    let worktrees = list_unattended_worktrees_in_environment(repo_root, store, environment)?;
    let mut result = UnattendedCleanupResult::default();
    for worktree in worktrees {
        if worktree.active {
            result.kept.push(worktree.run_id);
            continue;
        }
        if worktree.locked
            && let Some(path) = worktree.path.as_deref()
        {
            match unlock_worktree_in_environment(repo_root, path, environment) {
                Ok(()) => result.unlocked.push(worktree.run_id.clone()),
                Err(error) => {
                    result.errors.push(format!(
                        "{}: failed to unlock worktree: {error}",
                        worktree.run_id
                    ));
                    result.kept.push(worktree.run_id);
                    continue;
                }
            }
        }
        if worktree.has_changes {
            result.kept.push(worktree.run_id);
            continue;
        }
        match remove_unattended_worktree_in_environment(repo_root, &worktree, environment) {
            Ok(()) => result.removed.push(worktree.run_id),
            Err(error) => result
                .errors
                .push(format!("{}: cleanup failed: {error}", worktree.run_id)),
        }
    }
    Ok(result)
}

// ── Fork-subagent worktree factory (Sprint 8) ────────────────────────────

/// EKO's application-layer git isolation policy. Acquires one git worktree per explicit role identity
/// (via [`RunWorktree::acquire_fork`]) and reuses it across retries. Finalize
/// removes provably clean worktrees immediately and retains changed worktrees
/// for the original role result and a later explicit Git decision.
///
/// Used by [`EkoIsolationProvider`]; the framework does not know about git.
#[derive(Debug, Clone)]
pub struct EkoWorktreeFactory {
    environment: Option<Arc<ProjectExecutionEnvironment>>,
    /// Repository root the worktrees branch from. Resolved by the application
    /// (e.g. `git_repo_root_in_environment(cwd, environment)`); `None` makes `create` fail fast.
    pub repo_root: PathBuf,
}

impl EkoWorktreeFactory {
    fn isolate(
        &self,
        label: &str,
    ) -> Result<echo_agent::subagent::IsolationHandle, echo_agent::subagent::IsolationError> {
        // Build the worktree via the shared RunWorktree lifecycle. `acquire_fork`
        // runs blocking git subprocesses; Fork dispatch is already inside a
        // `tokio::spawn`, but the git ops themselves are short and synchronous
        // — acceptable. (If they ever block the runtime, wrap in
        // spawn_blocking inside the factory.)
        let environment = self.environment.as_deref();
        let repo_root = git_repo_root_in_environment(&self.repo_root, environment)
            .map_err(|error| echo_agent::subagent::IsolationError::new(error.message))?;
        let wt =
            RunWorktree::acquire_fork_in_environment(label, &repo_root, self.environment.clone())
                .map_err(|error| echo_agent::subagent::IsolationError::new(error.message))?;
        let resources = self.environment.clone();
        let path = wt.path.clone();
        let evidence_subject = path.to_string_lossy().to_string();
        tracing::info!(
            subagent_label = label,
            worktree = %path.display(),
            branch = %wt.branch,
            "Acquired Fork-subagent worktree"
        );
        // `finalize` owns `wt`: clean checkouts are disposable and removed
        // immediately; changed checkouts are summarized, unlocked, and retained
        // for retry or review/integration.
        Ok(echo_agent::subagent::IsolationHandle {
            path,
            observed: echo_agent::subagent::ObservedIsolation::new("worktree"),
            finalize: Box::new(move || {
                let environment = resources.as_deref();
                let has_changes = match wt.has_changes() {
                    Ok(has_changes) => has_changes,
                    Err(error) => {
                        let _ = wt.unlock();
                        return Err(echo_agent::subagent::IsolationError::new(error.message));
                    }
                };
                if !has_changes {
                    cleanup_managed_worktree_in_environment(
                        &wt.repo_root,
                        &wt.path,
                        &wt.branch,
                        environment,
                    )
                    .map_err(echo_agent::subagent::IsolationError::new)?;
                    tracing::info!(
                        worktree = %wt.path.display(),
                        branch = %wt.branch,
                        "Removed clean Fork-subagent worktree"
                    );
                    return Ok(echo_agent::subagent::IsolationOutcome {
                        summary: "(no worktree changes; clean checkout removed)".to_string(),
                        artifacts: Vec::new(),
                        evidence: vec![echo_agent::subagent::SubagentEvidence {
                            kind: "worktree".to_string(),
                            subject: evidence_subject,
                            outcome: Some("clean".to_string()),
                            details: String::new(),
                            source: echo_agent::subagent::SubagentEvidenceSource::Observed,
                            attributes: serde_json::Value::Null,
                        }],
                    });
                }
                // 仅原Git/isolation owner观察真实变化文件；模型声明的hash和
                // available不能成为证据。指纹读取沿该目标原FileSystem。
                let artifacts = observed_worktree_artifacts(&wt);
                let summary = wt.diff_summary();
                let unlock = wt.unlock();
                match (summary, artifacts, unlock) {
                    (Ok(summary), Ok(artifacts), Ok(())) => {
                        Ok(echo_agent::subagent::IsolationOutcome {
                            summary: summary.clone(),
                            artifacts,
                            evidence: vec![echo_agent::subagent::SubagentEvidence {
                                kind: "worktree".to_string(),
                                subject: evidence_subject,
                                outcome: Some("changed".to_string()),
                                details: summary,
                                source: echo_agent::subagent::SubagentEvidenceSource::Observed,
                                attributes: serde_json::Value::Null,
                            }],
                        })
                    }
                    (Err(error), _, _) | (_, Err(error), _) | (_, _, Err(error)) => {
                        Err(echo_agent::subagent::IsolationError::new(error.message))
                    }
                }
            }),
        })
    }
}

impl EkoWorktreeFactory {
    /// Construct a factory bound to the given repo root. The caller resolves
    /// the root (typically `git_repo_root_in_environment(cwd, environment)`); pass `None` up-front by not
    /// constructing a factory at all if isolation is unavailable.
    pub fn new(repo_root: PathBuf) -> Self {
        Self {
            repo_root,
            environment: None,
        }
    }
}

pub fn run_git(repo: &Path, args: &[&str]) -> Result<String, WorktreeError> {
    run_git_in_environment(repo, args, None)
}

pub fn git_repo_root(start: &Path) -> Result<PathBuf, WorktreeError> {
    git_repo_root_in_environment(start, None)
}

pub fn validate_branch_name(repo: &Path, branch: &str) -> Result<(), WorktreeError> {
    validate_branch_name_in_environment(repo, branch, None)
}

pub fn validate_worktree_target(repo_root: &Path, target: &Path) -> Result<(), WorktreeError> {
    validate_worktree_target_in_environment(repo_root, target, None)
}

pub fn parse_worktree_list(output: &str, repo_root: &Path) -> Vec<WorktreeInfo> {
    parse_worktree_list_in_environment(output, repo_root, None)
}

#[cfg(test)]
fn merge_fixture_role_checkout(
    repo_root: &Path,
    label: &str,
    description: &str,
    operation_id: &str,
) -> Result<WorktreeIntegrationOutcome, WorktreeError> {
    let branch = fork_branch_name(label);
    let trailer = format!("EKO-Manual-Operation-Id: {operation_id}");
    if let Some(commit) = find_integration_commit_in_environment(repo_root, &trailer, None)? {
        return Ok(WorktreeIntegrationOutcome {
            status: WorktreeIntegrationStatus::AlreadyIntegrated,
            branch,
            path: None,
            changed_files: Vec::new(),
            merge_commit: Some(commit),
            cleanup_warning: None,
        });
    }
    let path = find_worktree_path_in_environment(repo_root, &branch, None)?;
    if path.is_none() && !branch_exists_in_environment(repo_root, &branch, None)? {
        return Ok(WorktreeIntegrationOutcome {
            status: WorktreeIntegrationStatus::NoChanges,
            branch,
            path: None,
            changed_files: Vec::new(),
            merge_commit: None,
            cleanup_warning: None,
        });
    }
    let path = match path {
        Some(path) => path,
        None => {
            let path = default_worktree_path(repo_root, &branch)?;
            validate_worktree_target_in_environment(repo_root, &path, None)?;
            let text = path
                .to_str()
                .ok_or_else(|| WorktreeError::new("fixture worktree path is not UTF-8"))?;
            run_git(repo_root, &["worktree", "add", text, &branch])?;
            path
        }
    };
    integrate_existing_worktree_in_environment(repo_root, branch, path, description, &trailer, None)
}

#[cfg(test)]
fn find_worktree_path(repo_root: &Path, branch: &str) -> Result<Option<PathBuf>, WorktreeError> {
    find_worktree_path_in_environment(repo_root, branch, None)
}

#[cfg(test)]
fn find_worktree_info(
    repo_root: &Path,
    branch: &str,
) -> Result<Option<WorktreeInfo>, WorktreeError> {
    find_worktree_info_in_environment(repo_root, branch, None)
}

#[cfg(test)]
fn branch_exists(repo_root: &Path, branch: &str) -> Result<bool, WorktreeError> {
    branch_exists_in_environment(repo_root, branch, None)
}

#[cfg(test)]
fn unlock_worktree(repo_root: &Path, path: &Path) -> Result<(), WorktreeError> {
    unlock_worktree_in_environment(repo_root, path, None)
}

#[cfg(test)]
fn cleanup_managed_worktree(repo_root: &Path, path: &Path, branch: &str) -> Result<(), String> {
    cleanup_managed_worktree_in_environment(repo_root, path, branch, None)
}

pub fn list_unattended_worktrees(
    repo_root: &Path,
    store: Option<&crate::tasks::task_runtime::TaskRuntimeStore>,
) -> Result<Vec<UnattendedWorktreeInfo>, WorktreeError> {
    let environment = store.and_then(TaskRuntimeStore::project_environment);
    list_unattended_worktrees_in_environment(repo_root, store, environment.as_ref())
}

pub fn merge_unattended_worktree(
    repo_root: &Path,
    run_id: &str,
    store: Option<&crate::tasks::task_runtime::TaskRuntimeStore>,
) -> Result<WorktreeIntegrationOutcome, WorktreeError> {
    let environment = store.and_then(TaskRuntimeStore::project_environment);
    merge_unattended_worktree_in_environment(repo_root, run_id, store, environment.as_ref())
}

pub fn discard_unattended_worktree(
    repo_root: &Path,
    run_id: &str,
    store: Option<&crate::tasks::task_runtime::TaskRuntimeStore>,
) -> Result<(), WorktreeError> {
    let environment = store.and_then(TaskRuntimeStore::project_environment);
    discard_unattended_worktree_in_environment(repo_root, run_id, store, environment.as_ref())
}

pub fn cleanup_unattended_worktrees(
    repo_root: &Path,
    store: Option<&crate::tasks::task_runtime::TaskRuntimeStore>,
) -> Result<UnattendedCleanupResult, WorktreeError> {
    let environment = store.and_then(TaskRuntimeStore::project_environment);
    cleanup_unattended_worktrees_in_environment(repo_root, store, environment.as_ref())
}

/// 对声明的项目文件做真实目标读取，缺失/删除保持无产物，路径逃逸拒绝。
/// 返回的SHA/长度只来自该原owner读取，不接受模型自报的指纹。
pub(crate) fn observe_project_artifact(
    root: &Path,
    path: &Path,
    kind: &str,
    execution_id: Option<&str>,
    environment: Option<&ProjectExecutionEnvironment>,
) -> Result<Option<echo_agent::subagent::SubagentArtifact>, WorktreeError> {
    let metadata = match environment {
        Some(environment) => environment
            .files
            .symlink_metadata(path)
            .map(|value| value.is_file())
            .map_err(|error| WorktreeError::new(error.to_string())),
        None => std::fs::symlink_metadata(path)
            .map(|value| value.is_file())
            .map_err(WorktreeError::from),
    };
    let regular = match metadata {
        Ok(regular) => regular,
        Err(_) => return Ok(None),
    };
    if !regular {
        return Ok(None);
    }
    let canonical_root = canonicalize_target(root, environment)?;
    let canonical_path = canonicalize_target(path, environment)?;
    if !canonical_path.starts_with(&canonical_root) {
        return Err(WorktreeError::new(
            "project artifact escapes its captured original root",
        ));
    }
    let (sha256, bytes) = match environment {
        Some(environment) => {
            let mut reader = environment
                .files
                .open_read(&canonical_path)
                .map_err(|error| WorktreeError::new(error.to_string()))?;
            artifact_fingerprint(reader.as_mut()).map_err(WorktreeError::from)?
        }
        None => artifact_fingerprint(&mut std::fs::File::open(&canonical_path)?)
            .map_err(WorktreeError::from)?,
    };
    Ok(Some(echo_agent::subagent::SubagentArtifact {
        path: canonical_path.to_string_lossy().into_owned(),
        kind: kind.to_owned(),
        bytes: Some(bytes),
        sha256: Some(sha256),
        producer_execution_id: execution_id.map(str::to_owned),
        available: true,
    }))
}

fn observed_worktree_artifacts(
    wt: &RunWorktree,
) -> Result<Vec<echo_agent::subagent::SubagentArtifact>, WorktreeError> {
    let environment = wt.environment.as_deref();
    let mut changed = git_nul_paths_in_environment(
        &wt.path,
        &["diff", "--name-only", "-z", &wt.base],
        environment,
    )?;
    changed.extend(git_nul_paths_in_environment(
        &wt.path,
        &["ls-files", "--others", "--exclude-standard", "-z"],
        environment,
    )?);
    changed.sort();
    changed.dedup();
    let mut artifacts = Vec::new();
    for relative in changed {
        if let Some(artifact) = observe_project_artifact(
            &wt.path,
            &wt.path.join(relative),
            "worktree_output",
            None,
            environment,
        )? {
            artifacts.push(artifact);
        }
    }
    Ok(artifacts)
}

// ── Data-subagent workspace factory (Sprint 10) ──────────────────────────

/// EKO's application-layer data isolation policy. Creates a per-subagent `tempfile::TempDir`
/// (disjoint working directory, NO git coupling) for Fork-dispatched
/// data/research subagents emitting generated artifacts (CSVs/parquet/charts).
///
/// Unlike `EkoWorktreeFactory` (git-coupled, diff-finalize), this gives each
/// subagent an isolated tmpdir whose lifecycle is: create → subagent writes
/// disjoint output files into it → finalize lists those files (so the
/// orchestrator/analyst can concat+synthesize). The TempDir is KEPT across
/// the run (not auto-cleaned on finalize) so a downstream analyst subagent can
/// read the shards; it is dropped (cleaned) only when the handle itself is
/// dropped, which happens after finalize returns.
///
/// Used by [`EkoIsolationProvider`]; the framework does not know about tmpdirs.
#[derive(Debug, Clone)]
pub struct EkoDataWorkspaceFactory {
    environment: Option<Arc<ProjectExecutionEnvironment>>,
    /// Optional parent dir under which subagent tmpdirs are created. `None`
    /// uses the OS temp dir (`std::env::temp_dir()`). Keeping workspaces under
    /// a known parent aids debugging/cleanup.
    pub base_dir: Option<PathBuf>,
}

impl EkoDataWorkspaceFactory {
    fn isolate(
        &self,
        label: &str,
    ) -> Result<echo_agent::subagent::IsolationHandle, echo_agent::subagent::IsolationError> {
        // Sanitize the label into a directory-name prefix (TempDir appends a
        // random suffix, so collisions are impossible and the prefix just aids
        // debuggability when listing /tmp).
        let safe_label: String = label
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '-'
                }
            })
            .collect();
        let prefix = format!("eko-data-{safe_label}-");

        // Create the tmpdir (under base_dir if given, else OS temp).
        let final_path = match self.environment.as_ref() {
            Some(environment) => {
                let base = match self.base_dir.as_ref() {
                    Some(base) => base.clone(),
                    None => environment.files.current_dir().map_err(|error| {
                        echo_agent::subagent::IsolationError::new(error.to_string())
                    })?,
                };
                let path = base.join(format!("{prefix}{}", uuid::Uuid::new_v4()));
                environment.files.create_dir(&path).map_err(|error| {
                    echo_agent::subagent::IsolationError::new(error.to_string())
                })?;
                path
            }
            None => {
                let dir = match &self.base_dir {
                    Some(base) => tempfile::Builder::new().prefix(&prefix).tempdir_in(base),
                    None => tempfile::Builder::new().prefix(&prefix).tempdir(),
                }
                .map_err(|error| echo_agent::subagent::IsolationError::new(error.to_string()))?;
                // Existing retained output policy: downstream collect may still
                // need these shards. Never delete another invocation's files.
                dir.keep()
            }
        };

        tracing::info!(
            subagent_label = label,
            workspace = %final_path.display(),
            "Created Fork-data-subagent workspace (tmpdir, kept for collect)"
        );

        let path_for_finalize = final_path.clone();
        let resources = self.environment.clone();
        Ok(echo_agent::subagent::IsolationHandle {
            path: final_path,
            observed: echo_agent::subagent::ObservedIsolation::new("workspace"),
            finalize: Box::new(move || {
                // List the files the subagent generated (non-recursive top-level
                // entries; data tools typically write flat outputs). The
                // orchestrator/analyst reads this to find each subagent's shards
                // for concat+synthesize.
                let mut entries: Vec<String> = if let Some(environment) = resources.as_ref() {
                    environment
                        .files
                        .read_dir(&path_for_finalize)
                        .map_err(|error| {
                            echo_agent::subagent::IsolationError::new(error.to_string())
                        })?
                        .into_iter()
                        .map(|entry| entry.file_name.to_string_lossy().to_string())
                        .collect()
                } else {
                    std::fs::read_dir(&path_for_finalize)
                        .map_err(|e| {
                            echo_agent::subagent::IsolationError::new(format!(
                                "workspace finalize read_dir failed: {e}"
                            ))
                        })?
                        .filter_map(|e| e.ok())
                        .filter_map(|e| {
                            let name = e.file_name().to_string_lossy().to_string();
                            if name.is_empty() { None } else { Some(name) }
                        })
                        .collect()
                };
                entries.sort();
                let summary = if entries.is_empty() {
                    "(no output files generated)".to_string()
                } else {
                    entries.join("\n")
                };
                let artifacts = entries
                    .into_iter()
                    .map(|entry| {
                        let path = path_for_finalize.join(entry);
                        let fingerprint = match resources.as_ref() {
                            Some(environment) => environment
                                .files
                                .metadata(&path)
                                .ok()
                                .filter(|metadata| metadata.is_file())
                                .and_then(|_| environment.files.open_read(&path).ok())
                                .and_then(|mut reader| artifact_fingerprint(reader.as_mut()).ok()),
                            None => std::fs::metadata(&path)
                                .ok()
                                .filter(|metadata| metadata.is_file())
                                .and_then(|_| std::fs::File::open(&path).ok())
                                .and_then(|mut reader| artifact_fingerprint(&mut reader).ok()),
                        };
                        echo_agent::subagent::SubagentArtifact {
                            path: path.to_string_lossy().to_string(),
                            kind: "workspace_output".to_string(),
                            bytes: fingerprint.as_ref().map(|(_, bytes)| *bytes),
                            sha256: fingerprint.as_ref().map(|(digest, _)| digest.clone()),
                            producer_execution_id: None,
                            available: fingerprint.is_some(),
                        }
                    })
                    .collect();
                Ok(echo_agent::subagent::IsolationOutcome {
                    summary,
                    artifacts,
                    evidence: Vec::new(),
                })
            }),
        })
    }
}

#[derive(Debug, Clone, Default)]
pub struct EkoIsolationProvider {
    worktree: Option<EkoWorktreeFactory>,
    workspace: EkoDataWorkspaceFactory,
}

impl EkoIsolationProvider {
    pub fn new(repo_root: Option<PathBuf>) -> Self {
        Self {
            worktree: repo_root.map(EkoWorktreeFactory::new),
            workspace: EkoDataWorkspaceFactory::new(),
        }
    }

    pub(crate) fn for_environment(
        repo_root: Option<PathBuf>,
        environment: Option<Arc<ProjectExecutionEnvironment>>,
    ) -> Self {
        let Some(environment) = environment else {
            return Self::new(repo_root);
        };
        let root = repo_root.unwrap_or_else(|| match &environment.location {
            crate::workspace::ProjectLocation::Local { path } => path.clone(),
            crate::workspace::ProjectLocation::Ssh { path, .. } => PathBuf::from(path),
        });
        Self {
            worktree: Some(EkoWorktreeFactory {
                repo_root: root,
                environment: Some(environment.clone()),
            }),
            workspace: EkoDataWorkspaceFactory {
                base_dir: None,
                environment: Some(environment),
            },
        }
    }

    fn isolate_owned(
        &self,
        request: &echo_agent::subagent::IsolationRequest,
    ) -> Result<echo_agent::subagent::IsolationHandle, echo_agent::subagent::IsolationError> {
        match request.kind.as_str() {
            "worktree" => self
                .worktree
                .as_ref()
                .ok_or_else(|| {
                    echo_agent::subagent::IsolationError::new(
                        "worktree isolation requires a git repository",
                    )
                })?
                .isolate(&request.label),
            "workspace" => self.workspace.isolate(&request.label),
            kind => Err(echo_agent::subagent::IsolationError::new(format!(
                "unsupported EKO isolation kind '{kind}'"
            ))),
        }
    }
}

impl echo_agent::subagent::IsolationProvider for EkoIsolationProvider {
    fn isolate(
        &self,
        request: &echo_agent::subagent::IsolationRequest,
    ) -> Result<echo_agent::subagent::IsolationHandle, echo_agent::subagent::IsolationError> {
        // FileSystem is synchronous and remote adapters enter the original
        // Tokio runtime. Run the existing call on a joined blocking bridge;
        // neither a transport future nor its resource guard is detached.
        let handle = std::thread::scope(|scope| scope.spawn(|| self.isolate_owned(request)).join())
            .map_err(|_| {
                echo_agent::subagent::IsolationError::new("project isolation bridge failed")
            })??;
        let echo_agent::subagent::IsolationHandle {
            path,
            observed,
            finalize,
        } = handle;
        Ok(echo_agent::subagent::IsolationHandle {
            path,
            observed,
            finalize: Box::new(move || {
                std::thread::scope(|scope| scope.spawn(finalize).join()).map_err(|_| {
                    echo_agent::subagent::IsolationError::new(
                        "project isolation finalization bridge failed",
                    )
                })?
            }),
        })
    }
}

impl EkoDataWorkspaceFactory {
    /// Construct a factory that creates subagent tmpdirs under the OS temp dir.
    pub fn new() -> Self {
        Self {
            base_dir: None,
            environment: None,
        }
    }

    /// Create subagent tmpdirs under the given base directory (for debuggable
    /// placement / consolidated cleanup).
    pub fn with_base_dir(base_dir: PathBuf) -> Self {
        Self {
            base_dir: Some(base_dir),
            environment: None,
        }
    }
}

impl Default for EkoDataWorkspaceFactory {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    // ── Pure-logic tests (no git subprocess needed) ──

    use super::*;
    use std::path::PathBuf;

    fn init_named_fixture_repo(root: &Path, contents: &str) -> Result<(), String> {
        run_git(root, &["init", "-b", "main"]).map_err(|error| error.to_string())?;
        run_git(root, &["config", "user.name", "EKO routing test"])
            .map_err(|error| error.to_string())?;
        run_git(root, &["config", "user.email", "routing@local"])
            .map_err(|error| error.to_string())?;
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
    async fn merge_abort_checks_target_marker_and_preserves_target_stat_errors()
    -> Result<(), String> {
        // 同步 Git 在阻塞池执行，原 current_thread 继续驱动真实 Local owner。
        tokio::task::spawn_blocking(|| -> std::result::Result<(), String> {
            let fixture = super::super::project_environment_tests::EnvironmentFixture::new()?;
            init_named_fixture_repo(&fixture.visible_root, "LOCAL\n")?;
            init_named_fixture_repo(&fixture.target_root, "BASE\n")?;
            run_git(&fixture.target_root, &["checkout", "-b", "conflict-side"])
                .map_err(|error| error.to_string())?;
            commit_fixture_change(&fixture.target_root, "SIDE\n")?;
            run_git(&fixture.target_root, &["checkout", "main"])
                .map_err(|error| error.to_string())?;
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
    async fn retained_legacy_merge_and_discard_use_the_same_target_environment()
    -> Result<(), String> {
        // 同步 Git 在阻塞池执行，原 current_thread 继续驱动真实 Local owner。
        tokio::task::spawn_blocking(|| -> std::result::Result<(), String> {
            let fixture = super::super::project_environment_tests::EnvironmentFixture::new()?;
            init_named_fixture_repo(&fixture.visible_root, "LOCAL\n")?;
            init_named_fixture_repo(&fixture.target_root, "TARGET\n")?;
            let local_merge =
                create_legacy_unattended_worktree(&fixture.visible_root, "local-merge-decoy")?;
            let target_merge =
                create_legacy_unattended_worktree(&fixture.target_root, "legacy-merge")?;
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
                std::fs::read(local_discard.join("retain.txt"))
                    .map_err(|error| error.to_string())?,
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
        let outcome = merge_fixture_role_checkout(
            &repo,
            label,
            "cleanup-commit-race",
            "cleanup-commit-race:1",
        )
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
        std::fs::write(wt_a.path.join("shared.txt"), "first\n")
            .map_err(|error| error.to_string())?;
        std::fs::write(wt_b.path.join("shared.txt"), "second\n")
            .map_err(|error| error.to_string())?;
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
        std::fs::write(wt.path.join("shared.txt"), "subagent\n")
            .map_err(|error| error.to_string())?;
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

        let result =
            cleanup_unattended_worktrees(&repo, None).map_err(|error| error.to_string())?;
        if !result.removed.iter().any(|run_id| run_id == "clean-run")
            || !result.removed.iter().any(|run_id| run_id == "orphan-run")
        {
            return Err(format!("unexpected cleanup result: {result:?}"));
        }
        if clean_path.exists() {
            return Err("unchanged worktree directory should be removed".to_string());
        }
        let remaining =
            list_unattended_worktrees(&repo, None).map_err(|error| error.to_string())?;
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

        let result =
            cleanup_unattended_worktrees(&repo, None).map_err(|error| error.to_string())?;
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

        let outcome = merge_unattended_worktree(&repo, "merge-run", None)
            .map_err(|error| error.to_string())?;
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
        const NAME: &str = "tasks::task_runtime::worktree::tests::eko_worktree_factory_create_fails_outside_git_repo";
        let Some(nonrepo) = std::env::var_os("EKO_WORKTREE_NONREPO_FIXTURE") else {
            let fixture = tempfile::tempdir().map_err(|error| error.to_string())?;
            let nonrepo = fixture.path().join("nonrepo");
            std::fs::create_dir(&nonrepo).map_err(|error| error.to_string())?;
            let output = std::process::Command::new(
                std::env::current_exe().map_err(|error| error.to_string())?,
            )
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
}
