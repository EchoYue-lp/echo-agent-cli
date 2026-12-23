use super::*;
use echo_agent::{
    memory::{
        ConversationStore, ManagedConversationDelete, ManagedConversationDeleteStatus,
        ManagedConversationImportLocator, PersistenceCallCapability, SqliteConversationTransaction,
        TranscriptProjectionApplyStatus, TranscriptProjectionBatch, project_message,
        transcript_projection_message_digest,
    },
    state::{
        ManagedRuntimeStateSnapshot, RuntimeCheckpointCasReceipt, RuntimeCheckpointCasRequest,
        RuntimeCheckpointCasStatus, RuntimeGenerationRetireReceipt, RuntimeGenerationRetireRequest,
        RuntimeGenerationRetireStatus, RuntimeScopeAuthority, RuntimeScopeLifecycle,
        RuntimeStateCapability, RuntimeStateClearReceipt, RuntimeStateExpectedVersion,
        RuntimeStateScopeClearReceipt, RuntimeStateStore, RuntimeStateVersion,
        RuntimeTranscriptCommitOutcome, ScopeRetirementAdvance, ScopeRetirementItem,
        ScopeRetirementItemStatus, ScopeRetirementManifest, ScopeRetirementReceipt,
        ScopeRetirementRequest, ScopeRetirementStatus,
    },
};
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
struct Scope {
    authority: RuntimeScopeAuthority,
    retiring: Option<ScopeRetirementManifest>,
    completed: Vec<ScopeRetirementReceipt>,
}

impl Scope {
    fn empty(id: &str) -> Self {
        Self {
            authority: RuntimeScopeAuthority {
                scope_id: id.into(),
                conversation_epoch: None,
                revision: 0,
                lifecycle: RuntimeScopeLifecycle::Active,
            },
            retiring: None,
            completed: Vec::new(),
        }
    }

    fn completed(&self, operation_id: &str) -> Option<ScopeRetirementReceipt> {
        let floor = self
            .completed
            .iter()
            .map(|receipt| receipt.retention_floor_epoch)
            .chain(
                self.retiring
                    .as_ref()
                    .and_then(|retiring| retiring.conversation_delete_receipt.as_ref())
                    .map(|receipt| receipt.retention_floor_epoch),
            )
            .max()
            .unwrap_or_default();
        let mut receipt = self
            .completed
            .iter()
            .find(|receipt| receipt.manifest.delete_operation_id == operation_id)?
            .clone();
        receipt.retention_floor_epoch = floor;
        receipt.status = if floor >= receipt.manifest.expected_conversation_epoch {
            ScopeRetirementStatus::ReceiptExpired
        } else {
            ScopeRetirementStatus::AlreadyCompleted
        };
        Some(receipt)
    }
}

fn read_scope(connection: &Connection, id: &str) -> Result<Option<Scope>> {
    let raw: Option<Vec<u8>> = connection
        .query_row(
            "SELECT state FROM echo_product_runtime_scope WHERE conversation_id = ?1",
            [id],
            |row| row.get(0),
        )
        .optional()
        .map_err(sqlite_error)?;
    raw.map(|raw| decode_scope(id, &raw)).transpose()
}

fn decode_scope(id: &str, raw: &[u8]) -> Result<Scope> {
    let scope: Scope = serde_json::from_slice(raw).map_err(|error| invalid(error.to_string()))?;
    if scope.authority.scope_id != id
        || scope.authority.revision == 0
        || (scope.authority.lifecycle == RuntimeScopeLifecycle::Retiring)
            != scope.retiring.is_some()
    {
        return Err(invalid("invalid runtime scope authority"));
    }
    if let Some(manifest) = &scope.retiring {
        manifest.validate(id)?;
        if Some(manifest.expected_conversation_epoch) != scope.authority.conversation_epoch {
            return Err(invalid(
                "scope retirement epoch disagrees with scope authority",
            ));
        }
    }
    for receipt in &scope.completed {
        receipt.validate()?;
        if receipt.scope.scope_id != id || receipt.scope.revision > scope.authority.revision {
            return Err(invalid(
                "retained scope receipt disagrees with scope authority",
            ));
        }
    }
    Ok(scope)
}

pub(super) fn validate_scopes(connection: &Connection) -> Result<()> {
    let mut statement = connection
        .prepare("SELECT conversation_id, state FROM echo_product_runtime_scope")
        .map_err(sqlite_error)?;
    let mut rows = statement.query([]).map_err(sqlite_error)?;
    while let Some(row) = rows.next().map_err(sqlite_error)? {
        let id: String = row.get(0).map_err(sqlite_error)?;
        let raw: Vec<u8> = row.get(1).map_err(sqlite_error)?;
        decode_scope(&id, &raw)?;
    }
    Ok(())
}

fn store_scope(transaction: &Transaction<'_>, scope: &Scope) -> Result<()> {
    transaction
        .execute(
            "INSERT INTO echo_product_runtime_scope (conversation_id, state) VALUES (?1, ?2)
         ON CONFLICT (conversation_id) DO UPDATE SET state = excluded.state",
            params![scope.authority.scope_id, to_json(scope)?],
        )
        .map_err(sqlite_error)?;
    Ok(())
}

fn state_in_scope(
    connection: &Connection,
    scope: &str,
    id: &str,
) -> Result<Option<CheckpointRecord>> {
    let state = checkpoint_record(connection, id)?;
    if state
        .as_ref()
        .is_some_and(|state| state.conversation_id != scope)
    {
        return Err(invalid("runtime state belongs to another scope"));
    }
    Ok(state)
}

fn state_ids(connection: &Connection, scope: &str) -> Result<Vec<String>> {
    let mut statement = connection
        .prepare_cached(
            "SELECT runtime_state_id FROM echo_product_runtime_checkpoint
         WHERE conversation_id = ?1 ORDER BY runtime_state_id",
        )
        .map_err(sqlite_error)?;
    let rows = statement
        .query_map([scope], |row| row.get(0))
        .map_err(sqlite_error)?;
    Ok(rows
        .collect::<std::result::Result<_, _>>()
        .map_err(sqlite_error)?)
}

fn state_version(record: Option<&CheckpointRecord>) -> RuntimeStateVersion {
    let Some(row) = record else {
        return RuntimeStateVersion::Absent;
    };
    if let Some(operation_id) = &row.retired_by {
        RuntimeStateVersion::Retired {
            revision: row.revision as u64,
            operation_id: operation_id.clone(),
        }
    } else if let Some(digest) = &row.unmanaged_digest {
        RuntimeStateVersion::Unmanaged {
            digest: digest.clone(),
        }
    } else {
        RuntimeStateVersion::Managed {
            revision: row.revision as u64,
        }
    }
}

fn expected_matches(
    expected: &RuntimeStateExpectedVersion,
    observed: &RuntimeStateVersion,
) -> bool {
    match (expected, observed) {
        (RuntimeStateExpectedVersion::Absent, RuntimeStateVersion::Absent) => true,
        (
            RuntimeStateExpectedVersion::Unmanaged { digest: expected },
            RuntimeStateVersion::Unmanaged { digest },
        ) => expected == digest,
        (
            RuntimeStateExpectedVersion::Managed { revision: expected },
            RuntimeStateVersion::Managed { revision },
        ) => expected == revision,
        _ => false,
    }
}

fn next_revision(revision: u64) -> Result<u64> {
    revision
        .checked_add(1)
        .ok_or_else(|| invalid("runtime revision exhausted"))
}

fn expected_revision(expected: &RuntimeStateExpectedVersion) -> Result<i64> {
    match expected {
        RuntimeStateExpectedVersion::Managed { revision } => {
            i64::try_from(*revision).map_err(|_| invalid("runtime revision exceeds SQLite range"))
        }
        _ => Ok(0),
    }
}

fn retire_state(
    transaction: &Transaction<'_>,
    scope: &str,
    id: &str,
    epoch: u64,
    version: &RuntimeStateVersion,
    operation: &str,
) -> Result<RuntimeStateVersion> {
    let revision = match version {
        RuntimeStateVersion::Managed { revision } => next_revision(*revision)?,
        _ => 1,
    };
    let stored_revision =
        i64::try_from(revision).map_err(|_| invalid("runtime revision exceeds SQLite range"))?;
    transaction
        .execute(
            "DELETE FROM echo_product_runtime_checkpoint_message WHERE runtime_state_id = ?1",
            [id],
        )
        .map_err(sqlite_error)?;
    transaction.execute(
        "INSERT INTO echo_product_runtime_checkpoint
             (runtime_state_id, conversation_id, epoch, revision, operation_id, message_count, retired_by)
         VALUES (?1, ?2, ?3, ?4, ?5, 0, ?5)
         ON CONFLICT (runtime_state_id) DO UPDATE SET
            epoch = excluded.epoch, revision = excluded.revision, operation_id = excluded.operation_id,
            envelope = NULL, message_count = 0, retired_by = excluded.retired_by,
            append_digest = NULL, unmanaged_digest = NULL",
        params![id, scope, i64::try_from(epoch).map_err(|_| invalid("invalid retirement epoch"))?, stored_revision, operation],
    ).map_err(sqlite_error)?;
    Ok(RuntimeStateVersion::Retired {
        revision,
        operation_id: operation.into(),
    })
}

fn window_keys(checkpoint: &AgentCheckpoint, scope: &str) -> Result<Vec<Option<String>>> {
    let mut keys = vec![None; checkpoint.payload.messages.len()];
    let Some(cursor) = &checkpoint.payload.transcript_projection else {
        return Ok(keys);
    };
    let derived = cursor.context_only.as_deref().unwrap_or_default();
    let total = cursor.projected.len() + derived.len();
    let mut derived = derived.iter().peekable();
    let mut projected = cursor.projected.iter();
    let mut candidates = checkpoint.payload.messages.iter().enumerate();
    for position in 0..total {
        let (digest, durable) = match derived.next_if(|item| item.position == position) {
            Some(item) => (&item.digest, None),
            None => {
                let item = projected
                    .next()
                    .ok_or_else(|| invalid("runtime cursor has a missing occurrence"))?;
                (&item.digest, Some(item.ordinal))
            }
        };
        let mut matched = false;
        for (index, message) in candidates.by_ref() {
            if message.role == echo_agent::llm::types::Role::System {
                continue;
            }
            if message.role == echo_agent::llm::types::Role::Tool
                && (message.tool_call_id.is_none() || message.name.is_none())
            {
                continue;
            }
            let observed = transcript_projection_message_digest(&project_message(scope, message)?)?;
            if observed == *digest {
                keys[index] = durable.map(|ordinal| {
                    super::super::transcript::projection_message_key(&cursor.generation_id, ordinal)
                });
                matched = true;
                break;
            }
        }
        if !matched {
            return Err(invalid(
                "runtime cursor does not match its model window occurrence",
            ));
        }
    }
    Ok(keys)
}

fn prepare_managed_write(
    request: &RuntimeCheckpointCasRequest,
    append_digest: Option<[u8; 32]>,
) -> Result<PreparedWrite> {
    let epoch = request
        .conversation_epoch
        .and_then(|epoch| i64::try_from(epoch).ok())
        .filter(|epoch| *epoch > 0)
        .ok_or_else(|| {
            invalid("format 12 managed checkpoint requires a valid conversation epoch")
        })?;
    if request.scope_id.trim().is_empty()
        || request.checkpoint.conversation_id != request.runtime_state_id
    {
        return Err(invalid("checkpoint does not match its runtime identity"));
    }
    if let Some(import) = request.managed_import.as_ref() {
        import.validate_for(request)?;
    }
    request.checkpoint.restore_managed_runtime_payload()?;
    let keys = window_keys(&request.checkpoint, &request.scope_id)?;
    let operation = hex::encode(Sha256::digest(to_json(&(
        &request.scope_id,
        &request.runtime_state_id,
        epoch,
        request.expected_scope_revision,
        &request.expected_state_version,
        &request.checkpoint,
        append_digest,
    ))?));
    PreparedWrite::new(
        CheckpointWrite {
            conversation_id: request.scope_id.clone(),
            epoch,
            expected_revision: expected_revision(&request.expected_state_version)?,
            operation_id: operation,
            checkpoint: request.checkpoint.clone(),
            transcript_keys: keys,
        },
        append_digest,
    )
}

fn cas_check(
    transaction: &Transaction<'_>,
    request: &RuntimeCheckpointCasRequest,
    write: &PreparedWrite,
) -> Result<(Scope, RuntimeCheckpointCasReceipt)> {
    let scope = read_scope(transaction, &request.scope_id)?
        .unwrap_or_else(|| Scope::empty(&request.scope_id));
    let row = state_in_scope(transaction, &request.scope_id, &request.runtime_state_id)?;
    let version = state_version(row.as_ref());
    let authority = &scope.authority;
    let epoch = request.conversation_epoch;
    let active = current_conversation(transaction, &request.scope_id, write.epoch)?;
    let import = request.managed_import.as_ref();
    let import_matches = if let Some(import) = import {
        validate_import_locator(transaction, import)?
    } else {
        true
    };
    let generation_matches = row.as_ref().is_none_or(|record| {
        record.epoch == 0
            || record.epoch == write.epoch
            || import.is_some_and(|import| record.epoch as u64 == import.request.expected_epoch)
    });
    let epoch_allowed = match authority.lifecycle {
        RuntimeScopeLifecycle::Active => {
            authority.conversation_epoch == epoch
                || authority.conversation_epoch.is_none()
                || import.is_some_and(|import| {
                    authority.conversation_epoch == Some(import.request.expected_epoch)
                })
        }
        RuntimeScopeLifecycle::Retiring => false,
        RuntimeScopeLifecycle::Tombstoned => epoch > authority.conversation_epoch,
    };
    let status = if matches!(version, RuntimeStateVersion::Retired { .. }) {
        RuntimeCheckpointCasStatus::GenerationRetired
    } else if !active || !epoch_allowed || !import_matches || !generation_matches {
        RuntimeCheckpointCasStatus::ScopeFenced
    } else if row.as_ref().is_some_and(|row| {
        row.operation_id == write.operation_id
            && row.envelope.is_some()
            && row.epoch == write.epoch
            && row.revision == write.next_revision
    }) && authority.revision == next_revision(request.expected_scope_revision)?
    {
        RuntimeCheckpointCasStatus::AlreadyCurrent
    } else if authority.revision != request.expected_scope_revision
        || !expected_matches(&request.expected_state_version, &version)
    {
        RuntimeCheckpointCasStatus::RevisionConflict
    } else {
        RuntimeCheckpointCasStatus::Applied
    };
    let receipt = RuntimeCheckpointCasReceipt {
        scope: authority.clone(),
        runtime_state_id: request.runtime_state_id.clone(),
        version,
        status,
    };
    Ok((scope, receipt))
}

fn apply_checkpoint(
    transaction: &Transaction<'_>,
    mut scope: Scope,
    mut receipt: RuntimeCheckpointCasReceipt,
    write: PreparedWrite,
    load_message: LoadMessage,
    import_operation: Option<&str>,
) -> Result<RuntimeCheckpointCasReceipt> {
    let epoch = write.epoch as u64;
    let revision = write.next_revision as u64;
    if let Some(operation) = import_operation {
        for id in state_ids(transaction, &write.conversation_id)? {
            if id == write.runtime_state_id {
                continue;
            }
            let row = state_in_scope(transaction, &write.conversation_id, &id)?
                .ok_or_else(|| invalid("import runtime member is missing"))?;
            if row.retired_by.is_none() && row.epoch < write.epoch {
                let retired_at = if row.epoch == 0 {
                    epoch - 1
                } else {
                    row.epoch as u64
                };
                retire_state(
                    transaction,
                    &write.conversation_id,
                    &id,
                    retired_at,
                    &state_version(Some(&row)),
                    operation,
                )?;
            }
        }
    }
    transaction.execute(
        "DELETE FROM echo_product_runtime_checkpoint_message WHERE runtime_state_id = ?1 AND epoch <> ?2",
        params![write.runtime_state_id, write.epoch],
    ).map_err(sqlite_error)?;
    write.save(transaction, load_message)?;
    scope.authority.conversation_epoch = Some(epoch);
    scope.authority.revision = next_revision(scope.authority.revision)?;
    scope.authority.lifecycle = RuntimeScopeLifecycle::Active;
    store_scope(transaction, &scope)?;
    receipt.scope = scope.authority;
    receipt.version = RuntimeStateVersion::Managed { revision };
    Ok(receipt)
}

fn validate_import_locator(
    transaction: &Transaction<'_>,
    import: &echo_agent::state::ManagedImportEpochTransition,
) -> Result<bool> {
    let raw: Option<String> = transaction.query_row(
        "SELECT import_locator FROM echo_product_conversation WHERE conversation_id = ?1 AND epoch = ?2
             AND projection_revision = ?3 AND deleted = 0",
        params![import.request.conversation_id, import.receipt.authority.epoch as i64,
                import.receipt.authority.revision as i64],
        |row| row.get(0),
    ).optional().map_err(sqlite_error)?.flatten();
    let Some(raw) = raw else {
        return Ok(false);
    };
    let locator: ManagedConversationImportLocator =
        serde_json::from_str(&raw).map_err(|error| invalid(error.to_string()))?;
    Ok(locator.matches(&import.request)
        && locator.applied_epoch == import.receipt.authority.epoch
        && locator.applied_revision == import.receipt.authority.revision)
}

fn is_repairable_import_window(
    connection: &Connection,
    conversation: &str,
    id: &str,
    epoch: i64,
) -> Result<bool> {
    let locator: Option<(String, i64)> = connection
        .query_row(
            "SELECT import_locator, epoch FROM echo_product_conversation
         WHERE conversation_id = ?1 AND deleted = 0 AND import_locator IS NOT NULL",
            [conversation],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(sqlite_error)?;
    let Some((raw, current_epoch)) = locator else {
        return Ok(false);
    };
    let locator: ManagedConversationImportLocator =
        serde_json::from_str(&raw).map_err(|error| invalid(error.to_string()))?;
    Ok(locator.conversation_id == conversation
        && locator.generation_id == id
        && locator.expected_epoch == epoch as u64
        && locator.applied_epoch == current_epoch as u64)
}

impl RuntimeStore {
    fn scope_authority(
        &self,
        context: Option<PersistenceCallContext>,
        scope: &str,
    ) -> BoxFuture<'_, Result<Option<RuntimeScopeAuthority>>> {
        let scope = scope.to_owned();
        Box::pin(self.database.read(context, move |connection| {
            let snapshot = connection.unchecked_transaction().map_err(sqlite_error)?;
            if let Some(record) = read_scope(&snapshot, &scope)? {
                return Ok(Some(record.authority));
            }
            let present = !state_ids(&snapshot, &scope)?.is_empty();
            Ok(present.then(|| Scope::empty(&scope).authority))
        }))
    }

    fn managed_snapshot(
        &self,
        context: Option<PersistenceCallContext>,
        scope: &str,
        id: &str,
    ) -> BoxFuture<'_, Result<Option<ManagedRuntimeStateSnapshot>>> {
        let scope = scope.to_owned();
        let id = id.to_owned();
        let load_message = self.load_message;
        Box::pin(self.database.read(context, move |connection| {
            let snapshot = connection.unchecked_transaction().map_err(sqlite_error)?;
            let Some(record) = state_in_scope(&snapshot, &scope, &id)? else {
                return Ok(None);
            };
            let authority = read_scope(&snapshot, &scope)?
                .unwrap_or_else(|| Scope::empty(&scope))
                .authority;
            let version = state_version(Some(&record));
            let eligible = record.envelope.is_some()
                && authority.lifecycle == RuntimeScopeLifecycle::Active
                && (record.epoch == 0
                    || (authority.conversation_epoch == Some(record.epoch as u64)
                        && (current_conversation(&snapshot, &scope, record.epoch)?
                            || is_repairable_import_window(
                                &snapshot,
                                &scope,
                                &id,
                                record.epoch,
                            )?)));
            let checkpoint = if eligible {
                Some(hydrate(&snapshot, &id, record, load_message)?.checkpoint)
            } else {
                None
            };
            Ok(Some(ManagedRuntimeStateSnapshot {
                scope: authority,
                runtime_state_id: id,
                version,
                checkpoint,
            }))
        }))
    }

    fn save_managed(
        &self,
        context: Option<PersistenceCallContext>,
        request: RuntimeCheckpointCasRequest,
    ) -> BoxFuture<'_, Result<RuntimeCheckpointCasReceipt>> {
        let load_message = self.load_message;
        Box::pin(async move {
            let write = prepare_managed_write(&request, None)?;
            self.database
                .transaction(context, move |transaction| {
                    let (scope, receipt) = cas_check(transaction, &request, &write)?;
                    if receipt.status == RuntimeCheckpointCasStatus::Applied {
                        apply_checkpoint(
                            transaction,
                            scope,
                            receipt,
                            write,
                            load_message,
                            request
                                .managed_import
                                .as_ref()
                                .map(|import| import.request.operation_id.as_str()),
                        )
                    } else {
                        Ok(receipt)
                    }
                })
                .await
        })
    }
}

impl RuntimeStateStore for RuntimeStore {
    fn runtime_state_capability(&self) -> RuntimeStateCapability {
        RuntimeStateCapability::RevisionedV1
    }

    fn persistence_call_capability(&self) -> PersistenceCallCapability {
        PersistenceCallCapability::AbsoluteDeadlineV1
    }

    fn commit_transcript_checkpoint_with_context<'a>(
        &'a self,
        context: PersistenceCallContext,
        conversation_store: &'a dyn ConversationStore,
        request: &'a RuntimeCheckpointCasRequest,
    ) -> BoxFuture<'a, Result<Option<RuntimeTranscriptCommitOutcome>>> {
        let Some(participant) = SqliteConversationTransaction::for_store(conversation_store)
            .filter(|participant| self.database.same_owner(participant.database()))
        else {
            return Box::pin(async { Ok(None) });
        };
        let load_message = self.load_message;
        Box::pin(async move {
            context.ensure_not_expired()?;
            let mut request = request.clone();
            let payload = request.checkpoint.restore_managed_runtime_payload()?;
            let expected = expected_revision(&request.expected_state_version)?
                .checked_add(1)
                .ok_or_else(|| invalid("joint checkpoint revision exhausted"))?;
            let pending = payload
                .pending_transcript_projection
                .as_ref()
                .ok_or_else(|| invalid("joint checkpoint is missing its transcript append"))?;
            if request.managed_import.is_some()
                || pending.batch.conversation_id != request.scope_id
                || Some(pending.batch.conversation_epoch) != request.conversation_epoch
                || pending.batch.generation_id != request.runtime_state_id
                || pending.base_runtime_revision != expected as u64
                || pending.attempt != 1
                || pending.last_attempt_class.is_some()
                || pending.last_error.is_some()
                || payload.transcript_projection.as_ref() != Some(&pending.cursor_before)
            {
                return Err(invalid(
                    "joint checkpoint does not match its initial append",
                ));
            }
            let pending = request
                .checkpoint
                .payload
                .pending_transcript_projection
                .take()
                .ok_or_else(|| invalid("joint checkpoint is missing its transcript append"))?;
            let append_digest = Sha256::digest(pending.batch.payload_digest.as_bytes()).into();
            let batch = pending.batch;
            request.checkpoint.payload.transcript_projection = Some(pending.cursor_after);
            let write = prepare_managed_write(&request, Some(append_digest))?;
            self.database
                .transaction(Some(context), move |transaction| {
                    commit_joint(
                        transaction,
                        context,
                        &participant,
                        request,
                        batch,
                        write,
                        load_message,
                    )
                })
                .await
                .map(Some)
        })
    }

    fn load_runtime_state<'a>(
        &'a self,
        scope: &'a str,
        id: &'a str,
    ) -> BoxFuture<'a, Result<Option<ManagedRuntimeStateSnapshot>>> {
        self.managed_snapshot(None, scope, id)
    }

    fn load_runtime_state_with_context<'a>(
        &'a self,
        context: PersistenceCallContext,
        scope: &'a str,
        id: &'a str,
    ) -> BoxFuture<'a, Result<Option<ManagedRuntimeStateSnapshot>>> {
        self.managed_snapshot(Some(context), scope, id)
    }

    fn load_scope_authority<'a>(
        &'a self,
        scope: &'a str,
    ) -> BoxFuture<'a, Result<Option<RuntimeScopeAuthority>>> {
        self.scope_authority(None, scope)
    }

    fn load_scope_authority_with_context<'a>(
        &'a self,
        context: PersistenceCallContext,
        scope: &'a str,
    ) -> BoxFuture<'a, Result<Option<RuntimeScopeAuthority>>> {
        self.scope_authority(Some(context), scope)
    }

    fn load_retired_runtime_epoch_with_context<'a>(
        &'a self,
        context: PersistenceCallContext,
        scope: &'a str,
        id: &'a str,
    ) -> BoxFuture<'a, Result<Option<u64>>> {
        let scope = scope.to_owned();
        let id = id.to_owned();
        Box::pin(self.database.read(Some(context), move |connection| {
            Ok(state_in_scope(connection, &scope, &id)?
                .filter(|state| state.retired_by.is_some() && state.epoch > 0)
                .map(|state| state.epoch as u64))
        }))
    }

    fn compare_and_save_checkpoint(
        &self,
        request: RuntimeCheckpointCasRequest,
    ) -> BoxFuture<'_, Result<RuntimeCheckpointCasReceipt>> {
        self.save_managed(None, request)
    }

    fn compare_and_save_checkpoint_with_context(
        &self,
        context: PersistenceCallContext,
        request: RuntimeCheckpointCasRequest,
    ) -> BoxFuture<'_, Result<RuntimeCheckpointCasReceipt>> {
        self.save_managed(Some(context), request)
    }

    fn retire_runtime_generation(
        &self,
        request: RuntimeGenerationRetireRequest,
    ) -> BoxFuture<'_, Result<RuntimeGenerationRetireReceipt>> {
        Box::pin(
            self.database
                .transaction(None, move |tx| retire_generation(tx, request)),
        )
    }

    fn retire_runtime_generation_with_context(
        &self,
        context: PersistenceCallContext,
        request: RuntimeGenerationRetireRequest,
    ) -> BoxFuture<'_, Result<RuntimeGenerationRetireReceipt>> {
        Box::pin(
            self.database
                .transaction(Some(context), move |tx| retire_generation(tx, request)),
        )
    }

    fn begin_scope_retirement(
        &self,
        request: ScopeRetirementRequest,
    ) -> BoxFuture<'_, Result<ScopeRetirementReceipt>> {
        Box::pin(
            self.database
                .transaction(None, move |tx| begin_retirement(tx, request)),
        )
    }

    fn begin_scope_retirement_with_context(
        &self,
        context: PersistenceCallContext,
        request: ScopeRetirementRequest,
    ) -> BoxFuture<'_, Result<ScopeRetirementReceipt>> {
        Box::pin(
            self.database
                .transaction(Some(context), move |tx| begin_retirement(tx, request)),
        )
    }

    fn continue_scope_retirement<'a>(
        &'a self,
        scope: &'a str,
        operation: &'a str,
        revision: u64,
        advance: ScopeRetirementAdvance,
    ) -> BoxFuture<'a, Result<ScopeRetirementReceipt>> {
        Box::pin(self.database.transaction(None, {
            let scope = scope.to_owned();
            let operation = operation.to_owned();
            move |tx| continue_retirement(tx, &scope, &operation, revision, advance)
        }))
    }

    fn continue_scope_retirement_with_context<'a>(
        &'a self,
        context: PersistenceCallContext,
        scope: &'a str,
        operation: &'a str,
        revision: u64,
        advance: ScopeRetirementAdvance,
    ) -> BoxFuture<'a, Result<ScopeRetirementReceipt>> {
        Box::pin(self.database.transaction(Some(context), {
            let scope = scope.to_owned();
            let operation = operation.to_owned();
            move |tx| continue_retirement(tx, &scope, &operation, revision, advance)
        }))
    }

    fn load_completed_scope_retirement<'a>(
        &'a self,
        context: PersistenceCallContext,
        scope: &'a str,
        epoch: u64,
    ) -> BoxFuture<'a, Result<Option<ScopeRetirementReceipt>>> {
        let scope = scope.to_owned();
        Box::pin(self.database.read(Some(context), move |connection| {
            let operation = ManagedConversationDelete::prepare(&scope, epoch)?;
            Ok(read_scope(connection, &scope)?
                .and_then(|scope| scope.completed(&operation.operation_id)))
        }))
    }

    fn get_checkpoint<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<Option<AgentCheckpoint>>> {
        let id = id.to_owned();
        let load_message = self.load_message;
        Box::pin(self.database.read(None, move |connection| {
            let snapshot = connection.unchecked_transaction().map_err(sqlite_error)?;
            let Some(record) = checkpoint_record(&snapshot, &id)? else {
                return Ok(None);
            };
            if record.envelope.is_none()
                || (record.epoch != 0
                    && !current_conversation(&snapshot, &record.conversation_id, record.epoch)?)
            {
                return Ok(None);
            }
            Ok(Some(
                hydrate(&snapshot, &id, record, load_message)?.checkpoint,
            ))
        }))
    }

    fn save_checkpoint<'a>(&'a self, checkpoint: &'a AgentCheckpoint) -> BoxFuture<'a, Result<()>> {
        self.save_checkpoint_for_scope(&checkpoint.conversation_id, checkpoint)
    }

    fn save_checkpoint_for_scope<'a>(
        &'a self,
        scope: &'a str,
        checkpoint: &'a AgentCheckpoint,
    ) -> BoxFuture<'a, Result<()>> {
        let load_message = self.load_message;
        Box::pin(async move {
            let payload = checkpoint.restore_managed_runtime_payload()?;
            if scope.trim().is_empty()
                || payload.transcript_projection.is_some()
                || payload.pending_transcript_projection.is_some()
            {
                return Err(invalid(
                    "unmanaged checkpoint requires an unbound model window",
                ));
            }
            let id = checkpoint.conversation_id.clone();
            let scope = scope.to_owned();
            let digest = hex::encode(Sha256::digest(to_json(checkpoint)?));
            let write = PreparedWrite::new(
                CheckpointWrite {
                    conversation_id: scope.clone(),
                    epoch: 0,
                    expected_revision: 0,
                    operation_id: digest.clone(),
                    checkpoint: checkpoint.clone(),
                    transcript_keys: vec![None; payload.messages.len()],
                },
                None,
            )?;
            self.database.transaction(None, move |transaction| {
                ensure_unmanaged(transaction, &scope, &id)?;
                write.save(transaction, load_message)?;
                transaction.execute(
                    "UPDATE echo_product_runtime_checkpoint SET unmanaged_digest = ?2 WHERE runtime_state_id = ?1",
                    params![id, digest],
                ).map_err(sqlite_error)?;
                Ok(())
            }).await
        })
    }

    fn runtime_state_ids<'a>(&'a self, scope: &'a str) -> BoxFuture<'a, Result<Vec<String>>> {
        let scope = scope.to_owned();
        Box::pin(
            self.database
                .read(None, move |connection| state_ids(connection, &scope)),
        )
    }

    fn clear_runtime_state<'a>(
        &'a self,
        scope: &'a str,
        id: &'a str,
    ) -> BoxFuture<'a, Result<RuntimeStateClearReceipt>> {
        let scope = scope.to_owned();
        let id = id.to_owned();
        Box::pin(self.database.transaction(None, move |transaction| {
            ensure_unmanaged(transaction, &scope, &id)?;
            let checkpoint_removed = transaction
                .execute(
                    "DELETE FROM echo_product_runtime_checkpoint WHERE runtime_state_id = ?1",
                    [&id],
                )
                .map_err(sqlite_error)?
                != 0;
            Ok(RuntimeStateClearReceipt {
                scope_id: scope,
                runtime_state_id: id,
                checkpoint_removed,
            })
        }))
    }

    fn clear_runtime_state_scope<'a>(
        &'a self,
        scope: &'a str,
    ) -> BoxFuture<'a, Result<RuntimeStateScopeClearReceipt>> {
        let scope = scope.to_owned();
        Box::pin(self.database.transaction(None, move |transaction| {
            let ids = state_ids(transaction, &scope)?;
            for id in &ids {
                ensure_unmanaged(transaction, &scope, id)?;
            }
            transaction
                .execute(
                    "DELETE FROM echo_product_runtime_checkpoint WHERE conversation_id = ?1",
                    [&scope],
                )
                .map_err(sqlite_error)?;
            Ok(RuntimeStateScopeClearReceipt {
                scope_id: scope,
                runtime_state_ids: ids,
            })
        }))
    }

    fn clear_conversation<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move { self.clear_runtime_state(id, id).await.map(|_| ()) })
    }
}

fn ensure_unmanaged(transaction: &Transaction<'_>, scope: &str, id: &str) -> Result<()> {
    let state = state_in_scope(transaction, scope, id)?;
    if read_scope(transaction, scope)?.is_some()
        || state.is_some_and(|state| state.unmanaged_digest.is_none())
    {
        return Err(RuntimeStateError::ManagedStateRequiresCas(id.to_owned()).into());
    }
    Ok(())
}

fn commit_joint(
    transaction: &Transaction<'_>,
    context: PersistenceCallContext,
    participant: &SqliteConversationTransaction,
    request: RuntimeCheckpointCasRequest,
    batch: TranscriptProjectionBatch,
    write: PreparedWrite,
    load_message: LoadMessage,
) -> Result<RuntimeTranscriptCommitOutcome> {
    use RuntimeTranscriptCommitOutcome::*;
    let (scope, runtime) = cas_check(transaction, &request, &write)?;
    let projection = match runtime.status {
        RuntimeCheckpointCasStatus::Applied => {
            participant.append(transaction, batch, Some(context))?
        }
        RuntimeCheckpointCasStatus::AlreadyCurrent => {
            let Some(projection) = participant.lookup(transaction, &batch)? else {
                let mut runtime = runtime;
                runtime.status = RuntimeCheckpointCasStatus::RevisionConflict;
                return Ok(RuntimeRejected(runtime));
            };
            projection
        }
        _ => return Ok(RuntimeRejected(runtime)),
    };
    if !matches!(
        projection.status,
        TranscriptProjectionApplyStatus::Applied | TranscriptProjectionApplyStatus::AlreadyApplied
    ) {
        return Ok(ProjectionRejected(projection));
    }
    let runtime = if runtime.status == RuntimeCheckpointCasStatus::Applied {
        apply_checkpoint(transaction, scope, runtime, write, load_message, None)?
    } else {
        runtime
    };
    Ok(Committed {
        runtime,
        projection,
    })
}

fn retire_generation(
    transaction: &Transaction<'_>,
    request: RuntimeGenerationRetireRequest,
) -> Result<RuntimeGenerationRetireReceipt> {
    request.validate()?;
    let mut scope = read_scope(transaction, &request.scope_id)?
        .unwrap_or_else(|| Scope::empty(&request.scope_id));
    let record = state_in_scope(transaction, &request.scope_id, &request.runtime_state_id)?;
    let mut version = state_version(record.as_ref());
    let status = if let RuntimeStateVersion::Retired { operation_id, .. } = &version {
        if operation_id == &request.operation_id {
            RuntimeGenerationRetireStatus::AlreadyRetired
        } else {
            RuntimeGenerationRetireStatus::Conflict
        }
    } else if scope.authority.lifecycle != RuntimeScopeLifecycle::Active {
        RuntimeGenerationRetireStatus::ScopeFenced
    } else if scope.authority.revision != request.expected_scope_revision
        || !expected_matches(&request.expected_state_version, &version)
    {
        RuntimeGenerationRetireStatus::Conflict
    } else {
        let epoch = scope
            .authority
            .conversation_epoch
            .or_else(|| {
                record
                    .as_ref()
                    .filter(|row| row.epoch > 0)
                    .map(|row| row.epoch as u64)
            })
            .unwrap_or(0);
        version = retire_state(
            transaction,
            &request.scope_id,
            &request.runtime_state_id,
            epoch,
            &version,
            &request.operation_id,
        )?;
        scope.authority.revision = next_revision(scope.authority.revision)?;
        store_scope(transaction, &scope)?;
        RuntimeGenerationRetireStatus::Retired
    };
    Ok(RuntimeGenerationRetireReceipt {
        scope: scope.authority,
        runtime_state_id: request.runtime_state_id,
        version,
        status,
    })
}

fn retirement_receipt(
    scope: RuntimeScopeAuthority,
    manifest: ScopeRetirementManifest,
    status: ScopeRetirementStatus,
) -> ScopeRetirementReceipt {
    ScopeRetirementReceipt {
        scope,
        retention_floor_epoch: manifest
            .conversation_delete_receipt
            .as_ref()
            .map_or(0, |receipt| receipt.retention_floor_epoch),
        dropped_operation_ids: manifest
            .items
            .iter()
            .filter(|item| item.status == ScopeRetirementItemStatus::DroppedByDelete)
            .filter_map(|item| item.pending_operation_id.clone())
            .collect(),
        manifest,
        status,
    }
}

fn begin_retirement(
    transaction: &Transaction<'_>,
    request: ScopeRetirementRequest,
) -> Result<ScopeRetirementReceipt> {
    request.validate()?;
    let mut scope = read_scope(transaction, &request.scope_id)?
        .unwrap_or_else(|| Scope::empty(&request.scope_id));
    if let Some(receipt) = scope.completed(&request.delete_operation_id) {
        return Ok(receipt);
    }
    if let Some(existing) = scope.retiring {
        let status = if existing.delete_operation_id == request.delete_operation_id {
            ScopeRetirementStatus::InProgress
        } else {
            ScopeRetirementStatus::IdentityConflict
        };
        return Ok(retirement_receipt(scope.authority, existing, status));
    }
    let epoch = i64::try_from(request.expected_conversation_epoch)
        .map_err(|_| invalid("invalid retirement epoch"))?;
    let mut manifest = ScopeRetirementManifest {
        delete_operation_id: request.delete_operation_id,
        payload_digest: request.payload_digest,
        expected_conversation_epoch: request.expected_conversation_epoch,
        items: Vec::new(),
        conversation_delete_receipt: None,
    };
    let epoch_allowed = match scope.authority.lifecycle {
        RuntimeScopeLifecycle::Active => scope
            .authority
            .conversation_epoch
            .is_none_or(|old| old == request.expected_conversation_epoch),
        RuntimeScopeLifecycle::Tombstoned => scope
            .authority
            .conversation_epoch
            .is_some_and(|old| old < request.expected_conversation_epoch),
        RuntimeScopeLifecycle::Retiring => false,
    };
    let status = if !epoch_allowed || !current_conversation(transaction, &request.scope_id, epoch)?
    {
        ScopeRetirementStatus::EpochConflict
    } else if scope.authority.revision != request.expected_scope_revision {
        ScopeRetirementStatus::RevisionConflict
    } else {
        for id in state_ids(transaction, &request.scope_id)? {
            let record = state_in_scope(transaction, &request.scope_id, &id)?
                .ok_or_else(|| invalid("runtime retirement member is missing"))?;
            if record.retired_by.is_none() {
                manifest.items.push(ScopeRetirementItem {
                    runtime_state_id: id,
                    state_version: state_version(Some(&record)),
                    pending_operation_id: None,
                    status: ScopeRetirementItemStatus::Pending,
                });
            }
        }
        scope.authority.conversation_epoch = Some(request.expected_conversation_epoch);
        scope.authority.revision = next_revision(scope.authority.revision)?;
        scope.authority.lifecycle = RuntimeScopeLifecycle::Retiring;
        scope.retiring = Some(manifest.clone());
        store_scope(transaction, &scope)?;
        ScopeRetirementStatus::Begun
    };
    Ok(retirement_receipt(scope.authority, manifest, status))
}

fn continue_retirement(
    transaction: &Transaction<'_>,
    scope_id: &str,
    operation: &str,
    revision: u64,
    advance: ScopeRetirementAdvance,
) -> Result<ScopeRetirementReceipt> {
    use ScopeRetirementStatus::*;
    let mut scope = read_scope(transaction, scope_id)?
        .ok_or_else(|| RuntimeStateError::NotFound(scope_id.to_owned()))?;
    if let Some(receipt) = scope.completed(operation) {
        return Ok(receipt);
    }
    let mut manifest = scope
        .retiring
        .take()
        .ok_or_else(|| invalid("scope has no active retirement"))?;
    let unchanged =
        |manifest, status| retirement_receipt(scope.authority.clone(), manifest, status);
    if manifest.delete_operation_id != operation {
        return Ok(unchanged(manifest, IdentityConflict));
    }
    let epoch = manifest.expected_conversation_epoch;
    match &advance {
        ScopeRetirementAdvance::ConversationDeleted { receipt } => {
            if receipt.operation_id != operation
                || receipt.payload_digest != manifest.payload_digest
                || receipt.deleted_epoch != epoch
            {
                return Ok(unchanged(manifest, IdentityConflict));
            }
            match receipt.status {
                ManagedConversationDeleteStatus::EpochConflict => {
                    return Ok(unchanged(manifest, EpochConflict));
                }
                ManagedConversationDeleteStatus::IdentityConflict => {
                    return Ok(unchanged(manifest, IdentityConflict));
                }
                ManagedConversationDeleteStatus::ReceiptExpired => {
                    let floor = receipt.retention_floor_epoch;
                    let mut receipt = unchanged(manifest, ReceiptExpired);
                    receipt.retention_floor_epoch = floor;
                    return Ok(receipt);
                }
                ManagedConversationDeleteStatus::Deleted
                | ManagedConversationDeleteStatus::AlreadyDeleted => {}
            }
            let deleted: bool = transaction
                .query_row(
                    "SELECT EXISTS (SELECT 1 FROM echo_product_conversation
                 WHERE conversation_id = ?1 AND last_deleted_epoch = ?2)",
                    params![scope_id, epoch as i64],
                    |row| row.get(0),
                )
                .map_err(sqlite_error)?;
            if !deleted || receipt.retention_floor_epoch >= epoch {
                return Ok(unchanged(manifest, IdentityConflict));
            }
            if manifest
                .conversation_delete_receipt
                .as_ref()
                .is_some_and(|stored| stored.retention_floor_epoch >= receipt.retention_floor_epoch)
            {
                return Ok(unchanged(manifest, InProgress));
            }
        }
        ScopeRetirementAdvance::GenerationDropped {
            runtime_state_id,
            pending_operation_id,
        } => {
            let item = manifest
                .items
                .iter()
                .find(|item| item.runtime_state_id == *runtime_state_id);
            if item.is_none_or(|item| item.pending_operation_id != *pending_operation_id) {
                return Ok(unchanged(manifest, IdentityConflict));
            }
            if manifest.conversation_delete_receipt.is_none()
                || item
                    .is_some_and(|item| item.status == ScopeRetirementItemStatus::DroppedByDelete)
            {
                return Ok(unchanged(manifest, InProgress));
            }
        }
        ScopeRetirementAdvance::Complete => {
            if manifest.conversation_delete_receipt.is_none()
                || manifest
                    .items
                    .iter()
                    .any(|item| item.status != ScopeRetirementItemStatus::DroppedByDelete)
            {
                return Ok(unchanged(manifest, InProgress));
            }
        }
    }
    if scope.authority.revision != revision {
        return Ok(unchanged(manifest, RevisionConflict));
    }

    let status = match advance {
        ScopeRetirementAdvance::ConversationDeleted { receipt } => {
            manifest.conversation_delete_receipt = Some(receipt);
            InProgress
        }
        ScopeRetirementAdvance::GenerationDropped {
            runtime_state_id, ..
        } => {
            let item = manifest
                .items
                .iter_mut()
                .find(|item| item.runtime_state_id == runtime_state_id)
                .ok_or_else(|| invalid("runtime retirement member is missing"))?;
            let state = state_in_scope(transaction, scope_id, &runtime_state_id)?;
            if state_version(state.as_ref()) != item.state_version {
                return Ok(unchanged(manifest, IdentityConflict));
            }
            let retired_epoch = state
                .as_ref()
                .filter(|state| state.epoch > 0)
                .map_or(epoch, |state| state.epoch as u64);
            retire_state(
                transaction,
                scope_id,
                &runtime_state_id,
                retired_epoch,
                &item.state_version,
                operation,
            )?;
            item.status = ScopeRetirementItemStatus::DroppedByDelete;
            InProgress
        }
        ScopeRetirementAdvance::Complete => {
            scope.authority.lifecycle = RuntimeScopeLifecycle::Tombstoned;
            Completed
        }
    };
    scope.authority.revision = next_revision(scope.authority.revision)?;
    let receipt = retirement_receipt(scope.authority.clone(), manifest.clone(), status);
    receipt.validate()?;
    if status == Completed {
        scope.completed.push(receipt.clone());
    } else {
        scope.retiring = Some(manifest);
    }
    store_scope(transaction, &scope)?;
    Ok(receipt)
}

pub(super) fn evict_conversation_checkpoints(
    transaction: &Transaction<'_>,
    conversation: &str,
    epoch: i64,
) -> Result<()> {
    let scope = read_scope(transaction, conversation)?;
    if let Some(scope) = scope {
        if scope.authority.lifecycle != RuntimeScopeLifecycle::Retiring
            || scope.authority.conversation_epoch != Some(epoch as u64)
        {
            return Err(invalid(
                "checkpoint removal requires the retirement of its original epoch",
            ));
        }
        transaction
            .execute(
                "DELETE FROM echo_product_runtime_checkpoint_message
             WHERE conversation_id = ?1 AND epoch = ?2",
                params![conversation, epoch],
            )
            .map_err(sqlite_error)?;
        transaction
            .execute(
                "UPDATE echo_product_runtime_checkpoint SET envelope = NULL, message_count = 0
             WHERE conversation_id = ?1 AND epoch = ?2 AND retired_by IS NULL",
                params![conversation, epoch],
            )
            .map_err(sqlite_error)?;
    } else {
        transaction.execute(
            "DELETE FROM echo_product_runtime_checkpoint WHERE conversation_id = ?1 AND epoch = ?2",
            params![conversation, epoch],
        ).map_err(sqlite_error)?;
    }
    Ok(())
}
