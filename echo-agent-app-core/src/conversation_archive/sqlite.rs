//! SQLite policy adapter; the accepted runtime supplies its existing owner.

use super::{
    CompletedConversationHandoff, ConversationHandoffIntent, ConversationHandoffPhase,
    InternalTurnIntent, VisibilityTransfer,
};
use echo_agent::error::{ReactError, Result as DbResult};
use echo_agent::memory::StoredMessage;
use echo_agent::sqlite::rusqlite::{Connection, OptionalExtension, params, params_from_iter};
use echo_agent::sqlite::{
    CODEC_JSON, DatabaseKind, SqliteDatabase, decode_sequence, encode_sequence, put_json,
};
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
#[cfg(test)]
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

#[derive(Clone)]
pub struct ConversationArchiveStore {
    database: SqliteDatabase,
    #[cfg(test)]
    fail_next_persist: Arc<AtomicBool>,
}

struct VisibilityHead {
    epoch: Option<u64>,
    transfer: Option<String>,
}

// Only test fault injection is shared by temporary adapters for one owner.
// Weak flags retain neither the database nor a retired workspace host.
#[cfg(test)]
fn test_fault_flag(database: &SqliteDatabase) -> Result<Arc<AtomicBool>, String> {
    use std::sync::{LazyLock, Mutex, Weak};
    type FaultFlags = std::collections::HashMap<(PathBuf, String), Weak<AtomicBool>>;
    static FLAGS: LazyLock<Mutex<FaultFlags>> = LazyLock::new(|| Mutex::new(FaultFlags::new()));
    let mut flags = FLAGS
        .lock()
        .map_err(|_| "test policy fault registry poisoned".to_string())?;
    flags.retain(|_, flag| flag.strong_count() > 0);
    let key = (
        database.path().to_path_buf(),
        database.database_id().to_string(),
    );
    if let Some(flag) = flags.get(&key).and_then(Weak::upgrade) {
        return Ok(flag);
    }
    let flag = Arc::new(AtomicBool::new(false));
    flags.insert(key, Arc::downgrade(&flag));
    Ok(flag)
}

fn error(value: impl std::fmt::Display) -> ReactError {
    ReactError::Other(value.to_string())
}

fn head(connection: &Connection, conversation: &str) -> DbResult<Option<VisibilityHead>> {
    let row: Option<(Option<Vec<u8>>, Option<String>)> = connection
        .query_row(
            "SELECT epoch,transfer_content_id FROM echo_product_conversation_visibility WHERE conversation_id=?1",
            [conversation], |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional().map_err(error)?;
    row.map(|(epoch, transfer)| {
        Ok(VisibilityHead {
            epoch: epoch.as_deref().map(decode_sequence).transpose()?,
            transfer,
        })
    })
    .transpose()
}

fn ensure_head(connection: &Connection, conversation: &str) -> DbResult<()> {
    connection.execute(
        "INSERT OR IGNORE INTO echo_product_conversation_visibility(conversation_id,archived,epoch,transfer_content_id) VALUES(?1,0,NULL,NULL)",
        [conversation],
    ).map_err(error)?;
    Ok(())
}

fn load_json<T: DeserializeOwned>(connection: &Connection, content: &str) -> DbResult<T> {
    let (codec, bytes, length, digest): (String, Vec<u8>, i64, Vec<u8>) = connection.query_row(
        "SELECT codec,payload,byte_length,sha256 FROM echo_agent_content_blob WHERE content_id=?1",
        [content], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?)),
    ).map_err(error)?;
    if codec != CODEC_JSON
        || usize::try_from(length).ok() != Some(bytes.len())
        || digest.as_slice() != &Sha256::digest(&bytes)[..]
    {
        return Err(error("conversation policy content identity is invalid"));
    }
    serde_json::from_slice(&bytes).map_err(error)
}

fn members(
    connection: &Connection,
    conversation: &str,
    epoch: u64,
    delivery: Option<&str>,
) -> DbResult<BTreeSet<i64>> {
    let epoch = encode_sequence(epoch);
    let sql = if delivery.is_some() {
        "SELECT message_id FROM echo_product_internal_turn_message WHERE conversation_id=?1 AND epoch=?2 AND delivery_id=?3 ORDER BY message_id"
    } else {
        "SELECT DISTINCT m.message_id FROM echo_product_internal_turn_message m JOIN echo_product_internal_turn_receipt r USING(conversation_id,epoch,delivery_id) WHERE m.conversation_id=?1 AND m.epoch=?2 AND r.settled=1 ORDER BY m.message_id"
    };
    let mut statement = connection.prepare(sql).map_err(error)?;
    let mut values = vec![
        echo_agent::sqlite::rusqlite::types::Value::Text(conversation.into()),
        echo_agent::sqlite::rusqlite::types::Value::Blob(epoch.to_vec()),
    ];
    if let Some(delivery) = delivery {
        values.push(delivery.to_string().into());
    }
    statement
        .query_map(params_from_iter(values), |row| row.get::<_, i64>(0))
        .map_err(error)?
        .collect::<Result<BTreeSet<_>, _>>()
        .map_err(error)
}

fn insert_members(
    connection: &Connection,
    conversation: &str,
    epoch: u64,
    delivery: &str,
    ids: BTreeSet<i64>,
    compact: bool,
) -> DbResult<()> {
    let message_epoch = i64::try_from(epoch).map_err(error)?;
    let epoch = encode_sequence(epoch);
    let mut statement = connection.prepare_cached(
        "INSERT INTO echo_product_internal_turn_message(conversation_id,epoch,delivery_id,message_id) VALUES(?1,?2,?3,?4)"
    ).map_err(error)?;
    let mut visibility_changed = false;
    for id in ids {
        statement
            .execute(params![conversation, &epoch[..], delivery, id])
            .map_err(error)?;
        if compact {
            let changed = connection
                .execute(
                    "UPDATE echo_product_message SET internal_display = 1
                 WHERE conversation_id = ?1 AND epoch = ?2 AND id = ?3 AND internal_display = 0",
                    params![conversation, message_epoch, id],
                )
                .map_err(error)?;
            visibility_changed |= changed != 0;
        }
    }
    if visibility_changed {
        connection
            .execute(
                "UPDATE echo_product_conversation SET history_generation = lower(hex(randomblob(16)))
             WHERE conversation_id = ?1 AND epoch = ?2",
                params![conversation, message_epoch],
            )
            .map_err(error)?;
    }
    Ok(())
}

impl ConversationArchiveStore {
    pub fn at_default_path() -> Result<Self, String> {
        Self::open(crate::data_root::user_data_path("state.sqlite"))
    }

    /// Standalone global catalog. Workspace adapters use `from_database`.
    pub fn open(path: impl Into<PathBuf>) -> Result<Self, String> {
        let database =
            crate::state::sqlite::open_workspace_database(&path.into(), "global", "global")
                .map_err(|e| e.to_string())?;
        Self::from_database(database)
    }

    /// The application bootstrap has already created its policy schema.
    pub(crate) fn from_database(database: SqliteDatabase) -> Result<Self, String> {
        if database.kind() != DatabaseKind::Workspace
            || database.workspace_id().is_none_or(str::is_empty)
        {
            return Err(
                "conversation visibility requires an identified workspace SQLite owner".into(),
            );
        }
        #[cfg(test)]
        let fail_next_persist = test_fault_flag(&database)?;
        Ok(Self {
            database,
            #[cfg(test)]
            fail_next_persist,
        })
    }

    pub(crate) fn database(&self) -> &SqliteDatabase {
        &self.database
    }

    pub(crate) fn retaining<R: Send + Sync + 'static>(&self, resource: R) -> Self {
        Self {
            database: self.database.retaining(resource),
            #[cfg(test)]
            fail_next_persist: Arc::clone(&self.fail_next_persist),
        }
    }

    fn scope(&self, workspace: &str) -> Result<(), String> {
        if self.database.workspace_id() != Some(workspace) {
            return Err("conversation visibility workspace identity mismatch".into());
        }
        Ok(())
    }

    async fn read<T, F>(&self, operation: F) -> Result<T, String>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> DbResult<T> + Send + 'static,
    {
        let context =
            echo_agent::memory::PersistenceCallContext::with_timeout(Duration::from_secs(30))
                .map_err(|e| e.to_string())?;
        self.database
            .read(Some(context), move |connection| {
                let transaction = echo_agent::sqlite::rusqlite::Transaction::new_unchecked(
                    connection,
                    echo_agent::sqlite::rusqlite::TransactionBehavior::Deferred,
                )
                .map_err(error)?;
                let value = operation(&transaction)?;
                transaction.commit().map_err(error)?;
                Ok(value)
            })
            .await
            .map_err(|e| e.to_string())
    }

    async fn write<T, F>(&self, operation: F) -> Result<T, String>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> DbResult<T> + Send + 'static,
    {
        let context =
            echo_agent::memory::PersistenceCallContext::with_timeout(Duration::from_secs(30))
                .map_err(|e| e.to_string())?;
        #[cfg(test)]
        let fail = Arc::clone(&self.fail_next_persist);
        self.database
            .transaction(Some(context), move |transaction| {
                let result = operation(transaction)?;
                #[cfg(test)]
                if fail.swap(false, Ordering::SeqCst) {
                    return Err(error("injected visibility persistence failure"));
                }
                Ok(result)
            })
            .await
            .map_err(|e| e.to_string())
    }

    pub async fn archived_ids(&self, workspace: &str) -> Result<Vec<String>, String> {
        self.scope(workspace)?;
        self.read(|connection| {
            let mut statement = connection.prepare("SELECT conversation_id FROM echo_product_conversation_visibility WHERE archived=1 ORDER BY conversation_id").map_err(error)?;
            statement.query_map([],|row|row.get(0)).map_err(error)?.collect::<Result<Vec<_>,_>>().map_err(error)
        }).await
    }

    pub async fn archived_ids_for_page(
        &self,
        workspace: &str,
        conversation_ids: &[String],
    ) -> Result<Vec<String>, String> {
        self.scope(workspace)?;
        if conversation_ids.is_empty() {
            return Ok(Vec::new());
        }
        let placeholders = std::iter::repeat_n("?", conversation_ids.len())
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            "SELECT conversation_id FROM echo_product_conversation_visibility
             WHERE archived = 1 AND conversation_id IN ({placeholders}) ORDER BY conversation_id"
        );
        let conversation_ids = conversation_ids.to_vec();
        self.read(move |connection| {
            let mut statement = connection.prepare(&sql).map_err(error)?;
            statement
                .query_map(params_from_iter(conversation_ids.iter()), |row| row.get(0))
                .map_err(error)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(error)
        })
        .await
    }

    pub async fn set_archived(
        &self,
        workspace: &str,
        conversation: &str,
        archived: bool,
    ) -> Result<(), String> {
        self.scope(workspace)?;
        if conversation.trim().is_empty() {
            return Err("workspace_id and conversation_id must not be empty".into());
        }
        let conversation = conversation.to_string();
        self.write(move |connection| {
            ensure_head(connection,&conversation)?;
            connection.execute("UPDATE echo_product_conversation_visibility SET archived=?2 WHERE conversation_id=?1",params![conversation,i64::from(archived)]).map_err(error)?;
            Ok(())
        }).await
    }

    pub async fn remove(&self, workspace: &str, conversation: &str) -> Result<(), String> {
        self.scope(workspace)?;
        let conversation = conversation.to_string();
        self.write(move |connection| {
            connection
                .execute(
                    "DELETE FROM echo_product_conversation_visibility WHERE conversation_id=?1",
                    [conversation],
                )
                .map_err(error)?;
            Ok(())
        })
        .await
    }

    pub async fn prepare_internal_turn(
        &self,
        workspace: &str,
        conversation: &str,
        epoch: u64,
        delivery: &str,
        start_index: usize,
        instruction: &str,
    ) -> Result<(), String> {
        self.scope(workspace)?;
        if conversation.trim().is_empty() || epoch == 0 || delivery.trim().is_empty() {
            return Err("internal turn identity must not be empty".into());
        }
        let conversation = conversation.to_string();
        let delivery = delivery.to_string();
        let start = encode_sequence(u64::try_from(start_index).map_err(|e| e.to_string())?);
        let digest = format!("{:x}", Sha256::digest(instruction.as_bytes()));
        self.write(move |connection| {
            ensure_head(connection,&conversation)?;
            let current=head(connection,&conversation)?.ok_or_else(||error("visibility head missing"))?;
            let encoded=encode_sequence(epoch);
            if current.epoch!=Some(epoch) {
                connection.execute("DELETE FROM echo_product_internal_turn_receipt WHERE conversation_id=?1",[&conversation]).map_err(error)?;
                connection.execute("UPDATE echo_product_conversation_visibility SET epoch=?2,transfer_content_id=NULL WHERE conversation_id=?1",params![conversation,&encoded[..]]).map_err(error)?;
            }
            let existing:Option<(i64,Option<Vec<u8>>,Option<String>)>=connection.query_row(
                "SELECT settled,start_index,instruction_digest FROM echo_product_internal_turn_receipt WHERE conversation_id=?1 AND epoch=?2 AND delivery_id=?3",
                params![conversation,&encoded[..],delivery],|row|Ok((row.get(0)?,row.get(1)?,row.get(2)?)),
            ).optional().map_err(error)?;
            if let Some((settled,old_start,old_digest))=existing {
                if settled==1 || (old_start.as_deref()==Some(&start[..]) && old_digest.as_deref()==Some(&digest)) {return Ok(());}
                return Err(error("internal turn identity was reused with another intent"));
            }
            connection.execute("INSERT INTO echo_product_internal_turn_receipt VALUES(?1,?2,?3,?4,?5,0)",params![conversation,&encoded[..],delivery,&start[..],digest]).map_err(error)?;
            Ok(())
        }).await
    }

    pub async fn settle_internal_turn(
        &self,
        workspace: &str,
        conversation: &str,
        delivery: &str,
        ids: BTreeSet<i64>,
    ) -> Result<(), String> {
        self.scope(workspace)?;
        if ids.iter().any(|id| *id <= 0) {
            return Err("internal turn message IDs must be positive".into());
        }
        let conversation = conversation.to_string();
        let delivery = delivery.to_string();
        let compact = self
            .database
            .uses_application_schema(&crate::state::transcript::TRANSCRIPT_FORMAT);
        self.write(move |connection| {
            let epoch=head(connection,&conversation)?.and_then(|h|h.epoch).ok_or_else(||error("internal turn has no durable intent"))?;
            let encoded=encode_sequence(epoch);
            let settled:Option<i64>=connection.query_row("SELECT settled FROM echo_product_internal_turn_receipt WHERE conversation_id=?1 AND epoch=?2 AND delivery_id=?3",params![conversation,&encoded[..],delivery],|row|row.get(0)).optional().map_err(error)?;
            match settled {
                Some(1)=>{ if members(connection,&conversation,epoch,Some(&delivery))?==ids {return Ok(());}return Err(error("internal turn settlement conflicts with its receipt")); },
                Some(0)=>{},
                _=>return Err(error("internal turn has no pending intent")),
            }
            insert_members(connection,&conversation,epoch,&delivery,ids,compact)?;
            connection.execute("UPDATE echo_product_internal_turn_receipt SET settled=1,start_index=NULL,instruction_digest=NULL WHERE conversation_id=?1 AND epoch=?2 AND delivery_id=?3",params![conversation,&encoded[..],delivery]).map_err(error)?;
            Ok(())
        }).await
    }

    pub(crate) async fn pending_internal_turns(
        &self,
        workspace: &str,
        conversation: &str,
    ) -> Result<BTreeMap<String, InternalTurnIntent>, String> {
        self.scope(workspace)?;
        let conversation = conversation.to_string();
        self.read(move |connection| {
            let Some(epoch)=head(connection,&conversation)?.and_then(|h|h.epoch) else {return Ok(BTreeMap::new());};
            let encoded=encode_sequence(epoch);let mut statement=connection.prepare("SELECT delivery_id,start_index,instruction_digest FROM echo_product_internal_turn_receipt WHERE conversation_id=?1 AND epoch=?2 AND settled=0 ORDER BY delivery_id").map_err(error)?;
            let rows=statement.query_map(params![conversation,&encoded[..]],|row|Ok((row.get::<_,String>(0)?,row.get::<_,Vec<u8>>(1)?,row.get::<_,String>(2)?))).map_err(error)?;
            let mut result=BTreeMap::new();for row in rows {let(id,start,instruction_digest)=row.map_err(error)?;result.insert(id,InternalTurnIntent {start_index:usize::try_from(decode_sequence(&start)?).map_err(error)?,instruction_digest});}Ok(result)
        }).await
    }

    pub async fn internal_message_ids(
        &self,
        workspace: &str,
        conversation: &str,
    ) -> Result<BTreeSet<i64>, String> {
        self.scope(workspace)?;
        let conversation = conversation.to_string();
        self.read(
            move |connection| match head(connection, &conversation)?.and_then(|h| h.epoch) {
                Some(epoch) => members(connection, &conversation, epoch, None),
                None => Ok(BTreeSet::new()),
            },
        )
        .await
    }

    pub async fn internal_turn_is_settled(
        &self,
        workspace: &str,
        conversation: &str,
        delivery: &str,
    ) -> Result<bool, String> {
        self.scope(workspace)?;
        let conversation = conversation.to_string();
        let delivery = delivery.to_string();
        self.read(move |connection| {
            let Some(epoch)=head(connection,&conversation)?.and_then(|h|h.epoch) else {return Ok(false);};
            let encoded=encode_sequence(epoch);
            connection.query_row("SELECT settled=1 FROM echo_product_internal_turn_receipt WHERE conversation_id=?1 AND epoch=?2 AND delivery_id=?3",params![conversation,&encoded[..],delivery],|row|row.get(0)).optional().map(|v|v.unwrap_or(false)).map_err(error)
        }).await
    }

    pub(crate) async fn internal_message_ids_for_page(
        &self,
        workspace: &str,
        conversation: &str,
        expected_epoch: Option<u64>,
        ids: &[i64],
    ) -> Result<BTreeSet<i64>, String> {
        self.scope(workspace)?;
        if ids.len() > 50 {
            return Err("visibility page exceeds history row budget".into());
        }
        let conversation = conversation.to_string();
        let ids = ids.to_vec();
        self.read(move |connection| {
            let Some(current)=head(connection,&conversation)? else {return Ok(BTreeSet::new());};
            if current.epoch!=expected_epoch {return Err(error("history visibility epoch does not match the read snapshot"));}
            if current.transfer.is_some() {return Err(error("history visibility provenance is pending; bounded classification is not ready"));}
            let Some(epoch)=current.epoch else {return Ok(BTreeSet::new());};let encoded=encode_sequence(epoch);
            let pending=connection.query_row("SELECT 1 FROM echo_product_internal_turn_receipt WHERE conversation_id=?1 AND epoch=?2 AND settled=0 LIMIT 1",params![conversation,&encoded[..]],|_|Ok(())).optional().map_err(error)?.is_some();
            if pending {return Err(error("history visibility provenance is pending; bounded classification is not ready"));}
            if ids.is_empty() {return Ok(BTreeSet::new());}
            let markers=vec!["?";ids.len()].join(",");
            let sql=format!("SELECT DISTINCT message_id FROM echo_product_internal_turn_message WHERE conversation_id=? AND epoch=? AND message_id IN ({markers})");
            let mut values=vec![echo_agent::sqlite::rusqlite::types::Value::Text(conversation),echo_agent::sqlite::rusqlite::types::Value::Blob(encoded.to_vec())];values.extend(ids.into_iter().map(echo_agent::sqlite::rusqlite::types::Value::Integer));
            let mut statement=connection.prepare(&sql).map_err(error)?;
            statement.query_map(params_from_iter(values),|row|row.get(0)).map_err(error)?.collect::<Result<BTreeSet<_>,_>>().map_err(error)
        }).await
    }

    pub async fn ensure_internal_epoch(
        &self,
        workspace: &str,
        conversation: &str,
        epoch: Option<u64>,
    ) -> Result<(), String> {
        self.scope(workspace)?;
        let conversation = conversation.to_string();
        self.write(move |connection| {
            let Some(current)=head(connection,&conversation)? else {return Ok(());};
            if let Some(reference)=current.transfer {
                let transfer:VisibilityTransfer=load_json(connection,&reference)?;
                if epoch!=Some(transfer.expected_epoch) {return Err(error("visibility transfer target is not yet committed"));}
            }
            if current.epoch!=epoch {
                connection.execute("DELETE FROM echo_product_internal_turn_receipt WHERE conversation_id=?1",[&conversation]).map_err(error)?;
                let encoded=epoch.map(encode_sequence);
                connection.execute("UPDATE echo_product_conversation_visibility SET epoch=?2,transfer_content_id=NULL WHERE conversation_id=?1",params![conversation,encoded.as_ref().map(|v|&v[..])]).map_err(error)?;
            }
            Ok(())
        }).await
    }

    pub(crate) async fn prepare_visibility_transfer(
        &self,
        workspace: &str,
        conversation: &str,
        transfer: VisibilityTransfer,
    ) -> Result<(), String> {
        self.scope(workspace)?;
        if conversation.trim().is_empty()
            || transfer.expected_epoch == 0
            || transfer
                .hidden_rows
                .iter()
                .any(|(_, digest)| digest.len() != 64)
        {
            return Err("visibility transfer identity is invalid".into());
        }
        let conversation = conversation.to_string();
        self.write(move |connection| {
            ensure_head(connection,&conversation)?;
            let current=head(connection,&conversation)?.ok_or_else(||error("visibility head missing"))?;
            let has_receipts=connection.query_row("SELECT 1 FROM echo_product_internal_turn_receipt WHERE conversation_id=?1 LIMIT 1",[&conversation],|_|Ok(())).optional().map_err(error)?.is_some();
            if current.epoch.is_some_and(|epoch|epoch!=transfer.expected_epoch) || has_receipts {return Err(error("visibility transfer target is not empty"));}
            if let Some(reference)=current.transfer {let old:VisibilityTransfer=load_json(connection,&reference)?;if old==transfer {return Ok(());}return Err(error("visibility transfer conflicts with an existing intent"));}
            let reference=put_json(connection,CODEC_JSON,&transfer)?;let epoch=encode_sequence(transfer.expected_epoch);
            connection.execute("UPDATE echo_product_conversation_visibility SET epoch=?2,transfer_content_id=?3 WHERE conversation_id=?1",params![conversation,&epoch[..],reference]).map_err(error)?;Ok(())
        }).await
    }

    pub(crate) async fn pending_visibility_transfer(
        &self,
        workspace: &str,
        conversation: &str,
    ) -> Result<Option<VisibilityTransfer>, String> {
        self.scope(workspace)?;
        let conversation = conversation.to_string();
        self.read(move |connection| {
            head(connection, &conversation)?
                .and_then(|h| h.transfer)
                .map(|reference| load_json(connection, &reference))
                .transpose()
        })
        .await
    }

    pub async fn settle_visibility_transfer(
        &self,
        workspace: &str,
        conversation: &str,
        epoch: u64,
        messages: &[StoredMessage],
    ) -> Result<(), String> {
        self.scope(workspace)?;
        let conversation = conversation.to_string();
        let messages = messages.to_vec();
        let compact = self
            .database
            .uses_application_schema(&crate::state::transcript::TRANSCRIPT_FORMAT);
        self.write(move |connection| {
            let current=head(connection,&conversation)?.ok_or_else(||error("visibility transfer has no target intent"))?;
            let reference=current.transfer.ok_or_else(||error("visibility transfer was already settled"))?;
            let transfer:VisibilityTransfer=load_json(connection,&reference)?;
            if transfer.expected_epoch!=epoch || current.epoch!=Some(epoch) {return Err(error("visibility transfer target epoch is not committed"));}
            let mut ids=BTreeSet::new();
            for(index,expected_digest) in transfer.hidden_rows {
                let row=messages.get(index).ok_or_else(||error("visibility transfer target row is missing"))?;
                if echo_agent::memory::transcript_projection_message_digest(row)?!=expected_digest {return Err(error("visibility transfer target row changed"));}
                ids.insert(row.id.filter(|id|*id>0).ok_or_else(||error("visibility transfer target row has no stable ID"))?);
            }
            let encoded=encode_sequence(epoch);
            connection.execute("INSERT INTO echo_product_internal_turn_receipt VALUES(?1,?2,'handoff',NULL,NULL,1)",params![conversation,&encoded[..]]).map_err(error)?;
            insert_members(connection,&conversation,epoch,"handoff",ids,compact)?;
            connection.execute("UPDATE echo_product_conversation_visibility SET transfer_content_id=NULL WHERE conversation_id=?1",[conversation]).map_err(error)?;Ok(())
        }).await
    }

    #[cfg(test)]
    pub(crate) fn fail_next_persist_for_test(&self) {
        self.fail_next_persist.store(true, Ordering::SeqCst);
    }
}

fn phase_name(phase: ConversationHandoffPhase) -> &'static str {
    match phase {
        ConversationHandoffPhase::Prepared => "prepared",
        ConversationHandoffPhase::TargetImported => "target_imported",
        ConversationHandoffPhase::SourceRetired => "source_retired",
    }
}

type PendingHandoffRow = (
    String,
    String,
    String,
    String,
    String,
    Vec<u8>,
    String,
    String,
);

fn pending_handoff(
    connection: &Connection,
    operation: &str,
) -> DbResult<Option<ConversationHandoffIntent>> {
    let row: Option<PendingHandoffRow> = connection.query_row(
        "SELECT source_workspace_id,destination_workspace_id,conversation_id,source_database_id,destination_database_id,source_epoch,phase,payload_content_id FROM echo_product_conversation_handoff WHERE operation_id=?1 AND completed=0",
        [operation],|row|Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?,row.get(4)?,row.get(5)?,row.get(6)?,row.get(7)?)),
    ).optional().map_err(error)?;
    let Some((
        source,
        destination,
        conversation,
        source_database,
        destination_database,
        epoch,
        phase,
        reference,
    )) = row
    else {
        return Ok(None);
    };
    let intent: ConversationHandoffIntent = load_json(connection, &reference)?;
    if intent.operation_id != operation
        || intent.source_workspace_id != source
        || intent.destination_workspace_id != destination
        || intent.conversation_id != conversation
        || intent.source_database_id != source_database
        || intent.destination_database_id != destination_database
        || intent.source_epoch != decode_sequence(&epoch)?
        || phase_name(intent.phase) != phase
    {
        return Err(error("handoff intent differs from its durable identity"));
    }
    Ok(Some(intent))
}

impl ConversationArchiveStore {
    fn catalog(&self) -> Result<(), String> {
        self.scope("global")
    }

    pub(crate) fn handoff_operation_id(
        source: &str,
        destination: &str,
        conversation: &str,
    ) -> Result<String, String> {
        if source.trim().is_empty()
            || destination.trim().is_empty()
            || conversation.trim().is_empty()
            || source == destination
        {
            return Err("handoff addresses must be distinct and non-empty".into());
        }
        let bytes =
            serde_json::to_vec(&(source, destination, conversation)).map_err(|e| e.to_string())?;
        Ok(format!("handoff-{:x}", Sha256::digest(bytes)))
    }

    pub(crate) async fn handoff(
        &self,
        operation: &str,
    ) -> Result<Option<ConversationHandoffIntent>, String> {
        self.catalog()?;
        let operation = operation.to_string();
        self.read(move |connection| pending_handoff(connection, &operation))
            .await
    }

    pub(crate) async fn pending_handoffs(&self) -> Result<Vec<ConversationHandoffIntent>, String> {
        self.catalog()?;
        self.read(|connection| {
            let mut statement=connection.prepare("SELECT operation_id FROM echo_product_conversation_handoff WHERE completed=0 ORDER BY operation_id").map_err(error)?;
            let operations=statement.query_map([],|row|row.get::<_,String>(0)).map_err(error)?.collect::<Result<Vec<_>,_>>().map_err(error)?;
            operations.into_iter().map(|operation|pending_handoff(connection,&operation)?.ok_or_else(||error("pending handoff identity disappeared"))).collect()
        }).await
    }

    pub(crate) async fn has_pending_handoff_for(
        &self,
        workspace: &str,
        conversation: &str,
        database_id: &str,
    ) -> Result<bool, String> {
        self.catalog()?;
        let workspace = workspace.to_string();
        let conversation = conversation.to_string();
        let database_id = database_id.to_string();
        self.read(move |connection| {
            connection.query_row(
                "SELECT 1 FROM echo_product_conversation_handoff WHERE completed=0 AND conversation_id=?2 AND ((source_workspace_id=?1 AND source_database_id=?3) OR (destination_workspace_id=?1 AND destination_database_id=?3)) LIMIT 1",
                params![workspace,conversation,database_id],|_|Ok(()),
            ).optional().map(|value|value.is_some()).map_err(error)
        }).await
    }

    pub(crate) async fn completed_handoff(
        &self,
        operation: &str,
    ) -> Result<Option<CompletedConversationHandoff>, String> {
        self.catalog()?;
        let operation = operation.to_string();
        self.read(move |connection| {
            let row:Option<(String,String,Vec<u8>,String)>=connection.query_row(
                "SELECT source_database_id,destination_database_id,source_epoch,payload_content_id FROM echo_product_conversation_handoff WHERE operation_id=?1 AND completed=1 AND phase='source_retired'",
                [&operation],|row|Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?)),
            ).optional().map_err(error)?;
            let Some((source,destination,epoch,reference))=row else{return Ok(None);};
            let completed:CompletedConversationHandoff=load_json(connection,&reference)?;
            if completed.operation_id!=operation || completed.source_database_id!=source || completed.destination_database_id!=destination || completed.source_epoch!=decode_sequence(&epoch)? {
                return Err(error("handoff completion differs from its durable identity"));
            }
            Ok(Some(completed))
        }).await
    }

    pub(crate) async fn prepare_handoff(
        &self,
        intent: ConversationHandoffIntent,
    ) -> Result<(), String> {
        self.catalog()?;
        let expected = Self::handoff_operation_id(
            &intent.source_workspace_id,
            &intent.destination_workspace_id,
            &intent.conversation_id,
        )?;
        if intent.operation_id != expected
            || intent.source_fingerprint.len() != 64
            || intent.source_epoch == 0
            || intent.target_base_epoch == 0
            || intent.phase != ConversationHandoffPhase::Prepared
            || intent.source_database_id.is_empty()
            || intent.destination_database_id.is_empty()
        {
            return Err("handoff intent identity is invalid".into());
        }
        self.write(move |connection| {
            if let Some(existing)=pending_handoff(connection,&intent.operation_id)? {
                return if existing==intent {Ok(())} else {Err(error("handoff identity conflicts with a durable operation"))};
            }
            if connection.query_row("SELECT 1 FROM echo_product_conversation_handoff WHERE operation_id=?1",[&intent.operation_id],|_|Ok(())).optional().map_err(error)?.is_some() {
                return Err(error("handoff identity already completed"));
            }
            let reference=put_json(connection,CODEC_JSON,&intent)?;let epoch=encode_sequence(intent.source_epoch);
            connection.execute(
                "INSERT INTO echo_product_conversation_handoff(operation_id,source_workspace_id,destination_workspace_id,conversation_id,source_database_id,destination_database_id,source_epoch,phase,completed,payload_content_id) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,0,?9)",
                params![intent.operation_id,intent.source_workspace_id,intent.destination_workspace_id,intent.conversation_id,intent.source_database_id,intent.destination_database_id,&epoch[..],phase_name(intent.phase),reference],
            ).map_err(error)?;Ok(())
        }).await
    }

    pub(crate) async fn advance_handoff(
        &self,
        operation: &str,
        phase: ConversationHandoffPhase,
    ) -> Result<(), String> {
        self.catalog()?;
        let operation = operation.to_string();
        self.write(move |connection| {
            let mut intent=pending_handoff(connection,&operation)?.ok_or_else(||error("handoff intent is missing"))?;
            if !matches!((intent.phase,phase),(ConversationHandoffPhase::Prepared,ConversationHandoffPhase::TargetImported)|(ConversationHandoffPhase::TargetImported,ConversationHandoffPhase::SourceRetired)) && intent.phase!=phase {
                return Err(error("handoff phase transition is invalid"));
            }
            intent.phase=phase;let reference=put_json(connection,CODEC_JSON,&intent)?;
            connection.execute("UPDATE echo_product_conversation_handoff SET phase=?2,payload_content_id=?3 WHERE operation_id=?1 AND completed=0",params![operation,phase_name(phase),reference]).map_err(error)?;Ok(())
        }).await
    }

    pub(crate) async fn finish_handoff(
        &self,
        completed: CompletedConversationHandoff,
    ) -> Result<(), String> {
        self.catalog()?;
        self.write(move |connection| {
            let intent=pending_handoff(connection,&completed.operation_id)?.ok_or_else(||error("handoff intent is missing"))?;
            if intent.phase!=ConversationHandoffPhase::SourceRetired {return Err(error("handoff source has not retired"));}
            if intent.follow_up!=completed.follow_up || intent.source_epoch!=completed.source_epoch
                || completed.follow_up_delivered!=completed.follow_up.is_some()
                || intent.source_database_id!=completed.source_database_id || intent.destination_database_id!=completed.destination_database_id {
                return Err(error("handoff completion differs from its durable intent"));
            }
            let reference=put_json(connection,CODEC_JSON,&completed)?;
            connection.execute("UPDATE echo_product_conversation_handoff SET completed=1,payload_content_id=?2 WHERE operation_id=?1 AND completed=0",params![completed.operation_id,reference]).map_err(error)?;Ok(())
        }).await
    }

    pub(crate) async fn abandon_handoff(&self, operation: &str) -> Result<(), String> {
        self.catalog()?;
        let operation = operation.to_string();
        self.write(move |connection| {connection.execute("DELETE FROM echo_product_conversation_handoff WHERE operation_id=?1 AND completed=0",[operation]).map_err(error)?;Ok(())}).await
    }
}

#[cfg(test)]
mod core_schema_tests {
    use super::*;

    #[test]
    fn standalone_archive_reuses_the_application_core_without_journal_tables()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("state.sqlite");
        let database = crate::state::sqlite::open_workspace_database(&path, "global", "global")?;

        let archive = ConversationArchiveStore::open(path).map_err(std::io::Error::other)?;
        assert_eq!(archive.database().database_id(), database.database_id());
        let journal_tables: i64 = database.read_blocking(None, |connection| {
            connection
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_schema WHERE type='table' AND name GLOB 'echo_agent_journal_*'",
                    [],
                    |row| row.get(0),
                )
                .map_err(error)
        })?;
        assert_eq!(journal_tables, 0);
        Ok(())
    }
}
