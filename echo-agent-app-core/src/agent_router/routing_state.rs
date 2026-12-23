// Current address discovery and group state of the application router.
// Discovery is independent of delivery retention: an empty inbox remains an
// address until explicit retirement, while a group is one current entity.
use echo_agent::sqlite::rusqlite::{
    Connection as RoutingConnection, OptionalExtension as _, Transaction as RoutingTransaction,
    params as routing_params,
};

pub(crate) const AGENT_ROUTER_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS echo_product_agent_inbox_target (
    scope_id TEXT NOT NULL,
    workspace_id TEXT NOT NULL,
    conversation_id TEXT NOT NULL,
    target_key TEXT NOT NULL,
    PRIMARY KEY (scope_id, workspace_id, conversation_id),
    UNIQUE (scope_id, target_key)
);
CREATE TABLE IF NOT EXISTS echo_product_agent_group (
    scope_id TEXT NOT NULL,
    group_id TEXT NOT NULL,
    name TEXT NOT NULL,
    payload_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    PRIMARY KEY (scope_id, group_id)
);
CREATE INDEX IF NOT EXISTS idx_agent_group_name ON echo_product_agent_group(scope_id, name, group_id);
"#;

pub(crate) fn ensure_agent_router_schema(
    database: &echo_agent::sqlite::SqliteDatabase,
) -> Result<(), AgentRouterError> {
    database
        .transaction_blocking(None, |transaction| {
            transaction
                .execute_batch(AGENT_ROUTER_DDL)
                .map_err(|error| {
                    echo_agent::error::ReactError::Other(format!(
                        "create Agent router tables: {error}"
                    ))
                })
        })
        .map_err(routing_failure)
}

#[derive(Clone)]
pub(crate) struct AgentRoutingMetadata {
    database: echo_agent::sqlite::SqliteDatabase,
    scope_id: String,
}

fn routing_failure(error: impl std::fmt::Display) -> AgentRouterError {
    AgentRouterError::DeliveryAuthority(format!("Agent routing current-state storage: {error}"))
}

impl AgentRoutingMetadata {
    fn transaction<T>(
        &self,
        operation: impl FnOnce(&RoutingTransaction<'_>) -> Result<T, AgentRouterError>,
    ) -> Result<T, AgentRouterError> {
        let mut failure = None;
        let result = self.database.transaction_blocking(None, |transaction| {
            operation(transaction).map_err(|error| {
                failure = Some(error);
                echo_agent::error::ReactError::Other("Agent routing transaction aborted".into())
            })
        });
        match result {
            Ok(value) => Ok(value),
            Err(error) => Err(failure.unwrap_or_else(|| routing_failure(error))),
        }
    }

    fn read<T>(
        &self,
        operation: impl FnOnce(&RoutingConnection) -> Result<T, AgentRouterError>,
    ) -> Result<T, AgentRouterError> {
        let mut failure = None;
        let result = self.database.read_blocking(None, |connection| {
            operation(connection).map_err(|error| {
                failure = Some(error);
                echo_agent::error::ReactError::Other("Agent routing read failed".into())
            })
        });
        match result {
            Ok(value) => Ok(value),
            Err(error) => Err(failure.unwrap_or_else(|| routing_failure(error))),
        }
    }

    fn register_target(&self, target: &AgentAddress) -> Result<(), AgentRouterError> {
        target.validate()?;
        self.transaction(|transaction| {
            transaction
                .execute(
                    "INSERT INTO echo_product_agent_inbox_target
                         (scope_id, workspace_id, conversation_id, target_key)
                     VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT(scope_id, workspace_id, conversation_id) DO NOTHING",
                    routing_params![
                        self.scope_id,
                        target.workspace_id.as_str(),
                        target.conversation_id,
                        agent_address_key(target),
                    ],
                )
                .map_err(routing_failure)?;
            Ok(())
        })
    }

    fn list_targets(&self) -> Result<Vec<AgentAddress>, AgentRouterError> {
        self.read(|connection| {
            let mut statement = connection
                .prepare(
                    "SELECT workspace_id, conversation_id FROM echo_product_agent_inbox_target
                     WHERE scope_id = ?1 ORDER BY workspace_id, conversation_id",
                )
                .map_err(routing_failure)?;
            let mut rows = statement
                .query(routing_params![self.scope_id])
                .map_err(routing_failure)?;
            let mut targets = Vec::new();
            while let Some(row) = rows.next().map_err(routing_failure)? {
                let workspace: String = row.get(0).map_err(routing_failure)?;
                let conversation: String = row.get(1).map_err(routing_failure)?;
                let workspace_id = serde_json::from_value(serde_json::Value::String(workspace))
                    .map_err(routing_failure)?;
                let target = AgentAddress::new(workspace_id, conversation);
                target.validate()?;
                targets.push(target);
            }
            Ok(targets)
        })
    }

    fn target_exists(&self, target: &AgentAddress) -> Result<bool, AgentRouterError> {
        self.read(|connection| {
            connection
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM echo_product_agent_inbox_target
                     WHERE scope_id = ?1 AND workspace_id = ?2 AND conversation_id = ?3)",
                    routing_params![
                        self.scope_id,
                        target.workspace_id.as_str(),
                        target.conversation_id,
                    ],
                    |row| row.get(0),
                )
                .map_err(routing_failure)
        })
    }

    fn purge_target(&self, target: &AgentAddress) -> Result<(), AgentRouterError> {
        self.transaction(|transaction| {
            // Delivery attempts use ON DELETE CASCADE. Content retention remains
            // owned by the shared content store, just as in DeliveryStore::purge.
            transaction
                .execute(
                    "DELETE FROM echo_product_notification_obligation WHERE scope_id = ?1 AND target_key = ?2",
                    routing_params![self.scope_id, agent_address_key(target)],
                )
                .map_err(routing_failure)?;
            transaction
                .execute(
                    "DELETE FROM echo_product_agent_inbox_target
                 WHERE scope_id = ?1 AND workspace_id = ?2 AND conversation_id = ?3",
                    routing_params![
                        self.scope_id,
                        target.workspace_id.as_str(),
                        target.conversation_id
                    ],
                )
                .map_err(routing_failure)?;
            Ok(())
        })
    }

    fn purge_workspace(&self, workspace: &WorkspaceId) -> Result<(), AgentRouterError> {
        self.transaction(|transaction| {
            transaction.execute(
                "DELETE FROM echo_product_notification_obligation WHERE scope_id = ?1 AND target_key IN
                 (SELECT target_key FROM echo_product_agent_inbox_target
                  WHERE scope_id = ?1 AND workspace_id = ?2)",
                routing_params![self.scope_id, workspace.as_str()],
            ).map_err(routing_failure)?;
            transaction.execute(
                "DELETE FROM echo_product_agent_inbox_target WHERE scope_id = ?1 AND workspace_id = ?2",
                routing_params![self.scope_id, workspace.as_str()],
            ).map_err(routing_failure)?;
            Ok(())
        })
    }

    fn load_group(
        &self,
        connection: &RoutingConnection,
        group_id: &str,
    ) -> Result<Option<AgentGroup>, AgentRouterError> {
        let row: Option<(String, String)> = connection
            .query_row(
                "SELECT name, payload_content_id FROM echo_product_agent_group
             WHERE scope_id = ?1 AND group_id = ?2",
                routing_params![self.scope_id, group_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(routing_failure)?;
        let Some((name, content_id)) = row else {
            return Ok(None);
        };
        let (codec, bytes) = echo_agent::sqlite::get_content(connection, &content_id)
            .map_err(routing_failure)?
            .ok_or_else(|| {
                routing_failure(format!("group {group_id} has missing content {content_id}"))
            })?;
        if codec != echo_agent::sqlite::CODEC_JSON {
            return Err(routing_failure(format!(
                "group {group_id} has invalid content codec {codec}"
            )));
        }
        let group: AgentGroup = serde_json::from_slice(&bytes).map_err(routing_failure)?;
        if group.group_id != group_id || group.name != name {
            return Err(routing_failure(format!(
                "group {group_id} content identity does not match its current row"
            )));
        }
        group.validate()?;
        Ok(Some(group))
    }

    fn write_group(
        &self,
        transaction: &RoutingTransaction<'_>,
        group: &AgentGroup,
    ) -> Result<(), AgentRouterError> {
        group.validate()?;
        let content_id =
            echo_agent::sqlite::put_json(transaction, echo_agent::sqlite::CODEC_JSON, group)
                .map_err(routing_failure)?;
        transaction
            .execute(
                "INSERT INTO echo_product_agent_group(scope_id, group_id, name, payload_content_id)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(scope_id, group_id) DO UPDATE
                 SET name = excluded.name, payload_content_id = excluded.payload_content_id",
                routing_params![self.scope_id, group.group_id, group.name, content_id],
            )
            .map_err(routing_failure)?;
        Ok(())
    }

    fn list_groups(&self) -> Result<Vec<AgentGroup>, AgentRouterError> {
        self.read(|connection| {
            let mut statement = connection.prepare(
                "SELECT group_id FROM echo_product_agent_group WHERE scope_id = ?1 ORDER BY name, group_id",
            ).map_err(routing_failure)?;
            let ids = statement.query_map(routing_params![self.scope_id], |row| row.get::<_, String>(0))
                .map_err(routing_failure)?.collect::<Result<Vec<_>, _>>().map_err(routing_failure)?;
            let mut groups = Vec::with_capacity(ids.len());
            for id in ids {
                let group = self.load_group(connection, &id)?
                    .ok_or_else(|| routing_failure(format!("group {id} disappeared during one read")))?;
                groups.push(group);
            }
            groups.sort_by(|left, right| left.name.to_lowercase().cmp(&right.name.to_lowercase())
                .then_with(|| left.group_id.cmp(&right.group_id)));
            Ok(groups)
        })
    }

    fn create_group(&self, group: AgentGroup) -> Result<AgentGroup, AgentRouterError> {
        self.transaction(|transaction| {
            if self.load_group(transaction, &group.group_id)?.is_some() {
                return Err(AgentRouterError::IdCollision {
                    message_id: group.group_id.clone(),
                });
            }
            self.write_group(transaction, &group)?;
            Ok(group)
        })
    }

    fn mutate_group(
        &self,
        group_id: &str,
        mutate: impl FnOnce(&mut AgentGroup) -> Result<(), AgentRouterError>,
    ) -> Result<AgentGroup, AgentRouterError> {
        self.transaction(|transaction| {
            let mut group = self
                .load_group(transaction, group_id)?
                .ok_or_else(|| AgentRouterError::GroupNotFound(group_id.to_string()))?;
            mutate(&mut group)?;
            group.updated_at = Utc::now();
            self.write_group(transaction, &group)?;
            Ok(group)
        })
    }

    fn delete_group(
        &self,
        group_id: &str,
        allow_side_conversation: bool,
    ) -> Result<bool, AgentRouterError> {
        self.transaction(|transaction| {
            let Some(group) = self.load_group(transaction, group_id)? else {
                return Ok(false);
            };
            if !allow_side_conversation && group.side_conversation.is_some() {
                return Err(AgentRouterError::Validation(
                    "Side Conversation groups are managed by the Side Conversation service".into(),
                ));
            }
            let changed = transaction
                .execute(
                    "DELETE FROM echo_product_agent_group WHERE scope_id = ?1 AND group_id = ?2",
                    routing_params![self.scope_id, group_id],
                )
                .map_err(routing_failure)?;
            Ok(changed == 1)
        })
    }
}
