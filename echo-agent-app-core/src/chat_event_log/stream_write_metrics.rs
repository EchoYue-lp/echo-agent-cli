//! Test-utils measurements of the original Chat write calls, after real SQL
//! completion. No event body or alternate durability/flush state is retained.

use super::*;

type Key = (PathBuf, String);
type State = Arc<Mutex<ChatStreamWriteMetrics>>;
type Registry = Mutex<HashMap<Key, Weak<Mutex<ChatStreamWriteMetrics>>>>;

fn registry() -> &'static Registry {
    static REGISTRY: OnceLock<Registry> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Aggregated original append transactions. Encoded bytes count the unchanged
/// ChatDriverEvent JSON, excluding SQL/WAL and the generated Chat envelope head.
/// Elapsed time includes waiting for the original SQL owner and actual commit;
/// it excludes session queue delay and subsequent live rendering.
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct ChatStreamWriteMetrics {
    pub single_commits: u64,
    pub batch_commits: u64,
    pub committed_events: u64,
    pub committed_encoded_bytes: u64,
    pub failed_transactions: u64,
    pub total_transaction_ns: u64,
    pub max_transaction_ns: u64,
    /// Additive diagnostic partition for measured append attempts. Existing
    /// callers of record() remain explicitly unpartitioned.
    pub components: ChatTransactionComponents,
}

/// Per-attempt elapsed partitions, not exclusive process CPU/fsync time.
/// `after_txn_body_ns` includes real commit or rollback/destruction and error
/// mapping; `before_txn_body_ns` includes original connection admission/BEGIN.
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct ChatTransactionComponents {
    pub attempts: u64,
    pub body_entered: u64,
    pub body_not_entered: u64,
    pub body_returned_ok: u64,
    pub real_txn_ok: u64,
    pub unfinished_attempts: u64,
    pub unpartitioned_attempts: u64,
    pub unpartitioned_txn_ok: u64,
    pub unpartitioned_transaction_ns: u64,
    pub returned_partitioned_transaction_ns: u64,
    pub total_partitioned_attempt_ns: u64,
    pub before_txn_body_ns: u64,
    pub body_ns: u64,
    pub after_txn_body_ns: u64,
    pub max_before_txn_body_ns: u64,
    pub max_body_ns: u64,
    pub max_after_txn_body_ns: u64,
}

#[derive(Default)]
struct BodyTimes {
    entered: Option<std::time::Instant>,
    ended: Option<std::time::Instant>,
    returned_ok: bool,
}

/// One local diagnostic attempt. It stores no event, params or body, takes no
/// observer lock during per-event work, and merges once after physical return.
/// An unwind/unfinished Drop records an unreturned attempt, never a commit or
/// a fabricated transaction failure receipt.
pub(super) struct WriteAttempt<'a> {
    database: &'a echo_agent::sqlite::SqliteDatabase,
    batch: bool,
    events: usize,
    bytes: u64,
    started: std::time::Instant,
    body: std::cell::RefCell<BodyTimes>,
    recorded: bool,
}

pub(super) struct BodyGuard<'a> {
    body: &'a std::cell::RefCell<BodyTimes>,
    closed: bool,
}

impl BodyGuard<'_> {
    pub(super) fn finish(mut self, returned_ok: bool) {
        let ended = std::time::Instant::now();
        let mut body = self.body.borrow_mut();
        body.ended = Some(ended);
        body.returned_ok = returned_ok;
        self.closed = true;
    }
}

impl Drop for BodyGuard<'_> {
    fn drop(&mut self) {
        if !self.closed {
            let mut body = self.body.borrow_mut();
            body.ended = Some(std::time::Instant::now());
            body.returned_ok = false;
        }
    }
}

impl<'a> WriteAttempt<'a> {
    pub(super) fn new(
        database: &'a echo_agent::sqlite::SqliteDatabase,
        batch: bool,
        events: usize,
        bytes: u64,
        started: std::time::Instant,
    ) -> Self {
        Self {
            database,
            batch,
            events,
            bytes,
            started,
            body: std::cell::RefCell::new(BodyTimes::default()),
            recorded: false,
        }
    }

    pub(super) fn begin_body(&self) -> BodyGuard<'_> {
        self.body.borrow_mut().entered = Some(std::time::Instant::now());
        BodyGuard {
            body: &self.body,
            closed: false,
        }
    }

    pub(super) fn finish(&mut self, real_txn_ok: bool) {
        self.record(real_txn_ok, false);
    }

    fn record(&mut self, real_txn_ok: bool, unfinished: bool) {
        if self.recorded {
            return;
        }
        let ended = std::time::Instant::now();
        self.recorded = true;
        let elapsed = ended.saturating_duration_since(self.started);
        let body = self.body.borrow();
        let (before, inside, after) = if let Some(entered) = body.entered {
            let returned = body.ended.unwrap_or(ended);
            (
                entered.saturating_duration_since(self.started),
                returned.saturating_duration_since(entered),
                ended.saturating_duration_since(returned),
            )
        } else {
            (
                elapsed,
                std::time::Duration::ZERO,
                std::time::Duration::ZERO,
            )
        };
        let before = ns(before);
        let inside = ns(inside);
        let after = ns(after);
        let components = ChatTransactionComponents {
            attempts: 1,
            body_entered: u64::from(body.entered.is_some()),
            body_not_entered: u64::from(body.entered.is_none()),
            body_returned_ok: u64::from(body.returned_ok),
            real_txn_ok: u64::from(real_txn_ok),
            unfinished_attempts: u64::from(unfinished),
            returned_partitioned_transaction_ns: if unfinished { 0 } else { ns(elapsed) },
            total_partitioned_attempt_ns: ns(elapsed),
            before_txn_body_ns: before,
            body_ns: inside,
            after_txn_body_ns: after,
            max_before_txn_body_ns: before,
            max_body_ns: inside,
            max_after_txn_body_ns: after,
            ..Default::default()
        };
        // No observer/SQL lock is held by this diagnostic while the body runs.
        record_with_components(
            self.database,
            self.batch,
            self.events,
            self.bytes,
            elapsed,
            real_txn_ok,
            Some(&components),
        );
    }
}

impl Drop for WriteAttempt<'_> {
    fn drop(&mut self) {
        if !self.recorded {
            self.record(false, true);
        }
    }
}

fn ns(duration: std::time::Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}

pub struct ChatStreamWriteObservation {
    key: Key,
    state: State,
}

impl ChatStreamWriteObservation {
    pub fn snapshot(&self) -> ChatStreamWriteMetrics {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }
    pub fn finish(self) -> ChatStreamWriteMetrics {
        self.snapshot()
    }
}

impl Drop for ChatStreamWriteObservation {
    fn drop(&mut self) {
        let mut entries = registry().lock().unwrap_or_else(|error| error.into_inner());
        if entries
            .get(&self.key)
            .and_then(Weak::upgrade)
            .is_some_and(|state| Arc::ptr_eq(&state, &self.state))
        {
            entries.remove(&self.key);
        }
    }
}

impl ChatEventLog {
    /// Observe this exact existing physical owner. Merely taking a measurement
    /// never performs SQL, changes a flush boundary or opens another database.
    pub fn observe_stream_writes(&self) -> Result<ChatStreamWriteObservation, String> {
        let database = self
            .store
            .get()
            .map_err(|error| error.to_string())?
            .database();
        let key = (database.path().to_path_buf(), database.database_id().into());
        let mut entries = registry().lock().unwrap_or_else(|error| error.into_inner());
        entries.retain(|_, state| state.strong_count() > 0);
        if entries.get(&key).and_then(Weak::upgrade).is_some() {
            return Err(
                "this original Chat database already has a stream-write observation".into(),
            );
        }
        let state = Arc::new(Mutex::new(ChatStreamWriteMetrics::default()));
        entries.insert(key.clone(), Arc::downgrade(&state));
        Ok(ChatStreamWriteObservation { key, state })
    }
}

pub(super) fn encoded_bytes<'a>(events: impl Iterator<Item = &'a ChatDriverEvent>) -> u64 {
    events.fold(0u64, |total, event| {
        let bytes = session::encoded_bytes(event).unwrap_or(0);
        total.saturating_add(u64::try_from(bytes).unwrap_or(u64::MAX))
    })
}

pub(super) fn record(
    database: &echo_agent::sqlite::SqliteDatabase,
    batch: bool,
    events: usize,
    encoded_bytes: u64,
    elapsed: std::time::Duration,
    succeeded: bool,
) {
    record_with_components(
        database,
        batch,
        events,
        encoded_bytes,
        elapsed,
        succeeded,
        None,
    );
}

fn record_with_components(
    database: &echo_agent::sqlite::SqliteDatabase,
    batch: bool,
    events: usize,
    encoded_bytes: u64,
    elapsed: std::time::Duration,
    succeeded: bool,
    components: Option<&ChatTransactionComponents>,
) {
    let key = (database.path().to_path_buf(), database.database_id().into());
    let state = registry()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(&key)
        .and_then(Weak::upgrade);
    let Some(state) = state else {
        return;
    };
    let mut counters = state.lock().unwrap_or_else(|error| error.into_inner());
    if let Some(components) = components {
        merge_components(&mut counters.components, components);
        if components.unfinished_attempts > 0 {
            // No original transaction return was observed. Keep its diagnostic
            // attempt, but do not invent either a commit or an old failed-TX
            // receipt; the original aggregate only covers returned calls.
            return;
        }
    } else {
        counters.components.unpartitioned_attempts =
            counters.components.unpartitioned_attempts.saturating_add(1);
        counters.components.unpartitioned_txn_ok = counters
            .components
            .unpartitioned_txn_ok
            .saturating_add(u64::from(succeeded));
        counters.components.unpartitioned_transaction_ns = counters
            .components
            .unpartitioned_transaction_ns
            .saturating_add(ns(elapsed));
    }
    let elapsed = u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX);
    counters.total_transaction_ns = counters.total_transaction_ns.saturating_add(elapsed);
    counters.max_transaction_ns = counters.max_transaction_ns.max(elapsed);
    if succeeded {
        if batch {
            counters.batch_commits = counters.batch_commits.saturating_add(1);
        } else {
            counters.single_commits = counters.single_commits.saturating_add(1);
        }
        counters.committed_events = counters
            .committed_events
            .saturating_add(u64::try_from(events).unwrap_or(u64::MAX));
        counters.committed_encoded_bytes = counters
            .committed_encoded_bytes
            .saturating_add(encoded_bytes);
    } else {
        counters.failed_transactions = counters.failed_transactions.saturating_add(1);
    }
}

fn merge_components(total: &mut ChatTransactionComponents, one: &ChatTransactionComponents) {
    total.attempts = total.attempts.saturating_add(one.attempts);
    total.body_entered = total.body_entered.saturating_add(one.body_entered);
    total.body_not_entered = total.body_not_entered.saturating_add(one.body_not_entered);
    total.body_returned_ok = total.body_returned_ok.saturating_add(one.body_returned_ok);
    total.real_txn_ok = total.real_txn_ok.saturating_add(one.real_txn_ok);
    total.unfinished_attempts = total
        .unfinished_attempts
        .saturating_add(one.unfinished_attempts);
    total.returned_partitioned_transaction_ns = total
        .returned_partitioned_transaction_ns
        .saturating_add(one.returned_partitioned_transaction_ns);
    total.total_partitioned_attempt_ns = total
        .total_partitioned_attempt_ns
        .saturating_add(one.total_partitioned_attempt_ns);
    total.before_txn_body_ns = total
        .before_txn_body_ns
        .saturating_add(one.before_txn_body_ns);
    total.body_ns = total.body_ns.saturating_add(one.body_ns);
    total.after_txn_body_ns = total
        .after_txn_body_ns
        .saturating_add(one.after_txn_body_ns);
    total.max_before_txn_body_ns = total.max_before_txn_body_ns.max(one.max_before_txn_body_ns);
    total.max_body_ns = total.max_body_ns.max(one.max_body_ns);
    total.max_after_txn_body_ns = total.max_after_txn_body_ns.max(one.max_after_txn_body_ns);
}

#[cfg(test)]
mod component_accounting_tests {
    use super::*;

    fn original_observer() -> anyhow::Result<(
        tempfile::TempDir,
        ChatEventLog,
        echo_agent::sqlite::SqliteDatabase,
        ChatStreamWriteObservation,
    )> {
        let directory = tempfile::tempdir()?;
        let log = ChatEventLog::open(directory.path(), ChatEventRetention::default())?;
        let database = log.sqlite_database()?;
        let observation = log.observe_stream_writes().map_err(anyhow::Error::msg)?;
        Ok((directory, log, database, observation))
    }

    fn partition_sum(metrics: &ChatStreamWriteMetrics) -> u64 {
        metrics
            .components
            .before_txn_body_ns
            .saturating_add(metrics.components.body_ns)
            .saturating_add(metrics.components.after_txn_body_ns)
    }

    #[test]
    fn body_not_entered_and_body_ok_with_transaction_error_cannot_count_as_commits()
    -> anyhow::Result<()> {
        let (_directory, _log, database, observation) = original_observer()?;
        let mut not_entered =
            WriteAttempt::new(&database, true, 64, 123, std::time::Instant::now());
        not_entered.finish(false);
        drop(not_entered);
        let first = observation.snapshot();
        assert_eq!(first.components.attempts, 1);
        assert_eq!(first.components.body_not_entered, 1);
        assert_eq!(first.components.body_entered, 0);
        assert_eq!(first.components.body_ns, 0);
        assert_eq!(first.components.after_txn_body_ns, 0);
        assert_eq!(
            first.components.before_txn_body_ns,
            first.total_transaction_ns
        );
        assert_eq!(first.batch_commits, 0);
        assert_eq!(first.committed_events, 0);
        assert_eq!(first.committed_encoded_bytes, 0);
        assert_eq!(first.failed_transactions, 1);
        let mut commit_error =
            WriteAttempt::new(&database, false, 1, 321, std::time::Instant::now());
        commit_error.begin_body().finish(true);
        commit_error.finish(false);
        drop(commit_error);
        let all = observation.finish();
        assert_eq!(
            all.components.attempts, 2,
            "completed attempts merge only once despite Drop"
        );
        assert_eq!(all.components.body_entered, 1);
        assert_eq!(all.components.body_returned_ok, 1);
        assert_eq!(
            all.components.real_txn_ok, 0,
            "a successful SQL body is not proof of a successful COMMIT"
        );
        assert_eq!(all.single_commits + all.batch_commits, 0);
        assert_eq!(all.failed_transactions, 2);
        assert_eq!(
            partition_sum(&all),
            all.components.total_partitioned_attempt_ns
        );
        assert_eq!(partition_sum(&all), all.total_transaction_ns);
        Ok(())
    }

    #[test]
    fn dropped_unfinished_body_records_attempt_partition_without_fabricating_transaction_result()
    -> anyhow::Result<()> {
        let (_directory, _log, database, observation) = original_observer()?;
        {
            let attempt = WriteAttempt::new(&database, true, 64, 999, std::time::Instant::now());
            let _body = attempt.begin_body();
            // No real SQL return, and no finish(true) marker. Guard destruction
            // must record an attempt rather than label its unwind a success.
        }
        let all = observation.finish();
        assert_eq!(all.components.attempts, 1);
        assert_eq!(all.components.body_entered, 1);
        assert_eq!(all.components.unfinished_attempts, 1);
        assert_eq!(all.components.body_returned_ok, 0);
        assert_eq!(all.components.real_txn_ok, 0);
        assert_eq!(all.single_commits + all.batch_commits, 0);
        assert_eq!(
            all.failed_transactions, 0,
            "unknown/unreturned is not a fabricated failure receipt either"
        );
        assert_eq!(all.committed_events, 0);
        assert_eq!(all.committed_encoded_bytes, 0);
        assert_eq!(
            all.total_transaction_ns, 0,
            "old timing aggregate still covers only returned original calls"
        );
        assert_eq!(
            partition_sum(&all),
            all.components.total_partitioned_attempt_ns
        );
        Ok(())
    }
}
