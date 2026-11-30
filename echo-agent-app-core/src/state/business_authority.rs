//! 本机业务恢复的单一运行 owner；普通 SQLite 读连接和备份仍可并发。

use std::path::Path;
use std::sync::OnceLock;

use echo_agent::sqlite::SqliteDatabase;
use sha2::{Digest, Sha256};

use crate::tasks::task_runtime::root_authority::RootTransactionAuthority;

/// Reuses the TaskRuntime's process-canonical OS lease, including its closing
/// handshake. Cloning this handle shares the original owner, never a new lease.
#[derive(Clone)]
pub(crate) struct BusinessRuntimeAuthority {
    authority: Option<RootTransactionAuthority>,
}

impl BusinessRuntimeAuthority {
    pub(crate) fn acquire(database: &SqliteDatabase, scope: &str) -> anyhow::Result<Self> {
        Self::acquire_with(database, scope, || {})
    }

    pub(crate) fn acquire_for_startup(
        database: &SqliteDatabase,
        scope: &str,
    ) -> anyhow::Result<Self> {
        Self::acquire_with(database, scope, || {
            if let Err(error) =
                crate::application_backup::cleanup_expired_managed_artifacts(database)
            {
                tracing::warn!(%error, "Could not clean expired unreferenced application artifacts");
            }
        })
    }

    fn acquire_with(
        database: &SqliteDatabase,
        scope: &str,
        on_first_open: impl FnOnce(),
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(
            !scope.trim().is_empty(),
            "business runtime scope must not be empty"
        );
        if database.path() == Path::new(":memory:") {
            return Ok(Self { authority: None });
        }
        let name = database
            .path()
            .file_name()
            .ok_or_else(|| anyhow::anyhow!("business database has no physical file name"))?;
        // Recovery helpers such as tool interruption cover this database's
        // business scope. A logical Task namespace must not choose a different
        // lease and bypass that same producer admission.
        let authority_scope = crate::state::business_schema::business_scope_id(database);
        let scope_digest = Sha256::digest(authority_scope.as_bytes());
        let mut lease_name = name.to_os_string();
        lease_name.push(format!(".business-runtime-{scope_digest:x}"));
        let key = database.path().with_file_name(lease_name);
        // 本机场景仍需要此锁：第二个 Echo 进程不能将活跃 owner 当成崩溃，
        // 把其工具标 Interrupted 或移除 Task intent。它不是权限/full-auto 门控。
        // 该 sidecar 只证明运行所有权；当前业务事实仍只在 SQLite 表中。
        let authority = RootTransactionAuthority::open_with(&key, on_first_open).map_err(|error| {
            anyhow::anyhow!("Echo business runtime is already owned for scope {authority_scope} (requested {scope}): {error}")
        })?;
        Ok(Self {
            authority: Some(authority),
        })
    }

    pub(crate) fn process_epoch(&self) -> &'static str {
        match self.authority.as_ref() {
            Some(authority) => authority.process_epoch(),
            None => {
                static MEMORY_EPOCH: OnceLock<String> = OnceLock::new();
                MEMORY_EPOCH.get_or_init(|| uuid::Uuid::new_v4().to_string())
            }
        }
    }
}
