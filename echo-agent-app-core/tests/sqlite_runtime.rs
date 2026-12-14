#![cfg(feature = "test-utils")]

use anyhow::{Context, Result};
use echo_agent::{
    llm::types::Message,
    memory::{
        ConversationStore, EnsureConversationProjectionRequest, ManagedConversationDelete,
        ManagedConversationImport, NewConversation, PersistenceCallContext,
        TranscriptProjectionBatch, project_message, transcript_projection_message_digest,
    },
    state::{
        AgentCheckpoint, ManagedImportEpochTransition, PendingTranscriptProjection,
        RuntimeCheckpointCasRequest, RuntimeCheckpointCasStatus, RuntimeScopeLifecycle,
        RuntimeStateExpectedVersion, RuntimeStateStore, RuntimeStateVersion,
        RuntimeTranscriptCommitOutcome, ScopeRetirementStatus, TranscriptProjectionCheckpoint,
        TranscriptProjectionMessage, delete_persisted_conversation_managed,
    },
};
use echo_agent_app_core::api::state::{
    CheckpointOutcome, CheckpointWrite, TranscriptStore,
};

fn checkpoint_write(
    epoch: i64,
    expected_revision: i64,
    operation: &str,
    checkpoint: &AgentCheckpoint,
    transcript_keys: Vec<Option<String>>,
) -> CheckpointWrite {
    CheckpointWrite {
        conversation_id: "chat".into(),
        epoch,
        expected_revision,
        operation_id: operation.into(),
        checkpoint: checkpoint.clone(),
        transcript_keys,
    }
}

#[tokio::test]
async fn transcript_checkpoint_recovers_ordered_window_and_fences_deleted_epoch() -> Result<()> {
    use CheckpointOutcome::*;

    let root = tempfile::tempdir()?;
    let store =
        TranscriptStore::open(&root.path().join("state.sqlite"), "product", "workspace")?;
    store.create_conversation("chat", 1)?;
    let prompt = Message::user("用户消息".into());
    store.append("chat", 1, "first", prompt.clone())?;
    let runtime = store.runtime_store()?;
    let mut checkpoint = AgentCheckpoint::new("runtime");
    checkpoint.payload.messages = vec![
        Message::system("prior context summary".into()),
        prompt.clone(),
        prompt,
    ];
    checkpoint.active_skills = vec!["workspace-reader".into()];
    let request = || {
        checkpoint_write(
            1,
            0,
            "save",
            &checkpoint,
            vec![None, Some("first".into()), Some("first".into())],
        )
    };

    assert_eq!(runtime.compare_and_save(None, request()).await?, Updated(1));
    assert_eq!(
        runtime.compare_and_save(None, request()).await?,
        AlreadyCurrent(1)
    );
    let mut changed = request();
    changed.checkpoint.active_skills.clear();
    assert!(runtime.compare_and_save(None, changed).await.is_err());
    let mut conflicting = request();
    conflicting.operation_id = "parallel write".into();
    assert_eq!(
        runtime.compare_and_save(None, conflicting).await?,
        RevisionConflict(1)
    );

    let backup_path = root.path().join("snapshot.sqlite");
    store.database().backup_to(&backup_path)?;
    let copy = TranscriptStore::open(&backup_path, "product", "workspace")?;
    let restored = copy
        .runtime_store()?
        .load(None, "chat", 1, "runtime")
        .await?
        .context("restored checkpoint")?;
    assert_eq!(restored.revision, 1);
    assert_eq!(restored.checkpoint.payload, checkpoint.payload);
    assert_eq!(restored.checkpoint.active_skills, checkpoint.active_skills);

    assert!(store.retire_conversation("chat", 1)?);
    assert!(runtime.load(None, "chat", 1, "runtime").await?.is_none());
    store.create_conversation("chat", 2)?;
    assert_eq!(
        runtime.compare_and_save(None, request()).await?,
        StaleConversation
    );
    assert!(runtime.load(None, "chat", 2, "runtime").await?.is_none());
    Ok(())
}

#[tokio::test]
async fn transcript_checkpoint_rolls_back_staged_work_and_rejects_foreign_owner() -> Result<()> {
    use CheckpointOutcome::*;

    let root = tempfile::tempdir()?;
    let store =
        TranscriptStore::open(&root.path().join("state.sqlite"), "product", "workspace")?;
    let foreign =
        TranscriptStore::open(&root.path().join("foreign.sqlite"), "product", "workspace")?;
    store.create_conversation("chat", 1)?;
    foreign.create_conversation("chat", 1)?;
    let runtime = store.runtime_store()?;
    let mut checkpoint = AgentCheckpoint::new("runtime");
    checkpoint.payload.messages = vec![Message::user("body".to_owned())];
    let request = |key: &str| checkpoint_write(1, 0, "save", &checkpoint, vec![Some(key.into())]);
    let appended = || vec![("record".into(), Message::user("body".to_owned()))];
    assert!(
        runtime
            .commit_with_transcript(None, foreign.database(), request("record"), None, |_| {
                panic!("a different SQLite owner must never start the append")
            })
            .await
            .is_err()
    );
    assert!(
        store
            .commit_window_with_messages(None, request("missing-message"), appended())
            .await
            .is_err()
    );
    assert!(runtime.load(None, "chat", 1, "runtime").await?.is_none());
    assert!(store.load("chat", 1, "record")?.is_none());

    assert_eq!(
        store
            .commit_window_with_messages(None, request("record"), appended())
            .await?,
        Updated(1)
    );
    assert_eq!(
        store
            .commit_window_with_messages(None, request("record"), appended())
            .await?,
        AlreadyCurrent(1)
    );
    let mut changed_append = appended();
    changed_append.push((
        "extra record".into(),
        Message::user("additional output".to_owned()),
    ));
    assert!(
        store
            .commit_window_with_messages(None, request("record"), changed_append)
            .await
            .is_err()
    );
    assert!(store.load("chat", 1, "extra record")?.is_none());
    Ok(())
}

fn conversation() -> NewConversation {
    NewConversation {
        conversation_id: "chat".into(),
        user_id: "local".into(),
        agent_type: None,
        title: None,
    }
}

fn joint_request() -> Result<RuntimeCheckpointCasRequest> {
    let message = Message::user("body".into());
    let batch = TranscriptProjectionBatch::prepare(
        "chat",
        1,
        "runtime",
        0,
        vec![project_message("chat", &message)?],
    )?;
    let before = TranscriptProjectionCheckpoint {
        generation_id: "runtime".into(),
        next_ordinal: 0,
        projected: Vec::new(),
        context_only: None,
    };
    let after = TranscriptProjectionCheckpoint {
        next_ordinal: 1,
        projected: vec![TranscriptProjectionMessage {
            ordinal: 0,
            digest: transcript_projection_message_digest(&batch.items[0].message)?,
        }],
        ..before.clone()
    };
    let mut checkpoint = AgentCheckpoint::new("runtime");
    checkpoint.payload = AgentCheckpoint::prepare_managed_payload(
        vec![Message::system("system context".into()), message],
        Some(before.clone()),
        Some(PendingTranscriptProjection {
            batch,
            cursor_before: before,
            cursor_after: after,
            base_runtime_revision: 1,
            prepared_at: checkpoint.timestamp,
            attempt: 1,
            last_attempt_class: None,
            last_error: None,
        }),
    )?;
    Ok(RuntimeCheckpointCasRequest {
        scope_id: "chat".into(),
        runtime_state_id: "runtime".into(),
        conversation_epoch: Some(1),
        expected_scope_revision: 0,
        expected_state_version: RuntimeStateExpectedVersion::Absent,
        checkpoint,
        managed_import: None,
    })
}

#[tokio::test]
async fn managed_runtime_joint_commit_rolls_back_and_retires_generation() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store =
        TranscriptStore::open(&root.path().join("state.sqlite"), "product", "workspace")?;
    let runtime = store.runtime_store()?;
    store
        .ensure_projection_epoch(EnsureConversationProjectionRequest {
            conversation: conversation(),
            expected_tombstone_epoch: None,
        })
        .await?;
    let request = joint_request()?;
    let context = PersistenceCallContext::with_timeout(std::time::Duration::from_secs(10))?;
    store.database().transaction_blocking(None, |tx| {
        tx.execute_batch(
            "CREATE TRIGGER reject_window BEFORE INSERT ON echo_agent_runtime_checkpoint
             BEGIN SELECT RAISE(ABORT, 'window write failed'); END;",
        )
        .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
        Ok(())
    })?;
    assert!(
        runtime
            .commit_transcript_checkpoint_with_context(context, &store, &request)
            .await
            .is_err()
    );
    assert!(runtime.load_scope_authority("chat").await?.is_none());
    assert_eq!(store.count_messages("chat").await?, 0);
    store.database().transaction_blocking(None, |tx| {
        tx.execute_batch("DROP TRIGGER reject_window")
            .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
        Ok(())
    })?;
    for expected in [
        RuntimeCheckpointCasStatus::Applied,
        RuntimeCheckpointCasStatus::AlreadyCurrent,
    ] {
        let outcome = runtime
            .commit_transcript_checkpoint_with_context(context, &store, &request)
            .await?;
        let Some(RuntimeTranscriptCommitOutcome::Committed {
            runtime: receipt, ..
        }) = outcome
        else {
            anyhow::bail!("joint checkpoint must be committed");
        };
        assert_eq!(receipt.status, expected);
        assert_eq!(receipt.scope.revision, 1);
        assert_eq!(
            receipt.version,
            RuntimeStateVersion::Managed { revision: 1 }
        );
    }
    let saved = runtime
        .get_checkpoint("runtime")
        .await?
        .context("saved window")?;
    assert!(saved.payload.pending_transcript_projection.is_none());
    assert_eq!(
        serde_json::to_value(&saved.payload.messages)?,
        serde_json::to_value(&request.checkpoint.payload.messages)?
    );
    assert_eq!(store.count_messages("chat").await?, 1);
    let window_refs: i64 = store.database().read_blocking(None, |conn| {
        conn.query_row(
            "SELECT count(*) FROM echo_agent_runtime_checkpoint_message WHERE message_key IS NOT NULL",
            [],
            |row| row.get(0),
        ).map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))
    })?;
    assert_eq!(window_refs, 1);

    let delete = ManagedConversationDelete::prepare("chat", 1)?;
    let receipt = delete_persisted_conversation_managed(&store, &runtime, delete.clone()).await?;
    assert_eq!(receipt.runtime_state_ids, ["runtime"]);
    let retired = receipt.retirement.context("retirement receipt")?;
    assert_eq!(retired.status, ScopeRetirementStatus::Completed);
    assert_eq!(retired.scope.lifecycle, RuntimeScopeLifecycle::Tombstoned);
    assert!(runtime.get_checkpoint("runtime").await?.is_none());
    assert_eq!(
        runtime
            .load_retired_runtime_epoch_with_context(context, "chat", "runtime")
            .await?,
        Some(1)
    );
    store
        .ensure_projection_epoch(EnsureConversationProjectionRequest {
            conversation: conversation(),
            expected_tombstone_epoch: Some(1),
        })
        .await?;
    let replay = delete_persisted_conversation_managed(&store, &runtime, delete).await?;
    assert_eq!(
        replay.retirement.context("replayed retirement")?.status,
        ScopeRetirementStatus::AlreadyCompleted
    );
    let outcome = runtime
        .commit_transcript_checkpoint_with_context(context, &store, &request)
        .await?;
    assert!(
        matches!(outcome, Some(RuntimeTranscriptCommitOutcome::RuntimeRejected(rejection))
        if rejection.status == RuntimeCheckpointCasStatus::GenerationRetired)
    );
    assert!(store.get_conversation("chat").await?.is_some());
    assert_eq!(store.count_messages("chat").await?, 0);
    Ok(())
}

#[tokio::test]
async fn managed_import_rebinds_only_its_original_runtime_generation() -> Result<()> {
    let root = tempfile::tempdir()?;
    let path = root.path().join("state.sqlite");
    let store = TranscriptStore::open(&path, "product", "workspace")?;
    let runtime = store.runtime_store()?;
    store
        .ensure_projection_epoch(EnsureConversationProjectionRequest {
            conversation: conversation(),
            expected_tombstone_epoch: None,
        })
        .await?;
    let context = PersistenceCallContext::with_timeout(std::time::Duration::from_secs(10))?;
    let request = joint_request()?;
    assert!(matches!(
        runtime
            .commit_transcript_checkpoint_with_context(context, &store, &request)
            .await?,
        Some(RuntimeTranscriptCommitOutcome::Committed { .. })
    ));
    let other = runtime
        .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
            scope_id: "chat".into(),
            runtime_state_id: "independent".into(),
            conversation_epoch: Some(1),
            expected_scope_revision: 1,
            expected_state_version: RuntimeStateExpectedVersion::Absent,
            checkpoint: AgentCheckpoint::new("independent"),
            managed_import: None,
        })
        .await?;
    assert_eq!(other.status, RuntimeCheckpointCasStatus::Applied);
    let authority = store
        .get_projection_authority("chat")
        .await?
        .context("transcript authority")?;
    let message = Message::user("replacement".into());
    let row = project_message("chat", &message)?;
    let digest = transcript_projection_message_digest(&row)?;
    let import = ManagedConversationImport::prepare_for_generation(
        "chat",
        authority.epoch,
        authority.revision,
        "runtime",
        vec![row],
    )?;
    let imported = store.import_managed_messages(import.clone()).await?;
    assert_eq!(imported.authority.epoch, 2);
    drop(runtime);
    drop(store);

    let store = TranscriptStore::open(&path, "product", "workspace")?;
    let runtime = store.runtime_store()?;
    let previous = runtime
        .load_runtime_state("chat", "runtime")
        .await?
        .context("repair source")?;
    assert_eq!(previous.scope.conversation_epoch, Some(1));
    assert_eq!(
        previous
            .checkpoint
            .context("original checkpoint")?
            .payload
            .messages[1]
            .text_content()
            .as_deref(),
        Some("body")
    );
    assert!(runtime.get_checkpoint("runtime").await?.is_none());
    assert!(
        runtime
            .load_runtime_state("chat", "independent")
            .await?
            .context("independent generation")?
            .checkpoint
            .is_none()
    );

    let mut checkpoint = AgentCheckpoint::new("runtime");
    checkpoint.payload = AgentCheckpoint::prepare_payload(
        vec![message],
        Some(TranscriptProjectionCheckpoint {
            generation_id: "runtime".into(),
            next_ordinal: 1,
            projected: vec![TranscriptProjectionMessage { ordinal: 0, digest }],
            context_only: None,
        }),
    )?;
    let rebound = runtime
        .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
            scope_id: "chat".into(),
            runtime_state_id: "runtime".into(),
            conversation_epoch: Some(2),
            expected_scope_revision: previous.scope.revision,
            expected_state_version: RuntimeStateExpectedVersion::Managed { revision: 1 },
            checkpoint,
            managed_import: Some(ManagedImportEpochTransition {
                request: import,
                receipt: imported,
            }),
        })
        .await?;
    assert_eq!(rebound.status, RuntimeCheckpointCasStatus::Applied);
    assert_eq!(rebound.scope.conversation_epoch, Some(2));
    assert_eq!(
        runtime
            .get_checkpoint("runtime")
            .await?
            .context("current checkpoint")?
            .payload
            .messages[0]
            .text_content()
            .as_deref(),
        Some("replacement")
    );
    let old = runtime
        .load_runtime_state("chat", "independent")
        .await?
        .context("retired generation")?;
    assert!(matches!(old.version, RuntimeStateVersion::Retired { .. }));
    assert!(old.checkpoint.is_none());
    assert_eq!(
        runtime
            .load_retired_runtime_epoch_with_context(context, "chat", "independent")
            .await?,
        Some(1)
    );
    Ok(())
}
