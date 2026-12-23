//! Consistent SQLite snapshots and explicitly managed application files.
//!
//! This package does not copy projects, user databases, or remote environments.
//! Original database references are kept unchanged; verified package readers
//! resolve only an exact original reference through this manifest.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::CString;
#[cfg(windows)]
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use anyhow::{Context, ensure};
use echo_agent::sqlite::{
    SqliteBackupReceipt,
    rusqlite::{Connection, OpenFlags},
};
use echo_agent::tools::artifact::ToolOutputArtifactRef;
use echo_agent::utils::fs::{
    ExistingRegularFileGuard, open_existing_directory_guard, open_existing_regular_guard,
    read_existing, read_existing_matching, verify_existing_directory,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::state::transcript::{FORMAT_VERSION, TRANSCRIPT_FORMAT, visit_snapshot_messages};

const LEGACY_SCHEMA_VERSION: u32 = 1;
const SCHEMA_VERSION: u32 = 2;
const MANIFEST_PATH: &str = "application-backup/manifest.json";
const HOT_MEMORY_FILE: &str = "MEMORY.md";
const LEARNED_RULES_FILE: &str = "learned-rules.md";
const FILE_CHUNK_BYTES: usize = 64 * 1024;
const MANAGED_ARTIFACT_MAX_AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[serde(deny_unknown_fields)]
pub enum ManagedFileKind {
    Attachment,
    UserInput,
    ToolOutput,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupDatabase {
    pub relative_path: PathBuf,
    pub database_id: String,
    pub database_kind: echo_agent::sqlite::DatabaseKind,
    pub workspace_id: Option<String>,
    pub product_data_generation: String,
    pub format_version: i64,
    pub bytes: u64,
    pub sha256: String,
}

impl Serialize for BackupDatabase {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        #[derive(Serialize)]
        struct Wire<'a> {
            relative_path: &'a Path,
            database_id: &'a str,
            database_kind: &'static str,
            workspace_id: &'a Option<String>,
            product_data_generation: &'a str,
            format_version: i64,
            bytes: u64,
            sha256: &'a str,
        }

        Wire {
            relative_path: &self.relative_path,
            database_id: &self.database_id,
            database_kind: self.database_kind.as_str(),
            workspace_id: &self.workspace_id,
            product_data_generation: &self.product_data_generation,
            format_version: self.format_version,
            bytes: self.bytes,
            sha256: &self.sha256,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for BackupDatabase {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            relative_path: PathBuf,
            database_id: String,
            database_kind: String,
            workspace_id: Option<String>,
            product_data_generation: String,
            format_version: i64,
            bytes: u64,
            sha256: String,
        }

        let wire = Wire::deserialize(deserializer)?;
        let database_kind = match wire.database_kind.as_str() {
            "workspace" => echo_agent::sqlite::DatabaseKind::Workspace,
            "user" => echo_agent::sqlite::DatabaseKind::User,
            other => {
                return Err(serde::de::Error::custom(format!(
                    "unknown application backup database kind {other}"
                )));
            }
        };
        Ok(Self {
            relative_path: wire.relative_path,
            database_id: wire.database_id,
            database_kind,
            workspace_id: wire.workspace_id,
            product_data_generation: wire.product_data_generation,
            format_version: wire.format_version,
            bytes: wire.bytes,
            sha256: wire.sha256,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedFile {
    pub kind: ManagedFileKind,
    pub original_path: PathBuf,
    pub relative_path: PathBuf,
    pub bytes: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExternalDependency {
    pub kind: String,
    pub location: String,
    pub reason: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExternalDependencyStatus {
    Present,
    Missing,
    ReconnectRequired,
    Unverified,
    Informational,
}

#[derive(Debug, Serialize)]
pub struct RestoredExternalDependency {
    #[serde(flatten)]
    pub dependency: ExternalDependency,
    pub status: ExternalDependencyStatus,
}

#[derive(Debug, Serialize)]
pub struct ApplicationBackupRestore {
    pub data_root: PathBuf,
    pub external_dependencies: Vec<RestoredExternalDependency>,
    pub memory_files: Option<BackupMemoryFiles>,
}

fn local_dependency_status(path: &Path, directory: bool) -> ExternalDependencyStatus {
    use ExternalDependencyStatus::*;
    if !path.is_absolute() {
        return Unverified;
    }
    match fs::metadata(path) {
        Ok(metadata) if (directory && metadata.is_dir()) || (!directory && metadata.is_file()) => {
            Present
        }
        Ok(_) => Missing,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Missing,
        Err(_) => Unverified,
    }
}

impl ExternalDependency {
    fn project_location(&self) -> Option<crate::workspace::ProjectLocation> {
        (self.kind == "project_environment")
            .then(|| serde_json::from_str(&self.location).ok())
            .flatten()
    }

    fn restore_status(&self, has_remote_project: bool) -> ExternalDependencyStatus {
        use crate::workspace::ProjectLocation;
        use ExternalDependencyStatus::*;
        match self.kind.as_str() {
            "attachment_reference_scope" => Informational,
            "channel_credentials" => ReconnectRequired,
            "user_database" | "attachment" => {
                local_dependency_status(Path::new(&self.location), false)
            }
            "workspace_execution_environment" if has_remote_project => Unverified,
            "workspace_execution_environment" => {
                local_dependency_status(Path::new(&self.location), true)
            }
            "project_environment" => match self.project_location() {
                Some(ProjectLocation::Local { path }) => local_dependency_status(&path, true),
                Some(ProjectLocation::Ssh { .. }) => ReconnectRequired,
                None => Unverified,
            },
            _ => Unverified,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum BackupMemoryFile {
    Absent,
    Present { bytes: u64, sha256: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackupMemoryFiles {
    pub memory: BackupMemoryFile,
    pub learned_rules: BackupMemoryFile,
}

impl BackupMemoryFiles {
    fn entries(&self) -> [(&'static str, &BackupMemoryFile); 2] {
        [
            (HOT_MEMORY_FILE, &self.memory),
            (LEARNED_RULES_FILE, &self.learned_rules),
        ]
    }
}

fn deserialize_memory_files<'de, D>(deserializer: D) -> Result<Option<BackupMemoryFiles>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    BackupMemoryFiles::deserialize(deserializer).map(Some)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApplicationBackupScope {
    pub scope_id: String,
    pub database: BackupDatabase,
    pub managed_files: Vec<ManagedFile>,
    pub external_dependencies: Vec<ExternalDependency>,
    #[serde(
        default,
        deserialize_with = "deserialize_memory_files",
        skip_serializing_if = "Option::is_none"
    )]
    pub memory_files: Option<BackupMemoryFiles>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApplicationBackupManifest {
    pub schema_version: u32,
    pub scopes: Vec<ApplicationBackupScope>,
}

pub type ApplicationBackupError = anyhow::Error;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedManagedFile {
    pub root: PathBuf,
    pub path: PathBuf,
    pub byte_length: u64,
    pub sha256: String,
}

/// Read-only exact mapping from a persisted original path to a verified package
/// file. This carries no database, tool, or execution authority.
pub trait VerifiedApplicationFileResolver: Send + Sync {
    fn resolve(
        &self,
        kind: ManagedFileKind,
        original_path: &Path,
        byte_length: u64,
        sha256: &str,
    ) -> Result<Option<VerifiedManagedFile>, ApplicationBackupError>;

    /// Resolve an AttachmentRef, whose durable shape carries no byte count or
    /// digest. The captured manifest supplies its byte count/SHA, which is
    /// checked against the physical file before returning the package path.
    fn resolve_declared(
        &self,
        kind: ManagedFileKind,
        original_path: &Path,
    ) -> Result<Option<VerifiedManagedFile>, ApplicationBackupError>;

    /// Resolve a Framework artifact reference from the current captured scope.
    /// Only package-managed tool output and prepared user-input files are valid.
    fn resolve_artifact_reference(
        &self,
        original_path: &Path,
        expected_sha256: Option<&str>,
    ) -> Result<Option<VerifiedManagedFile>, ApplicationBackupError>;
}

pub struct VerifiedApplicationBackup {
    data_root: PathBuf,
    manifest: ApplicationBackupManifest,
}

fn digest_file(path: &Path) -> anyhow::Result<(u64, String)> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut count = 0_u64;
    let mut buffer = vec![0_u8; FILE_CHUNK_BYTES];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        count = count
            .checked_add(u64::try_from(read)?)
            .context("managed-file byte count overflow")?;
        hasher.update(&buffer[..read]);
    }
    Ok((count, format!("{:x}", hasher.finalize())))
}

fn check_relative(path: &Path) -> anyhow::Result<()> {
    ensure!(
        !path.as_os_str().is_empty()
            && path
                .components()
                .all(|part| matches!(part, Component::Normal(_))),
        "unsafe application backup relative path: {}",
        path.display()
    );
    Ok(())
}

fn checked_regular_path(root: &Path, relative: &Path) -> anyhow::Result<PathBuf> {
    check_relative(relative)?;
    let mut path = root.to_path_buf();
    let parts = relative.components().collect::<Vec<_>>();
    for (index, part) in parts.iter().enumerate() {
        path.push(part.as_os_str());
        let metadata = fs::symlink_metadata(&path)?;
        ensure!(
            !metadata.file_type().is_symlink(),
            "application backup path contains a symbolic link: {}",
            path.display()
        );
        if index + 1 == parts.len() {
            ensure!(
                metadata.is_file(),
                "application backup entry is not a regular file"
            );
        } else {
            ensure!(
                metadata.is_dir(),
                "application backup parent is not a directory"
            );
        }
    }
    let canonical_root = fs::canonicalize(root)?;
    let canonical_path = fs::canonicalize(&path)?;
    ensure!(
        canonical_path.starts_with(&canonical_root),
        "application backup entry escaped its root"
    );
    Ok(canonical_path)
}

fn checked_directory_path(root: &Path, relative: &Path) -> anyhow::Result<PathBuf> {
    check_relative(relative)?;
    let mut path = root.to_path_buf();
    for part in relative.components() {
        path.push(part.as_os_str());
        let metadata = fs::symlink_metadata(&path)?;
        ensure!(
            metadata.is_dir() && !metadata.file_type().is_symlink(),
            "managed read root contains a non-directory or symbolic link: {}",
            path.display()
        );
    }
    let canonical_root = fs::canonicalize(root)?;
    let canonical_path = fs::canonicalize(&path)?;
    ensure!(
        canonical_path.starts_with(&canonical_root),
        "managed read root escaped its data root"
    );
    Ok(canonical_path)
}

fn verified_path(
    root: &Path,
    relative: &Path,
    bytes: u64,
    sha256: &str,
) -> anyhow::Result<PathBuf> {
    let canonical_path = checked_regular_path(root, relative)?;
    let (actual_bytes, actual_sha) = digest_file(&canonical_path)?;
    ensure!(
        actual_bytes == bytes && actual_sha.eq_ignore_ascii_case(sha256),
        "managed package file length/SHA mismatch: {}",
        relative.display()
    );
    Ok(canonical_path)
}

/// Keep the original file open while the database snapshot is made. Desktop
/// writers cooperate with the snapshot guards and editors can replace the file.
struct CapturedMemoryFile {
    identity: ExistingRegularFileGuard,
    bytes: Vec<u8>,
    modified: SystemTime,
}

fn capture_memory_file(path: &Path) -> anyhow::Result<Option<CapturedMemoryFile>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    ensure!(
        metadata.is_file(),
        "memory source must be a regular file: {}",
        path.display()
    );
    let identity = open_existing_regular_guard(path)?;
    let bytes = read_existing_matching(path, &identity)?;
    std::str::from_utf8(&bytes)
        .with_context(|| format!("memory source is not UTF-8: {}", path.display()))?;
    Ok(Some(CapturedMemoryFile {
        identity,
        bytes,
        modified: metadata.modified()?,
    }))
}

fn capture_memory_snapshot<T>(
    source_root: &Path,
    bundle_root: &Path,
    snapshot: impl FnOnce() -> anyhow::Result<T>,
) -> anyhow::Result<(T, BackupMemoryFiles)> {
    let root_identity = open_existing_directory_guard(source_root)?;
    let memory_path = source_root.join(HOT_MEMORY_FILE);
    let rules_path = source_root.join(LEARNED_RULES_FILE);
    let memory = capture_memory_file(&memory_path)?;
    let rules = capture_memory_file(&rules_path)?;
    let snapshot = snapshot()?;
    verify_existing_directory(source_root, &root_identity)?;
    let memory =
        copy_captured_memory_file(&memory_path, bundle_root.join(HOT_MEMORY_FILE), memory)?;
    let learned_rules =
        copy_captured_memory_file(&rules_path, bundle_root.join(LEARNED_RULES_FILE), rules)?;
    Ok((
        snapshot,
        BackupMemoryFiles {
            memory,
            learned_rules,
        },
    ))
}

fn copy_captured_memory_file(
    source: &Path,
    destination: PathBuf,
    captured: Option<CapturedMemoryFile>,
) -> anyhow::Result<BackupMemoryFile> {
    let changed = || {
        format!(
            "memory changed while taking the backup, retry: {}",
            source.display()
        )
    };
    let Some(captured) = captured else {
        match fs::symlink_metadata(source) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(BackupMemoryFile::Absent);
            }
            Err(error) => return Err(error.into()),
            Ok(_) => anyhow::bail!(changed()),
        }
    };
    ensure!(
        read_existing_matching(source, &captured.identity).with_context(changed)? == captured.bytes
            && fs::symlink_metadata(source)?.modified()? == captured.modified,
        "{}",
        changed()
    );
    let declaration = BackupMemoryFile::Present {
        bytes: u64::try_from(captured.bytes.len())?,
        sha256: format!("{:x}", Sha256::digest(&captured.bytes)),
    };
    write_new_synced(&destination, &captured.bytes)?;
    Ok(declaration)
}

fn read_packaged_memory(
    root: &Path,
    name: &str,
    declaration: &BackupMemoryFile,
) -> anyhow::Result<Option<Vec<u8>>> {
    let path = root.join(name);
    match declaration {
        BackupMemoryFile::Absent => match fs::symlink_metadata(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
            Ok(_) => anyhow::bail!("package contains memory declared absent: {name}"),
        },
        BackupMemoryFile::Present { bytes, sha256 } => {
            let path = checked_regular_path(root, Path::new(name))
                .with_context(|| format!("open packaged memory file: {name}"))?;
            let data = read_existing(&path)
                .with_context(|| format!("read packaged memory file: {name}"))?;
            ensure!(
                u64::try_from(data.len())? == *bytes
                    && format!("{:x}", Sha256::digest(&data)).eq_ignore_ascii_case(sha256),
                "packaged memory file length/SHA mismatch: {name}"
            );
            std::str::from_utf8(&data)
                .with_context(|| format!("packaged memory file is not UTF-8: {name}"))?;
            Ok(Some(data))
        }
    }
}

fn write_new_synced(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    let mut output = OpenOptions::new().write(true).create_new(true).open(path)?;
    output.write_all(bytes)?;
    output.sync_all()?;
    Ok(())
}

/// Inspect a standalone snapshot using the current Echo schema.
pub fn inspect_application_snapshot(path: &Path) -> anyhow::Result<SqliteBackupReceipt> {
    Ok(SqliteBackupReceipt::inspect_application(
        path,
        &TRANSCRIPT_FORMAT,
    )?)
}

fn validate_database(data_root: &Path, scope: &ApplicationBackupScope) -> anyhow::Result<()> {
    let path = checked_regular_path(data_root, &scope.database.relative_path)?;
    ensure!(
        scope.database.sha256.len() == 64
            && scope
                .database
                .sha256
                .chars()
                .all(|value| value.is_ascii_hexdigit()),
        "application backup database SHA is malformed"
    );
    let receipt = inspect_application_snapshot(&path)?;
    ensure!(
        receipt.database_id == scope.database.database_id
            && receipt.database_kind == scope.database.database_kind
            && receipt.workspace_id == scope.database.workspace_id
            && receipt.product_data_generation == scope.database.product_data_generation
            && receipt.format_version == scope.database.format_version
            && receipt.bytes == scope.database.bytes,
        "application backup database identity/size differs from its manifest"
    );
    let (bytes, digest) = digest_file(&path)?;
    ensure!(
        bytes == scope.database.bytes && digest.eq_ignore_ascii_case(&scope.database.sha256),
        "application backup database SHA differs from its manifest"
    );
    let connection = Connection::open_with_flags(
        &path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    let transaction = connection.unchecked_transaction()?;
    let inventory =
        crate::tasks::task_runtime::restore_validation::validate_current_records(&transaction)?;
    ensure!(
        inventory.database_id == receipt.database_id
            && inventory.product_data_generation == receipt.product_data_generation,
        "application backup current session records disagree with the SQLite identity"
    );
    let content_scope = crate::state::content_inventory::ContentInventoryScope {
        database_id: receipt.database_id.clone(),
        product_data_generation: receipt.product_data_generation.clone(),
        workspace_id: receipt.workspace_id.clone(),
        database_kind: receipt.database_kind.as_str().to_owned(),
        format_version: receipt.format_version,
    };
    let content_report =
        crate::state::content_inventory::scan_content_inventory_in(&transaction, &content_scope)?;
    let summary = crate::state::content_inventory::anonymous_summary(&content_report);
    // 完整备份保留所有内容。未知业务编码仅阻止清理，不阻止原件的无损备份。
    tracing::debug!(
        outcome = summary.outcome,
        blocks = summary.totals.pool_blocks,
        candidates = summary.totals.candidate_blocks,
        unknown = summary.totals.unknown_blocks,
        "application backup content inventory"
    );
    crate::chat_event_log::validate_snapshot_activity_bodies(&transaction)?;
    validate_snapshot_files(&transaction, scope)?;
    transaction.commit()?;
    Ok(())
}

fn validate_snapshot_files(
    connection: &Connection,
    scope: &ApplicationBackupScope,
) -> anyhow::Result<()> {
    let files: BTreeMap<_, _> = scope
        .managed_files
        .iter()
        .map(|file| ((file.kind, file.original_path.as_path()), file))
        .collect();
    let verify = |kind, reference: &ToolOutputArtifactRef| -> anyhow::Result<()> {
        let path = reference.path.as_path();
        let file = files.get(&(kind, path)).with_context(|| {
            format!(
                "snapshot managed file is missing from the backup: {}",
                path.display()
            )
        })?;
        ensure!(
            file.bytes == reference.artifact_bytes
                && file.sha256.eq_ignore_ascii_case(&reference.sha256),
            "backup file differs from the SQLite snapshot reference: {}",
            path.display(),
        );
        Ok(())
    };
    visit_referenced_artifacts(connection, verify)?;
    visit_snapshot_command_cell_artifacts(connection, |path, sha256| {
        let file = files
            .get(&(ManagedFileKind::ToolOutput, path))
            .with_context(|| {
                format!(
                    "snapshot managed file is missing from the backup: {}",
                    path.display()
                )
            })?;
        ensure!(
            file.sha256.eq_ignore_ascii_case(sha256),
            "backup file differs from the SQLite snapshot reference: {}",
            path.display()
        );
        Ok(())
    })?;
    crate::tasks::task_runtime::business_tables::visit_snapshot_attachments(connection, |path| {
        let managed = files.contains_key(&(ManagedFileKind::Attachment, path))
            || files.contains_key(&(ManagedFileKind::UserInput, path));
        let declared_external = scope.external_dependencies.iter().any(|dependency| {
            dependency.kind == "attachment" && Path::new(&dependency.location) == path
        }) && is_external_attachment(path, &scope.external_dependencies);
        ensure!(
            managed || declared_external,
            "snapshot managed file is missing from the backup: {}",
            path.display(),
        );
        Ok(())
    })
}

fn visit_referenced_artifacts(
    connection: &Connection,
    mut visit: impl FnMut(ManagedFileKind, &ToolOutputArtifactRef) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    crate::tool_execution::visit_snapshot_artifacts(connection, |reference| {
        visit(ManagedFileKind::ToolOutput, reference)
    })?;
    visit_snapshot_messages(connection, |message| {
        for (kind, reference) in crate::prepared_turn::persisted_managed_artifacts(message)? {
            visit(kind, &reference)?;
        }
        Ok(())
    })
}

fn visit_snapshot_command_cell_artifacts(
    connection: &Connection,
    mut visit: impl FnMut(&Path, &str) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    use crate::tasks::task_runtime::types::{BackgroundCellArtifactStatus, BackgroundCellState};

    let mut visit_cell = |cell: &BackgroundCellState| match (
        cell.artifact_path.as_deref(),
        cell.artifact_sha256.as_deref(),
    ) {
        (None, None) if cell.artifact_status != BackgroundCellArtifactStatus::Available => Ok(()),
        (Some(path), Some(sha256))
            if Path::new(path).is_absolute()
                && sha256.len() == 64
                && sha256.bytes().all(|byte| byte.is_ascii_hexdigit()) =>
        {
            visit(Path::new(path), sha256)
        }
        _ => anyhow::bail!(
            "snapshot command cell has an incomplete output reference: {}",
            cell.cell_id
        ),
    };
    crate::chat_event_log::visit_snapshot_command_cells(connection, &mut visit_cell)?;
    crate::tasks::task_runtime::business_tables::visit_snapshot_run_command_cells(
        connection, visit_cell,
    )
}

/// Runs while the original producer lease is being opened, before any
/// producer can publish another reference or create a file under this root.
pub(crate) fn cleanup_expired_managed_artifacts(
    database: &echo_agent::sqlite::SqliteDatabase,
) -> anyhow::Result<()> {
    ensure!(
        database.uses_application_schema(&TRANSCRIPT_FORMAT),
        "artifact cleanup requires the current Echo database format"
    );
    let root = database
        .path()
        .parent()
        .context("artifact database has no parent")?
        .join("artifacts");
    match fs::symlink_metadata(&root) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => anyhow::bail!("application artifact root is not an owned directory"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    }
    let root = root.canonicalize()?;
    let guard = echo_agent::utils::fs::open_existing_directory_guard(&root)?;
    let cutoff = SystemTime::now()
        .checked_sub(MANAGED_ARTIFACT_MAX_AGE)
        .context("could not calculate application artifact retention cutoff")?;
    let mut expired = BTreeSet::new();
    collect_expired_artifacts(&root, cutoff, &mut expired)?;
    if expired.is_empty() {
        return Ok(());
    }

    database.read_blocking(None, |connection| {
        let check = (|| -> anyhow::Result<()> {
            let snapshot = connection.unchecked_transaction()?;
            let mut protect = |path: &Path| {
                expired.remove(path);
                if let Ok(canonical) = path.canonicalize()
                    && canonical.starts_with(&root)
                {
                    expired.remove(&canonical);
                }
                Ok(())
            };
            visit_referenced_artifacts(&snapshot, |_, reference| protect(&reference.path))?;
            visit_snapshot_command_cell_artifacts(&snapshot, |path, _| protect(path))?;
            crate::tasks::task_runtime::business_tables::visit_snapshot_attachments(
                &snapshot,
                &mut protect,
            )?;
            crate::tasks::task_runtime::business_tables::visit_snapshot_run_artifact_paths(
                &snapshot, protect,
            )?;
            snapshot.commit()?;
            Ok(())
        })();
        check.map_err(|error| echo_agent::error::ReactError::Other(format!("{error:#}")))?;
        Ok(())
    })?;
    echo_agent::utils::fs::verify_existing_directory(&root, &guard)?;
    for path in expired {
        echo_agent::utils::fs::verify_existing_directory(&root, &guard)?;
        let relative = path.strip_prefix(&root)?;
        let file = checked_regular_path(&root, relative)?;
        if fs::symlink_metadata(&file)?.modified()? < cutoff {
            fs::remove_file(file)?;
        }
    }
    Ok(())
}

fn collect_expired_artifacts(
    directory: &Path,
    cutoff: SystemTime,
    expired: &mut BTreeSet<PathBuf>,
) -> std::io::Result<()> {
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let metadata = fs::symlink_metadata(entry.path())?;
        if metadata.is_dir() {
            collect_expired_artifacts(&entry.path(), cutoff, expired)?;
        } else if metadata.is_file() && metadata.modified()? < cutoff {
            expired.insert(entry.path());
        }
    }
    Ok(())
}

fn is_external_attachment(path: &Path, dependencies: &[ExternalDependency]) -> bool {
    let mut product_roots = dependencies
        .iter()
        .filter(|dependency| dependency.kind == "attachment_reference_scope")
        .map(|dependency| Path::new(&dependency.location))
        .filter(|path| path.is_absolute() && path.file_name().is_some_and(|name| name == "uploads"))
        .filter_map(Path::parent)
        .peekable();
    path.is_absolute()
        && !path
            .components()
            .any(|component| component == Component::ParentDir)
        && product_roots.peek().is_some()
        && product_roots.all(|root| !path.starts_with(root))
}

fn collect_package_files(
    root: &Path,
    current: &Path,
    files: &mut BTreeSet<PathBuf>,
) -> anyhow::Result<()> {
    for entry in fs::read_dir(current)? {
        let entry = entry?;
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path)?;
        ensure!(
            !metadata.file_type().is_symlink(),
            "application backup contains a symbolic link: {}",
            path.display()
        );
        if metadata.is_dir() {
            collect_package_files(root, &path, files)?;
        } else {
            ensure!(
                metadata.is_file(),
                "application backup contains a non-file entry"
            );
            files.insert(path.strip_prefix(root)?.to_path_buf());
        }
    }
    Ok(())
}

fn sync_tree_directories(root: &Path, current: &Path) -> anyhow::Result<()> {
    for entry in fs::read_dir(current)? {
        let path = entry?.path();
        let metadata = fs::symlink_metadata(&path)?;
        ensure!(
            !metadata.file_type().is_symlink(),
            "cannot publish an application package containing a symlink"
        );
        if metadata.is_dir() {
            sync_tree_directories(root, &path)?;
        }
    }
    if current != root {
        sync_directory(current)?;
    }
    Ok(())
}

fn copy_new_verified(source: &Path, destination: &Path) -> anyhow::Result<(u64, String)> {
    let metadata = fs::symlink_metadata(source)?;
    ensure!(
        metadata.file_type().is_file(),
        "managed source is not a regular file"
    );
    let source = fs::canonicalize(source)?;
    let before = digest_file(&source)?;
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut input = File::open(&source)?;
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(destination)?;
    let mut hasher = Sha256::new();
    let mut count = 0_u64;
    let mut buffer = vec![0_u8; FILE_CHUNK_BYTES];
    loop {
        let read = input.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        output.write_all(&buffer[..read])?;
        count = count
            .checked_add(u64::try_from(read)?)
            .context("managed-file byte count overflow")?;
        hasher.update(&buffer[..read]);
    }
    output.sync_all()?;
    drop(output);
    let copied = (count, format!("{:x}", hasher.finalize()));
    ensure!(
        copied == before && digest_file(&source)? == before,
        "managed source changed while copying: {}",
        source.display()
    );
    Ok(copied)
}

fn copy_manifest_file(
    source_root: &Path,
    destination_root: &Path,
    file: &ManagedFile,
) -> anyhow::Result<()> {
    let source = verified_path(source_root, &file.relative_path, file.bytes, &file.sha256)?;
    let destination = destination_root.join(&file.relative_path);
    let (bytes, sha256) = copy_new_verified(&source, &destination)?;
    ensure!(
        bytes == file.bytes && sha256.eq_ignore_ascii_case(&file.sha256),
        "copied managed file differs from its manifest"
    );
    Ok(())
}

fn append_managed_file(
    source: &Path,
    bundle_root: &Path,
    mut file: ManagedFile,
    manifest: &mut Vec<ManagedFile>,
) -> anyhow::Result<()> {
    check_relative(&file.relative_path)?;
    let (bytes, sha256) = digest_file(source)?;
    ensure!(
        bytes == file.bytes && sha256.eq_ignore_ascii_case(&file.sha256),
        "managed backup source differs from its declared length/SHA"
    );
    if let Some(existing) = manifest
        .iter()
        .find(|existing| existing.kind == file.kind && existing.original_path == file.original_path)
    {
        ensure!(
            existing.bytes == file.bytes && existing.sha256.eq_ignore_ascii_case(&file.sha256),
            "managed backup alias has conflicting bytes/SHA: {}",
            file.original_path.display()
        );
        verified_path(
            bundle_root,
            &existing.relative_path,
            existing.bytes,
            &existing.sha256,
        )?;
        return Ok(());
    }
    if manifest
        .iter()
        .any(|existing| existing.relative_path == file.relative_path)
    {
        let source_identity = file
            .original_path
            .to_str()
            .context("managed backup original path is not UTF-8")?;
        let file_name = file
            .relative_path
            .file_name()
            .context("managed backup entry has no filename")?;
        let parent = file
            .relative_path
            .parent()
            .context("managed backup entry has no parent")?;
        let separated = parent
            .join("refs")
            .join(safe_component(source_identity))
            .join(file_name);
        check_relative(&separated)?;
        ensure!(
            !manifest
                .iter()
                .any(|existing| existing.relative_path == separated),
            "separated managed backup target is already occupied: {}",
            separated.display()
        );
        file.relative_path = separated;
    }
    let copied = copy_new_verified(source, &bundle_root.join(&file.relative_path))?;
    ensure!(
        copied.0 == file.bytes && copied.1.eq_ignore_ascii_case(&file.sha256),
        "copied managed backup file differs from its original reference"
    );
    manifest.push(file);
    Ok(())
}

fn copy_restored_managed_files(
    mapping: &VerifiedApplicationBackup,
    captured_resolver: &dyn VerifiedApplicationFileResolver,
    bundle_root: &Path,
    files: &mut Vec<ManagedFile>,
) -> anyhow::Result<()> {
    for file in &mapping.scope().managed_files {
        let resolved = captured_resolver
            .resolve(file.kind, &file.original_path, file.bytes, &file.sha256)?
            .context("captured restored manifest no longer contains its original managed alias")?;
        let original_package_file = verified_path(
            &mapping.data_root,
            &file.relative_path,
            file.bytes,
            &file.sha256,
        )?;
        ensure!(
            resolved.path == original_package_file
                && resolved.byte_length == file.bytes
                && resolved.sha256.eq_ignore_ascii_case(&file.sha256),
            "restored managed alias changed its original package mapping"
        );
        append_managed_file(&resolved.path, bundle_root, file.clone(), files)?;
    }
    Ok(())
}

impl VerifiedApplicationBackup {
    /// Manifest location below a package root or a restored application data root.
    pub const MANIFEST_PATH: &'static str = MANIFEST_PATH;

    /// Inspect an immutable backup package, including the snapshot and every
    /// managed file. Installed data roots may change through their normal DB
    /// owner and must use `capture_managed_files` instead.
    pub fn open_restored_root(data_root: impl AsRef<Path>) -> anyhow::Result<Option<Arc<Self>>> {
        let Some(mapping) = Self::read_mapping(data_root.as_ref())? else {
            return Ok(None);
        };
        let mut expected_files = BTreeSet::from([PathBuf::from(MANIFEST_PATH)]);
        let scope = mapping.scope();
        validate_database(&mapping.data_root, scope)?;
        expected_files.insert(scope.database.relative_path.clone());
        for file in &scope.managed_files {
            verified_path(
                &mapping.data_root,
                &file.relative_path,
                file.bytes,
                &file.sha256,
            )?;
            expected_files.insert(file.relative_path.clone());
        }
        if let Some(memory_files) = &scope.memory_files {
            for (name, declaration) in memory_files.entries() {
                if read_packaged_memory(&mapping.data_root, name, declaration)?.is_some() {
                    expected_files.insert(PathBuf::from(name));
                }
            }
        }
        let mut actual_files = BTreeSet::new();
        collect_package_files(&mapping.data_root, &mapping.data_root, &mut actual_files)?;
        ensure!(
            actual_files == expected_files,
            "application backup contains missing or undeclared files"
        );
        Ok(Some(Arc::new(mapping)))
    }

    /// Capture a manifest mapping for an installed data root from its original,
    /// already-open SQLite owner. This reads no historical content or managed
    /// file bodies; actual file reads validate manifest length/SHA on demand.
    pub fn capture_managed_files(
        data_root: &Path,
        database: &echo_agent::sqlite::SqliteDatabase,
    ) -> anyhow::Result<Option<Arc<Self>>> {
        let Some(mapping) = Self::read_mapping(data_root)? else {
            return Ok(None);
        };
        ensure!(
            mapping.matches_database(database)?,
            "installed application file manifest belongs to another SQLite database"
        );
        let scope = mapping.scope();
        ensure!(
            fs::canonicalize(database.path())?
                == mapping.data_root.join(&scope.database.relative_path),
            "installed application file manifest belongs to another data root"
        );
        Ok(Some(Arc::new(mapping)))
    }

    fn read_mapping(requested_root: &Path) -> anyhow::Result<Option<Self>> {
        let root_metadata = fs::symlink_metadata(requested_root)?;
        ensure!(
            root_metadata.is_dir() && !root_metadata.file_type().is_symlink(),
            "application backup root must be a real directory"
        );
        let root = fs::canonicalize(requested_root)?;
        let manifest_path = root.join(MANIFEST_PATH);
        let manifest_metadata = match fs::symlink_metadata(&manifest_path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        ensure!(
            manifest_metadata.is_file() && !manifest_metadata.file_type().is_symlink(),
            "application backup manifest must be a regular non-symlink file"
        );
        let canonical_manifest = checked_regular_path(&root, Path::new(MANIFEST_PATH))?;
        let manifest: ApplicationBackupManifest =
            serde_json::from_slice(&fs::read(&canonical_manifest)?)?;
        ensure!(
            matches!(
                manifest.schema_version,
                LEGACY_SCHEMA_VERSION | SCHEMA_VERSION
            ) && manifest.scopes.len() == 1,
            "unsupported application backup manifest or scope count"
        );
        let mut managed = BTreeSet::new();
        let mut package_paths = BTreeSet::new();
        let scope = &manifest.scopes[0];
        ensure!(
            scope.memory_files.is_some() == (manifest.schema_version == SCHEMA_VERSION),
            "application backup memory declaration does not match the manifest version"
        );
        if let Some(memory_files) = &scope.memory_files {
            for (name, declaration) in memory_files.entries() {
                if let BackupMemoryFile::Present { sha256, .. } = declaration {
                    ensure!(
                        sha256.len() == 64 && sha256.chars().all(|c| c.is_ascii_hexdigit()),
                        "invalid application backup memory SHA: {name}"
                    );
                    ensure!(
                        package_paths.insert(PathBuf::from(name)),
                        "duplicate application backup memory path: {name}"
                    );
                }
            }
        }
        ensure!(!scope.scope_id.trim().is_empty(), "empty backup scope");
        ensure!(
            scope.database.relative_path == Path::new("state.sqlite")
                && !scope.database.database_id.trim().is_empty()
                && !scope.database.product_data_generation.trim().is_empty()
                && scope.database.bytes > 0
                && scope.database.sha256.len() == 64
                && scope
                    .database
                    .sha256
                    .chars()
                    .all(|ch| ch.is_ascii_hexdigit()),
            "application backup database declaration is malformed"
        );
        ensure!(
            scope.database.format_version == FORMAT_VERSION,
            "unsupported application backup database format {}",
            scope.database.format_version,
        );
        ensure!(
            scope.database.database_kind == echo_agent::sqlite::DatabaseKind::Workspace
                && scope.database.workspace_id.as_deref() == Some(scope.scope_id.as_str()),
            "application backup database kind/workspace differs from its scope"
        );
        ensure!(
            package_paths.insert(scope.database.relative_path.clone()),
            "duplicate application backup database path"
        );
        let mut original_paths = BTreeMap::new();
        for file in &scope.managed_files {
            let category = match file.kind {
                ManagedFileKind::Attachment => "attachments",
                ManagedFileKind::UserInput => "user-input",
                ManagedFileKind::ToolOutput => "tool-output",
            };
            let expected_root = PathBuf::from("application-backup")
                .join("files")
                .join(safe_component(&scope.scope_id))
                .join(category);
            ensure!(
                file.original_path.is_absolute()
                    && file.sha256.len() == 64
                    && file.sha256.chars().all(|c| c.is_ascii_hexdigit())
                    && managed.insert((
                        scope.scope_id.clone(),
                        file.kind,
                        file.original_path.clone()
                    )),
                "invalid or duplicate managed-file reference"
            );
            if let Some(other_kind) = original_paths.insert(&file.original_path, file.kind) {
                // User-input files participate in both kind-independent
                // lookups, so they cannot share an alias with either kind.
                ensure!(
                    other_kind != ManagedFileKind::UserInput
                        && file.kind != ManagedFileKind::UserInput,
                    "ambiguous managed-file reference: {}",
                    file.original_path.display()
                );
            }
            ensure!(
                file.relative_path.starts_with("application-backup/files")
                    && file.relative_path.starts_with(&expected_root)
                    && package_paths.insert(file.relative_path.clone()),
                "managed file path is outside the package files tree or duplicated"
            );
            check_relative(&file.relative_path)?;
        }
        for dependency in &scope.external_dependencies {
            ensure!(
                !dependency.kind.trim().is_empty()
                    && !dependency.location.trim().is_empty()
                    && !dependency.reason.trim().is_empty(),
                "external dependency is incomplete"
            );
        }
        Ok(Some(Self {
            data_root: root,
            manifest,
        }))
    }

    pub fn manifest(&self) -> &ApplicationBackupManifest {
        &self.manifest
    }

    fn package_managed_root(
        &self,
        scope_id: &str,
        kind: ManagedFileKind,
    ) -> anyhow::Result<PathBuf> {
        let category = match kind {
            ManagedFileKind::Attachment => "attachments",
            ManagedFileKind::UserInput => "user-input",
            ManagedFileKind::ToolOutput => "tool-output",
        };
        checked_directory_path(
            &self.data_root,
            &PathBuf::from("application-backup")
                .join("files")
                .join(safe_component(scope_id))
                .join(category),
        )
    }

    fn resolve_in_scope(
        &self,
        kind: ManagedFileKind,
        original_path: &Path,
        byte_length: u64,
        sha256: &str,
    ) -> anyhow::Result<Option<VerifiedManagedFile>> {
        let scope = self.scope();
        let entries = scope
            .managed_files
            .iter()
            .filter(|value| value.kind == kind && value.original_path == original_path)
            .collect::<Vec<_>>();
        ensure!(
            entries.len() <= 1,
            "managed file source is ambiguous in the verified package"
        );
        let Some(file) = entries.first() else {
            return self.resolve_current_file(kind, original_path, Some(byte_length), Some(sha256));
        };
        ensure!(
            file.bytes == byte_length && file.sha256.eq_ignore_ascii_case(sha256),
            "persisted managed-file reference differs from its verified manifest entry"
        );
        let path = verified_path(
            &self.data_root,
            &file.relative_path,
            file.bytes,
            &file.sha256,
        )?;
        let root = self.package_managed_root(&scope.scope_id, kind)?;
        ensure!(
            path.starts_with(&root),
            "verified application file is outside its package managed root"
        );
        Ok(Some(VerifiedManagedFile {
            root,
            path,
            byte_length: file.bytes,
            sha256: file.sha256.to_ascii_lowercase(),
        }))
    }

    fn resolve_declared_in_scope(
        &self,
        kind: ManagedFileKind,
        original_path: &Path,
    ) -> anyhow::Result<Option<VerifiedManagedFile>> {
        ensure!(
            kind == ManagedFileKind::Attachment,
            "declared-reference resolution is only valid for attachments"
        );
        let scope = self.scope();
        let entries = scope
            .managed_files
            .iter()
            .filter(|value| {
                matches!(
                    value.kind,
                    ManagedFileKind::Attachment | ManagedFileKind::UserInput
                ) && value.original_path == original_path
            })
            .collect::<Vec<_>>();
        ensure!(
            entries.len() <= 1,
            "managed attachment reference is ambiguous in the verified package"
        );
        let Some(file) = entries.first() else {
            if let Some(input) =
                self.resolve_current_file(ManagedFileKind::UserInput, original_path, None, None)?
            {
                return Ok(Some(input));
            }
            return self.resolve_current_file(kind, original_path, None, None);
        };
        let path = verified_path(
            &self.data_root,
            &file.relative_path,
            file.bytes,
            &file.sha256,
        )?;
        let root = self.package_managed_root(&scope.scope_id, file.kind)?;
        ensure!(
            path.starts_with(&root),
            "verified attachment is outside its package managed root"
        );
        Ok(Some(VerifiedManagedFile {
            root,
            path,
            byte_length: file.bytes,
            sha256: file.sha256.to_ascii_lowercase(),
        }))
    }

    fn resolve_artifact_reference_in_scope(
        &self,
        original_path: &Path,
        expected_sha256: Option<&str>,
    ) -> anyhow::Result<Option<VerifiedManagedFile>> {
        let scope = self.scope();
        let entries = scope
            .managed_files
            .iter()
            .filter(|value| {
                matches!(
                    value.kind,
                    ManagedFileKind::UserInput | ManagedFileKind::ToolOutput
                ) && value.original_path == original_path
            })
            .collect::<Vec<_>>();
        ensure!(
            entries.len() <= 1,
            "managed artifact source is ambiguous across package file kinds"
        );
        let Some(file) = entries.first() else {
            if let Some(input) = self.resolve_current_file(
                ManagedFileKind::UserInput,
                original_path,
                None,
                expected_sha256,
            )? {
                return Ok(Some(input));
            }
            return self.resolve_current_file(
                ManagedFileKind::ToolOutput,
                original_path,
                None,
                expected_sha256,
            );
        };
        if let Some(expected_sha256) = expected_sha256 {
            ensure!(
                file.sha256.eq_ignore_ascii_case(expected_sha256),
                "persisted artifact SHA differs from its verified package manifest entry"
            );
        }
        let path = verified_path(
            &self.data_root,
            &file.relative_path,
            file.bytes,
            &file.sha256,
        )?;
        let root = self.package_managed_root(&scope.scope_id, file.kind)?;
        ensure!(
            path.starts_with(&root),
            "verified artifact is outside its package managed root"
        );
        Ok(Some(VerifiedManagedFile {
            root,
            path,
            byte_length: file.bytes,
            sha256: file.sha256.to_ascii_lowercase(),
        }))
    }

    fn resolve_current_file(
        &self,
        kind: ManagedFileKind,
        original_path: &Path,
        expected_byte_length: Option<u64>,
        expected_sha256: Option<&str>,
    ) -> anyhow::Result<Option<VerifiedManagedFile>> {
        let managed_root = match kind {
            ManagedFileKind::Attachment => self.data_root.join("uploads"),
            ManagedFileKind::UserInput => self.data_root.join("artifacts/user-input"),
            ManagedFileKind::ToolOutput => self.data_root.join("artifacts"),
        };
        let managed_root = match fs::canonicalize(&managed_root) {
            Ok(path) => path,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        ensure!(
            managed_root.starts_with(&self.data_root),
            "current application managed root escaped its captured data root"
        );
        let source_metadata = match fs::symlink_metadata(original_path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        ensure!(
            !source_metadata.file_type().is_symlink(),
            "current application resource reference is a symbolic link"
        );
        let canonical_source = fs::canonicalize(original_path)?;
        if !canonical_source.starts_with(&managed_root) {
            return Ok(None);
        }
        if kind == ManagedFileKind::ToolOutput {
            let user_input_root = self.data_root.join("artifacts/user-input");
            if let Ok(canonical_user_input_root) = fs::canonicalize(&user_input_root)
                && canonical_source.starts_with(canonical_user_input_root)
            {
                return Ok(None);
            }
        }
        let relative = canonical_source
            .strip_prefix(&self.data_root)
            .context("canonical current application resource is outside its captured data root")?;
        let path = checked_regular_path(&self.data_root, relative)?;
        let root =
            checked_directory_path(&self.data_root, managed_root.strip_prefix(&self.data_root)?)?;
        let (byte_length, sha256) = digest_file(&path)?;
        if let Some(expected_byte_length) = expected_byte_length {
            ensure!(
                byte_length == expected_byte_length,
                "current application resource length differs from its reference"
            );
        }
        if let Some(expected_sha256) = expected_sha256 {
            ensure!(
                sha256.eq_ignore_ascii_case(expected_sha256),
                "current application resource SHA differs from its reference"
            );
        }
        Ok(Some(VerifiedManagedFile {
            root,
            path,
            byte_length,
            sha256,
        }))
    }

    fn scope(&self) -> &ApplicationBackupScope {
        // read_mapping validates the wire format and constructs this owner.
        &self.manifest.scopes[0]
    }

    pub fn scope_id(&self) -> anyhow::Result<&str> {
        Ok(&self.scope().scope_id)
    }

    pub fn matches_database(
        &self,
        database: &echo_agent::sqlite::SqliteDatabase,
    ) -> anyhow::Result<bool> {
        let scope = self.scope();
        Ok(database.uses_application_schema(&TRANSCRIPT_FORMAT)
            && scope.database.format_version == FORMAT_VERSION
            && scope.database.database_id == database.database_id()
            && scope.database.database_kind == database.kind()
            && scope.database.workspace_id.as_deref() == database.workspace_id()
            && scope.database.product_data_generation == database.product_data_generation())
    }
}

impl VerifiedApplicationFileResolver for VerifiedApplicationBackup {
    fn resolve(
        &self,
        kind: ManagedFileKind,
        original_path: &Path,
        byte_length: u64,
        sha256: &str,
    ) -> anyhow::Result<Option<VerifiedManagedFile>> {
        self.resolve_in_scope(kind, original_path, byte_length, sha256)
    }

    fn resolve_declared(
        &self,
        kind: ManagedFileKind,
        original_path: &Path,
    ) -> anyhow::Result<Option<VerifiedManagedFile>> {
        self.resolve_declared_in_scope(kind, original_path)
    }

    fn resolve_artifact_reference(
        &self,
        original_path: &Path,
        expected_sha256: Option<&str>,
    ) -> anyhow::Result<Option<VerifiedManagedFile>> {
        self.resolve_artifact_reference_in_scope(original_path, expected_sha256)
    }
}

/// Create one workspace/global scope bundle from the already captured runtime.
/// Carry installed package aliases/files forward alongside live uploads and
/// artifacts. Project data stays external; SQLite is always a current snapshot.
pub fn create_application_backup(
    runtime: &crate::state::ScopedChatRuntime,
    destination: impl AsRef<Path>,
) -> anyhow::Result<PathBuf> {
    let source_root = fs::canonicalize(runtime.product_data_root())?;
    let (parent, destination) = destination_path(destination.as_ref())?;
    ensure!(
        !destination.starts_with(&source_root) && !source_root.starts_with(&destination),
        "application backup destination and source data root may not contain each other"
    );
    let database = runtime.sqlite_database().map_err(anyhow::Error::msg)?;
    ensure!(
        database.uses_application_schema(&TRANSCRIPT_FORMAT),
        "application backup requires the current Echo database format"
    );
    let db_path = database.path();
    ensure!(
        db_path.starts_with(&source_root),
        "captured SQLite database is outside its application data root"
    );
    let staging = StagingDirectory::create(&parent, "application-backup")?;
    let root = staging.path.as_path();
    let db_relative = PathBuf::from("state.sqlite");
    let (backup, memory_files) = {
        let review = runtime
            .review_integration()
            .context("captured application data root has no memory owner")?;
        let _memory_guard = review.try_memory_backup_guard(runtime)?;
        capture_memory_snapshot(&source_root, root, || {
            Ok(database.backup_to(root.join(&db_relative))?)
        })?
    };
    let (db_bytes, db_sha) = digest_file(&backup.path)?;
    ensure!(
        db_bytes == backup.bytes,
        "SQLite snapshot size changed after backup"
    );
    let scope_id = runtime.execution_scope().workspace_id().to_owned();
    let mut scope = ApplicationBackupScope {
        scope_id: scope_id.clone(),
        database: BackupDatabase {
            relative_path: db_relative,
            database_id: backup.database_id,
            database_kind: backup.database_kind,
            workspace_id: backup.workspace_id,
            product_data_generation: backup.product_data_generation,
            format_version: backup.format_version,
            bytes: db_bytes,
            sha256: db_sha,
        },
        managed_files: Vec::new(),
        external_dependencies: Vec::new(),
        memory_files: Some(memory_files),
    };
    let captured_resolver = runtime
        .verified_application_file_resolver()
        .map_err(anyhow::Error::msg)?;
    let restored = VerifiedApplicationBackup::capture_managed_files(&source_root, &database)?;
    ensure!(
        captured_resolver.is_some() == restored.is_some(),
        "captured restored manifest availability changed before backup"
    );
    if let (Some(mapping), Some(resolver)) = (restored.as_ref(), captured_resolver.as_deref()) {
        ensure!(
            mapping.scope_id()? == scope_id,
            "restored backup belongs to another captured scope"
        );
        copy_restored_managed_files(mapping, resolver, root, &mut scope.managed_files)?;
        scope.external_dependencies = mapping.scope().external_dependencies.clone();
    }
    let uploads_root = runtime.uploads_dir();
    let artifact_root = runtime.artifact_config().root_dir;
    let user_input_root = runtime.user_input_spill_dir();
    collect_managed_root(
        &source_root,
        root,
        &scope_id,
        ManagedFileKind::Attachment,
        &uploads_root,
        None,
        &mut scope.managed_files,
    )?;
    collect_managed_root(
        &source_root,
        root,
        &scope_id,
        ManagedFileKind::UserInput,
        &user_input_root,
        None,
        &mut scope.managed_files,
    )?;
    let excluded_user_input = fs::canonicalize(&user_input_root).ok();
    collect_managed_root(
        &source_root,
        root,
        &scope_id,
        ManagedFileKind::ToolOutput,
        &artifact_root,
        excluded_user_input.as_deref(),
        &mut scope.managed_files,
    )?;
    scope.external_dependencies.push(ExternalDependency {
        kind: "attachment_reference_scope".into(),
        location: source_root.join("uploads").display().to_string(),
        reason: "only files under the application uploads directory are packaged; references to files outside it remain external dependencies".into(),
    });
    scope.external_dependencies.push(ExternalDependency {
        kind: "channel_credentials".into(),
        location: "platform-channel-credentials".into(),
        reason: "channel credentials and authorizations are not included in the package; reconnect and revalidate each channel explicitly".into(),
    });
    let snapshot = Connection::open_with_flags(
        &backup.path,
        echo_agent::sqlite::rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    crate::tasks::task_runtime::business_tables::visit_snapshot_attachments(&snapshot, |path| {
        // A missing file under the original product root still belongs to the
        // package and will be rejected by snapshot validation.
        if is_external_attachment(path, &scope.external_dependencies)
            && !path.starts_with(&uploads_root)
            && !path.starts_with(&user_input_root)
            && !scope
                .managed_files
                .iter()
                .any(|file| file.original_path == path)
        {
            scope.external_dependencies.push(ExternalDependency {
                kind: "attachment".into(),
                location: path
                    .to_str()
                    .context("external attachment path is not UTF-8")?
                    .into(),
                reason: "attachment is outside the application-managed data root".into(),
            });
        }
        Ok(())
    })?;
    drop(snapshot);
    let user_database = crate::data_root::user_data_dir().join("state.sqlite");
    if !user_database.starts_with(&source_root) {
        scope.external_dependencies.push(ExternalDependency {
            kind: "user_database".into(),
            location: user_database.display().to_string(),
            reason: "the global user database is outside this workspace application backup scope"
                .into(),
        });
    }
    if let Some(environment) = runtime
        .task_runtime()
        .and_then(|store| store.project_environment())
    {
        let location = serde_json::to_string(&environment.location)?;
        scope.external_dependencies.push(ExternalDependency {
            kind: "project_environment".into(),
            location,
            reason: "project source files must be reconnected explicitly".into(),
        });
    } else {
        scope.external_dependencies.push(ExternalDependency {
            kind: "workspace_execution_environment".into(),
            location: runtime.execution_scope().root().display().to_string(),
            reason: "project files and execution environment are not managed application data"
                .into(),
        });
    }
    let mut dependencies = BTreeSet::new();
    scope.external_dependencies.retain(|dependency| {
        dependencies.insert((
            dependency.kind.clone(),
            dependency.location.clone(),
            dependency.reason.clone(),
        ))
    });
    let manifest = ApplicationBackupManifest {
        schema_version: SCHEMA_VERSION,
        scopes: vec![scope],
    };
    let path = root.join(MANIFEST_PATH);
    fs::create_dir_all(
        path.parent()
            .context("application backup manifest parent")?,
    )?;
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)?;
    file.write_all(&serde_json::to_vec_pretty(&manifest)?)?;
    file.sync_all()?;
    sync_tree_directories(root, root)?;
    ensure!(
        VerifiedApplicationBackup::open_restored_root(root)?.is_some(),
        "created application backup did not verify"
    );
    staging.publish(&destination)
}

/// Install a verified bundle into a new app data root without replacing files.
/// The manifest remains in the root and is consumed by a later captured runtime.
pub fn restore_application_backup(
    package_root: impl AsRef<Path>,
    destination_root: impl AsRef<Path>,
) -> anyhow::Result<ApplicationBackupRestore> {
    let verified = VerifiedApplicationBackup::open_restored_root(package_root)?
        .ok_or_else(|| anyhow::anyhow!("application backup manifest is absent"))?;
    let (parent, destination) = destination_path(destination_root.as_ref())?;
    ensure!(
        !destination.starts_with(&verified.data_root)
            && !verified.data_root.starts_with(&destination),
        "restore destination and package root may not contain each other"
    );
    let staging = StagingDirectory::create(&parent, "application-restore")?;
    let staged_root = staging.path.as_path();
    let scope = verified.scope();
    let source = verified.data_root.join(&scope.database.relative_path);
    let target = staged_root.join(&scope.database.relative_path);
    let (bytes, sha) = copy_new_verified(&source, &target)?;
    ensure!(
        bytes == scope.database.bytes && sha.eq_ignore_ascii_case(&scope.database.sha256),
        "restored SQLite snapshot differs from its package manifest"
    );
    for file in &scope.managed_files {
        copy_manifest_file(&verified.data_root, staged_root, file)?;
    }
    if let Some(memory_files) = &scope.memory_files {
        for (name, declaration) in memory_files.entries() {
            if let Some(bytes) = read_packaged_memory(&verified.data_root, name, declaration)? {
                write_new_synced(&staged_root.join(name), &bytes)?;
            }
        }
    }
    let destination_manifest = staged_root.join(MANIFEST_PATH);
    fs::create_dir_all(
        destination_manifest
            .parent()
            .context("restored manifest parent")?,
    )?;
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&destination_manifest)?;
    output.write_all(&serde_json::to_vec_pretty(&verified.manifest)?)?;
    output.sync_all()?;
    sync_tree_directories(staged_root, staged_root)?;
    ensure!(
        VerifiedApplicationBackup::open_restored_root(staged_root)?.is_some(),
        "restored application bundle did not verify"
    );
    let data_root = staging.publish(&destination)?;
    let external_dependencies = &verified.scope().external_dependencies;
    let has_remote_project = external_dependencies.iter().any(|dependency| {
        matches!(
            dependency.project_location(),
            Some(crate::workspace::ProjectLocation::Ssh { .. })
        )
    });
    let external_dependencies = external_dependencies
        .iter()
        .map(|dependency| RestoredExternalDependency {
            status: dependency.restore_status(has_remote_project),
            dependency: dependency.clone(),
        })
        .collect();
    Ok(ApplicationBackupRestore {
        data_root,
        external_dependencies,
        memory_files: verified.scope().memory_files.clone(),
    })
}

fn collect_managed_root(
    source_root: &Path,
    bundle_root: &Path,
    scope_id: &str,
    kind: ManagedFileKind,
    source_directory: &Path,
    excluded_root: Option<&Path>,
    manifest: &mut Vec<ManagedFile>,
) -> anyhow::Result<()> {
    let metadata = match fs::symlink_metadata(source_directory) {
        Ok(value) => value,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    ensure!(
        metadata.is_dir() && !metadata.file_type().is_symlink(),
        "application-managed directory is not an owned directory: {}",
        source_directory.display()
    );
    let canonical_source = fs::canonicalize(source_directory)?;
    ensure!(
        canonical_source.starts_with(source_root),
        "application-managed directory escaped its captured data root"
    );
    let canonical_excluded = excluded_root.map(fs::canonicalize).transpose()?;
    let category = match kind {
        ManagedFileKind::Attachment => "attachments",
        ManagedFileKind::UserInput => "user-input",
        ManagedFileKind::ToolOutput => "tool-output",
    };
    let base = PathBuf::from("application-backup")
        .join("files")
        .join(safe_component(scope_id))
        .join(category);
    collect_directory(
        source_root,
        bundle_root,
        &canonical_source,
        &canonical_source,
        &base,
        kind,
        canonical_excluded.as_deref(),
        manifest,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "the recursive copy keeps source containment and output roots explicit"
)]
fn collect_directory(
    source_root: &Path,
    bundle_root: &Path,
    source_base: &Path,
    current: &Path,
    package_base: &Path,
    kind: ManagedFileKind,
    excluded_root: Option<&Path>,
    manifest: &mut Vec<ManagedFile>,
) -> anyhow::Result<()> {
    for entry in fs::read_dir(current)? {
        let entry = entry?;
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path)?;
        ensure!(
            !metadata.file_type().is_symlink(),
            "app-managed tree contains a symlink: {}",
            path.display()
        );
        if excluded_root.is_some_and(|excluded| path == excluded) {
            continue;
        }
        if metadata.is_dir() {
            let nested = path.strip_prefix(source_base)?;
            collect_directory(
                source_root,
                bundle_root,
                source_base,
                &path,
                package_base,
                kind,
                excluded_root,
                manifest,
            )
            .with_context(|| format!("scan managed directory {}", nested.display()))?;
            continue;
        }
        ensure!(
            metadata.is_file(),
            "app-managed tree contains a non-file: {}",
            path.display()
        );
        let source = fs::canonicalize(&path)?;
        ensure!(
            source.starts_with(source_root),
            "managed file escaped app data root"
        );
        let relative_source = path.strip_prefix(source_base)?;
        let relative_path = package_base.join(relative_source);
        let (bytes, sha256) = digest_file(&source)?;
        append_managed_file(
            &source,
            bundle_root,
            ManagedFile {
                kind,
                original_path: path,
                relative_path,
                bytes,
                sha256,
            },
            manifest,
        )?;
    }
    Ok(())
}

fn safe_component(value: &str) -> String {
    hex::encode(Sha256::digest(value.as_bytes()))
}

fn sync_directory(path: &Path) -> anyhow::Result<()> {
    File::open(path)?.sync_all()?;
    Ok(())
}

struct StagingDirectory {
    path: PathBuf,
    published: bool,
}

impl StagingDirectory {
    fn create(parent: &Path, name: &str) -> anyhow::Result<Self> {
        let path = parent.join(format!(".{name}.staging-{}", uuid::Uuid::new_v4()));
        // The published bundle keeps the staging directory's permissions.
        echo_agent::utils::fs::create_private_directory(&path)?;
        Ok(Self {
            path,
            published: false,
        })
    }

    fn publish(mut self, destination: &Path) -> anyhow::Result<PathBuf> {
        match fs::symlink_metadata(destination) {
            Ok(_) => anyhow::bail!(
                "application backup destination already exists: {}",
                destination.display()
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        rename_directory_noreplace(&self.path, destination)?;
        self.published = true;
        sync_directory(
            destination
                .parent()
                .ok_or_else(|| anyhow::anyhow!("application backup destination has no parent"))?,
        )?;
        Ok(destination.to_path_buf())
    }
}

impl Drop for StagingDirectory {
    fn drop(&mut self) {
        if !self.published {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

fn destination_path(requested: &Path) -> anyhow::Result<(PathBuf, PathBuf)> {
    let name = requested
        .file_name()
        .filter(|name| !name.is_empty())
        .ok_or_else(|| anyhow::anyhow!("application backup destination must name a directory"))?;
    let parent = requested.parent().unwrap_or_else(|| Path::new("."));
    let parent = fs::canonicalize(parent)?;
    let destination = parent.join(name);
    match fs::symlink_metadata(&destination) {
        Ok(_) => anyhow::bail!(
            "application backup destination already exists: {}",
            destination.display()
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok((parent, destination))
}

#[cfg(target_os = "macos")]
fn rename_directory_noreplace(source: &Path, destination: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;

    unsafe extern "C" {
        fn renamex_np(
            from: *const std::ffi::c_char,
            to: *const std::ffi::c_char,
            flags: u32,
        ) -> std::ffi::c_int;
    }

    // Xcode's macOS SDK sys/stdio.h defines RENAME_EXCL as 0x4.
    let source = CString::new(source.as_os_str().as_bytes()).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "application backup source path contains a NUL",
        )
    })?;
    let destination = CString::new(destination.as_os_str().as_bytes()).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "application backup destination path contains a NUL",
        )
    })?;
    // SAFETY: both CStrings remain alive for the call and contain terminated paths.
    let result = unsafe { renamex_np(source.as_ptr(), destination.as_ptr(), 0x4) };
    if result == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(target_os = "linux")]
fn rename_directory_noreplace(source: &Path, destination: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;

    unsafe extern "C" {
        fn renameat2(
            old_dirfd: std::ffi::c_int,
            old_path: *const std::ffi::c_char,
            new_dirfd: std::ffi::c_int,
            new_path: *const std::ffi::c_char,
            flags: u32,
        ) -> std::ffi::c_int;
    }

    // Linux UAPI defines AT_FDCWD=-100 and RENAME_NOREPLACE=1.
    let source = CString::new(source.as_os_str().as_bytes()).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "application backup source path contains a NUL",
        )
    })?;
    let destination = CString::new(destination.as_os_str().as_bytes()).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "application backup destination path contains a NUL",
        )
    })?;
    // SAFETY: both CStrings remain alive for the call and contain terminated paths.
    let result = unsafe { renameat2(-100, source.as_ptr(), -100, destination.as_ptr(), 1) };
    if result == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(windows)]
fn rename_directory_noreplace(source: &Path, destination: &Path) -> std::io::Result<()> {
    #[link(name = "Kernel32")]
    unsafe extern "system" {
        fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
    }

    let source = windows_wide_path(source.as_os_str())?;
    let destination = windows_wide_path(destination.as_os_str())?;
    // Omitting MOVEFILE_REPLACE_EXISTING preserves no-replace semantics.
    const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
    // SAFETY: both vectors remain alive and contain UTF-16 paths with a final NUL.
    let result = unsafe {
        MoveFileExW(
            source.as_ptr(),
            destination.as_ptr(),
            MOVEFILE_WRITE_THROUGH,
        )
    };
    if result != 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(windows)]
fn windows_wide_path(path: &OsStr) -> std::io::Result<Vec<u16>> {
    use std::os::windows::ffi::OsStrExt;

    let wide = path.encode_wide().collect::<Vec<_>>();
    if wide.contains(&0) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "application backup path contains a NUL",
        ));
    }
    Ok(wide.into_iter().chain(Some(0)).collect())
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
fn rename_directory_noreplace(_: &Path, _: &Path) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "atomic no-replace directory publication is unsupported on this platform",
    ))
}

#[cfg(test)]
mod tests;
