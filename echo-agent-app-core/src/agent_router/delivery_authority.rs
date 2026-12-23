// Application injection point for the Agent inbox delivery authority.
//
// The framework `DeliveryStore` contract owns the lifecycle; this module only
// answers "which store backs this inbox target" and "how does a workspace
// retirement purge every inbox of that workspace". The router therefore never
// constructs a file journal, and a host can hand in the workspace database it
// already owns.

use echo_agent::delivery::{DeliveryStore, SqliteDeliveryStore};
use echo_agent::sqlite::SqliteDatabase;

/// Stable database `target_key` for one Agent inbox.
fn agent_address_key(target: &AgentAddress) -> String {
    // The namespace separates Agent inboxes from cron/channel deliveries. A
    // length prefix makes arbitrary Unicode/control characters in ids safe.
    let workspace = target.workspace_id.as_str();
    format!(
        "agent-inbox:{}:{workspace}{}",
        workspace.len(),
        target.conversation_id
    )
}

/// One delivery authority per router root.
///
/// Implementations may open their store lazily; every method is called from a
/// blocking task, so a SQL implementation can use the owner's blocking API.
pub(crate) trait AgentDeliveryAuthority: Send + Sync {
    /// Application metadata shares the delivery database owner; no sidecar
    /// manifests or group files participate in discovery or recovery.
    fn metadata(&self) -> Result<AgentRoutingMetadata, AgentRouterError>;

    /// Retire the current target and its deliveries in one database transaction.
    fn purge_target(&self, target: &AgentAddress) -> Result<(), AgentRouterError> {
        self.metadata()?.purge_target(target)
    }

    /// Open (or return) the store of one inbox target.
    fn open(
        &self,
        target: &AgentAddress,
    ) -> Result<Arc<dyn DeliveryStore<AgentAddress, AgentMessage>>, AgentRouterError>;

    /// Purge every retained inbox of one workspace.
    fn purge_workspace(&self, workspace_id: &WorkspaceId) -> Result<(), AgentRouterError>;
}

/// Delivery authority backed by an injected current-format database.
pub(crate) struct SqliteDeliveryAuthority {
    database: SqliteDatabase,
    scope_id: String,
}

impl SqliteDeliveryAuthority {
    /// Bind the application database and its business scope.
    ///
    /// The scope comes from the application (`business_scope_id`), so global
    /// and workspace databases never share delivery rows by accident.
    pub(crate) fn new(database: SqliteDatabase, scope_id: impl Into<String>) -> Self {
        Self {
            database,
            scope_id: scope_id.into(),
        }
    }

    /// Create the delivery tables in this database (idempotent).
    pub(crate) fn ensure_schema(&self) -> Result<(), AgentRouterError> {
        crate::scheduler::schedule_sqlite::NOTIFICATION_TABLES.ensure(&self.database).map_err(|error| {
            AgentRouterError::DeliveryAuthority(format!("create delivery tables: {error}"))
        })?;
        ensure_agent_router_schema(&self.database)
    }
}

impl AgentDeliveryAuthority for SqliteDeliveryAuthority {
    fn metadata(&self) -> Result<AgentRoutingMetadata, AgentRouterError> {
        Ok(AgentRoutingMetadata {
            database: self.database.clone(),
            scope_id: self.scope_id.clone(),
        })
    }

    fn open(
        &self,
        target: &AgentAddress,
    ) -> Result<Arc<dyn DeliveryStore<AgentAddress, AgentMessage>>, AgentRouterError> {
        self.metadata()?.register_target(target)?;
        Ok(Arc::new(
            SqliteDeliveryStore::new(
                self.database.clone(),
                self.scope_id.clone(),
                target.clone(),
                agent_address_key(target),
            ).with_tables(crate::scheduler::schedule_sqlite::NOTIFICATION_TABLES)
            .with_retention(DeliveryLedgerConfig {
                terminal_retention: INBOX_TERMINAL_RETENTION,
                terminal_retention_bytes: INBOX_TERMINAL_RETENTION_BYTES,
            }),
        ))
    }

    fn purge_workspace(&self, workspace_id: &WorkspaceId) -> Result<(), AgentRouterError> {
        self.metadata()?.purge_workspace(workspace_id)
    }
}

/// Delivery authority that opens its own current-format database under the
/// router root on first use.
///
/// This keeps `AgentRouter::new(root)` usable for standalone hosts and tests
/// without reintroducing a file ledger. Production wiring injects the
/// application database with [`SqliteDeliveryAuthority`] instead.
pub(crate) struct LocalDeliveryAuthority {
    root: PathBuf,
    opened: StdMutex<Option<Arc<SqliteDeliveryAuthority>>>,
}

/// Database identity of the router-owned fallback database.
///
/// The generation is a stable constant so reopening the same root keeps the same
/// database identity; a different value would be rejected as another format.
const LOCAL_DELIVERY_GENERATION: &str = "echo-agent-router-delivery-v12";
/// Business scope of the router-owned fallback database.
const LOCAL_DELIVERY_SCOPE: &str = "user";

impl LocalDeliveryAuthority {
    pub(crate) fn new(root: PathBuf) -> Self {
        Self {
            root,
            opened: StdMutex::new(None),
        }
    }

    fn authority(&self) -> Result<Arc<SqliteDeliveryAuthority>, AgentRouterError> {
        let mut guard = self
            .opened
            .lock()
            .map_err(|_| AgentRouterError::StateUnavailable)?;
        if let Some(authority) = guard.as_ref() {
            return Ok(Arc::clone(authority));
        }
        let database = SqliteDatabase::open_user_core(
            self.root.join("delivery.sqlite3"),
            LOCAL_DELIVERY_GENERATION,
        )
        .map_err(|error| {
            AgentRouterError::DeliveryAuthority(format!(
                "open local delivery database {}: {error}",
                self.root.display()
            ))
        })?;
        let authority = Arc::new(SqliteDeliveryAuthority::new(database, LOCAL_DELIVERY_SCOPE));
        authority.ensure_schema()?;
        *guard = Some(Arc::clone(&authority));
        Ok(authority)
    }
}

impl AgentDeliveryAuthority for LocalDeliveryAuthority {
    fn metadata(&self) -> Result<AgentRoutingMetadata, AgentRouterError> {
        self.authority()?.metadata()
    }

    fn open(
        &self,
        target: &AgentAddress,
    ) -> Result<Arc<dyn DeliveryStore<AgentAddress, AgentMessage>>, AgentRouterError> {
        self.authority()?.open(target)
    }

    fn purge_workspace(&self, workspace_id: &WorkspaceId) -> Result<(), AgentRouterError> {
        self.authority()?.purge_workspace(workspace_id)
    }
}
