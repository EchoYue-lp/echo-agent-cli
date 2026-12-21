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
mod tests {
    use super::*;
    use crate::state::sqlite::{conversation_store, runtime_state_store};
    use crate::state::transcript::TranscriptStore;
    use echo_agent::sqlite::SqliteDatabase;

    fn open_backup_test_database(
        path: impl AsRef<Path>,
        generation: &str,
        workspace: &str,
    ) -> anyhow::Result<SqliteDatabase> {
        Ok(TranscriptStore::open(path.as_ref(), generation, workspace)?
            .database()
            .clone())
    }

    struct ObservedSessionApproval(std::sync::atomic::AtomicUsize);

    impl echo_agent::human_loop::HumanLoopProvider for ObservedSessionApproval {
        fn request(
            &self,
            request: echo_agent::human_loop::HumanLoopRequest,
        ) -> futures::future::BoxFuture<
            '_,
            echo_agent::error::Result<echo_agent::human_loop::HumanLoopResponse>,
        > {
            Box::pin(async move {
                if request.tool_name.as_deref() != Some("shell")
                    || request.session_id.as_deref() != Some("copy-conversation")
                {
                    return Err(echo_agent::error::ReactError::Other(
                        "unexpected approval request".into(),
                    ));
                }
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(
                    echo_agent::human_loop::HumanLoopResponse::ApprovedWithScope {
                        scope: echo_agent::human_loop::ApprovalScope::SessionTool,
                    },
                )
            })
        }
    }

    struct SilentChatSink;

    impl crate::chat_driver::ChatSink for SilentChatSink {
        fn on_event(&self, _: crate::chat_driver::ChatDriverEvent) -> bool {
            true
        }
    }

    async fn run_copy_permission_tool(
        database: &echo_agent::sqlite::SqliteDatabase,
        permissions: &Arc<echo_agent::human_loop::service::PermissionService>,
        project: &Path,
        turn: &str,
    ) -> anyhow::Result<bool> {
        use echo_agent::agent::{Agent, AgentEvent, AgentInvocationContext, CancellationToken};
        use echo_agent::tools::ExternalRunContext;
        use futures::StreamExt;

        let conversation = "copy-conversation";
        let workspace = "workspace-test";
        let identity = echo_agent::agent::EventIdentity::for_chat(
            Some(conversation.into()),
            turn,
            turn,
            None,
        )?
        .with_execution_id(turn)?;
        let resources = Arc::new(crate::chat_resources::ChatResources {
            notification_source: None,
            execution_scope: crate::workspace::WorkspaceExecutionScope::workspace(
                &crate::workspace::WorkspaceId::from_name(workspace),
                project.to_path_buf(),
            ),
            workspace_io_receipt: None,
            pool: None,
            store: Some(Arc::new(
                crate::tasks::task_runtime::TaskRuntimeStore::open_for_workspace_sqlite(
                    database.clone(),
                    workspace,
                )?,
            )),
            sink: Arc::new(SilentChatSink),
            webhook_emitter: None,
            conv_id: Some(conversation.into()),
            root_message_id: turn.into(),
            attachments: Vec::new(),
            cancel: CancellationToken::new(),
            review_integration: None,
            memory_generation: None,
            human_loop_provider: None,
        });
        let scope =
            crate::chat_resources::ChatToolExecutionScope::capture_root(resources, identity)
                .map_err(anyhow::Error::msg)?;
        let call = format!("{turn}-shell");
        let agent = echo_agent::agent::ReactAgentBuilder::new()
            .model("test-model")
            .conversation_id(conversation)
            .working_dir(project.to_path_buf())
            .conversation_store(conversation_store(database.clone())?)
            .state_store(runtime_state_store(database.clone())?)
            .permission_service(permissions.clone())
            .tool(Box::new(
                echo_agent::tools::shell::ShellTool::new()
                    .with_command_policy(Arc::new(crate::permission::EkoCommandPolicy))
                    .with_sandbox(Arc::new(
                        echo_agent::sandbox::SandboxManager::local_sandbox(),
                    )),
            ))
            .llm_client(Arc::new(
                echo_agent::testing::MockLlmClient::new()
                    .then_tool_call(
                        &call,
                        "shell",
                        r#"{"command":"printf '%s\\n' effect >> effects.txt","timeout":10}"#,
                    )
                    .with_response("done"),
            ))
            .build()?;
        let mut stream = agent
            .execute_stream_with_invocation_context(
                "Run the bounded permission fixture",
                CancellationToken::new(),
                AgentInvocationContext {
                    tool_execution_scope: Some(scope),
                    runtime: Some(ExternalRunContext {
                        conversation_id: Some(conversation.into()),
                        turn_id: Some(turn.into()),
                        execution_id: Some(turn.into()),
                        message_id: Some(turn.into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await?;
        let mut observed = None;
        while let Some(event) = stream.next().await {
            if let AgentEvent::ToolResult {
                call_id, result, ..
            } = event?
                && call_id == call
            {
                ensure!(
                    observed.replace(result.success).is_none(),
                    "duplicate Shell result"
                );
            }
        }
        let success = observed.context("Shell result did not reach the stream")?;
        let repository =
            crate::tool_execution::ToolExecutionRepository::from_database(database.clone())?;
        let owner = crate::tool_execution::ToolExecutionOwner::Chat {
            message_id: turn.into(),
        };
        let summary = repository
            .checked_summary_for(workspace, &owner, &call)?
            .context("original database lacks its Shell result")?;
        ensure!(
            summary.status
                == if success {
                    crate::tool_execution::ToolExecutionStatus::Succeeded
                } else {
                    crate::tool_execution::ToolExecutionStatus::Failed
                }
        );
        Ok(success)
    }

    #[tokio::test]
    async fn shell_approval_and_denial_history_distinguish_copied_and_restored_owners()
    -> anyhow::Result<()> {
        use echo_agent::human_loop::service::PermissionService;
        use echo_agent::memory::{EnsureConversationProjectionRequest, NewConversation};
        use echo_agent::tools::permission::PermissionMode;
        use std::sync::atomic::Ordering;

        let temp = tempfile::tempdir()?;
        let project = temp.path().join("project");
        fs::create_dir(&project)?;
        let generation = "backup-test-generation";
        let workspace = "workspace-test";
        let original =
            open_backup_test_database(temp.path().join("original.sqlite"), generation, workspace)?;
        crate::state::sqlite::ensure_workspace_schema(&original)?;
        let authority = conversation_store(original.clone())?
            .ensure_projection_epoch(EnsureConversationProjectionRequest {
                conversation: NewConversation {
                    conversation_id: "copy-conversation".into(),
                    user_id: "fixture".into(),
                    agent_type: None,
                    title: None,
                },
                expected_tombstone_epoch: None,
            })
            .await?
            .authority;
        let package_root = temp.path().join("package");
        fs::create_dir_all(package_root.join("application-backup"))?;
        let snapshot = original.backup_to(package_root.join("state.sqlite"))?;
        let (bytes, sha256) = digest_file(&snapshot.path)?;
        let manifest = ApplicationBackupManifest {
            schema_version: LEGACY_SCHEMA_VERSION,
            scopes: vec![ApplicationBackupScope {
                scope_id: workspace.into(),
                database: BackupDatabase {
                    relative_path: PathBuf::from("state.sqlite"),
                    database_id: snapshot.database_id,
                    database_kind: snapshot.database_kind,
                    workspace_id: snapshot.workspace_id,
                    product_data_generation: snapshot.product_data_generation,
                    format_version: snapshot.format_version,
                    bytes,
                    sha256,
                },
                managed_files: Vec::new(),
                external_dependencies: Vec::new(),
                memory_files: None,
            }],
        };
        fs::write(
            package_root.join(MANIFEST_PATH),
            serde_json::to_vec(&manifest)?,
        )?;
        let direct_copy_path = temp.path().join("copy.sqlite");
        fs::copy(&snapshot.path, &direct_copy_path)?;
        let restored_root = temp.path().join("restored");
        restore_application_backup(&package_root, &restored_root)?;
        let copy = open_backup_test_database(direct_copy_path, generation, workspace)?;
        let restored =
            open_backup_test_database(restored_root.join("state.sqlite"), generation, workspace)?;
        for database in [&copy, &restored] {
            ensure!(!database.same_owner(&original));
            ensure!(database.database_id() == original.database_id());
            ensure!(database.product_data_generation() == original.product_data_generation());
            let loaded = conversation_store(database.clone())?
                .get_projection_authority("copy-conversation")
                .await?;
            ensure!(loaded.as_ref() == Some(&authority));
        }
        ensure!(!copy.same_owner(&restored));
        let effects = project.join("effects.txt");
        ensure!(!effects.exists(), "backup or restore executed a tool");

        let approvals = Arc::new(ObservedSessionApproval(0.into()));
        let permissions = Arc::new(
            PermissionService::from_provider(approvals.clone())
                .with_mode(PermissionMode::StrictConfirm),
        );
        for (database, turn, expected_requests) in [
            (&original, "original-approval", 1),
            (&original, "original-repeat", 1),
            (&copy, "copy-approval", 2),
            (&restored, "restored-approval", 3),
        ] {
            ensure!(run_copy_permission_tool(database, &permissions, &project, turn).await?);
            ensure!(
                approvals.0.load(Ordering::SeqCst) == expected_requests,
                "approval scope changed in {turn}"
            );
        }

        let refusals = Arc::new(ObservedSessionApproval(0.into()));
        let permissions = Arc::new(
            PermissionService::from_provider(refusals.clone()).with_mode(PermissionMode::DontAsk),
        );
        for (database, turn) in [
            (&original, "original-denial-1"),
            (&original, "original-denial-2"),
            (&original, "original-denial-3"),
            (&copy, "copy-denial"),
            (&restored, "restored-denial"),
        ] {
            ensure!(!run_copy_permission_tool(database, &permissions, &project, turn).await?);
            ensure!(
                refusals.0.load(Ordering::SeqCst) == 0,
                "denial history escaped its owner in {turn}"
            );
        }
        ensure!(
            run_copy_permission_tool(&original, &permissions, &project, "original-fallback")
                .await?
        );
        ensure!(
            refusals.0.load(Ordering::SeqCst) == 1,
            "original denial history did not survive three turns"
        );
        ensure!(fs::read_to_string(effects)? == "effect\n".repeat(5));
        ensure!(
            digest_file(&snapshot.path)? == (bytes, manifest.scopes[0].database.sha256.clone())
        );
        Ok(())
    }

    fn package(root: &Path) -> anyhow::Result<(PathBuf, PathBuf, PathBuf, PathBuf)> {
        let database_path = root.join("state.sqlite");
        let source = tempfile::tempdir_in(root.parent().context("package fixture parent")?)?;
        let database = open_backup_test_database(
            source.path().join("state.sqlite"),
            "backup-test-generation",
            "workspace-test",
        )?;
        crate::state::sqlite::ensure_workspace_schema(&database)?;
        database.backup_to(&database_path)?;
        drop(database);

        let package_scope =
            PathBuf::from("application-backup/files").join(safe_component("workspace-test"));
        let original = PathBuf::from("/source-unavailable/uploads/attachment.bin");
        let relative = package_scope.join("attachments/attachment.bin");
        let stored = root.join(&relative);
        fs::create_dir_all(stored.parent().context("attachment parent")?)?;
        fs::write(&stored, b"application managed attachment")?;
        let user_input_original =
            PathBuf::from("/source-unavailable/artifacts/user-input/conversation/turn/spill.txt");
        let user_input_relative = package_scope.join("user-input/conversation/turn/spill.txt");
        let user_input_stored = root.join(&user_input_relative);
        fs::create_dir_all(user_input_stored.parent().context("user input parent")?)?;
        fs::write(&user_input_stored, b"spilled user input")?;
        let tool_output_original =
            PathBuf::from("/source-unavailable/artifacts/tool-output/output.txt");
        let tool_output_relative = package_scope.join("tool-output/output.txt");
        let tool_output_stored = root.join(&tool_output_relative);
        fs::create_dir_all(tool_output_stored.parent().context("tool output parent")?)?;
        fs::write(&tool_output_stored, b"packaged tool output")?;
        let receipt = inspect_application_snapshot(&database_path)?;
        let (db_bytes, db_sha256) = digest_file(&database_path)?;
        let (bytes, sha256) = digest_file(&stored)?;
        let (user_input_bytes, user_input_sha256) = digest_file(&user_input_stored)?;
        let (tool_output_bytes, tool_output_sha256) = digest_file(&tool_output_stored)?;
        let manifest = ApplicationBackupManifest {
            schema_version: LEGACY_SCHEMA_VERSION,
            scopes: vec![ApplicationBackupScope {
                scope_id: "workspace-test".into(),
                database: BackupDatabase {
                    relative_path: PathBuf::from("state.sqlite"),
                    database_id: receipt.database_id,
                    database_kind: receipt.database_kind,
                    workspace_id: receipt.workspace_id,
                    product_data_generation: receipt.product_data_generation,
                    format_version: receipt.format_version,
                    bytes: db_bytes,
                    sha256: db_sha256,
                },
                managed_files: vec![
                    ManagedFile {
                        kind: ManagedFileKind::Attachment,
                        original_path: original.clone(),
                        relative_path: relative,
                        bytes,
                        sha256,
                    },
                    ManagedFile {
                        kind: ManagedFileKind::UserInput,
                        original_path: user_input_original.clone(),
                        relative_path: user_input_relative,
                        bytes: user_input_bytes,
                        sha256: user_input_sha256,
                    },
                    ManagedFile {
                        kind: ManagedFileKind::ToolOutput,
                        original_path: tool_output_original,
                        relative_path: tool_output_relative,
                        bytes: tool_output_bytes,
                        sha256: tool_output_sha256,
                    },
                ],
                external_dependencies: Vec::new(),
                memory_files: None,
            }],
        };
        let manifest_path = root.join(MANIFEST_PATH);
        fs::create_dir_all(manifest_path.parent().context("manifest parent")?)?;
        fs::write(&manifest_path, serde_json::to_vec(&manifest)?)?;
        Ok((original, stored, user_input_original, user_input_stored))
    }

    #[test]
    fn verified_manifest_resolves_managed_files_after_original_path_is_unavailable()
    -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let package_root = temp.path().join("package");
        fs::create_dir(&package_root)?;
        let (original, stored, user_input_original, user_input_stored) = package(&package_root)?;
        assert!(!original.exists());

        let verified = VerifiedApplicationBackup::open_restored_root(&package_root)?
            .context("verified package missing")?;
        let (byte_length, sha256) = digest_file(&stored)?;
        let resolved = verified
            .resolve(ManagedFileKind::Attachment, &original, byte_length, &sha256)?
            .context("manifest mapping missing")?;
        assert_eq!(resolved.path, fs::canonicalize(&stored)?);
        assert!(resolved.root.ends_with("attachments"));
        assert!(resolved.path.starts_with(&resolved.root));
        assert_eq!(resolved.byte_length, byte_length);
        assert_eq!(resolved.sha256, sha256);
        assert!(
            verified
                .resolve_declared(ManagedFileKind::Attachment, &original)?
                .is_some()
        );
        assert!(
            verified
                .resolve_declared(ManagedFileKind::ToolOutput, &original)
                .is_err()
        );
        let (user_input_bytes, user_input_sha256) = digest_file(&user_input_stored)?;
        let user_input = VerifiedApplicationFileResolver::resolve(
            verified.as_ref(),
            ManagedFileKind::UserInput,
            &user_input_original,
            user_input_bytes,
            &user_input_sha256,
        )?
        .context("manifest user-input spill mapping missing")?;
        assert_eq!(user_input.path, fs::canonicalize(user_input_stored)?);
        assert!(user_input.root.ends_with("user-input"));
        assert!(user_input.path.starts_with(&user_input.root));
        let tool_output_original =
            PathBuf::from("/source-unavailable/artifacts/tool-output/output.txt");
        let tool_output_sha256 = &verified.manifest().scopes[0]
            .managed_files
            .iter()
            .find(|file| file.kind == ManagedFileKind::ToolOutput)
            .context("tool output manifest declaration")?
            .sha256;
        let tool_output_ref = VerifiedApplicationFileResolver::resolve_artifact_reference(
            verified.as_ref(),
            &tool_output_original,
            Some(tool_output_sha256),
        )?
        .context("manifest tool-output mapping missing")?;
        assert!(tool_output_ref.root.ends_with("tool-output"));
        let artifact_ref = VerifiedApplicationFileResolver::resolve_artifact_reference(
            verified.as_ref(),
            &user_input_original,
            Some(&user_input_sha256),
        )?
        .context("Framework artifact hook missed the captured user-input spill")?;
        assert_eq!(artifact_ref, user_input);
        assert!(
            VerifiedApplicationFileResolver::resolve_artifact_reference(
                verified.as_ref(),
                &user_input_original,
                Some("00".repeat(32).as_str()),
            )
            .is_err()
        );
        assert!(
            verified
                .resolve(
                    ManagedFileKind::Attachment,
                    &original,
                    byte_length + 1,
                    &sha256,
                )
                .is_err()
        );

        let current_attachment = package_root.join("uploads/live.txt");
        let current_user_input = package_root.join("artifacts/user-input/c/new.txt");
        let current_tool_output = package_root.join("artifacts/tool-output/new.txt");
        fs::create_dir_all(current_attachment.parent().context("live uploads")?)?;
        fs::create_dir_all(current_user_input.parent().context("live user input")?)?;
        fs::create_dir_all(current_tool_output.parent().context("live tool output")?)?;
        fs::write(&current_attachment, b"new upload")?;
        fs::write(&current_user_input, b"new input spill")?;
        fs::write(&current_tool_output, b"new tool output")?;
        let current_attachment_ref = VerifiedApplicationFileResolver::resolve_declared(
            verified.as_ref(),
            ManagedFileKind::Attachment,
            &current_attachment,
        )?
        .context("captured active-root upload was not readable")?;
        let current_tool_output_ref = VerifiedApplicationFileResolver::resolve_artifact_reference(
            verified.as_ref(),
            &current_tool_output,
            None,
        )?
        .context("captured active-root tool output was not readable")?;
        let current_user_input_ref = VerifiedApplicationFileResolver::resolve_artifact_reference(
            verified.as_ref(),
            &current_user_input,
            None,
        )?
        .context("captured active-root user-input spill was not readable")?;
        assert_eq!(fs::read(current_attachment_ref.path)?, b"new upload");
        assert_eq!(fs::read(current_tool_output_ref.path)?, b"new tool output");
        assert_eq!(fs::read(current_user_input_ref.path)?, b"new input spill");
        assert_eq!(
            current_attachment_ref.root,
            fs::canonicalize(package_root.join("uploads"))?
        );
        assert_eq!(
            current_user_input_ref.root,
            fs::canonicalize(package_root.join("artifacts/user-input"))?
        );
        assert_eq!(
            current_tool_output_ref.root,
            fs::canonicalize(package_root.join("artifacts"))?
        );
        assert!(
            VerifiedApplicationFileResolver::resolve_declared(
                verified.as_ref(),
                ManagedFileKind::Attachment,
                Path::new("/unavailable/old-source/outside-uploads.txt"),
            )?
            .is_none()
        );
        Ok(())
    }

    #[test]
    fn damaged_package_file_is_rejected_and_restore_does_not_overwrite_target() -> anyhow::Result<()>
    {
        let temp = tempfile::tempdir()?;
        let package_root = temp.path().join("package");
        fs::create_dir(&package_root)?;
        let (_, stored, _, _) = package(&package_root)?;
        fs::write(&stored, b"tampered managed file")?;
        assert!(VerifiedApplicationBackup::open_restored_root(&package_root).is_err());

        let bad_package = temp.path().join("bad-package");
        fs::create_dir(&bad_package)?;
        let (_, bad_stored, _, _) = package(&bad_package)?;
        fs::write(&bad_stored, b"tampered managed file")?;
        let target = temp.path().join("existing-target");
        fs::create_dir(&target)?;
        fs::write(target.join("keep"), b"original")?;
        let before = fs::read(target.join("keep"))?;
        assert!(restore_application_backup(&bad_package, &target).is_err());
        assert_eq!(fs::read(target.join("keep"))?, before);
        Ok(())
    }

    #[test]
    fn old_database_format_is_rejected_without_changing_the_source_package() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let bundle = temp.path().join("package");
        fs::create_dir(&bundle)?;
        let (original, managed_file, _, _) = package(&bundle)?;
        let manifest_path = bundle.join(MANIFEST_PATH);
        let mut manifest: ApplicationBackupManifest =
            serde_json::from_slice(&fs::read(&manifest_path)?)?;
        let old = SqliteDatabase::open_workspace_core(
            temp.path().join("old.sqlite"),
            "backup-test-generation",
            "workspace-test",
        )?;
        let snapshot = bundle.join("state.sqlite");
        fs::remove_file(&snapshot)?;
        let receipt = old.backup_to(&snapshot)?;
        let snapshot_before = digest_file(&snapshot)?;
        let file_before = digest_file(&managed_file)?;
        let database = &mut manifest.scopes[0].database;
        database.database_id = receipt.database_id;
        database.format_version = receipt.format_version;
        database.bytes = snapshot_before.0;
        database.sha256.clone_from(&snapshot_before.1);
        assert_ne!(database.format_version, FORMAT_VERSION);
        assert!(!original.exists());
        let error = inspect_application_snapshot(&snapshot)
            .expect_err("standalone inspection accepted an earlier database format");
        assert!(format!("{error:#}").contains("format version"));

        for version in [receipt.format_version, FORMAT_VERSION] {
            manifest.scopes[0].database.format_version = version;
            let manifest_before = serde_json::to_vec(&manifest)?;
            fs::write(&manifest_path, &manifest_before)?;
            let destination = temp.path().join("restored");
            let error = restore_application_backup(&bundle, &destination)
                .expect_err("restore accepted an earlier database format");
            assert!(format!("{error:#}").contains("format"));
            assert!(!destination.exists());
            assert_eq!(fs::read(&manifest_path)?, manifest_before);
            assert_eq!(digest_file(&snapshot)?, snapshot_before);
            assert_eq!(digest_file(&managed_file)?, file_before);
        }
        Ok(())
    }

    #[tokio::test]
    async fn compact_transcript_requires_its_managed_output_in_the_restore_package()
    -> anyhow::Result<()> {
        compact_package_requires_its_managed_output(false).await
    }

    #[tokio::test]
    async fn compact_checkpoint_requires_its_managed_output_in_the_restore_package()
    -> anyhow::Result<()> {
        compact_package_requires_its_managed_output(true).await
    }

    fn linked_tool_output(
        reference: &ToolOutputArtifactRef,
        preview: String,
    ) -> anyhow::Result<echo_agent::llm::types::Message> {
        use echo_agent::llm::types::{ContentPart, LinkedResource, Message, MessageContent};

        let bytes = reference.artifact_bytes;
        let sha256 = &reference.sha256;
        let mut message = Message::tool_result("call".into(), "shell".into(), preview.clone());
        message.content = MessageContent::Parts(vec![
            ContentPart::Text { text: preview },
            ContentPart::ResourceLink {
                resource: Box::new(LinkedResource {
                    annotations: None,
                    description: None,
                    mime_type: None,
                    name: "shell output".into(),
                    size: Some(i64::try_from(bytes)?),
                    title: None,
                    uri: format!("echo-tool-output:sha256:{sha256}"),
                    meta: Some(serde_json::json!({"echo_tool_output_artifact": {
                        "version": 1, "call_id": "call", "tool_name": "shell",
                        "reference": reference, "text_reference": null
                    }})),
                }),
            },
        ]);
        Ok(message)
    }

    async fn save_checkpoint_output(
        store: &TranscriptStore,
        message: echo_agent::llm::types::Message,
    ) -> anyhow::Result<()> {
        use crate::state::{CheckpointOutcome, CheckpointWrite};
        use echo_agent::{
            llm::types::{FunctionCall, Message, ToolCall},
            state::AgentCheckpoint,
        };
        let mut checkpoint = AgentCheckpoint::new("runtime");
        checkpoint.payload.messages = vec![
            Message::assistant_with_tools(vec![ToolCall {
                provider_source: None,
                id: "call".into(),
                call_type: "function".into(),
                function: FunctionCall {
                    name: "shell".into(),
                    arguments: "{}".into(),
                },
            }]),
            message,
        ];
        let outcome = store
            .runtime_store()?
            .compare_and_save(
                None,
                CheckpointWrite {
                    conversation_id: "chat".into(),
                    epoch: 1,
                    expected_revision: 0,
                    operation_id: "save".into(),
                    checkpoint,
                    transcript_keys: vec![None, None],
                },
            )
            .await?;
        assert_eq!(outcome, CheckpointOutcome::Updated(1));
        Ok(())
    }

    async fn compact_package_requires_its_managed_output(
        checkpoint_only: bool,
    ) -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let source = temp.path().join("source");
        let bundle = temp.path().join("bundle");
        fs::create_dir(&source)?;
        fs::create_dir(&bundle)?;
        let store = TranscriptStore::open(&source.join("state.sqlite"), "generation", "scope")?;
        let database = store.database();
        crate::tasks::task_runtime::business_tables::ensure_task_runtime_schema(database)?;
        crate::chat_event_log::ensure_chat_event_schema(database)?;
        crate::tool_execution::ensure_tool_execution_schema(database)?;
        store.create_conversation("chat", 1)?;

        let body = b"original command output";
        let original_path = source.join("artifacts/output.txt");
        fs::create_dir(original_path.parent().context("fixture artifact parent")?)?;
        fs::write(&original_path, body)?;
        let bytes = u64::try_from(body.len())?;
        let sha256 = hex::encode(Sha256::digest(body));
        let reference = ToolOutputArtifactRef {
            path: original_path.clone(),
            artifact_bytes: bytes,
            payload_bytes: bytes,
            sha256: sha256.clone(),
            retention: "conversation_or_30d".into(),
        };
        let message = linked_tool_output(&reference, "captured preview".repeat(5_000))?;
        if checkpoint_only {
            save_checkpoint_output(&store, message).await?;
        } else {
            store.append("chat", 1, "message", message)?;
        }
        let database_path = bundle.join("state.sqlite");
        let receipt = database.backup_to(&database_path)?;
        let (database_bytes, database_sha) = digest_file(&database_path)?;
        drop(store);
        fs::rename(&source, temp.path().join("offline-source"))?;
        assert!(!original_path.exists());

        let mut manifest = ApplicationBackupManifest {
            schema_version: LEGACY_SCHEMA_VERSION,
            scopes: vec![ApplicationBackupScope {
                scope_id: "scope".into(),
                database: BackupDatabase {
                    relative_path: PathBuf::from("state.sqlite"),
                    database_id: receipt.database_id,
                    database_kind: receipt.database_kind,
                    workspace_id: receipt.workspace_id,
                    product_data_generation: receipt.product_data_generation,
                    format_version: receipt.format_version,
                    bytes: database_bytes,
                    sha256: database_sha.clone(),
                },
                managed_files: Vec::new(),
                external_dependencies: Vec::new(),
                memory_files: None,
            }],
        };
        let manifest_path = bundle.join(MANIFEST_PATH);
        fs::create_dir_all(manifest_path.parent().context("fixture manifest parent")?)?;
        fs::write(&manifest_path, serde_json::to_vec(&manifest)?)?;
        let destination = temp.path().join("restored");
        let error = restore_application_backup(&bundle, &destination)
            .expect_err("compact snapshot still refers to omitted tool output");
        assert!(format!("{error:#}").contains("managed file is missing from the backup"));
        assert!(!destination.exists());

        let relative_path = PathBuf::from("application-backup/files")
            .join(safe_component("scope"))
            .join("tool-output/output.txt");
        let packaged = bundle.join(&relative_path);
        fs::create_dir_all(packaged.parent().context("fixture package file parent")?)?;
        fs::write(&packaged, body)?;
        manifest.scopes[0].managed_files.push(ManagedFile {
            kind: ManagedFileKind::ToolOutput,
            original_path: original_path.clone(),
            relative_path,
            bytes,
            sha256: sha256.clone(),
        });
        fs::write(&manifest_path, serde_json::to_vec(&manifest)?)?;
        restore_application_backup(&bundle, &destination)?;
        let restored_store =
            TranscriptStore::open(&destination.join("state.sqlite"), "generation", "scope")?;
        let mapping = VerifiedApplicationBackup::capture_managed_files(
            &destination,
            restored_store.database(),
        )?
        .context("restored package lost its managed file mapping")?;
        let file = mapping
            .resolve(ManagedFileKind::ToolOutput, &original_path, bytes, &sha256)?
            .context("managed output did not resolve")?;
        assert_eq!(fs::read(file.path)?, body);
        if checkpoint_only {
            assert!(restored_store.load("chat", 1, "message")?.is_none());
            let checkpoint = restored_store
                .runtime_store()?
                .load(None, "chat", 1, "runtime")
                .await?
                .context("restored package lost its inline checkpoint messages")?;
            assert_eq!(checkpoint.checkpoint.restore_messages()?.len(), 2);
        } else {
            assert!(restored_store.load("chat", 1, "message")?.is_some());
        }

        manifest.scopes[0].database.format_version = echo_agent::sqlite::FORMAT_VERSION;
        fs::write(&manifest_path, serde_json::to_vec(&manifest)?)?;
        assert!(VerifiedApplicationBackup::open_restored_root(&bundle).is_err());
        assert_eq!(digest_file(&database_path)?, (database_bytes, database_sha));
        Ok(())
    }

    #[test]
    fn backup_rejects_ambiguous_managed_file_aliases() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let bundle = temp.path().join("package");
        fs::create_dir(&bundle)?;
        let (attachment, _, _, _) = package(&bundle)?;
        let manifest_path = bundle.join(MANIFEST_PATH);
        let manifest: ApplicationBackupManifest =
            serde_json::from_slice(&fs::read(&manifest_path)?)?;
        let scope = manifest.scopes.first().context("missing fixture scope")?;
        let mut ambiguous = manifest.clone();
        let user_input = scope
            .managed_files
            .iter()
            .position(|file| file.kind == ManagedFileKind::UserInput)
            .context("missing fixture user input")?;
        let tool_output = scope
            .managed_files
            .iter()
            .find(|file| file.kind == ManagedFileKind::ToolOutput)
            .context("missing fixture tool output")?;
        for duplicate in [attachment, tool_output.original_path.clone()] {
            ambiguous
                .scopes
                .first_mut()
                .and_then(|scope| scope.managed_files.get_mut(user_input))
                .context("missing user input alias")?
                .original_path = duplicate;
            let before = serde_json::to_vec(&ambiguous)?;
            fs::write(&manifest_path, &before)?;
            let target = temp.path().join("rejected-alias");
            let error = restore_application_backup(&bundle, &target)
                .expect_err("backup accepted an ambiguous managed file alias");
            assert!(format!("{error:#}").contains("ambiguous managed-file reference"));
            assert!(!target.exists());
            assert_eq!(fs::read(&manifest_path)?, before);
        }
        Ok(())
    }

    #[test]
    fn restore_reports_unavailable_external_dependencies() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let package_root = temp.path().join("package");
        fs::create_dir(&package_root)?;
        package(&package_root)?;
        let path = package_root.join(MANIFEST_PATH);
        let mut manifest: ApplicationBackupManifest = serde_json::from_slice(&fs::read(&path)?)?;
        let database = temp.path().join("missing-user.sqlite");
        manifest.scopes[0].external_dependencies = vec![
            ExternalDependency {
                kind: "user_database".into(),
                location: database.display().to_string(),
                reason: "user data is external".into(),
            },
            ExternalDependency {
                kind: "project_environment".into(),
                location: serde_json::to_string(&crate::workspace::ProjectLocation::Ssh {
                    host: "example.invalid".into(),
                    user: None,
                    port: None,
                    path: "/project".into(),
                })?,
                reason: "explicit reconnection is required".into(),
            },
        ];
        fs::write(&path, serde_json::to_vec(&manifest)?)?;
        let target = temp.path().join("restored");
        let result = serde_json::to_value(restore_application_backup(&package_root, &target)?)?;
        assert!(target.join("state.sqlite").is_file());
        assert_eq!(result.get("memory_files"), Some(&serde_json::Value::Null));
        assert_eq!(
            result.pointer("/external_dependencies/0/status"),
            Some(&serde_json::json!("missing"))
        );
        assert_eq!(
            result.pointer("/external_dependencies/1/status"),
            Some(&serde_json::json!("reconnect_required"))
        );
        Ok(())
    }

    #[test]
    fn memory_snapshot_detects_external_edits_and_file_creation() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let source = temp.path().join("source");
        let bundle = temp.path().join("bundle");
        fs::create_dir(&source)?;
        fs::create_dir(&bundle)?;
        let memory = source.join(HOT_MEMORY_FILE);
        let rules = source.join(LEARNED_RULES_FILE);
        fs::write(&memory, b"memory before snapshot")?;
        let result = capture_memory_snapshot(&source, &bundle, || {
            fs::write(&memory, b"memory during snapshot")?;
            Ok(())
        });
        assert!(format!("{:#}", result.unwrap_err()).contains("memory changed"));
        assert!(!bundle.join(HOT_MEMORY_FILE).exists());

        let result = capture_memory_snapshot(&source, &bundle, || {
            fs::write(&rules, b"rule created during snapshot")?;
            Ok(())
        });
        assert!(format!("{:#}", result.unwrap_err()).contains("memory changed"));
        assert!(!bundle.join(LEARNED_RULES_FILE).exists());
        Ok(())
    }

    #[test]
    fn backup_memory_v2_restores_current_files_and_rejects_damage() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let source = temp.path().join("source");
        let bundle = temp.path().join("package");
        fs::create_dir(&source)?;
        fs::create_dir(&bundle)?;
        let (original, _, _, _) = package(&bundle)?;
        let hot_memory = "仓库发布规则\n";
        let learned_rules = "# Rules\nConfirm production releases.\n";
        fs::write(source.join(HOT_MEMORY_FILE), hot_memory)?;
        fs::write(source.join(LEARNED_RULES_FILE), learned_rules)?;
        let (_, memory_files) = capture_memory_snapshot(&source, &bundle, || Ok(()))?;
        let manifest_path = bundle.join(MANIFEST_PATH);
        let mut manifest: ApplicationBackupManifest =
            serde_json::from_slice(&fs::read(&manifest_path)?)?;
        manifest.schema_version = SCHEMA_VERSION;
        manifest.scopes[0].memory_files = Some(memory_files.clone());
        fs::write(&manifest_path, serde_json::to_vec(&manifest)?)?;
        fs::remove_dir_all(&source)?;

        let restored = temp.path().join("restored");
        let receipt = restore_application_backup(&bundle, &restored)?;
        assert_eq!(receipt.memory_files, Some(memory_files));
        assert_eq!(
            fs::read_to_string(restored.join(HOT_MEMORY_FILE))?,
            hot_memory
        );
        assert_eq!(
            fs::read_to_string(restored.join(LEARNED_RULES_FILE))?,
            learned_rules
        );
        let verified =
            VerifiedApplicationBackup::open_restored_root(&restored)?.context("restored backup")?;
        assert!(
            verified
                .resolve_declared(ManagedFileKind::Attachment, &original)?
                .is_some()
        );

        let edited_memory = "Only ask before shipping to production.\n";
        fs::write(restored.join(HOT_MEMORY_FILE), edited_memory)?;
        fs::remove_file(restored.join(LEARNED_RULES_FILE))?;
        let next_bundle = temp.path().join("second-package");
        fs::create_dir(&next_bundle)?;
        package(&next_bundle)?;
        let (_, memory_files) = capture_memory_snapshot(&restored, &next_bundle, || Ok(()))?;
        assert_eq!(memory_files.learned_rules, BackupMemoryFile::Absent);
        let next_manifest_path = next_bundle.join(MANIFEST_PATH);
        let mut next_manifest: ApplicationBackupManifest =
            serde_json::from_slice(&fs::read(&next_manifest_path)?)?;
        next_manifest.schema_version = SCHEMA_VERSION;
        next_manifest.scopes[0].memory_files = Some(memory_files);
        fs::write(&next_manifest_path, serde_json::to_vec(&next_manifest)?)?;
        fs::remove_dir_all(restored)?;
        let second_restore = temp.path().join("second-restore");
        restore_application_backup(&next_bundle, &second_restore)?;
        assert_eq!(
            fs::read_to_string(second_restore.join(HOT_MEMORY_FILE))?,
            edited_memory
        );
        assert!(!second_restore.join(LEARNED_RULES_FILE).exists());

        let target = temp.path().join("must-not-publish");
        fs::write(next_bundle.join(LEARNED_RULES_FILE), b"undeclared rule")?;
        assert!(restore_application_backup(&next_bundle, &target).is_err());
        assert!(!target.exists());
        fs::remove_file(next_bundle.join(LEARNED_RULES_FILE))?;
        fs::write(next_bundle.join(HOT_MEMORY_FILE), b"wrong data")?;
        assert!(restore_application_backup(&next_bundle, &target).is_err());
        assert!(!target.exists());
        fs::remove_file(next_bundle.join(HOT_MEMORY_FILE))?;
        assert!(restore_application_backup(&next_bundle, &target).is_err());
        assert!(!target.exists());
        Ok(())
    }

    #[tokio::test]
    async fn startup_age_cleanup_preserves_referenced_input_and_output() -> anyhow::Result<()> {
        use crate::prepared_turn::{PreparedUserTurn, UserTurnInput};
        use crate::state::business_authority::BusinessRuntimeAuthority;
        use crate::tool_execution::{ToolExecutionOwner, ToolExecutionRepository};
        use echo_agent::agent::ToolInvocation;
        use echo_agent::memory::NewConversation;
        use echo_agent::tools::ToolResult;
        use echo_agent::tools::artifact::{
            ToolOutputArtifactConfig, ToolOutputArtifactIdentity, persist_tool_output,
        };

        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        let database =
            open_backup_test_database(root.join("state.sqlite"), "age-cleanup", "workspace-test")?;
        crate::state::sqlite::ensure_workspace_schema(&database)?;
        let artifacts = root.join("artifacts");
        let spills = artifacts.join("user-input");
        let conversations = conversation_store(database.clone())?;
        conversations
            .create_conversation(NewConversation {
                conversation_id: "conversation".into(),
                user_id: "fixture".into(),
                agent_type: None,
                title: None,
            })
            .await?;
        let prepared = PreparedUserTurn::build(UserTurnInput {
            text: &"备份保留原文".repeat(10_000),
            attachments: &[],
            spill_dir: &spills,
            conversation_id: Some("conversation"),
            turn_id: Some("turn"),
        })?;
        let input_path = prepared
            .resources
            .first()
            .context("input did not spill")?
            .path
            .clone();
        let stored = echo_agent::memory::project_message("conversation", &prepared.to_message()?)?;
        conversations
            .save_messages("conversation", &[stored])
            .await?;

        let output = persist_tool_output(
            ToolOutputArtifactConfig::new(&artifacts, "conversation_or_30d").threshold_bytes(1),
            ToolOutputArtifactIdentity {
                conversation_id: Some("conversation".into()),
                run_id: None,
                call_id: "call".into(),
                tool_name: "shell".into(),
            },
            "original output",
        )?
        .context("tool output did not spill")?;
        let output_path = output.path.clone();
        let repository = ToolExecutionRepository::from_database(database.clone())?;
        let owner = ToolExecutionOwner::Chat {
            message_id: "turn".into(),
        };
        repository.project_start(
            "workspace-test",
            owner.clone(),
            Some("conversation"),
            None,
            "call",
            &ToolInvocation {
                requested_name: "shell".into(),
                name: "shell".into(),
                requested_args: serde_json::json!({}),
                args: serde_json::json!({}),
                rewrites: Vec::new(),
            },
        )?;
        repository.project_finish(
            "workspace-test",
            &owner,
            "call",
            &ToolResult::success("output stored in artifact").with_artifact(output),
        )?;
        drop(repository);
        let orphan_input = spills.join("orphan.txt");
        let orphan_output = artifacts.join("orphan.log");
        let recent = artifacts.join("recent.log");
        for path in [&orphan_input, &orphan_output, &recent] {
            fs::write(path, "unreferenced")?;
        }
        for path in [&input_path, &output_path, &orphan_input, &orphan_output] {
            File::open(path)?
                .set_times(fs::FileTimes::new().set_modified(SystemTime::UNIX_EPOCH))?;
        }

        let owner = BusinessRuntimeAuthority::acquire_for_startup(&database, "workspace-test")?;
        assert!(input_path.is_file());
        assert_eq!(fs::read_to_string(output_path)?, "original output");
        assert!(!orphan_input.exists());
        assert!(!orphan_output.exists());
        assert!(recent.is_file());
        drop(owner);
        Ok(())
    }

    #[tokio::test]
    async fn startup_age_cleanup_keeps_checkpoint_only_output_and_refuses_bad_digest()
    -> anyhow::Result<()> {
        use crate::state::business_authority::BusinessRuntimeAuthority;

        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        let store = TranscriptStore::open(&root.join("state.sqlite"), "age-cleanup", "scope")?;
        let database = store.database();
        crate::state::sqlite::ensure_workspace_schema(database)?;
        store.create_conversation("chat", 1)?;

        let artifacts = root.join("artifacts");
        fs::create_dir(&artifacts)?;
        let output = artifacts.join("checkpoint-output.txt");
        let orphan = artifacts.join("orphan.txt");
        let body = b"checkpoint output";
        fs::write(&output, body)?;
        fs::write(&orphan, b"expired orphan")?;
        let bytes = u64::try_from(body.len())?;
        let reference = ToolOutputArtifactRef {
            path: output.clone(),
            artifact_bytes: bytes,
            payload_bytes: bytes,
            sha256: hex::encode(Sha256::digest(body)),
            retention: "conversation_or_30d".into(),
        };
        save_checkpoint_output(&store, linked_tool_output(&reference, "preview".into())?).await?;
        database.read_blocking(None, |connection| {
            let transcript_count: i64 = connection
                .query_row("SELECT COUNT(*) FROM echo_agent_message", [], |row| {
                    row.get(0)
                })
                .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
            assert_eq!(transcript_count, 0);
            Ok(())
        })?;

        for path in [&output, &orphan] {
            File::open(path)?
                .set_times(fs::FileTimes::new().set_modified(SystemTime::UNIX_EPOCH))?;
        }
        let owner = BusinessRuntimeAuthority::acquire_for_startup(database, "scope")?;
        assert_eq!(fs::read(&output)?, body);
        assert!(
            !orphan.exists(),
            "cleanup must remove a genuinely expired orphan"
        );
        drop(owner);

        fs::write(&orphan, b"expired orphan")?;
        File::open(&orphan)?
            .set_times(fs::FileTimes::new().set_modified(SystemTime::UNIX_EPOCH))?;
        database.transaction_blocking(None, |connection| {
            let changed = connection
                .execute(
                    "UPDATE echo_agent_runtime_checkpoint_message SET digest = zeroblob(32)
                     WHERE runtime_state_id = 'runtime' AND position = 1 AND inline_message IS NOT NULL",
                    [],
                )
                .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
            assert_eq!(changed, 1);
            Ok(())
        })?;
        let error = cleanup_expired_managed_artifacts(database)
            .expect_err("cleanup accepted a checkpoint message with an incorrect digest");
        assert!(
            format!("{error:#}").contains("checkpoint message digest disagrees with its content"),
            "{error:#}"
        );
        assert_eq!(fs::read(&output)?, body);
        assert_eq!(fs::read(&orphan)?, b"expired orphan");

        // Startup keeps the runtime available after skipping failed cleanup.
        let _owner = BusinessRuntimeAuthority::acquire_for_startup(database, "scope")?;
        assert_eq!(fs::read(&output)?, body);
        assert_eq!(fs::read(&orphan)?, b"expired orphan");
        Ok(())
    }

    #[tokio::test]
    async fn background_command_outputs_survive_cold_cleanup_and_are_required_in_backups()
    -> anyhow::Result<()> {
        use crate::chat_driver::ChatDriverEvent;
        use crate::chat_event_log::ChatEventLog;
        use crate::product_data_io::ProductDataIoService;
        use crate::state::business_authority::BusinessRuntimeAuthority;
        use crate::tasks::task_runtime::command_cells::CommandCellRuntimeService;
        use crate::tasks::task_runtime::{
            AttendedMode, DomainProfile, TaskRunStatus, TaskRuntimeStore,
        };
        use crate::workspace::{WorkspaceExecutionScope, WorkspaceId};
        use echo_agent::sandbox::{LocalConfig, LocalSandbox};
        use echo_agent::tools::artifact::{ToolOutputArtifactConfig, ToolOutputArtifactIdentity};
        use echo_agent::tools::cell::{CommandCellOwner, CommandCellRequest};

        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        let source = root.join("source");
        let artifacts = source.join("artifacts");
        fs::create_dir_all(&artifacts)?;
        let database_path = source.join("state.sqlite");
        let scope_id = "workspace-test";
        let generation = "backup-test-generation";
        let database = open_backup_test_database(&database_path, generation, scope_id)?;
        crate::state::sqlite::ensure_workspace_schema(&database)?;
        let initial_owner = BusinessRuntimeAuthority::acquire_for_startup(&database, scope_id)?;
        let chat_events = Arc::new(ChatEventLog::from_database(database.clone())?);
        let tasks = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
            database.clone(),
            scope_id,
        )?);
        tasks.create_run(
            "run",
            scope_id,
            "conversation",
            "run-root",
            DomainProfile::General,
            "retain command results",
            "fixture",
            AttendedMode::Attended,
        )?;
        tasks.transition_run("run", TaskRunStatus::Running)?;
        let service = CommandCellRuntimeService::new(
            Arc::new(LocalSandbox::new(LocalConfig {
                enable_os_sandbox: false,
                ..Default::default()
            })),
            chat_events.clone(),
            ProductDataIoService::new(),
        )
        .map_err(anyhow::Error::msg)?;
        let registry = service.scoped(
            WorkspaceExecutionScope::workspace(&WorkspaceId::from_name(scope_id), &root),
            Some(tasks.clone()),
        );
        let mut outputs = Vec::new();
        for (call, run_id, message) in [
            ("chat-call", None, "chat-root"),
            ("run-call", Some("run"), "run-root"),
        ] {
            let receipt = registry
                .launch(CommandCellRequest {
                    command: format!("printf 'complete command output for {call}'"),
                    working_dir: Some(root.display().to_string()),
                    owner: CommandCellOwner {
                        call_id: Some(call.into()),
                        run_id: run_id.map(str::to_owned),
                        conversation_id: Some("conversation".into()),
                        message_id: Some(message.into()),
                        turn_id: Some(message.into()),
                        ..Default::default()
                    },
                    output_artifacts: Some(
                        ToolOutputArtifactConfig::new(&artifacts, "conversation_or_30d")
                            .threshold_bytes(1),
                    ),
                    artifact_identity: Some(ToolOutputArtifactIdentity {
                        conversation_id: Some("conversation".into()),
                        run_id: run_id.map(str::to_owned),
                        call_id: call.into(),
                        tool_name: "shell".into(),
                    }),
                    ..Default::default()
                })
                .await?;
            let cell = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let cell = if let Some(run_id) = run_id {
                        tasks
                            .list_background_cells(run_id)?
                            .into_iter()
                            .find(|cell| cell.cell_id == receipt.cell_id && !cell.is_active())
                    } else {
                        chat_events
                            .replay(scope_id, Some("conversation"), message, 0)?
                            .events
                            .into_iter()
                            .find_map(|event| match event.payload {
                                ChatDriverEvent::CommandCellSettled { cell }
                                    if cell.cell_id == receipt.cell_id =>
                                {
                                    Some(*cell)
                                }
                                _ => None,
                            })
                    };
                    if let Some(cell) = cell {
                        return Ok::<_, anyhow::Error>(cell);
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await??;
            assert_eq!(cell.exit_code, Some(0));
            let path = PathBuf::from(cell.artifact_path.context("command output missing")?);
            let sha256 = cell.artifact_sha256.context("command output SHA missing")?;
            assert!(fs::read_to_string(&path)?.contains(call));
            assert_eq!(digest_file(&path)?.1, sha256);
            outputs.push(path);
        }
        service.shutdown().await.map_err(anyhow::Error::msg)?;
        tasks
            .shutdown_operations()
            .await
            .map_err(anyhow::Error::msg)?;
        drop(registry);
        drop(service);
        drop(tasks);
        drop(initial_owner);
        drop(chat_events);
        drop(database);

        let orphan = artifacts.join("unreferenced.log");
        fs::write(&orphan, "unreferenced")?;
        for path in outputs.iter().chain([&orphan]) {
            File::open(path)?
                .set_times(fs::FileTimes::new().set_modified(SystemTime::UNIX_EPOCH))?;
        }
        let database = open_backup_test_database(&database_path, generation, scope_id)?;
        let _owner = BusinessRuntimeAuthority::acquire_for_startup(&database, scope_id)?;
        assert_eq!(
            (outputs[0].is_file(), outputs[1].is_file(), orphan.exists()),
            (true, true, false),
            "startup must keep both command outputs and remove the old orphan"
        );

        let bundle = root.join("backup");
        fs::create_dir(&bundle)?;
        let manifest_path = bundle.join(MANIFEST_PATH);
        let relative_path = PathBuf::from("state.sqlite");
        let backup = database.backup_to(bundle.join(&relative_path))?;
        let (bytes, sha256) = digest_file(&backup.path)?;
        let mut managed_files = Vec::new();
        collect_managed_root(
            &source,
            &bundle,
            scope_id,
            ManagedFileKind::ToolOutput,
            &artifacts,
            None,
            &mut managed_files,
        )?;
        let mut manifest = ApplicationBackupManifest {
            schema_version: LEGACY_SCHEMA_VERSION,
            scopes: vec![ApplicationBackupScope {
                scope_id: scope_id.into(),
                database: BackupDatabase {
                    relative_path,
                    database_id: backup.database_id,
                    database_kind: backup.database_kind,
                    workspace_id: backup.workspace_id,
                    product_data_generation: backup.product_data_generation,
                    format_version: backup.format_version,
                    bytes,
                    sha256,
                },
                managed_files,
                external_dependencies: Vec::new(),
                memory_files: None,
            }],
        };
        fs::create_dir_all(manifest_path.parent().context("manifest parent")?)?;
        fs::write(&manifest_path, serde_json::to_vec(&manifest)?)?;
        let unavailable = root.join("source-unavailable");
        drop(_owner);
        drop(database);
        fs::rename(&source, &unavailable)?;
        let restored = root.join("restored");
        restore_application_backup(&bundle, &restored)?;
        let installed = VerifiedApplicationBackup::open_restored_root(&restored)?
            .context("restored command outputs missing")?;
        for path in outputs {
            let file = installed
                .resolve_artifact_reference(&path, None)?
                .context("original command output path did not resolve")?;
            let index = manifest.scopes[0]
                .managed_files
                .iter()
                .position(|file| file.original_path == path)
                .context("command output missing from fixture manifest")?;
            let entry = manifest.scopes[0].managed_files.remove(index);
            let packaged_file = bundle.join(&entry.relative_path);
            fs::remove_file(&packaged_file)?;
            fs::write(&manifest_path, serde_json::to_vec(&manifest)?)?;
            let rejected = root.join("rejected");
            let error = restore_application_backup(&bundle, &rejected)
                .expect_err("backup omitted a persisted command output");
            assert!(format!("{error:#}").contains("managed file is missing from the backup"));
            assert!(!rejected.exists());
            fs::copy(file.path, packaged_file)?;
            manifest.scopes[0].managed_files.insert(index, entry);
            fs::write(&manifest_path, serde_json::to_vec(&manifest)?)?;
        }
        let snapshot_path = bundle.join("state.sqlite");
        let snapshot = Connection::open(&snapshot_path)?;
        let (cell_id, payload_content_id): (String, String) = snapshot.query_row(
            "SELECT control_id, payload_content_id FROM echo_agent_chat_control
             WHERE control_kind = 'command_cell' AND status = 'settled'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let (_, payload_bytes) = echo_agent::sqlite::get_content(&snapshot, &payload_content_id)?
            .context("original command cell content missing")?;
        drop(snapshot);
        let payload: serde_json::Value = serde_json::from_slice(&payload_bytes)?;
        for (fields, expected) in [
            (
                serde_json::json!({"artifact_path":null, "artifact_sha256":null}),
                "incomplete output reference",
            ),
            (
                serde_json::json!({"phase":"running"}),
                "disagrees with its control row",
            ),
        ] {
            let snapshot = Connection::open(&snapshot_path)?;
            let mut damaged = payload.clone();
            damaged
                .get_mut("cell")
                .and_then(serde_json::Value::as_object_mut)
                .context("original cell payload missing")?
                .extend(fields.as_object().context("expected object")?.clone());
            let content_id =
                echo_agent::sqlite::put_json(&snapshot, echo_agent::sqlite::CODEC_JSON, &damaged)?;
            let changed = snapshot.execute(
                "UPDATE echo_agent_chat_control SET payload_content_id = ?1 WHERE control_id = ?2",
                echo_agent::sqlite::rusqlite::params![content_id, cell_id],
            )?;
            assert_eq!(changed, 1);
            drop(snapshot);
            let declared = &mut manifest
                .scopes
                .first_mut()
                .context("missing scope")?
                .database;
            (declared.bytes, declared.sha256) = digest_file(&snapshot_path)?;
            fs::write(&manifest_path, serde_json::to_vec(&manifest)?)?;
            let target = root.join("rejected-cell");
            let error = restore_application_backup(&bundle, &target)
                .expect_err("backup accepted inconsistent command cell output");
            assert!(format!("{error:#}").contains(expected), "{error:#}");
            assert!(!target.exists());
        }
        Ok(())
    }

    #[test]
    fn snapshot_tool_output_cannot_disappear_from_the_package_inventory() -> anyhow::Result<()> {
        use crate::tool_execution::{ToolExecutionOwner, ToolExecutionRepository};
        use echo_agent::agent::ToolInvocation;
        use echo_agent::tools::{ToolResult, artifact::ToolOutputArtifactRef};

        let temp = tempfile::tempdir()?;
        let package_root = temp.path().join("package");
        fs::create_dir(&package_root)?;
        package(&package_root)?;
        let manifest_path = package_root.join(MANIFEST_PATH);
        let mut manifest: ApplicationBackupManifest =
            serde_json::from_slice(&fs::read(&manifest_path)?)?;
        let scope = &mut manifest.scopes[0];
        let output_index = scope
            .managed_files
            .iter()
            .position(|file| file.kind == ManagedFileKind::ToolOutput)
            .context("fixture tool output missing")?;
        let file = scope.managed_files[output_index].clone();
        let source_path = temp.path().join("source.sqlite");
        fs::copy(package_root.join("state.sqlite"), &source_path)?;
        let database =
            open_backup_test_database(source_path, "backup-test-generation", "workspace-test")?;
        let repository = ToolExecutionRepository::from_database(database.clone())?;
        let owner = ToolExecutionOwner::Chat {
            message_id: "message-1".into(),
        };
        repository.project_start(
            "workspace-test",
            owner.clone(),
            Some("conversation-1"),
            None,
            "call-output",
            &ToolInvocation {
                requested_name: "shell".into(),
                name: "shell".into(),
                requested_args: serde_json::json!({}),
                args: serde_json::json!({}),
                rewrites: Vec::new(),
            },
        )?;
        let mut result = ToolResult::success("tool output stored in artifact");
        result.artifact = Some(ToolOutputArtifactRef {
            path: file.original_path.clone(),
            artifact_bytes: file.bytes,
            payload_bytes: file.bytes,
            sha256: file.sha256.clone(),
            retention: "conversation_or_30d".into(),
        });
        repository.project_finish("workspace-test", &owner, "call-output", &result)?;
        let snapshot = package_root.join("state.sqlite");
        fs::remove_file(&snapshot)?;
        database.backup_to(&snapshot)?;
        (scope.database.bytes, scope.database.sha256) = digest_file(&snapshot)?;
        fs::write(&manifest_path, serde_json::to_vec(&manifest)?)?;
        assert!(VerifiedApplicationBackup::open_restored_root(&package_root)?.is_some());

        // File cleanup after the DB snapshot and before the scan would omit
        // this entry from both the manifest and the staged directory.
        fs::remove_file(package_root.join(&file.relative_path))?;
        manifest.scopes[0].managed_files.remove(output_index);
        fs::write(&manifest_path, serde_json::to_vec(&manifest)?)?;
        let target = temp.path().join("restored");
        let error = restore_application_backup(&package_root, &target)
            .expect_err("snapshot still refers to the omitted output");
        assert!(format!("{error:#}").contains("managed file is missing from the backup"));
        assert!(!target.exists());
        Ok(())
    }

    #[tokio::test]
    async fn installed_mapping_survives_normal_message_checkpoint_and_interruption_writes()
    -> anyhow::Result<()> {
        use crate::tasks::task_runtime::{
            AttendedMode, DomainProfile, TaskRunStatus, TaskRuntimeStore,
        };
        use echo_agent::llm::types::Message;
        use echo_agent::memory::NewConversation;
        use echo_agent::state::AgentCheckpoint;

        let temp = tempfile::tempdir()?;
        let package_root = temp.path().join("package");
        fs::create_dir(&package_root)?;
        let (original, _, _, _) = package(&package_root)?;
        let installed_root = temp.path().join("installed");
        restore_application_backup(&package_root, &installed_root)?;
        let manifest_before = fs::read(installed_root.join(MANIFEST_PATH))?;
        let database = open_backup_test_database(
            installed_root.join("state.sqlite"),
            "backup-test-generation",
            "workspace-test",
        )?;
        let database_id = database.database_id().to_string();
        let mapping = VerifiedApplicationBackup::capture_managed_files(&installed_root, &database)?
            .context("installed manifest mapping missing")?;
        assert!(mapping.matches_database(&database)?);

        let conversations = conversation_store(database.clone())?;
        conversations
            .create_conversation(NewConversation {
                conversation_id: "continued-conversation".into(),
                user_id: "backup-test".into(),
                agent_type: None,
                title: Some("continued after restore".into()),
            })
            .await?;
        let messages = vec![Message::user("保存恢复后的新消息".into())];
        conversations
            .save_messages(
                "continued-conversation",
                &echo_agent::memory::project_messages("continued-conversation", &messages)?,
            )
            .await?;
        let runtime_state = runtime_state_store(database.clone())?;
        let mut checkpoint = AgentCheckpoint::new("continued-conversation");
        checkpoint.payload = AgentCheckpoint::prepare_payload(messages.clone(), None)?;
        runtime_state.save_checkpoint(&checkpoint).await?;

        let tasks =
            TaskRuntimeStore::open_for_workspace_sqlite(database.clone(), "workspace-test")?;
        tasks.create_run(
            "interrupted-run",
            "workspace-test",
            "continued-conversation",
            "root-message",
            DomainProfile::General,
            "continue saved work",
            "backup-test",
            AttendedMode::Attended,
        )?;
        tasks.transition_run("interrupted-run", TaskRunStatus::Running)?;
        assert_eq!(tasks.recover_incomplete()?, 1);
        assert_eq!(
            tasks
                .get_run("interrupted-run")?
                .context("saved Run missing")?
                .status,
            TaskRunStatus::Interrupted
        );
        tasks
            .shutdown_operations()
            .await
            .map_err(anyhow::Error::msg)?;
        drop(tasks);
        drop(runtime_state);
        drop(conversations);
        drop(database);
        drop(mapping);

        let reopened = open_backup_test_database(
            installed_root.join("state.sqlite"),
            "backup-test-generation",
            "workspace-test",
        )?;
        assert_eq!(reopened.database_id(), database_id);
        let recaptured =
            VerifiedApplicationBackup::capture_managed_files(&installed_root, &reopened)?
                .context("ordinary reopen lost the historical file mapping")?;
        let attachment = recaptured
            .resolve_declared(ManagedFileKind::Attachment, &original)?
            .context("historical attachment mapping missing")?;
        assert_eq!(
            fs::read(attachment.path)?,
            b"application managed attachment"
        );
        let conversations = conversation_store(reopened.clone())?;
        assert_eq!(
            conversations
                .get_messages("continued-conversation")
                .await?
                .len(),
            1
        );
        let runtime_state = runtime_state_store(reopened.clone())?;
        assert_eq!(
            serde_json::to_value(
                runtime_state
                    .get_checkpoint("continued-conversation")
                    .await?
                    .context("saved checkpoint missing")?
                    .restore_runtime_payload()?
                    .messages
            )?,
            serde_json::to_value(&messages)?
        );
        assert_eq!(
            fs::read(installed_root.join(MANIFEST_PATH))?,
            manifest_before
        );
        assert!(
            VerifiedApplicationBackup::open_restored_root(&installed_root).is_err(),
            "installed mutable database is no longer the immutable snapshot"
        );
        Ok(())
    }

    #[test]
    fn installed_capture_defers_historical_blob_and_managed_file_validation_to_reads()
    -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let package_root = temp.path().join("package");
        fs::create_dir(&package_root)?;
        let (original, _, user_input_original, _) = package(&package_root)?;
        let installed_root = temp.path().join("installed");
        restore_application_backup(&package_root, &installed_root)?;
        let database = open_backup_test_database(
            installed_root.join("state.sqlite"),
            "backup-test-generation",
            "workspace-test",
        )?;
        let initial = VerifiedApplicationBackup::capture_managed_files(&installed_root, &database)?
            .context("installed manifest missing")?;
        let attachment = initial.manifest().scopes[0]
            .managed_files
            .iter()
            .find(|file| file.kind == ManagedFileKind::Attachment)
            .context("attachment declaration missing")?;
        let attachment_path = installed_root.join(&attachment.relative_path);
        fs::write(&attachment_path, b"damaged attachment bytes")?;
        let bad_content = database.transaction_blocking(None, |connection| {
            let content_id = echo_agent::sqlite::put_text(connection, "historical content")?;
            connection
                .execute(
                    "UPDATE echo_agent_content_blob SET sha256=zeroblob(32) WHERE content_id=?1",
                    [&content_id],
                )
                .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
            Ok(content_id)
        })?;
        let captured =
            VerifiedApplicationBackup::capture_managed_files(&installed_root, &database)?
                .context("light capture must not inspect historical blob or attachment bytes")?;
        assert!(
            captured
                .resolve_declared(ManagedFileKind::Attachment, &original)
                .is_err()
        );
        database.read_blocking(None, |connection| {
            assert!(echo_agent::sqlite::get_content(connection, &bad_content).is_err());
            Ok(())
        })?;
        fs::remove_file(&attachment_path)?;
        let captured =
            VerifiedApplicationBackup::capture_managed_files(&installed_root, &database)?
                .context("missing managed file must not fail ordinary manifest capture")?;
        assert!(
            captured
                .resolve_declared(ManagedFileKind::Attachment, &original)
                .is_err()
        );
        let user_input = captured
            .resolve_artifact_reference(&user_input_original, None)?
            .context("unrelated historical file was lost")?;
        assert_eq!(fs::read(user_input.path)?, b"spilled user input");
        assert!(VerifiedApplicationBackup::open_restored_root(&installed_root).is_err());
        // The immutable original package still passes full validation.
        assert!(VerifiedApplicationBackup::open_restored_root(&package_root)?.is_some());
        Ok(())
    }

    #[test]
    fn installed_capture_requires_the_original_database_identity_and_safe_manifest_shape()
    -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let package_root = temp.path().join("package");
        fs::create_dir(&package_root)?;
        package(&package_root)?;
        let installed_root = temp.path().join("installed");
        restore_application_backup(&package_root, &installed_root)?;
        let database = open_backup_test_database(
            installed_root.join("state.sqlite"),
            "backup-test-generation",
            "workspace-test",
        )?;
        let manifest_path = installed_root.join(MANIFEST_PATH);
        let original_bytes = fs::read(&manifest_path)?;
        let manifest: ApplicationBackupManifest = serde_json::from_slice(&original_bytes)?;
        for field in [
            "database_id",
            "generation",
            "scope",
            "format",
            "relative_path",
        ] {
            let mut changed = manifest.clone();
            let scope = &mut changed.scopes[0];
            match field {
                "database_id" => scope.database.database_id = "foreign-database".into(),
                "generation" => {
                    scope.database.product_data_generation = "foreign-generation".into()
                }
                "scope" => scope.scope_id = "foreign-scope".into(),
                "format" => scope.database.format_version += 1,
                "relative_path" => {
                    scope.managed_files[0].relative_path = PathBuf::from("../outside")
                }
                _ => unreachable!(),
            }
            let bad_bytes = serde_json::to_vec(&changed)?;
            fs::write(&manifest_path, &bad_bytes)?;
            assert!(
                VerifiedApplicationBackup::capture_managed_files(&installed_root, &database)
                    .is_err(),
                "light capture accepted a changed {field}"
            );
            assert_eq!(fs::read(&manifest_path)?, bad_bytes);
        }
        fs::write(&manifest_path, &original_bytes)?;
        assert!(
            VerifiedApplicationBackup::capture_managed_files(&installed_root, &database)?.is_some()
        );
        Ok(())
    }

    #[test]
    fn rebackup_merge_preserves_inherited_aliases_and_live_files_without_old_database_hash()
    -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let b1 = temp.path().join("b1");
        fs::create_dir(&b1)?;
        package(&b1)?;
        let r1 = temp.path().join("r1");
        restore_application_backup(&b1, &r1)?;
        let database = open_backup_test_database(
            r1.join("state.sqlite"),
            "backup-test-generation",
            "workspace-test",
        )?;
        database.transaction_blocking(None, |connection| {
            echo_agent::sqlite::put_text(connection, "new committed database content").map(|_| ())
        })?;
        let mapping = VerifiedApplicationBackup::capture_managed_files(&r1, &database)?
            .context("installed mapping missing")?;
        let inherited = mapping.manifest().scopes[0].managed_files.clone();
        let uploads = r1.join("uploads");
        let artifacts = r1.join("artifacts");
        let user_input = artifacts.join("user-input");
        for path in [&uploads, &user_input] {
            fs::create_dir_all(path)?;
        }
        fs::write(uploads.join("attachment.bin"), b"new upload")?;
        fs::create_dir_all(user_input.join("conversation/turn"))?;
        fs::write(user_input.join("conversation/turn/spill.txt"), b"new spill")?;
        fs::write(artifacts.join("output.txt"), b"new output")?;
        let staged = temp.path().join("b2-staged");
        fs::create_dir(&staged)?;
        let mut files = Vec::new();
        copy_restored_managed_files(&mapping, mapping.as_ref(), &staged, &mut files)?;
        for (kind, directory, excluded) in [
            (ManagedFileKind::Attachment, uploads.as_path(), None),
            (ManagedFileKind::UserInput, user_input.as_path(), None),
            (
                ManagedFileKind::ToolOutput,
                artifacts.as_path(),
                Some(user_input.as_path()),
            ),
        ] {
            collect_managed_root(
                &fs::canonicalize(&r1)?,
                &staged,
                "workspace-test",
                kind,
                directory,
                excluded,
                &mut files,
            )?;
        }
        assert_eq!(files.len(), inherited.len() + 3);
        for file in &inherited {
            assert!(
                files.contains(file),
                "inherited alias changed: {}",
                file.original_path.display()
            );
            verified_path(&staged, &file.relative_path, file.bytes, &file.sha256)?;
        }
        for file in files.iter().filter(|file| !inherited.contains(file)) {
            let original = inherited
                .iter()
                .find(|original| original.kind == file.kind)
                .context("original file kind missing")?;
            assert_eq!(
                file.relative_path.file_name(),
                original.relative_path.file_name()
            );
            assert_ne!(file.relative_path, original.relative_path);
            assert_ne!(file.sha256, original.sha256);
            verified_path(&staged, &file.relative_path, file.bytes, &file.sha256)?;
        }
        copy_restored_managed_files(&mapping, mapping.as_ref(), &staged, &mut files)?;
        assert_eq!(
            files.len(),
            inherited.len() + 3,
            "identical aliases must be idempotent"
        );
        assert!(VerifiedApplicationBackup::open_restored_root(&r1).is_err());
        Ok(())
    }

    #[test]
    fn rebackup_merge_keeps_colliding_aliases_and_rejects_changed_or_occupied_targets()
    -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let source = temp.path().join("source.txt");
        fs::write(&source, b"original file")?;
        let (bytes, sha256) = digest_file(&source)?;
        let file = ManagedFile {
            kind: ManagedFileKind::Attachment,
            original_path: temp.path().join("original-alias.txt"),
            relative_path: PathBuf::from("application-backup/files/scope/attachments/file.txt"),
            bytes,
            sha256,
        };
        let staged = temp.path().join("staged");
        fs::create_dir(&staged)?;
        let mut files = Vec::new();
        append_managed_file(&source, &staged, file.clone(), &mut files)?;
        let mut distinct = file.clone();
        distinct.original_path = temp.path().join("distinct-alias-same-sha.txt");
        append_managed_file(&source, &staged, distinct.clone(), &mut files)?;
        assert_eq!(files.len(), 2);
        assert_eq!(files[0], file);
        assert_eq!(files[1].original_path, distinct.original_path);
        assert_eq!(files[1].sha256, file.sha256);
        assert_ne!(files[1].relative_path, file.relative_path);
        assert_eq!(
            fs::read(staged.join(&files[1].relative_path))?,
            b"original file"
        );
        fs::write(&source, b"changed file")?;
        let (bytes, sha256) = digest_file(&source)?;
        let changed = ManagedFile {
            bytes,
            sha256,
            ..file.clone()
        };
        assert!(append_managed_file(&source, &staged, changed, &mut files).is_err());
        let occupied_alias = temp.path().join("occupied-alias.txt");
        let occupied_path = file
            .relative_path
            .parent()
            .context("test package parent")?
            .join("refs")
            .join(safe_component(
                occupied_alias.to_str().context("test alias UTF-8")?,
            ))
            .join(
                file.relative_path
                    .file_name()
                    .context("test package filename")?,
            );
        fs::create_dir_all(
            staged
                .join(&occupied_path)
                .parent()
                .context("occupied target parent")?,
        )?;
        fs::write(staged.join(&occupied_path), b"unclaimed original bytes")?;
        let blocked = ManagedFile {
            original_path: occupied_alias,
            ..file.clone()
        };
        fs::write(&source, b"original file")?;
        assert!(append_managed_file(&source, &staged, blocked, &mut files).is_err());
        let unsafe_entry = ManagedFile {
            relative_path: PathBuf::from("../escape"),
            ..file.clone()
        };
        assert!(append_managed_file(&source, &staged, unsafe_entry, &mut files).is_err());
        assert_eq!(files.len(), 2);
        assert_eq!(
            fs::read(staged.join(&file.relative_path))?,
            b"original file"
        );
        assert_eq!(
            fs::read(staged.join(occupied_path))?,
            b"unclaimed original bytes"
        );
        Ok(())
    }

    #[test]
    fn rebackup_rejects_missing_or_corrupted_inherited_files() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let b1 = temp.path().join("b1");
        fs::create_dir(&b1)?;
        package(&b1)?;
        let r1 = temp.path().join("r1");
        restore_application_backup(&b1, &r1)?;
        let database = open_backup_test_database(
            r1.join("state.sqlite"),
            "backup-test-generation",
            "workspace-test",
        )?;
        let mapping = VerifiedApplicationBackup::capture_managed_files(&r1, &database)?
            .context("installed mapping missing")?;
        let file = &mapping.manifest().scopes[0].managed_files[0];
        let physical = r1.join(&file.relative_path);
        fs::write(&physical, b"damaged inherited file")?;
        for label in ["damaged", "missing"] {
            if label == "missing" {
                fs::remove_file(&physical)?;
            }
            let staged = temp.path().join(label);
            fs::create_dir(&staged)?;
            assert!(
                copy_restored_managed_files(&mapping, mapping.as_ref(), &staged, &mut Vec::new())
                    .is_err()
            );
            assert!(!staged.join(MANIFEST_PATH).exists());
        }
        Ok(())
    }

    #[test]
    fn staging_publication_never_replaces_an_existing_directory() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let destination = temp.path().join("published");
        fs::create_dir(&destination)?;
        fs::write(destination.join("keep"), b"original")?;
        let staging = StagingDirectory::create(temp.path(), "backup")?;
        fs::write(staging.path.join("new"), b"candidate")?;
        assert!(staging.publish(&destination).is_err());
        assert_eq!(fs::read(destination.join("keep"))?, b"original");
        assert!(!destination.join("new").exists());
        Ok(())
    }
    // ── 08d: new-root backup and independent restore ──────────────────────────

    const GENERATION_08D: &str = "08d-generation";
    const WORKSPACE_08D: &str = "workspace-08d";
    const CREDENTIAL_SENTINEL_08D: &[u8] = b"08d-DO-NOT-MIGRATE";

    fn snapshot_tree(root: &Path) -> anyhow::Result<BTreeMap<PathBuf, (u64, String)>> {
        fn visit(
            root: &Path,
            current: &Path,
            out: &mut BTreeMap<PathBuf, (u64, String)>,
        ) -> anyhow::Result<()> {
            let mut entries = fs::read_dir(current)?.collect::<std::io::Result<Vec<_>>>()?;
            entries.sort_by_key(|entry| entry.file_name());
            for entry in entries {
                let path = entry.path();
                let metadata = fs::symlink_metadata(&path)?;
                let relative = path.strip_prefix(root)?.to_path_buf();
                if metadata.file_type().is_symlink() {
                    let target = fs::read_link(&path)?;
                    out.insert(relative, (0, format!("symlink:{}", target.display())));
                } else if metadata.is_dir() {
                    out.insert(relative, (0, "dir".to_string()));
                    visit(root, &path, out)?;
                } else if metadata.is_file() {
                    out.insert(relative, digest_file(&path)?);
                } else {
                    anyhow::bail!("unexpected snapshot entry: {}", path.display());
                }
            }
            Ok(())
        }
        let mut out = BTreeMap::new();
        visit(root, root, &mut out)?;
        Ok(out)
    }

    fn read_manifest(root: &Path) -> anyhow::Result<ApplicationBackupManifest> {
        Ok(serde_json::from_slice(&fs::read(
            root.join(MANIFEST_PATH),
        )?)?)
    }

    fn write_manifest(root: &Path, manifest: &ApplicationBackupManifest) -> anyhow::Result<()> {
        fs::write(
            root.join(MANIFEST_PATH),
            serde_json::to_vec_pretty(manifest)?,
        )?;
        Ok(())
    }

    fn assert_restore_rejected(
        package_root: &Path,
        target: &Path,
        expected: &str,
    ) -> anyhow::Result<()> {
        let before = snapshot_tree(package_root)?;
        let error = restore_application_backup(package_root, target)
            .expect_err("restore accepted an invalid package");
        if !expected.is_empty() {
            assert!(
                format!("{error:#}").contains(expected),
                "unexpected restore rejection (expected {expected:?}): {error:#}"
            );
        }
        assert!(!target.exists(), "rejected restore published its target");
        assert_eq!(
            snapshot_tree(package_root)?,
            before,
            "rejected restore changed the package"
        );
        Ok(())
    }

    fn package_with_memory(root: &Path) -> anyhow::Result<BackupMemoryFiles> {
        package(root)?;
        let hot_memory: &[u8] = b"# 08d memory\n\n- keep the original decision\n";
        let learned_rules: &[u8] = b"# 08d learned rules\n\n- verify before shipping\n";
        fs::write(root.join(HOT_MEMORY_FILE), hot_memory)?;
        fs::write(root.join(LEARNED_RULES_FILE), learned_rules)?;
        let memory_files = BackupMemoryFiles {
            memory: BackupMemoryFile::Present {
                bytes: u64::try_from(hot_memory.len())?,
                sha256: hex::encode(Sha256::digest(hot_memory)),
            },
            learned_rules: BackupMemoryFile::Present {
                bytes: u64::try_from(learned_rules.len())?,
                sha256: hex::encode(Sha256::digest(learned_rules)),
            },
        };
        let mut manifest = read_manifest(root)?;
        manifest.schema_version = SCHEMA_VERSION;
        manifest.scopes[0].memory_files = Some(memory_files.clone());
        write_manifest(root, &manifest)?;
        Ok(memory_files)
    }

    fn sqlite_row_counts(path: &Path) -> anyhow::Result<BTreeMap<String, i64>> {
        let connection = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        let names = {
            let mut statement = connection.prepare(
                "SELECT name FROM sqlite_schema WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
            )?;
            let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
            rows.collect::<std::result::Result<Vec<_>, _>>()?
        };
        let mut counts = BTreeMap::new();
        for name in names {
            let count: i64 = connection.query_row(
                &format!("SELECT COUNT(*) FROM \"{}\"", name.replace('"', "\"\"")),
                [],
                |row| row.get(0),
            )?;
            counts.insert(name, count);
        }
        Ok(counts)
    }

    fn count_rows(path: &Path, sql: &str) -> anyhow::Result<i64> {
        let connection = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        Ok(connection.query_row(sql, [], |row| row.get(0))?)
    }

    #[test]
    fn manifest_version_format_and_identity_matrix_rejects_without_writing() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let package_root = temp.path().join("package");
        fs::create_dir(&package_root)?;
        package(&package_root)?;
        let manifest_path = package_root.join(MANIFEST_PATH);
        let original_manifest: ApplicationBackupManifest =
            serde_json::from_slice(&fs::read(&manifest_path)?)?;
        let original_bytes = fs::read(&manifest_path)?;
        let original_tree = snapshot_tree(&package_root)?;

        let check = |label: &str,
                     manifest: &ApplicationBackupManifest,
                     expected: &str|
         -> anyhow::Result<()> {
            write_manifest(&package_root, manifest)?;
            let before = snapshot_tree(&package_root)?;
            let target = temp.path().join(format!("target-{label}"));
            let error = restore_application_backup(&package_root, &target)
                .expect_err("restore accepted a mutated manifest");
            assert!(
                format!("{error:#}").contains(expected),
                "{label}: unexpected error: {error:#}"
            );
            assert!(
                !target.exists(),
                "{label}: rejected restore published a target"
            );
            assert_eq!(
                snapshot_tree(&package_root)?,
                before,
                "{label}: manifest rejection changed the package"
            );
            Ok(())
        };

        for version in [0_u32, 3_u32] {
            let mut manifest = original_manifest.clone();
            manifest.schema_version = version;
            check(
                &format!("schema-version-{version}"),
                &manifest,
                "unsupported application backup manifest",
            )?;
        }

        let mut manifest = original_manifest.clone();
        manifest.schema_version = SCHEMA_VERSION;
        manifest.scopes[0].memory_files = None;
        check(
            "v2-without-memory",
            &manifest,
            "memory declaration does not match",
        )?;

        let mut manifest = original_manifest.clone();
        manifest.scopes[0].memory_files = Some(BackupMemoryFiles {
            memory: BackupMemoryFile::Absent,
            learned_rules: BackupMemoryFile::Absent,
        });
        check(
            "v1-with-memory",
            &manifest,
            "memory declaration does not match",
        )?;

        let mut manifest = original_manifest.clone();
        manifest.scopes[0].database.format_version = FORMAT_VERSION + 1;
        check(
            "manifest-format",
            &manifest,
            "unsupported application backup database format",
        )?;

        let mut manifest = original_manifest.clone();
        manifest.scopes[0].database.database_kind = echo_agent::sqlite::DatabaseKind::User;
        check(
            "database-kind",
            &manifest,
            "kind/workspace differs from its scope",
        )?;

        let mut manifest = original_manifest.clone();
        manifest.scopes[0].database.workspace_id = Some("foreign-workspace".into());
        check(
            "workspace-id",
            &manifest,
            "kind/workspace differs from its scope",
        )?;

        let mut manifest = original_manifest.clone();
        manifest.scopes[0].scope_id = "foreign-scope".into();
        check(
            "scope-id",
            &manifest,
            "kind/workspace differs from its scope",
        )?;

        let mut manifest = original_manifest.clone();
        manifest.scopes[0].scope_id = "   ".into();
        check("blank-scope", &manifest, "empty backup scope")?;

        let mut manifest = original_manifest.clone();
        manifest.scopes[0].database.database_id = "foreign-database".into();
        check(
            "database-id",
            &manifest,
            "identity/size differs from its manifest",
        )?;

        let mut manifest = original_manifest.clone();
        manifest.scopes[0].database.product_data_generation = "foreign-generation".into();
        check(
            "generation",
            &manifest,
            "identity/size differs from its manifest",
        )?;

        let mut manifest = original_manifest.clone();
        manifest.scopes[0].database.bytes += 1;
        check(
            "bytes",
            &manifest,
            "identity/size differs from its manifest",
        )?;

        let mut manifest = original_manifest.clone();
        manifest.scopes[0].database.sha256 = "00".repeat(32);
        check("sha256", &manifest, "SHA differs from its manifest")?;

        let mut manifest = original_manifest.clone();
        manifest.scopes[0].database.relative_path = PathBuf::from("other.sqlite");
        check("relative-path", &manifest, "declaration is malformed")?;

        let mut manifest = original_manifest.clone();
        manifest.scopes[0].database.database_id = String::new();
        check("blank-database-id", &manifest, "declaration is malformed")?;

        let mut manifest = original_manifest.clone();
        manifest.scopes[0].database.product_data_generation = String::new();
        check("blank-generation", &manifest, "declaration is malformed")?;

        let mut manifest = original_manifest.clone();
        let duplicate_scope = manifest.scopes[0].clone();
        manifest.scopes.push(duplicate_scope);
        check("two-scopes", &manifest, "scope count")?;
        fs::write(&manifest_path, &original_bytes)?;

        // Missing manifest: the same package directory must not be a valid restore source.
        fs::remove_file(&manifest_path)?;
        let before = snapshot_tree(&package_root)?;
        let target = temp.path().join("target-missing-manifest");
        let error = restore_application_backup(&package_root, &target)
            .expect_err("restore accepted a package without a manifest");
        assert!(
            format!("{error:#}").contains("application backup manifest is absent"),
            "{error:#}"
        );
        assert!(!target.exists());
        assert_eq!(snapshot_tree(&package_root)?, before);
        fs::write(&manifest_path, &original_bytes)?;

        // Missing database file: rejected before any staging/publish.
        let db_path = package_root.join("state.sqlite");
        let db_bytes = fs::read(&db_path)?;
        fs::remove_file(&db_path)?;
        let before = snapshot_tree(&package_root)?;
        let target = temp.path().join("target-missing-database");
        assert!(restore_application_backup(&package_root, &target).is_err());
        assert!(!target.exists());
        assert_eq!(snapshot_tree(&package_root)?, before);
        fs::write(&db_path, &db_bytes)?;

        // A different valid format-11 database with matching bytes/SHA still has another identity.
        // Build the foreign snapshot through the same VACUUM INTO path as a real package so it
        // stays in SQLite's rollback-journal mode: a read-only validation of a WAL-mode file
        // would create `state.sqlite-shm`/`state.sqlite-wal` sidecars inside this package, which
        // is a SQLite open effect and not a restore mutation. The package tree comparison must
        // only see restore activity.
        let other_source_path = temp.path().join("other-source.sqlite");
        let other_source = open_backup_test_database(
            &other_source_path,
            "backup-test-generation",
            "workspace-test",
        )?;
        crate::state::sqlite::ensure_workspace_schema(&other_source)?;
        let other_path = temp.path().join("other.sqlite");
        other_source.backup_to(&other_path)?;
        drop(other_source);
        let other_bytes = fs::read(&other_path)?;
        let (other_len, other_sha) = digest_file(&other_path)?;
        fs::write(&db_path, &other_bytes)?;
        let mut swapped = original_manifest.clone();
        swapped.scopes[0].database.bytes = other_len;
        swapped.scopes[0].database.sha256 = other_sha;
        check(
            "foreign-database-file",
            &swapped,
            "identity/size differs from its manifest",
        )?;
        fs::write(&manifest_path, &original_bytes)?;
        fs::write(&db_path, &db_bytes)?;

        assert_eq!(
            snapshot_tree(&package_root)?,
            original_tree,
            "matrix cases left the original package changed"
        );
        Ok(())
    }

    #[test]
    fn managed_attachment_memory_and_alias_damage_is_rejected_before_publication()
    -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let fresh = |label: &str| -> anyhow::Result<PathBuf> {
            let root = temp.path().join(format!("package-{label}"));
            fs::create_dir(&root)?;
            package_with_memory(&root)?;
            Ok(root)
        };

        // (a) a declared managed attachment disappears.
        let root = fresh("missing-managed")?;
        let manifest = read_manifest(&root)?;
        let missing = manifest.scopes[0]
            .managed_files
            .iter()
            .find(|file| file.kind == ManagedFileKind::Attachment)
            .context("fixture attachment missing")?
            .clone();
        fs::remove_file(root.join(&missing.relative_path))?;
        assert_restore_rejected(&root, &temp.path().join("target-missing-managed"), "")?;

        // (b) a managed attachment changes without updating its declared leaf.
        let root = fresh("changed-managed")?;
        let manifest = read_manifest(&root)?;
        let changed = manifest.scopes[0].managed_files[0].clone();
        let mut changed_bytes = fs::read(root.join(&changed.relative_path))?;
        changed_bytes.push(b'!');
        fs::write(root.join(&changed.relative_path), &changed_bytes)?;
        assert_restore_rejected(
            &root,
            &temp.path().join("target-changed-managed"),
            "managed package file length/SHA mismatch",
        )?;

        // (c) an undeclared extra file appears in the package.
        let root = fresh("extra-file")?;
        fs::write(root.join("unlisted.txt"), b"not in the manifest")?;
        assert_restore_rejected(
            &root,
            &temp.path().join("target-extra-file"),
            "missing or undeclared files",
        )?;

        // (d) a managed relative path escapes its package root.
        let root = fresh("traversal")?;
        let mut manifest = read_manifest(&root)?;
        let relative = manifest.scopes[0].managed_files[0].relative_path.clone();
        manifest.scopes[0].managed_files[0].relative_path = relative
            .parent()
            .context("fixture relative parent")?
            .join("..")
            .join("..")
            .join("escape.bin");
        write_manifest(&root, &manifest)?;
        assert_restore_rejected(
            &root,
            &temp.path().join("target-traversal"),
            "unsafe application backup relative path",
        )?;

        // (e) an absolute relative path is outside the package files tree.
        let root = fresh("absolute")?;
        let mut manifest = read_manifest(&root)?;
        manifest.scopes[0].managed_files[0].relative_path = PathBuf::from("/escape.bin");
        write_manifest(&root, &manifest)?;
        assert_restore_rejected(
            &root,
            &temp.path().join("target-absolute"),
            "outside the package files tree",
        )?;

        // (f) MEMORY.md bytes are changed after the snapshot declaration.
        let root = fresh("memory-changed")?;
        fs::write(root.join(HOT_MEMORY_FILE), b"tampered memory")?;
        assert_restore_rejected(
            &root,
            &temp.path().join("target-memory-changed"),
            "packaged memory file length/SHA mismatch",
        )?;

        // (g) a declared-present memory file is missing.
        let root = fresh("memory-missing")?;
        fs::remove_file(root.join(HOT_MEMORY_FILE))?;
        assert_restore_rejected(&root, &temp.path().join("target-memory-missing"), "")?;

        // (h) an absent-declared memory file exists on disk.
        let root = fresh("memory-absent-present")?;
        let mut manifest = read_manifest(&root)?;
        manifest.scopes[0]
            .memory_files
            .as_mut()
            .context("fixture memory files")?
            .memory = BackupMemoryFile::Absent;
        write_manifest(&root, &manifest)?;
        assert_restore_rejected(
            &root,
            &temp.path().join("target-memory-absent-present"),
            "package contains memory declared absent",
        )?;

        // (i) a present memory file is not UTF-8.
        let root = fresh("memory-not-utf8")?;
        let invalid = [0xff_u8, 0xfe, 0x00];
        fs::write(root.join(HOT_MEMORY_FILE), invalid)?;
        let mut manifest = read_manifest(&root)?;
        manifest.scopes[0]
            .memory_files
            .as_mut()
            .context("fixture memory files")?
            .memory = BackupMemoryFile::Present {
            bytes: u64::try_from(invalid.len())?,
            sha256: hex::encode(Sha256::digest(invalid)),
        };
        write_manifest(&root, &manifest)?;
        assert_restore_rejected(
            &root,
            &temp.path().join("target-memory-not-utf8"),
            "packaged memory file is not UTF-8",
        )?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            // (j) a managed leaf is replaced by a symlink with identical bytes.
            let root = fresh("symlink-managed")?;
            let manifest = read_manifest(&root)?;
            let relative = manifest.scopes[0].managed_files[0].relative_path.clone();
            let bytes = fs::read(root.join(&relative))?;
            let elsewhere = temp.path().join("managed-bytes-copy.bin");
            fs::write(&elsewhere, &bytes)?;
            fs::remove_file(root.join(&relative))?;
            symlink(&elsewhere, root.join(&relative))?;
            assert_restore_rejected(
                &root,
                &temp.path().join("target-symlink-managed"),
                "application backup path contains a symbolic link",
            )?;

            // (k) manifest.json itself is a symlink.
            let root = fresh("symlink-manifest")?;
            let manifest_bytes = fs::read(root.join(MANIFEST_PATH))?;
            let elsewhere = temp.path().join("manifest-copy.json");
            fs::write(&elsewhere, &manifest_bytes)?;
            fs::remove_file(root.join(MANIFEST_PATH))?;
            symlink(&elsewhere, root.join(MANIFEST_PATH))?;
            assert_restore_rejected(
                &root,
                &temp.path().join("target-symlink-manifest"),
                "application backup manifest must be a regular non-symlink file",
            )?;
        }

        // (l) an existing directory target is never replaced.
        let root = fresh("existing-dir")?;
        let target = temp.path().join("target-existing-dir");
        fs::create_dir(&target)?;
        fs::write(target.join("keep"), b"original")?;
        let before = snapshot_tree(&target)?;
        let error = restore_application_backup(&root, &target)
            .expect_err("restore replaced an existing directory");
        assert!(
            format!("{error:#}").contains("destination already exists"),
            "{error:#}"
        );
        assert_eq!(snapshot_tree(&target)?, before);

        // (m) an existing regular-file target is never replaced.
        let target = temp.path().join("target-existing-file");
        fs::write(&target, b"original file")?;
        let before = digest_file(&target)?;
        let error = restore_application_backup(&root, &target)
            .expect_err("restore replaced an existing file");
        assert!(
            format!("{error:#}").contains("destination already exists"),
            "{error:#}"
        );
        assert_eq!(digest_file(&target)?, before);

        // (n) a destination nested inside the package is refused.
        let nested = root.join("nested-target");
        let error = restore_application_backup(&root, &nested)
            .expect_err("restore published inside its package");
        assert!(
            format!("{error:#}").contains("may not contain each other"),
            "{error:#}"
        );
        assert!(!nested.exists());
        Ok(())
    }

    #[test]
    fn external_dependency_matrix_separates_missing_dependency_from_bad_package()
    -> anyhow::Result<()> {
        use ExternalDependencyStatus::*;

        let temp = tempfile::tempdir()?;
        let root = temp.path().join("package-dependencies");
        fs::create_dir(&root)?;
        package_with_memory(&root)?;

        let existing_file = temp.path().join("existing-user.sqlite");
        fs::write(&existing_file, b"user database stand-in")?;
        let existing_dir = temp.path().join("existing-project");
        fs::create_dir(&existing_dir)?;
        let missing_file = temp.path().join("missing-user.sqlite");
        let missing_dir = temp.path().join("missing-project");
        let uploads_location = root.join("uploads").display().to_string();
        let local_location = serde_json::to_string(&crate::workspace::ProjectLocation::Local {
            path: existing_dir.clone(),
        })?;
        let local_missing_location =
            serde_json::to_string(&crate::workspace::ProjectLocation::Local {
                path: missing_dir.clone(),
            })?;
        let ssh_location = serde_json::to_string(&crate::workspace::ProjectLocation::Ssh {
            host: "example.invalid".into(),
            user: None,
            port: None,
            path: "/project".into(),
        })?;
        let dependency = |kind: &str, location: String| ExternalDependency {
            kind: kind.into(),
            location,
            reason: format!("08d {kind} dependency"),
        };
        let mut dependencies = vec![
            dependency("attachment_reference_scope", uploads_location.clone()),
            dependency("user_database", existing_file.display().to_string()),
            dependency("user_database", missing_file.display().to_string()),
            dependency("attachment", existing_file.display().to_string()),
            dependency("attachment", missing_file.display().to_string()),
            dependency(
                "workspace_execution_environment",
                existing_dir.display().to_string(),
            ),
            dependency(
                "workspace_execution_environment",
                missing_dir.display().to_string(),
            ),
            dependency("project_environment", local_location),
            dependency("project_environment", local_missing_location),
            dependency("channel_credentials", "platform-channel-credentials".into()),
            dependency("mystery_dependency", "somewhere".into()),
        ];
        let mut manifest = read_manifest(&root)?;
        manifest.scopes[0].external_dependencies = dependencies.clone();
        write_manifest(&root, &manifest)?;

        let target = temp.path().join("restored-dependencies");
        let receipt = restore_application_backup(&root, &target)?;
        let statuses: BTreeMap<(String, String), ExternalDependencyStatus> = receipt
            .external_dependencies
            .iter()
            .map(|entry| {
                (
                    (
                        entry.dependency.kind.clone(),
                        entry.dependency.location.clone(),
                    ),
                    entry.status,
                )
            })
            .collect();
        let status_of = |kind: &str, location: &str| -> Option<ExternalDependencyStatus> {
            statuses
                .get(&(kind.to_string(), location.to_string()))
                .copied()
        };
        assert_eq!(
            status_of("attachment_reference_scope", &uploads_location),
            Some(Informational)
        );
        assert_eq!(
            status_of("user_database", &existing_file.display().to_string()),
            Some(Present)
        );
        assert_eq!(
            status_of("user_database", &missing_file.display().to_string()),
            Some(Missing)
        );
        assert_eq!(
            status_of("attachment", &existing_file.display().to_string()),
            Some(Present)
        );
        assert_eq!(
            status_of("attachment", &missing_file.display().to_string()),
            Some(Missing)
        );
        assert_eq!(
            status_of(
                "workspace_execution_environment",
                &existing_dir.display().to_string()
            ),
            Some(Present)
        );
        assert_eq!(
            status_of(
                "workspace_execution_environment",
                &missing_dir.display().to_string()
            ),
            Some(Missing)
        );
        assert_eq!(
            status_of("channel_credentials", "platform-channel-credentials"),
            Some(ReconnectRequired)
        );
        assert_eq!(
            status_of("mystery_dependency", "somewhere"),
            Some(Unverified)
        );

        // A remote project flips workspace execution dependencies to unverified,
        // and its own project dependency to reconnect_required.
        let ssh_dependency = dependency("project_environment", ssh_location.clone());
        dependencies.push(ssh_dependency);
        manifest.scopes[0].external_dependencies = dependencies;
        write_manifest(&root, &manifest)?;
        let target = temp.path().join("restored-dependencies-ssh");
        let receipt = restore_application_backup(&root, &target)?;
        let statuses: BTreeMap<(String, String), ExternalDependencyStatus> = receipt
            .external_dependencies
            .iter()
            .map(|entry| {
                (
                    (
                        entry.dependency.kind.clone(),
                        entry.dependency.location.clone(),
                    ),
                    entry.status,
                )
            })
            .collect();
        let status_of = |kind: &str, location: &str| -> Option<ExternalDependencyStatus> {
            statuses
                .get(&(kind.to_string(), location.to_string()))
                .copied()
        };
        assert_eq!(
            status_of(
                "workspace_execution_environment",
                &existing_dir.display().to_string()
            ),
            Some(Unverified)
        );
        assert_eq!(
            status_of("project_environment", &ssh_location),
            Some(ReconnectRequired)
        );
        assert_eq!(
            status_of("channel_credentials", "platform-channel-credentials"),
            Some(ReconnectRequired)
        );

        // Contrast: a missing external dependency is reported but does not fail
        // restore; a missing managed package file is a rejected bad package.
        let damaged = temp.path().join("package-dependencies-damaged");
        fs::create_dir(&damaged)?;
        package_with_memory(&damaged)?;
        let damaged_manifest = read_manifest(&damaged)?;
        fs::remove_file(damaged.join(&damaged_manifest.scopes[0].managed_files[0].relative_path))?;
        assert_restore_rejected(
            &damaged,
            &temp.path().join("target-dependencies-damaged"),
            "",
        )?;
        Ok(())
    }

    fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
        needle.is_empty()
            || haystack
                .windows(needle.len())
                .any(|window| window == needle)
    }

    async fn build_rich_source(
        source: &Path,
        generation: &str,
        workspace: &str,
    ) -> anyhow::Result<()> {
        use crate::tasks::task_runtime::agent_invocation_store::{
            AgentInvocationInput, AgentInvocationStatus, AgentInvocationStore, AgentSessionInput,
        };
        use crate::tasks::task_runtime::weixin_delivery::WeixinDeliveryTarget;
        use crate::tasks::task_runtime::{
            AttendedMode, DomainProfile, OccurrenceIdentity, OccurrenceRunRequest,
            TaskRunExecutionProfile, TaskRunStatus, TaskRuntimeStore,
        };
        use crate::tool_execution::{
            ToolExecutionDetailChannel, ToolExecutionOwner, ToolExecutionRepository,
        };
        use echo_agent::agent::ToolInvocation;
        use echo_agent::llm::types::Message;
        use echo_agent::state::AgentCheckpoint;
        use echo_agent::tools::ToolResult;

        fs::create_dir_all(source)?;
        let store = TranscriptStore::open(&source.join("state.sqlite"), generation, workspace)?;
        let database = store.database().clone();
        crate::state::sqlite::ensure_workspace_schema(&database)?;
        store.create_conversation("conversation-08d", 1)?;
        store.append(
            "conversation-08d",
            1,
            "message-user",
            Message::user("08d 恢复正文".to_string()),
        )?;
        store.append(
            "conversation-08d",
            1,
            "message-assistant",
            Message::assistant("08d 已保存正文".to_string()),
        )?;

        let runtime_state = runtime_state_store(database.clone())?;
        let mut checkpoint = AgentCheckpoint::new("conversation-08d");
        checkpoint.payload = AgentCheckpoint::prepare_payload(
            vec![Message::user("08d checkpoint 中文".to_string())],
            None,
        )?;
        runtime_state.save_checkpoint(&checkpoint).await?;

        let tasks = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
            database.clone(),
            workspace,
        )?);
        tasks.create_run(
            "run-08d-open",
            workspace,
            "conversation-08d",
            "message-user",
            DomainProfile::General,
            "leave one run unfinished after restore",
            "agent_run",
            AttendedMode::Attended,
        )?;
        tasks.transition_run("run-08d-open", TaskRunStatus::Running)?;

        tasks.create_run(
            "run-08d-calls",
            workspace,
            "conversation-08d",
            "message-user",
            DomainProfile::General,
            "keep one accepted invocation after restore",
            "agent_run",
            AttendedMode::Attended,
        )?;
        let calls = AgentInvocationStore::bind(
            tasks.clone(),
            "run-08d-calls",
            database.product_data_generation(),
        )?;
        calls.register_session(AgentSessionInput {
            session_id: "session-08d".into(),
            agent_id: "agent-08d".into(),
            agent_role: "researcher".into(),
            conversation_id: "child-conversation-08d".into(),
        })?;
        calls.record_call(
            AgentInvocationInput {
                execution_id: "execution-08d".into(),
                session_id: "session-08d".into(),
                parent_run_id: "run-08d-calls".into(),
                parent_execution_id: None,
                turn_id: "turn-08d".into(),
                status: AgentInvocationStatus::Accepted,
                outcome: None,
                result: None,
            },
            0,
        )?;

        let occurrence = OccurrenceIdentity {
            workspace_id: workspace.to_owned(),
            occurrence_id: "scheduled:08d-notice".into(),
            scheduler_task_id: "task-08d".into(),
            scheduled_at: chrono::Utc::now(),
        };
        let notice_target = WeixinDeliveryTarget {
            source_im: None,
            wecom: None,
            account_id: "original-account".into(),
            credential_generation: "generation-uuid".into(),
            peer_id: "original-peer".into(),
            context_ref: "opaque-original-context-reference".into(),
            workspace_id: workspace.to_owned(),
            channel_conversation: "original-conversation".into(),
            definition_id: "original-definition".into(),
        };
        let notice_request = OccurrenceRunRequest {
            identity: occurrence,
            conversation_id: "cron-08d-notice-conversation".into(),
            root_message_id: String::new(),
            domain_profile: DomainProfile::General,
            goal: "record a result notice obligation".into(),
            route: "cron".into(),
            attended_mode: AttendedMode::Unattended,
            execution_profile: TaskRunExecutionProfile::long_running(),
        };
        let (notice_run, _) = tasks
            .get_or_create_occurrence_run_with_weixin(&notice_request, Some(&notice_target))?;
        tasks.transition_run(&notice_run.run_id, TaskRunStatus::Running)?;
        tasks.transition_run(&notice_run.run_id, TaskRunStatus::Failed)?;

        let repository = ToolExecutionRepository::from_database(database.clone())?;
        let owner = ToolExecutionOwner::Chat {
            message_id: "message-user".into(),
        };
        repository.project_start(
            workspace,
            owner.clone(),
            Some("conversation-08d"),
            Some("run-08d-open"),
            "call-08d",
            &ToolInvocation {
                requested_name: "shell".into(),
                name: "shell".into(),
                requested_args: serde_json::json!({"command": "printf 08d"}),
                args: serde_json::json!({"command": "printf 08d"}),
                rewrites: Vec::new(),
            },
        )?;
        repository.project_stream(
            workspace,
            &owner,
            "call-08d",
            ToolExecutionDetailChannel::Stdout,
            "08d tool output line\n",
        )?;
        repository.project_finish(
            workspace,
            &owner,
            "call-08d",
            &ToolResult::success("08d tool finished"),
        )?;
        drop(repository);
        drop(calls);
        drop(tasks);
        drop(runtime_state);
        drop(database);
        drop(store);

        fs::create_dir_all(source.join("uploads"))?;
        fs::write(
            source.join("uploads/attachment-08d.bin"),
            b"08d attachment bytes",
        )?;
        fs::create_dir_all(source.join("artifacts/user-input/conversation-08d/turn-08d"))?;
        fs::write(
            source.join("artifacts/user-input/conversation-08d/turn-08d/spill.txt"),
            b"08d spilled input",
        )?;
        fs::create_dir_all(source.join("artifacts/tool-output"))?;
        fs::write(
            source.join("artifacts/tool-output/output-08d.txt"),
            b"08d packaged tool output",
        )?;
        fs::write(
            source.join(HOT_MEMORY_FILE),
            b"# 08d memory\n\n- keep the original decision\n",
        )?;
        fs::write(
            source.join(LEARNED_RULES_FILE),
            b"# 08d learned rules\n\n- verify before shipping\n",
        )?;
        fs::write(
            source.join("config.yaml"),
            b"channels:\n  client_secret: \"08d-DO-NOT-MIGRATE\"\n",
        )?;
        Ok(())
    }

    fn build_package_from_source(
        source_root: &Path,
        package_root: &Path,
        generation: &str,
        workspace: &str,
    ) -> anyhow::Result<ApplicationBackupManifest> {
        let source_root = fs::canonicalize(source_root)?;
        fs::create_dir_all(package_root)?;
        let database =
            open_backup_test_database(source_root.join("state.sqlite"), generation, workspace)?;
        let (receipt, memory_files) = capture_memory_snapshot(&source_root, package_root, || {
            Ok(database.backup_to(package_root.join("state.sqlite"))?)
        })?;
        let (db_bytes, db_sha256) = digest_file(&package_root.join("state.sqlite"))?;
        let scope_id = workspace.to_owned();
        let uploads = source_root.join("uploads");
        let artifact_root = source_root.join("artifacts");
        let user_input = artifact_root.join("user-input");
        let mut managed_files = Vec::new();
        collect_managed_root(
            &source_root,
            package_root,
            &scope_id,
            ManagedFileKind::Attachment,
            &uploads,
            None,
            &mut managed_files,
        )?;
        collect_managed_root(
            &source_root,
            package_root,
            &scope_id,
            ManagedFileKind::UserInput,
            &user_input,
            None,
            &mut managed_files,
        )?;
        let excluded_user_input = fs::canonicalize(&user_input).ok();
        collect_managed_root(
            &source_root,
            package_root,
            &scope_id,
            ManagedFileKind::ToolOutput,
            &artifact_root,
            excluded_user_input.as_deref(),
            &mut managed_files,
        )?;
        let manifest = ApplicationBackupManifest {
            schema_version: SCHEMA_VERSION,
            scopes: vec![ApplicationBackupScope {
                scope_id,
                database: BackupDatabase {
                    relative_path: PathBuf::from("state.sqlite"),
                    database_id: receipt.database_id,
                    database_kind: receipt.database_kind,
                    workspace_id: receipt.workspace_id,
                    product_data_generation: receipt.product_data_generation,
                    format_version: receipt.format_version,
                    bytes: db_bytes,
                    sha256: db_sha256,
                },
                managed_files,
                external_dependencies: vec![
                    ExternalDependency {
                        kind: "attachment_reference_scope".into(),
                        location: uploads.display().to_string(),
                        reason: "only files under the application uploads directory are packaged; references to files outside it remain external dependencies".into(),
                    },
                    ExternalDependency {
                        kind: "channel_credentials".into(),
                        location: "platform-channel-credentials".into(),
                        reason: "channel credentials and authorizations are not included in the package; reconnect and revalidate each channel explicitly".into(),
                    },
                ],
                memory_files: Some(memory_files),
            }],
        };
        write_manifest(package_root, &manifest)?;
        ensure!(
            VerifiedApplicationBackup::open_restored_root(package_root)?.is_some(),
            "built package did not verify"
        );
        Ok(manifest)
    }

    fn build_rebackup_from_restored(
        restored_root: &Path,
        package_root: &Path,
        generation: &str,
        workspace: &str,
    ) -> anyhow::Result<ApplicationBackupManifest> {
        let restored_root = fs::canonicalize(restored_root)?;
        fs::create_dir_all(package_root)?;
        let database =
            open_backup_test_database(restored_root.join("state.sqlite"), generation, workspace)?;
        let mapping = VerifiedApplicationBackup::capture_managed_files(&restored_root, &database)?
            .context("restored root lost its managed file mapping")?;
        let (receipt, memory_files) =
            capture_memory_snapshot(&restored_root, package_root, || {
                Ok(database.backup_to(package_root.join("state.sqlite"))?)
            })?;
        let (db_bytes, db_sha256) = digest_file(&package_root.join("state.sqlite"))?;
        let mut managed_files = Vec::new();
        copy_restored_managed_files(&mapping, mapping.as_ref(), package_root, &mut managed_files)?;
        let uploads = restored_root.join("uploads");
        let artifact_root = restored_root.join("artifacts");
        let user_input = artifact_root.join("user-input");
        collect_managed_root(
            &restored_root,
            package_root,
            workspace,
            ManagedFileKind::Attachment,
            &uploads,
            None,
            &mut managed_files,
        )?;
        collect_managed_root(
            &restored_root,
            package_root,
            workspace,
            ManagedFileKind::UserInput,
            &user_input,
            None,
            &mut managed_files,
        )?;
        let excluded_user_input = fs::canonicalize(&user_input).ok();
        collect_managed_root(
            &restored_root,
            package_root,
            workspace,
            ManagedFileKind::ToolOutput,
            &artifact_root,
            excluded_user_input.as_deref(),
            &mut managed_files,
        )?;
        let mut external_dependencies = mapping.manifest().scopes[0].external_dependencies.clone();
        external_dependencies.push(ExternalDependency {
            kind: "attachment_reference_scope".into(),
            location: uploads.display().to_string(),
            reason: "only files under the application uploads directory are packaged; references to files outside it remain external dependencies".into(),
        });
        let manifest = ApplicationBackupManifest {
            schema_version: SCHEMA_VERSION,
            scopes: vec![ApplicationBackupScope {
                scope_id: workspace.to_owned(),
                database: BackupDatabase {
                    relative_path: PathBuf::from("state.sqlite"),
                    database_id: receipt.database_id,
                    database_kind: receipt.database_kind,
                    workspace_id: receipt.workspace_id,
                    product_data_generation: receipt.product_data_generation,
                    format_version: receipt.format_version,
                    bytes: db_bytes,
                    sha256: db_sha256,
                },
                managed_files,
                external_dependencies,
                memory_files: Some(memory_files),
            }],
        };
        write_manifest(package_root, &manifest)?;
        ensure!(
            VerifiedApplicationBackup::open_restored_root(package_root)?.is_some(),
            "rebackup package did not verify"
        );
        Ok(manifest)
    }

    fn spawn_restore_child(package: &Path, target: &Path, report: &Path) -> anyhow::Result<()> {
        let executable = std::env::current_exe()?;
        let output = std::process::Command::new(&executable)
            .args([
                "--exact",
                "application_backup::tests::restore_child_probe",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("ECHO_08D_RESTORE_PACKAGE", package)
            .env("ECHO_08D_RESTORE_TARGET", target)
            .env("ECHO_08D_RESTORE_REPORT", report)
            .output()?;
        ensure!(
            output.status.success(),
            "independent restore child failed: status={}; stdout={}; stderr={}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        ensure!(
            String::from_utf8_lossy(&output.stdout).contains("08D_RESTORE_CHILD_OK"),
            "independent restore child did not reach its completion marker"
        );
        Ok(())
    }

    #[test]
    #[ignore = "08d internal child restore probe; invoked with ECHO_08D_RESTORE_* by the parent test"]
    fn restore_child_probe() -> anyhow::Result<()> {
        let Ok(package) = std::env::var("ECHO_08D_RESTORE_PACKAGE") else {
            return Ok(());
        };
        let package = PathBuf::from(package);
        let target = PathBuf::from(std::env::var("ECHO_08D_RESTORE_TARGET")?);
        let report = PathBuf::from(std::env::var("ECHO_08D_RESTORE_REPORT")?);
        let restored = restore_application_backup(&package, &target)?;
        // 只读校验即可；不要在这里打开可写 SqliteDatabase：open_application 会执行
        // PRAGMA journal_mode=WAL 并改写 state.sqlite 头部字节，之后父进程按清单
        // 核对 database SHA 时就会误判为 SHA 不符（这是打开副作用，不是恢复改了包）。
        let _verified = VerifiedApplicationBackup::open_restored_root(&target)?
            .context("child restored root did not verify")?;
        let payload = serde_json::json!({
            "restored": true,
            "data_root": restored.data_root,
            "external_dependencies": restored.external_dependencies,
            "memory_files": restored.memory_files,
            "pid": std::process::id(),
        });
        fs::write(&report, serde_json::to_vec_pretty(&payload)?)?;
        println!("08D_RESTORE_CHILD_OK");
        Ok(())
    }

    #[tokio::test]
    async fn independent_process_restore_from_unavailable_source_then_rebackup_and_restore()
    -> anyhow::Result<()> {
        use echo_agent::llm::types::Message;

        let temp = tempfile::tempdir()?;
        let source = temp.path().join("source");
        build_rich_source(&source, GENERATION_08D, WORKSPACE_08D).await?;
        let source = fs::canonicalize(&source)?;
        let b1 = temp.path().join("b1");
        let manifest_b1 = build_package_from_source(&source, &b1, GENERATION_08D, WORKSPACE_08D)?;
        let b1_tree = snapshot_tree(&b1)?;
        assert_eq!(
            manifest_b1.scopes.len(),
            1,
            "single-scope manifest expected"
        );
        let original = manifest_b1.scopes[0]
            .managed_files
            .iter()
            .find(|file| file.kind == ManagedFileKind::Attachment)
            .context("fixture attachment missing")?
            .original_path
            .clone();
        assert!(
            original.starts_with(&source),
            "fixture original path escaped the source root"
        );

        let retained_source = temp.path().join("source-retained");
        fs::rename(&source, &retained_source)?;
        assert!(!source.exists(), "source root is still available");
        assert!(
            !original.exists(),
            "managed original path is still available"
        );

        let r1 = temp.path().join("r1");
        let report1 = temp.path().join("r1-report.json");
        spawn_restore_child(&b1, &r1, &report1)?;
        let report1: serde_json::Value = serde_json::from_slice(&fs::read(&report1)?)?;
        assert_eq!(report1["restored"], serde_json::json!(true));
        assert_eq!(
            snapshot_tree(&b1)?,
            b1_tree,
            "independent restore changed b1"
        );

        let restored1 = VerifiedApplicationBackup::open_restored_root(&r1)?
            .context("independent restored root did not verify")?;
        let scope1 = &restored1.manifest().scopes[0];
        assert_eq!(scope1.scope_id, WORKSPACE_08D);
        assert_eq!(
            scope1.database.database_id,
            manifest_b1.scopes[0].database.database_id
        );
        assert_eq!(
            scope1.database.product_data_generation,
            manifest_b1.scopes[0].database.product_data_generation
        );
        assert_eq!(scope1.memory_files, manifest_b1.scopes[0].memory_files);
        assert_eq!(
            scope1.database.sha256,
            manifest_b1.scopes[0].database.sha256
        );

        // First-generation restore preserves the original transcript; then the
        // restored root is written through its ordinary owner before rebackup.
        let store = TranscriptStore::open(&r1.join("state.sqlite"), GENERATION_08D, WORKSPACE_08D)?;
        assert_eq!(
            store
                .read_page("conversation-08d", 1, None, 10, 4096)?
                .messages
                .len(),
            2
        );
        store.append(
            "conversation-08d",
            1,
            "message-after-restore",
            Message::user("08d 恢复后的新消息".to_string()),
        )?;
        drop(store);
        let revised_memory: &[u8] = b"# 08d memory after restore\n";
        fs::write(r1.join(HOT_MEMORY_FILE), revised_memory)?;
        fs::remove_file(r1.join(LEARNED_RULES_FILE))?;
        fs::create_dir_all(r1.join("artifacts/tool-output"))?;
        fs::write(
            r1.join("artifacts/tool-output/new-after-restore.txt"),
            b"08d new artifact after restore",
        )?;

        let b2 = temp.path().join("b2");
        let manifest_b2 = build_rebackup_from_restored(&r1, &b2, GENERATION_08D, WORKSPACE_08D)?;
        let scope2 = &manifest_b2.scopes[0];
        assert_eq!(scope2.scope_id, WORKSPACE_08D);
        assert_eq!(
            scope2.database.database_id,
            manifest_b1.scopes[0].database.database_id
        );
        assert_eq!(
            scope2.database.product_data_generation,
            manifest_b1.scopes[0].database.product_data_generation
        );
        let memory_b2 = scope2
            .memory_files
            .as_ref()
            .context("rebackup lost memory declarations")?;
        assert_eq!(memory_b2.learned_rules, BackupMemoryFile::Absent);
        assert_eq!(
            memory_b2.memory,
            BackupMemoryFile::Present {
                bytes: u64::try_from(revised_memory.len())?,
                sha256: hex::encode(Sha256::digest(revised_memory)),
            }
        );
        let new_file = scope2
            .managed_files
            .iter()
            .find(|file| file.original_path.ends_with("new-after-restore.txt"))
            .context("rebackup did not merge the new managed artifact")?
            .clone();
        assert_eq!(
            fs::read(b2.join(&new_file.relative_path))?,
            b"08d new artifact after restore"
        );
        assert_eq!(
            scope2.managed_files.len(),
            4,
            "rebackup did not preserve inherited aliases plus the new file"
        );

        let b2_tree = snapshot_tree(&b2)?;
        fs::rename(&b1, temp.path().join("b1-retained"))?;
        fs::rename(&r1, temp.path().join("r1-retained"))?;
        assert!(
            !b1.exists() && !r1.exists(),
            "first generation paths are still available"
        );

        let r2 = temp.path().join("r2");
        let report2 = temp.path().join("r2-report.json");
        spawn_restore_child(&b2, &r2, &report2)?;
        let report2: serde_json::Value = serde_json::from_slice(&fs::read(&report2)?)?;
        assert_eq!(report2["restored"], serde_json::json!(true));
        assert_eq!(snapshot_tree(&b2)?, b2_tree, "second restore changed b2");
        assert!(VerifiedApplicationBackup::open_restored_root(&r2)?.is_some());

        let store2 =
            TranscriptStore::open(&r2.join("state.sqlite"), GENERATION_08D, WORKSPACE_08D)?;
        let page2 = store2.read_page("conversation-08d", 1, None, 10, 4096)?;
        assert_eq!(
            page2.messages.len(),
            3,
            "second restore lost the post-restore message"
        );
        assert!(page2.messages.iter().any(|row| {
            row.text
                .as_deref()
                .is_some_and(|text| text.contains("08d 恢复后的新消息"))
        }));
        assert_eq!(fs::read(r2.join(HOT_MEMORY_FILE))?, revised_memory.to_vec());
        assert!(
            !r2.join(LEARNED_RULES_FILE).exists(),
            "deleted memory file reappeared after second restore"
        );
        assert_eq!(
            fs::read(r2.join(&new_file.relative_path))?,
            b"08d new artifact after restore"
        );
        let receipt2 = inspect_application_snapshot(&r2.join("state.sqlite"))?;
        assert_eq!(
            receipt2.database_id,
            manifest_b1.scopes[0].database.database_id
        );
        assert_eq!(
            receipt2.product_data_generation,
            manifest_b1.scopes[0].database.product_data_generation
        );
        Ok(())
    }

    #[tokio::test]
    async fn restore_keeps_pending_invocation_notice_and_tool_records_without_recovery_or_effects()
    -> anyhow::Result<()> {
        use crate::tasks::task_runtime::agent_invocation_store::{
            AgentInvocationStatus, AgentInvocationStore,
        };
        use crate::tasks::task_runtime::{TaskRunStatus, TaskRuntimeStore};
        use crate::tool_execution::ToolExecutionRepository;

        let temp = tempfile::tempdir()?;
        let source = temp.path().join("source");
        build_rich_source(&source, GENERATION_08D, WORKSPACE_08D).await?;
        let package = temp.path().join("package");
        build_package_from_source(&source, &package, GENERATION_08D, WORKSPACE_08D)?;
        let package_before = snapshot_tree(&package)?;
        let package_counts = sqlite_row_counts(&package.join("state.sqlite"))?;
        assert_eq!(
            package_counts.get("echo_agent_task_run"),
            Some(&3),
            "rich fixture must carry three runs"
        );

        let target = temp.path().join("restored-effects");
        restore_application_backup(&package, &target)?;
        let verified = VerifiedApplicationBackup::open_restored_root(&target)?
            .context("restored root did not verify after effects-free restore")?;
        assert_eq!(
            snapshot_tree(&package)?,
            package_before,
            "restore changed its own package"
        );
        assert_eq!(
            sqlite_row_counts(&target.join("state.sqlite"))?,
            package_counts,
            "restore changed current row counts"
        );

        let store =
            TranscriptStore::open(&target.join("state.sqlite"), GENERATION_08D, WORKSPACE_08D)?;
        let database = store.database().clone();
        assert!(verified.matches_database(&database)?);
        let page = store.read_page("conversation-08d", 1, None, 10, 4096)?;
        assert_eq!(page.messages.len(), 2, "restored transcript page differs");
        let page_text = page
            .messages
            .iter()
            .filter_map(|row| row.text.clone())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            page_text.contains("08d 恢复正文"),
            "restored transcript lost the user text: {page_text}"
        );
        assert!(
            page_text.contains("08d 已保存正文"),
            "restored transcript lost the assistant text: {page_text}"
        );

        let checkpoint = runtime_state_store(database.clone())?
            .get_checkpoint("conversation-08d")
            .await?
            .context("restored checkpoint missing")?;
        assert_eq!(
            checkpoint.restore_runtime_payload()?.messages.len(),
            1,
            "restored checkpoint message count differs"
        );

        let tasks = TaskRuntimeStore::open_for_workspace_sqlite(database.clone(), WORKSPACE_08D)?;
        assert_eq!(
            tasks
                .get_run("run-08d-open")?
                .context("restored unfinished run missing")?
                .status,
            TaskRunStatus::Running,
            "restore must not settle an unfinished run"
        );
        let invocation = AgentInvocationStore::read_execution(&tasks, "execution-08d")?
            .context("restored accepted invocation missing")?;
        assert_eq!(
            invocation.invocation.status,
            AgentInvocationStatus::Accepted,
            "restore must not interrupt or settle an accepted invocation"
        );

        let repository = ToolExecutionRepository::from_database(database.clone())?;
        let summaries =
            repository.checked_summaries_for_conversation(WORKSPACE_08D, "conversation-08d")?;
        let detail_ref = summaries
            .iter()
            .find(|summary| summary.call_id == "call-08d")
            .context("restored tool summary missing")?
            .detail_ref
            .clone();
        assert!(
            repository
                .detail_manifest(WORKSPACE_08D, &detail_ref)?
                .result
                .is_some(),
            "restored tool result missing"
        );
        let mut cursor: Option<String> = None;
        let mut output = String::new();
        loop {
            let page =
                repository.read_output(WORKSPACE_08D, &detail_ref, cursor.as_deref(), 4096)?;
            for chunk in &page.chunks {
                output.push_str(&chunk.text);
            }
            if page.complete {
                assert!(
                    page.next_cursor.is_none(),
                    "complete tool page kept a cursor"
                );
                break;
            }
            cursor = page.next_cursor.clone();
            ensure!(cursor.is_some(), "incomplete tool page lacked a cursor");
        }
        assert!(
            output.contains("08d tool output"),
            "restored tool output differs: {output}"
        );
        drop(repository);
        drop(tasks);
        drop(store);
        drop(database);

        assert_eq!(
            sqlite_row_counts(&target.join("state.sqlite"))?,
            package_counts,
            "restore plus readback changed current row counts (recovery or compensation ran)"
        );
        let notices = count_rows(
            &target.join("state.sqlite"),
            "SELECT COUNT(*) FROM echo_agent_task_record WHERE record_kind='result_notice_v1'",
        )?;
        assert_eq!(
            notices, 1,
            "restored result notice obligation missing or duplicated"
        );
        Ok(())
    }

    #[tokio::test]
    async fn credential_and_unlisted_scope_files_are_not_packaged_or_restored() -> anyhow::Result<()>
    {
        let temp = tempfile::tempdir()?;
        let source = temp.path().join("source");
        build_rich_source(&source, GENERATION_08D, WORKSPACE_08D).await?;
        fs::write(
            source.join("unlisted-notes.txt"),
            b"not application-managed data",
        )?;
        assert!(
            contains_bytes(
                &fs::read(source.join("config.yaml"))?,
                CREDENTIAL_SENTINEL_08D
            ),
            "fixture credential sentinel missing"
        );

        let other_root = temp.path().join("other-workspace");
        fs::create_dir(&other_root)?;
        let other = open_backup_test_database(
            other_root.join("state.sqlite"),
            "other-generation",
            "other-workspace",
        )?;
        drop(other);
        let other_before = digest_file(&other_root.join("state.sqlite"))?;

        let package = temp.path().join("package");
        build_package_from_source(&source, &package, GENERATION_08D, WORKSPACE_08D)?;
        let package_tree = snapshot_tree(&package)?;
        assert!(
            !package_tree.contains_key(&PathBuf::from("config.yaml")),
            "credential file was packaged"
        );
        assert!(
            !package_tree.contains_key(&PathBuf::from("unlisted-notes.txt")),
            "unlisted source file was packaged"
        );
        for (relative, (_, marker)) in &package_tree {
            if marker.as_str() == "dir" {
                continue;
            }
            let bytes = fs::read(package.join(relative))?;
            assert!(
                !contains_bytes(&bytes, CREDENTIAL_SENTINEL_08D),
                "credential sentinel reached package file {}",
                relative.display()
            );
        }
        let manifest_text = fs::read_to_string(package.join(MANIFEST_PATH))?;
        assert!(
            !manifest_text.contains("08d-DO-NOT-MIGRATE"),
            "credential sentinel reached the manifest"
        );
        assert!(
            manifest_text.contains("channel_credentials"),
            "manifest lost its channel credential dependency note"
        );

        let target = temp.path().join("restored-credentials");
        let restored = restore_application_backup(&package, &target)?;
        assert!(
            !target.join("config.yaml").exists(),
            "credential file was restored"
        );
        assert!(
            !target.join("unlisted-notes.txt").exists(),
            "unlisted source file was restored"
        );
        let restored_tree = snapshot_tree(&target)?;
        for (relative, (_, marker)) in &restored_tree {
            if marker.as_str() == "dir" || relative.as_path() == Path::new(MANIFEST_PATH) {
                continue;
            }
            let bytes = fs::read(target.join(relative))?;
            assert!(
                !contains_bytes(&bytes, CREDENTIAL_SENTINEL_08D),
                "credential sentinel reached restored file {}",
                relative.display()
            );
        }
        assert!(
            restored.external_dependencies.iter().any(|entry| {
                entry.dependency.kind == "channel_credentials"
                    && entry.status == ExternalDependencyStatus::ReconnectRequired
            }),
            "restored receipt lost its reconnect-required credential dependency"
        );
        assert_eq!(
            digest_file(&other_root.join("state.sqlite"))?,
            other_before,
            "restore changed another workspace root"
        );
        assert!(
            source.join("config.yaml").is_file(),
            "source credential sentinel was removed"
        );
        Ok(())
    }
}
