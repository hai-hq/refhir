//! Snapshot, transaction, and one committer.
//!
//! The committer picks the next commit timestamp (`next_commit_ts`), checks the read set
//! for conflicts (`validate_commit`), writes to persistence and publishes the commit
//! (`publish_commit`). Read-only transactions skip persistence.
//! An uncertain persist exits the process: it cannot tell whether the transaction reached disk.

mod cache;
mod change_log;
mod commit_bus;
mod commit_limit;
pub mod feed;
mod reads;
pub mod sink;
mod snapshot_manager;
mod subscription;
mod table_counts;
mod transaction;
mod write_batcher;
mod write_log;

pub use commit_limit::{CommitLimit, COMMITS_FULL};

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock, Weak};
use std::time::{Duration, Instant};

use refhir_persistence::{
    work, DocumentLogEntry, PersistError, Persistence, PersistenceGlobalKey, PersistenceReader,
    PoolStats, TimestampRange,
};
use refhir_types::{IndexId, TabletId, Timestamp};
use tokio::sync::mpsc::UnboundedSender;

const ENGINE: &str = "refhir_engine";

/// The writer's published watermark, if it has recorded one.
fn read_published(persistence: &dyn Persistence) -> Result<Option<Timestamp>, PersistError> {
    let value = persistence.get_persistence_global(PersistenceGlobalKey::PublishedTimestamp)?;
    let Some(value) = value else {
        return Ok(None);
    };
    let number = value
        .as_u64()
        .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
        .ok_or_else(|| PersistError::Definite(format!("bad published timestamp {value}")))?;
    Timestamp::from_u64(number)
        .map(Some)
        .map_err(|_| PersistError::Definite(format!("bad published timestamp {number}")))
}

fn write_keys_summary(keys: &[(IndexId, Vec<u8>)], limit: usize) -> String {
    keys.iter()
        .take(limit)
        .map(|(index, key)| format!("{}:{}", index.as_str(), String::from_utf8_lossy(key)))
        .collect::<Vec<_>>()
        .join(", ")
}

pub use commit_bus::{
    CommitBus, CommitNote, CommitSource, DatabaseSource, Heard, InProcessBus, NoteQueue,
};
pub use reads::ReadSet;
pub use subscription::{Invalidation, SubToken};
pub use transaction::{
    Body, Delete, DocumentWrite, IndexPut, Put, Revision, Scanned, ScannedEntry, ScannedRow,
    ScannedText, Stored, Transaction, TransactionLimits, WrittenId,
};

/// OCC conflict, reduced to the index key and the write timestamp.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OccConflict {
    pub index_id: IndexId,
    pub key: Vec<u8>,
    pub write_ts: Timestamp,
}

#[derive(Debug)]
pub enum CommitError {
    Occ(OccConflict),
    Persist(String),
    Invalid(String),
    /// A service the commit needs first, such as the object store, did not answer.
    Unavailable(String),
    /// This database is a reader in a multi-process deployment. The write belongs on the
    /// primary.
    ReadOnly,
    /// The tenant takes no writes ([`Database::refuse_writes`]), on any process.
    WritesRefused,
}

/// What a client is told of a write to a tenant that takes none.
pub const WRITES_REFUSED: &str = "this tenant is read-only: it can be read, and not written to";

impl CommitError {
    pub fn is_occ(&self) -> bool {
        matches!(self, CommitError::Occ(_))
    }

    /// What a client may be told. `Display` is for the log: a failed persist carries the
    /// database's own message.
    pub fn client_message(&self) -> String {
        match self {
            CommitError::Persist(_) => "The database failed to store the change.".into(),
            CommitError::Unavailable(_) => {
                "A service the server needs is busy. Retry the request.".into()
            }
            CommitError::Occ(_) => "Other writes changed what this request read. Retry it.".into(),
            other => other.to_string(),
        }
    }
}

impl std::fmt::Display for CommitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CommitError::Occ(conflict) => write!(
                f,
                "occ conflict on {} at {}",
                conflict.index_id, conflict.write_ts
            ),
            CommitError::Persist(message) => write!(f, "{message}"),
            CommitError::Invalid(message) => write!(f, "{message}"),
            CommitError::Unavailable(message) => write!(f, "{message}"),
            CommitError::ReadOnly => {
                write!(
                    f,
                    "this server is a read-only replica; send writes to the primary"
                )
            }
            CommitError::WritesRefused => write!(f, "{WRITES_REFUSED}"),
        }
    }
}

impl std::error::Error for CommitError {}

#[derive(Debug)]
pub enum SubscribeError {
    Stale,
    Gone,
}

impl std::fmt::Display for SubscribeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SubscribeError::Stale => write!(f, "subscription read set is stale"),
            SubscribeError::Gone => write!(f, "subscription is closed"),
        }
    }
}

impl std::error::Error for SubscribeError {}

thread_local! {
    static UNCERTAIN_HOOK: RefCell<Option<fn(String)>> = RefCell::new(None);
}

/// Test harness stand-in for `process::exit` after an uncertain persist.
#[cfg(test)]
pub(crate) fn set_uncertain_hook(hook: Option<fn(String)>) {
    UNCERTAIN_HOOK.with(|slot| *slot.borrow_mut() = hook);
}

fn uncertain_persist(message: String) -> ! {
    let hook = UNCERTAIN_HOOK.with(|slot| *slot.borrow());
    if let Some(hook) = hook {
        hook(message.clone());
    }
    eprintln!("refhir: uncertain persistence write, exiting: {message}");
    std::process::exit(70);
}

/// A newer writer holds the lease, so this process is a stale primary. It must not write
/// again, and it cannot tell what the new primary has done since, so it exits.
fn fenced_persist(message: String) -> ! {
    let hook = UNCERTAIN_HOOK.with(|slot| *slot.borrow());
    if let Some(hook) = hook {
        hook(message.clone());
    }
    eprintln!("refhir: fenced by a newer writer, exiting: {message}");
    std::process::exit(71);
}

struct Committer {
    snapshot: snapshot_manager::SnapshotManager,
    changes: change_log::ChangeLog,
    pending: write_log::PendingWrites,
    last_assigned_ts: Timestamp,
    occ_faults: usize,
}

impl Committer {
    fn new(latest: Timestamp) -> Self {
        Self {
            snapshot: snapshot_manager::SnapshotManager::new(latest),
            changes: change_log::ChangeLog::new(latest),
            pending: write_log::PendingWrites::default(),
            last_assigned_ts: latest,
            occ_faults: 0,
        }
    }

    fn next_commit_ts(&mut self) -> Result<Timestamp, CommitError> {
        let latest = self.snapshot.latest_ts();
        let pending = self.pending.max_ts().unwrap_or(latest);
        let base = latest.max(pending).max(self.last_assigned_ts);
        let next = base
            .succ()
            .map_err(|_| CommitError::Invalid("commit timestamp overflow".into()))?;
        self.last_assigned_ts = next;
        Ok(next)
    }

    /// Checks `reads` against the commits after `validated_through`, published or pending, and
    /// assigns the commit timestamp. The commits from `begin_ts` to `validated_through` were
    /// checked before the committer lock.
    fn validate_commit(
        &mut self,
        log: &write_log::WriteLog,
        reads: &ReadSet,
        begin_ts: Timestamp,
        validated_through: Timestamp,
        keys: &[(IndexId, Vec<u8>)],
    ) -> Result<Timestamp, CommitError> {
        if self.occ_faults > 0 {
            self.occ_faults -= 1;
            tracing::debug!(target: ENGINE, begin_ts = begin_ts.as_u64(), "occ fault injected (test)");
            return Err(CommitError::Occ(OccConflict {
                index_id: IndexId::new("occ-fault"),
                key: Vec::new(),
                write_ts: self.snapshot.latest_ts(),
            }));
        }
        let commit_ts = self.next_commit_ts()?;
        if let Some(conflict) = log.is_stale(reads, validated_through, commit_ts) {
            tracing::debug!(
                target: ENGINE,
                begin_ts = begin_ts.as_u64(),
                commit_ts = commit_ts.as_u64(),
                index = conflict.index_id.as_str(),
                write_ts = conflict.write_ts.as_u64(),
                reads = reads.summary(),
                "occ conflict (published write log)"
            );
            return Err(CommitError::Occ(conflict));
        }
        if let Some(conflict) = self.pending.is_stale(reads) {
            tracing::debug!(
                target: ENGINE,
                begin_ts = begin_ts.as_u64(),
                commit_ts = commit_ts.as_u64(),
                index = conflict.index_id.as_str(),
                write_ts = conflict.write_ts.as_u64(),
                reads = reads.summary(),
                "occ conflict (pending commit)"
            );
            return Err(CommitError::Occ(conflict));
        }
        self.pending.push(commit_ts, keys.to_vec());
        Ok(commit_ts)
    }

    fn reads_are_stale(&self, log: &write_log::WriteLog, reads: &ReadSet, ts: Timestamp) -> bool {
        if ts > self.snapshot.latest_ts() {
            return true;
        }
        log.is_stale(reads, ts, self.snapshot.latest_ts()).is_some()
            || self.pending.is_stale(reads).is_some()
    }
}

/// Where time goes in a commit and in the connection pool. Cumulative since start.
#[derive(Clone, Copy, Debug, Default)]
pub struct DatabaseStats {
    pub commits: u64,
    pub occ_conflicts: u64,
    /// Waiting for the committer lock, then validating and assigning a timestamp.
    /// The sum of `enter_wait_ns` and `check_ns`.
    pub validate_ns: u64,
    /// Waiting for the committer lock before the conflict check.
    pub enter_wait_ns: u64,
    /// The conflict check and the timestamp, under the committer lock.
    pub check_ns: u64,
    /// The conflict check against the published commits, before the committer lock.
    pub precheck_ns: u64,
    /// The persistence write: waiting for a connection plus the SQL transaction.
    pub persist_ns: u64,
    /// Waiting for earlier commits to publish before this one may.
    pub publish_wait_ns: u64,
    /// Writing the published-up-to watermark.
    pub watermark_ns: u64,
    /// Calls to the persistence write made for commits. A group of commits is one call.
    pub group_writes: u64,
    /// Commits written by those calls.
    pub group_commits: u64,
    /// Reads answered from the cache kept across transactions.
    pub cache_hits: u64,
    /// Reads the cache could not answer.
    pub cache_misses: u64,
    /// Refreshes of a read-only database that moved its snapshot forward.
    pub refreshes: u64,
    /// Reads of the index log (`load_index_writes`) by a read-only database.
    pub log_reads: u64,
    pub pool: Option<PoolStats>,
}

#[derive(Default)]
struct Counters {
    commits: AtomicU64,
    occ_conflicts: AtomicU64,
    validate_ns: AtomicU64,
    enter_wait_ns: AtomicU64,
    check_ns: AtomicU64,
    precheck_ns: AtomicU64,
    persist_ns: AtomicU64,
    publish_wait_ns: AtomicU64,
    watermark_ns: AtomicU64,
    refreshes: AtomicU64,
    log_reads: AtomicU64,
}

fn add_ns(counter: &AtomicU64, started: Instant) {
    counter.fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    /// Owns the committer: assigns timestamps, persists, publishes.
    Writer,
    /// Follows the published watermark of a writer in another process.
    Reader,
}

/// Removes a validated commit from the pending list if its thread leaves before publishing.
/// Without it a panic between validation and publish would leave a pending entry that no
/// one ever removes, and every later publish would wait for it forever.
struct PendingGuard<'a> {
    db: &'a Database,
    ts: Timestamp,
    armed: bool,
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        // The lock may be poisoned by the very panic that brought us here.
        let mut state = match self.db.state.lock() {
            Ok(state) => state,
            Err(poisoned) => poisoned.into_inner(),
        };
        state.pending.remove(self.ts);
        self.db.cv.notify_all();
    }
}

/// The published watermark and its recording. Shared with the thread that retries a write that
/// failed, which must not keep the whole database alive.
#[derive(Default)]
struct Watermark {
    /// Highest timestamp that wants to be recorded as published.
    target: AtomicU64,
    /// Highest timestamp actually recorded. The lock makes concurrent publishers share one
    /// write: whoever gets it records the newest target, the rest find it already covered.
    written: Mutex<u64>,
    /// A copy of `written` that is read without waiting for a write in progress.
    recorded: AtomicU64,
    /// The last attempt to record it failed, and nothing has recorded it since.
    failing: AtomicBool,
    /// A thread is retrying a failed write.
    retrying: AtomicBool,
}

impl Watermark {
    /// Records the newest target unless `covering` is already recorded.
    fn flush(&self, persistence: &dyn Persistence, covering: u64) -> Result<(), PersistError> {
        let mut written = self.written.lock().expect("published");
        if *written >= covering {
            return Ok(());
        }
        let target = self.target.load(Ordering::SeqCst);
        work::add(|work| work.calls += 1);
        let result = Timestamp::from_u64(target)
            .map_err(|_| PersistError::Definite(format!("bad timestamp {target}")))
            .and_then(|target| persistence.advance_published_ts(target));
        match &result {
            Ok(()) => {
                *written = target;
                self.recorded.fetch_max(target, Ordering::SeqCst);
                self.failing.store(false, Ordering::SeqCst);
            }
            Err(_) => self.failing.store(true, Ordering::SeqCst),
        }
        result
    }
}

/// A published commit and the keys it wrote.
type QueuedCommit = (Timestamp, Vec<(IndexId, Vec<u8>)>);

pub struct Database {
    persistence: Arc<dyn Persistence>,
    reader: Arc<dyn PersistenceReader>,
    state: Mutex<Committer>,
    /// The write log. Written under `state`, so in commit order. Read without `state` to check a
    /// commit before it takes the committer lock.
    log: RwLock<write_log::WriteLog>,
    /// The snapshot's latest timestamp, stored under `state` each time it moves, so `begin` and
    /// `latest_ts` take no lock.
    latest: AtomicU64,
    cv: Condvar,
    /// Live queries. Taken after `state` when both are held.
    subscriptions: Mutex<subscription::SubscriptionManager>,
    /// Published commits not yet checked against the live queries, in commit order.
    invalidations: Mutex<VecDeque<QueuedCommit>>,
    /// Live queries, as of the last change under `subscriptions`.
    live_subscriptions: AtomicUsize,
    commit_listeners: Mutex<Vec<UnboundedSender<Timestamp>>>,
    mode: Mode,
    counters: Counters,
    watermark: Arc<Watermark>,
    /// The writer's watermark as of the last refresh (or when the reader opened), so asking how
    /// far behind a reader is does not query the database. `u64::MAX` before one is known.
    seen_published: AtomicU64,
    /// Serializes `refresh` so two threads never apply the same commits twice.
    refresh_lock: Mutex<()>,
    /// Woken when the snapshot moves, for `wait_for_ts`.
    advanced: (Mutex<()>, Condvar),
    /// When a reader last confirmed it was in step with the writer's watermark.
    refreshed_at: Mutex<Option<Instant>>,
    /// Writer side: where each published commit is noted for readers in other processes.
    bus: OnceLock<Arc<dyn CommitBus>>,
    /// Reader side: what `start_follower` follows, and what it did.
    follow: OnceLock<Arc<dyn CommitSource>>,
    follow_counters: FollowCounters,
    /// Runs before each commit takes a timestamp. See [`BeforeCommit`].
    before_commit: OnceLock<Arc<dyn BeforeCommit>>,
    /// The limit on commits in progress, if one is set.
    commit_limit: OnceLock<Arc<CommitLimit>>,
    /// Writes validated commits in groups.
    batcher: write_batcher::WriteBatcher,
    /// The limits of an API transaction, if set.
    transaction_limits: OnceLock<TransactionLimits>,
    /// The live document count of each tablet. Kept by the writer only.
    counts: Arc<table_counts::TableCounts>,
    /// Documents and small index ranges kept across transactions. Kept by the writer only.
    cache: Arc<cache::Cache>,
    /// Commits that write a document are refused. See [`Database::refuse_writes`].
    writes_refused: AtomicBool,
}

/// Work a commit needs before it takes a timestamp, outside every lock: for example, moving large
/// content to an object store. What it returns is held until the commit is persisted or fails.
pub trait BeforeCommit: Send + Sync {
    fn before_commit(&self, tx: &mut Transaction) -> Result<Box<dyn Send + '_>, CommitError>;
}

/// What a reader did with what its [`CommitSource`] gave it. Cumulative since start.
#[derive(Default)]
struct FollowCounters {
    notes_applied: AtomicU64,
    notes_refused: AtomicU64,
    notes_skipped: AtomicU64,
    timer_refreshes: AtomicU64,
    last_note: Mutex<Option<Instant>>,
}

impl Database {
    /// Opens the writer: the one process that assigns timestamps. Records the current
    /// timestamp as published, since everything already in the log is.
    pub fn open(persistence: Arc<dyn Persistence>) -> Result<Self, PersistError> {
        let latest = persistence.max_ts()?.unwrap_or(Timestamp::ZERO);
        persistence.advance_published_ts(latest)?;
        let db = Self::new(persistence, latest, Mode::Writer);
        *db.watermark.written.lock().expect("published") = latest.as_u64();
        db.watermark
            .recorded
            .store(latest.as_u64(), Ordering::SeqCst);
        db.watermark.target.store(latest.as_u64(), Ordering::SeqCst);
        Ok(db)
    }

    /// Opens a reader for a database another process writes. It has no committer: its
    /// snapshot is the writer's published watermark, moved forward by `refresh`, and a
    /// transaction with writes fails with `CommitError::ReadOnly`.
    pub fn open_read_only(persistence: Arc<dyn Persistence>) -> Result<Self, PersistError> {
        let published = read_published(persistence.as_ref())?.ok_or_else(|| {
            PersistError::Definite(
                "the writer has not published a timestamp yet; start the primary first".into(),
            )
        })?;
        let db = Self::new(persistence, published, Mode::Reader);
        db.seen_published
            .store(published.as_u64(), Ordering::SeqCst);
        Ok(db)
    }

    fn new(persistence: Arc<dyn Persistence>, latest: Timestamp, mode: Mode) -> Self {
        let reader = persistence.reader();
        Self {
            persistence,
            reader,
            state: Mutex::new(Committer::new(latest)),
            log: RwLock::new(write_log::WriteLog::new(latest)),
            latest: AtomicU64::new(latest.as_u64()),
            cv: Condvar::new(),
            subscriptions: Mutex::new(subscription::SubscriptionManager::new()),
            invalidations: Mutex::new(VecDeque::new()),
            live_subscriptions: AtomicUsize::new(0),
            commit_listeners: Mutex::new(Vec::new()),
            mode,
            counters: Counters::default(),
            watermark: Arc::new(Watermark::default()),
            seen_published: AtomicU64::new(u64::MAX),
            refresh_lock: Mutex::new(()),
            advanced: (Mutex::new(()), Condvar::new()),
            refreshed_at: Mutex::new((mode == Mode::Reader).then(Instant::now)),
            bus: OnceLock::new(),
            follow: OnceLock::new(),
            follow_counters: FollowCounters::default(),
            before_commit: OnceLock::new(),
            commit_limit: OnceLock::new(),
            batcher: write_batcher::WriteBatcher::default(),
            transaction_limits: OnceLock::new(),
            counts: Arc::default(),
            cache: Arc::new(cache::Cache::new(latest)),
            writes_refused: AtomicBool::new(false),
        }
    }

    /// Reader side: how long since the last successful `refresh`, whether or not it moved
    /// the snapshot. `None` for a writer.
    pub fn refreshed_ago(&self) -> Option<Duration> {
        self.refreshed_at
            .lock()
            .expect("refreshed")
            .map(|at| at.elapsed())
    }

    /// Reader side: how many timestamps the writer's watermark was ahead of this snapshot when the
    /// reader last looked at it. From memory, so a health check can call it freely.
    pub fn published_lag(&self) -> Result<Option<u64>, PersistError> {
        match self.seen_published.load(Ordering::SeqCst) {
            u64::MAX => Ok(None),
            published => Ok(Some(published.saturating_sub(self.latest_ts().as_u64()))),
        }
    }

    /// Writer side: the last attempt to record the published watermark failed and none has
    /// succeeded since, so readers are not being told about the newest commits.
    pub fn watermark_failing(&self) -> bool {
        self.watermark.failing.load(Ordering::SeqCst)
    }

    /// Writer side: the newest published watermark recorded in the database. From memory.
    pub fn recorded_published(&self) -> Timestamp {
        Timestamp::from_u64(self.watermark.recorded.load(Ordering::SeqCst))
            .unwrap_or(Timestamp::ZERO)
    }

    /// Writer side: notes each commit published from now on to `bus`. Set once; a reader ignores
    /// it, since it publishes nothing.
    pub fn set_commit_bus(&self, bus: Arc<dyn CommitBus>) -> bool {
        self.mode == Mode::Writer && self.bus.set(bus).is_ok()
    }

    /// Whether the persistence announces each publish to readers that listen for it.
    pub fn set_announcing(&self, on: bool) {
        self.persistence.set_announcing(on);
    }

    /// What the commit bus (writer) or the followed source (reader) reports, if there is one.
    pub fn commit_stream_status(&self) -> Option<serde_json::Value> {
        if let Some(bus) = self.bus.get() {
            return Some(bus.status());
        }
        let source = self.follow.get()?;
        let c = &self.follow_counters;
        let last_note = c
            .last_note
            .lock()
            .expect("last note")
            .map(|at| at.elapsed());
        Some(serde_json::json!({
            "streaming": source.streaming(),
            "notes_applied": c.notes_applied.load(Ordering::Relaxed),
            "notes_refused": c.notes_refused.load(Ordering::Relaxed),
            "notes_skipped": c.notes_skipped.load(Ordering::Relaxed),
            "timer_refreshes": c.timer_refreshes.load(Ordering::Relaxed),
            "last_note_ms_ago": last_note.map(|age| age.as_millis() as u64),
            "source": source.status(),
        }))
    }

    pub fn is_read_only(&self) -> bool {
        self.mode == Mode::Reader
    }

    /// Whether the backend answers: one single-row read of the published watermark (a global,
    /// not a resource), the cheapest query there is. For a readiness probe. Only a failure to
    /// run the query counts; what the row holds is not looked at. It takes a connection, so it
    /// can wait as long as the pool makes it wait; the caller bounds that.
    pub fn ping(&self) -> Result<(), PersistError> {
        self.persistence
            .get_persistence_global(PersistenceGlobalKey::PublishedTimestamp)
            .map(|_| ())
    }

    pub fn latest_ts(&self) -> Timestamp {
        Timestamp::from_u64(self.latest.load(Ordering::Acquire)).expect("a stored timestamp")
    }

    /// The ids of `tablet` whose documents the commits in `(from, to]` created, updated, or
    /// deleted. `None` when that cannot be told: `to` is not published yet, the range reaches back
    /// past what is kept, a commit came from another process, or one wrote index rows alone.
    pub fn changed_ids(
        &self,
        tablet: &TabletId,
        from: Timestamp,
        to: Timestamp,
    ) -> Option<BTreeSet<String>> {
        let state = self.state.lock().expect("committer");
        if to > state.snapshot.latest_ts() {
            return None;
        }
        state.changes.changed(tablet, from, to)
    }

    /// A value the database keeps besides the logs.
    pub fn global(
        &self,
        key: PersistenceGlobalKey,
    ) -> Result<Option<serde_json::Value>, PersistError> {
        self.persistence.get_persistence_global(key)
    }

    /// Stores a value the database keeps besides the logs. A read-only database refuses.
    pub fn set_global(
        &self,
        key: PersistenceGlobalKey,
        value: &serde_json::Value,
    ) -> Result<(), PersistError> {
        if self.mode == Mode::Reader {
            return Err(PersistError::Definite(
                "a read-only database keeps no values".into(),
            ));
        }
        self.persistence.write_persistence_global(key, value)
    }

    pub fn reader(&self) -> Arc<dyn PersistenceReader> {
        self.reader.clone()
    }

    pub fn stats(&self) -> DatabaseStats {
        let c = &self.counters;
        DatabaseStats {
            commits: c.commits.load(Ordering::Relaxed),
            occ_conflicts: c.occ_conflicts.load(Ordering::Relaxed),
            validate_ns: c.validate_ns.load(Ordering::Relaxed),
            enter_wait_ns: c.enter_wait_ns.load(Ordering::Relaxed),
            check_ns: c.check_ns.load(Ordering::Relaxed),
            precheck_ns: c.precheck_ns.load(Ordering::Relaxed),
            persist_ns: c.persist_ns.load(Ordering::Relaxed),
            publish_wait_ns: c.publish_wait_ns.load(Ordering::Relaxed),
            watermark_ns: c.watermark_ns.load(Ordering::Relaxed),
            group_writes: self.batcher.writes.load(Ordering::Relaxed),
            group_commits: self.batcher.commits.load(Ordering::Relaxed),
            cache_hits: self.cache.hits.load(Ordering::Relaxed),
            cache_misses: self.cache.misses.load(Ordering::Relaxed),
            refreshes: c.refreshes.load(Ordering::Relaxed),
            log_reads: c.log_reads.load(Ordering::Relaxed),
            pool: self.persistence.pool_stats(),
        }
    }

    pub fn begin(&self) -> Transaction {
        let snapshot_ts = self.latest_ts();
        tracing::trace!(
            target: ENGINE,
            snapshot_ts = snapshot_ts.as_u64(),
            "transaction opened at snapshot"
        );
        let mut tx = Transaction::new(snapshot_ts, self.reader.clone());
        if self.mode == Mode::Writer {
            tx.counts = Some(self.counts.clone());
            if self.persistence.caches_reads() {
                tx.cache = Some(self.cache.clone());
            }
        }
        tx
    }

    /// A transaction for reading the database as the commit at `ts` left it: what someone who gets
    /// to a commit late needs, to see what it saw. A `ts` that has not been published is read as the
    /// newest that has.
    ///
    /// Do not write in it. A commit is checked for conflicts as from any other snapshot, but only
    /// against what was written since this process opened the database.
    pub fn begin_at(&self, ts: Timestamp) -> Transaction {
        Transaction::new(ts.min(self.latest_ts()), self.reader.clone())
    }

    /// Drops what the write log holds of commits at or before `ts`. A transaction that began
    /// before `ts` can then no longer be checked for conflicts, so only a caller that runs one
    /// transaction at a time may call it: a bulk load, whose log would otherwise keep every key
    /// it wrote.
    pub fn forget_writes_through(&self, ts: Timestamp) {
        let _state = self.state.lock().expect("committer");
        self.log.write().expect("write log").forget_through(ts);
    }

    pub fn commit(&self, tx: Transaction) -> Result<Timestamp, CommitError> {
        self.commit_with(tx, |_json, _ts| {})
    }

    /// Assigns a timestamp, checks OCC, persists, then publishes.
    /// `stamp` rewrites buffered JSON once `commit_ts` is known and before the log write.
    pub fn commit_with(
        &self,
        tx: Transaction,
        stamp: impl FnMut(&mut serde_json::Value, Timestamp),
    ) -> Result<Timestamp, CommitError> {
        self.commit_logged(tx, stamp).map(|(ts, _)| ts)
    }

    /// `commit_with`, and the documents it created, updated, or deleted, as stored.
    pub fn commit_writes(
        &self,
        tx: Transaction,
        stamp: impl FnMut(&mut serde_json::Value, Timestamp),
    ) -> Result<(Timestamp, Vec<DocumentWrite>), CommitError> {
        let (ts, documents) = self.commit_logged(tx, stamp)?;
        let writes = documents
            .into_iter()
            .map(|document| DocumentWrite {
                tablet: document.id.tablet.as_str().to_string(),
                id: String::from_utf8(document.id.id)
                    .unwrap_or_else(|bytes| String::from_utf8_lossy(bytes.as_bytes()).into_owned()),
                json: document.value,
            })
            .collect();
        Ok((ts, writes))
    }

    fn commit_logged(
        &self,
        mut tx: Transaction,
        mut stamp: impl FnMut(&mut serde_json::Value, Timestamp),
    ) -> Result<(Timestamp, Vec<DocumentLogEntry>), CommitError> {
        if !tx.has_writes() {
            tracing::debug!(
                target: ENGINE,
                snapshot_ts = tx.begin_timestamp().as_u64(),
                reads = tx.read_set().summary(),
                "read-only transaction finished (no publish)"
            );
            return Ok((tx.begin_timestamp(), Vec::new()));
        }
        if self.mode == Mode::Reader {
            return Err(CommitError::ReadOnly);
        }
        let writes_documents = tx.document_write_count() > 0;
        // Before the hook below, which may store what the commit holds somewhere else.
        if writes_documents && self.writes_refused() {
            return Err(CommitError::WritesRefused);
        }
        let _place = match self.commit_limit.get() {
            Some(limit) => Some(
                limit
                    .enter()
                    .ok_or_else(|| CommitError::Unavailable(COMMITS_FULL.into()))?,
            ),
            None => None,
        };
        tx.require_indexed()
            .map_err(|err| CommitError::Persist(err.to_string()))?;
        let _prepared = match self.before_commit.get() {
            Some(hook) => Some(hook.before_commit(&mut tx)?),
            None => None,
        };
        let drafts = tx.index_drafts();
        let keys: Vec<(IndexId, Vec<u8>)> = drafts
            .iter()
            .map(|draft| (draft.index_id.clone(), draft.key.clone()))
            .collect();
        let begin_ts = tx.begin_timestamp();
        tx.settle_reads();
        let read_intervals = tx.read_set().interval_count() as u64;
        work::add(|work| work.read_intervals += read_intervals);
        // Before the committer lock, and in parallel with other commits: the published commits
        // so far. Under the lock only the ones published since remain.
        let prechecking = Instant::now();
        let validated_through = {
            let log = self.log.read().expect("write log");
            let through = log.max_ts().max(begin_ts);
            if let Some(conflict) = log.is_stale(tx.read_set(), begin_ts, through) {
                tracing::debug!(
                    target: ENGINE,
                    begin_ts = begin_ts.as_u64(),
                    index = conflict.index_id.as_str(),
                    write_ts = conflict.write_ts.as_u64(),
                    "occ conflict (before the committer lock)"
                );
                self.counters.occ_conflicts.fetch_add(1, Ordering::Relaxed);
                return Err(CommitError::Occ(conflict));
            }
            through
        };
        let prechecked = prechecking.elapsed().as_nanos() as u64;
        self.counters
            .precheck_ns
            .fetch_add(prechecked, Ordering::Relaxed);
        work::add(|work| work.precheck_ns += prechecked);
        let validating = Instant::now();
        let commit_ts = {
            let mut state = self.state.lock().expect("committer");
            let entered = validating.elapsed().as_nanos() as u64;
            self.counters
                .enter_wait_ns
                .fetch_add(entered, Ordering::Relaxed);
            work::add(|work| work.enter_wait_ns += entered);
            // Again, under the lock that `refuse_writes` takes: a commit is either in the queue it
            // waits for, or refused here.
            if writes_documents && self.writes_refused() {
                return Err(CommitError::WritesRefused);
            }
            let checking = Instant::now();
            let validated = state.validate_commit(
                &self.log.read().expect("write log"),
                tx.read_set(),
                begin_ts,
                validated_through,
                &keys,
            );
            let checked = checking.elapsed().as_nanos() as u64;
            self.counters.check_ns.fetch_add(checked, Ordering::Relaxed);
            work::add(|work| work.check_ns += checked);
            match validated {
                Ok(ts) => ts,
                Err(err) => {
                    if err.is_occ() {
                        self.counters.occ_conflicts.fetch_add(1, Ordering::Relaxed);
                    }
                    return Err(err);
                }
            }
        };
        add_ns(&self.counters.validate_ns, validating);
        let mut pending = PendingGuard {
            db: self,
            ts: commit_ts,
            armed: true,
        };
        tracing::debug!(
            target: ENGINE,
            begin_ts = begin_ts.as_u64(),
            commit_ts = commit_ts.as_u64(),
            write_keys = keys.len(),
            keys = write_keys_summary(&keys, 12),
            reads = tx.read_set().summary(),
            "commit validated, persisting"
        );
        let expected = write_batcher::Expected::new(&self.batcher);
        tx.stamp_new_json(commit_ts, &mut stamp);
        let written = tx.written_documents();
        let count_changes = tx.count_changes();
        let (documents, indexes) = tx.log_entries(commit_ts, drafts);
        let persisting = Instant::now();
        let index_rows = indexes.len();
        work::add(|work| {
            work.calls += 1;
            work.documents_written += documents.len() as u64;
            work.index_rows_written += index_rows as u64;
        });
        let (persisted, documents) = expected.write(
            self.persistence.as_ref(),
            self.persistence.max_concurrent_writes(),
            documents,
            indexes,
        );
        let persisted_ns = persisting.elapsed().as_nanos() as u64;
        self.counters
            .persist_ns
            .fetch_add(persisted_ns, Ordering::Relaxed);
        work::add(|work| work.persist_ns += persisted_ns);
        match persisted {
            Ok(()) => {}
            // The guard removes the pending entry and wakes the publishers.
            Err(PersistError::Definite(message)) => return Err(CommitError::Persist(message)),
            Err(err @ PersistError::Unavailable(_)) => {
                return Err(CommitError::Unavailable(err.to_string()))
            }
            Err(PersistError::Uncertain(message)) => uncertain_persist(message),
            Err(PersistError::Fenced(message)) => fenced_persist(message),
        }
        tracing::debug!(
            target: ENGINE,
            commit_ts = commit_ts.as_u64(),
            documents = documents.len(),
            index_rows,
            "persisted, publishing"
        );
        // `publish_commit` takes over the pending entry.
        pending.armed = false;
        self.publish_commit(commit_ts, keys, written, &count_changes, &documents);
        self.counters.commits.fetch_add(1, Ordering::Relaxed);
        Ok((commit_ts, documents))
    }

    /// Append the write log, push the snapshot and wake subscribers.
    /// Waits until this timestamp is the oldest pending commit so publishes stay ordered.
    fn publish_commit(
        &self,
        ts: Timestamp,
        keys: Vec<(IndexId, Vec<u8>)>,
        written: Vec<change_log::Written>,
        count_changes: &[(TabletId, i64)],
        documents: &[DocumentLogEntry],
    ) {
        let waiting = Instant::now();
        let mut state = self.state.lock().expect("committer");
        while state.pending.front_ts() != Some(ts) {
            state = self.cv.wait(state).expect("committer wait");
        }
        let waited = waiting.elapsed().as_nanos() as u64;
        self.counters
            .publish_wait_ns
            .fetch_add(waited, Ordering::Relaxed);
        work::add(|work| work.publish_wait_ns += waited);
        state.pending.pop_front();
        let prev_ts = state.snapshot.latest_ts();
        self.log.write().expect("write log").append(ts, &keys);
        state.changes.known(ts, written);
        self.counts.publish(ts, count_changes);
        self.cache.publish(ts, documents, &keys);
        state.snapshot.push(ts);
        self.latest.store(ts.as_u64(), Ordering::Release);
        self.queue_invalidation(ts, &keys);
        tracing::debug!(
            target: ENGINE,
            commit_ts = ts.as_u64(),
            latest_ts = state.snapshot.latest_ts().as_u64(),
            write_keys = keys.len(),
            "commit published, snapshot advanced"
        );
        // Under the lock, so notes leave in commit order.
        if let Some(bus) = self.bus.get() {
            bus.publish(CommitNote { ts, prev_ts, keys });
        }
        self.cv.notify_all();
        drop(state);
        self.drain_invalidations();
        // Recorded after the in-order pop, so the watermark never covers a timestamp whose
        // predecessor is still pending. Everything at or below it is already persisted.
        self.record_published(ts);
        self.notify_advanced();
        let listeners = self
            .commit_listeners
            .lock()
            .expect("commit listeners")
            .clone();
        for listener in listeners {
            let _ = listener.send(ts);
        }
    }

    /// Queues a published commit for the live queries. The caller holds `state`, so the queue is
    /// in commit order. With no live query nothing is queued: one subscribed later checks its
    /// read set against the write log, which already holds this commit.
    fn queue_invalidation(&self, ts: Timestamp, keys: &[(IndexId, Vec<u8>)]) {
        if self.live_subscriptions.load(Ordering::SeqCst) == 0 || keys.is_empty() {
            return;
        }
        self.invalidations
            .lock()
            .expect("invalidations")
            .push_back((ts, keys.to_vec()));
    }

    /// Checks the queued commits against the live queries, in order, outside the committer
    /// lock. A thread that waits here finds its own commit done when it gets the lock: whoever
    /// holds it drains the whole queue.
    fn drain_invalidations(&self) {
        let mut subscriptions = self.subscriptions.lock().expect("subscriptions");
        loop {
            let next = self
                .invalidations
                .lock()
                .expect("invalidations")
                .pop_front();
            let Some((ts, keys)) = next else {
                break;
            };
            subscriptions.invalidate(&keys, ts);
        }
        self.live_subscriptions
            .store(subscriptions.len(), Ordering::SeqCst);
    }

    /// Writes the published watermark. Concurrent publishers share one write.
    fn record_published(&self, ts: Timestamp) {
        let started = Instant::now();
        self.watermark
            .target
            .fetch_max(ts.as_u64(), Ordering::SeqCst);
        if let Err(err) = self.watermark.flush(self.persistence.as_ref(), ts.as_u64()) {
            // The commit itself is durable; readers just have not been told. Without another
            // commit nothing would tell them, so keep trying.
            tracing::warn!(
                target: ENGINE,
                "could not record the published watermark {}: {err}",
                self.watermark.target.load(Ordering::SeqCst)
            );
            self.retry_published();
        }
        add_ns(&self.counters.watermark_ns, started);
    }

    /// Retries a failed watermark write in the background, backing off, until it is recorded.
    fn retry_published(&self) {
        if self.watermark.retrying.swap(true, Ordering::SeqCst) {
            return;
        }
        let watermark = self.watermark.clone();
        let persistence = self.persistence.clone();
        let spawned = std::thread::Builder::new()
            .name("refhir-watermark".into())
            .spawn(move || {
                let mut wait = Duration::from_millis(100);
                loop {
                    std::thread::sleep(wait);
                    // Only this thread holds it once the database is gone.
                    if Arc::strong_count(&watermark) == 1 {
                        return;
                    }
                    let target = watermark.target.load(Ordering::SeqCst);
                    match watermark.flush(persistence.as_ref(), target) {
                        Ok(()) => {
                            watermark.retrying.store(false, Ordering::SeqCst);
                            // A commit that failed to record just after this one succeeded saw
                            // `retrying` still set and left the retry to this thread.
                            if !watermark.failing.load(Ordering::SeqCst)
                                || watermark.retrying.swap(true, Ordering::SeqCst)
                            {
                                return;
                            }
                        }
                        Err(err) => {
                            tracing::warn!(
                                target: ENGINE,
                                "still cannot record the published watermark: {err}"
                            );
                            wait = (wait * 2).min(Duration::from_secs(2));
                        }
                    }
                }
            });
        if let Err(err) = spawned {
            tracing::error!(target: ENGINE, "could not start the watermark retry thread: {err}");
            self.watermark.retrying.store(false, Ordering::SeqCst);
        }
    }

    fn notify_advanced(&self) {
        let _guard = self.advanced.0.lock().expect("advanced");
        self.advanced.1.notify_all();
    }

    /// Reader side: move the snapshot up to the writer's published watermark, applying what
    /// each new commit wrote to the write log and to live-query subscriptions, in order.
    /// Returns the snapshot timestamp afterwards.
    pub fn refresh(&self) -> Result<Timestamp, PersistError> {
        let ts = self.refresh_inner()?;
        *self.refreshed_at.lock().expect("refreshed") = Some(Instant::now());
        Ok(ts)
    }

    fn refresh_inner(&self) -> Result<Timestamp, PersistError> {
        let _one_at_a_time = self.refresh_lock.lock().expect("refresh");
        let Some(target) = read_published(self.persistence.as_ref())? else {
            return Ok(self.latest_ts());
        };
        self.seen_published.store(target.as_u64(), Ordering::SeqCst);
        let from = self.latest_ts();
        if target <= from {
            return Ok(from);
        }
        let start = from
            .succ()
            .map_err(|_| PersistError::Definite("timestamp overflow".into()))?;
        let end = target
            .succ()
            .map_err(|_| PersistError::Definite("timestamp overflow".into()))?;
        self.counters.log_reads.fetch_add(1, Ordering::Relaxed);
        let rows = self.reader.load_index_writes(TimestampRange {
            start_inclusive: start,
            end_exclusive: end,
        })?;
        let mut by_ts: BTreeMap<Timestamp, Vec<(IndexId, Vec<u8>)>> = BTreeMap::new();
        for row in rows {
            by_ts
                .entry(row.ts)
                .or_default()
                .push((row.index_id, row.key));
        }
        let mut moved = false;
        for (ts, keys) in by_ts {
            moved |= self.apply_external_commit(ts, &keys);
        }
        // A timestamp with no index rows still moves the snapshot.
        moved |= self.apply_external_commit(target, &[]);
        if moved {
            self.counters.refreshes.fetch_add(1, Ordering::Relaxed);
        }
        Ok(self.latest_ts())
    }

    /// Reader side: apply one commit another process made. Appends what it wrote to the write
    /// log, moves the snapshot to `ts`, invalidates the live queries that read those keys, and
    /// wakes `on_commit` listeners and `wait_for_ts` callers, in the same way publishing a local
    /// commit does. `ts` must be newer than the snapshot, and commits must be applied in order;
    /// an older one is ignored. Returns whether the snapshot moved. A writer never takes commits
    /// from elsewhere, so on one this does nothing.
    pub fn apply_external_commit(&self, ts: Timestamp, keys: &[(IndexId, Vec<u8>)]) -> bool {
        if self.mode != Mode::Reader {
            return false;
        }
        {
            let mut state = self.state.lock().expect("committer");
            if ts <= state.snapshot.latest_ts() {
                return false;
            }
            self.log.write().expect("write log").append(ts, keys);
            state.changes.unknown(ts);
            state.snapshot.push(ts);
            self.latest.store(ts.as_u64(), Ordering::Release);
            self.queue_invalidation(ts, keys);
        }
        self.drain_invalidations();
        self.notify_advanced();
        let listeners = self
            .commit_listeners
            .lock()
            .expect("commit listeners")
            .clone();
        for listener in &listeners {
            let _ = listener.send(ts);
        }
        true
    }

    /// Reader side: keep `refresh`ing in the background until the database is dropped.
    pub fn start_refresher(self: &Arc<Self>, interval: Duration) {
        let weak: Weak<Database> = Arc::downgrade(self);
        // Held by the thread itself, so waiting does not keep the database alive.
        let persistence = self.persistence.clone();
        let spawned = std::thread::Builder::new()
            .name("refhir-refresh".into())
            .spawn(move || loop {
                // Wakes as soon as the writer announces a publish where the backend can say so,
                // and otherwise after `interval`.
                persistence.wait_for_publish(interval);
                let Some(db) = weak.upgrade() else {
                    return;
                };
                if let Err(err) = db.refresh() {
                    tracing::warn!(target: ENGINE, "refresh failed: {err}");
                }
            });
        if let Err(err) = spawned {
            tracing::error!(target: ENGINE, "could not start the refresh thread: {err}");
        }
    }

    /// Reader side: applies `note` if it is the commit after the last one applied, and says
    /// whether it did. A note that does not follow (a gap, a repeat, or one out of order) changes
    /// nothing: read the log instead with [`Database::refresh`].
    pub fn apply_note(&self, note: CommitNote) -> bool {
        if self.mode != Mode::Reader || note.ts <= note.prev_ts {
            return false;
        }
        let _one_at_a_time = self.refresh_lock.lock().expect("refresh");
        if note.prev_ts != self.latest_ts() {
            return false;
        }
        self.apply_external_commit(note.ts, &note.keys);
        // The writer notes only what its recorded watermark covers.
        self.seen_published
            .fetch_max(note.ts.as_u64(), Ordering::SeqCst);
        *self.refreshed_at.lock().expect("refreshed") = Some(Instant::now());
        true
    }

    /// Reader side: reads the writer's published watermark, without the log. Marks the reader in
    /// step if its snapshot has reached it.
    pub fn read_watermark(&self) -> Result<Timestamp, PersistError> {
        let Some(published) = read_published(self.persistence.as_ref())? else {
            return Ok(self.latest_ts());
        };
        self.seen_published
            .store(published.as_u64(), Ordering::SeqCst);
        if self.latest_ts() >= published {
            *self.refreshed_at.lock().expect("refreshed") = Some(Instant::now());
        }
        Ok(published)
    }

    /// Reader side: follows `source` in the background until the database is dropped, in place
    /// of [`Database::start_refresher`]. Applies each note that follows the last commit, and reads
    /// the log for any other note or wake-up. Every `interval` it reads the watermark: while
    /// notes stream, it reads the log only when the snapshot has not reached the watermark of the
    /// tick before (a note was lost), and otherwise on every tick.
    pub fn start_follower(self: &Arc<Self>, source: Arc<dyn CommitSource>, interval: Duration) {
        if self.mode != Mode::Reader || self.follow.set(source.clone()).is_err() {
            return;
        }
        let weak: Weak<Database> = Arc::downgrade(self);
        let spawned = std::thread::Builder::new()
            .name("refhir-follow".into())
            .spawn(move || {
                let mut next_tick = Instant::now() + interval;
                // The watermark of the last tick, while the snapshot had not reached it.
                let mut behind: Option<Timestamp> = None;
                loop {
                    let heard = source.next(next_tick.saturating_duration_since(Instant::now()));
                    let Some(db) = weak.upgrade() else {
                        return;
                    };
                    if let Err(err) = db.follow_step(
                        heard,
                        source.as_ref(),
                        &mut next_tick,
                        &mut behind,
                        interval,
                    ) {
                        tracing::warn!(target: ENGINE, "following the writer failed: {err}");
                    }
                }
            });
        if let Err(err) = spawned {
            tracing::error!(target: ENGINE, "could not start the follow thread: {err}");
        }
    }

    fn follow_step(
        &self,
        heard: Option<Heard>,
        source: &dyn CommitSource,
        next_tick: &mut Instant,
        behind: &mut Option<Timestamp>,
        interval: Duration,
    ) -> Result<(), PersistError> {
        let c = &self.follow_counters;
        match heard {
            Some(Heard::Note(note)) => {
                *c.last_note.lock().expect("last note") = Some(Instant::now());
                // Already read from the log, as after the catch-up that starts a stream.
                if note.ts <= self.latest_ts() {
                    c.notes_skipped.fetch_add(1, Ordering::Relaxed);
                } else if self.apply_note(note) {
                    c.notes_applied.fetch_add(1, Ordering::Relaxed);
                    self.counters.refreshes.fetch_add(1, Ordering::Relaxed);
                } else {
                    c.notes_refused.fetch_add(1, Ordering::Relaxed);
                    self.refresh()?;
                }
            }
            Some(Heard::Wake) => {
                self.refresh()?;
            }
            None => {}
        }
        if Instant::now() < *next_tick {
            return Ok(());
        }
        *next_tick = Instant::now() + interval;
        if !source.streaming() {
            *behind = None;
            c.timer_refreshes.fetch_add(1, Ordering::Relaxed);
            self.refresh()?;
            return Ok(());
        }
        let published = self.read_watermark()?;
        let latest = self.latest_ts();
        if behind.is_some_and(|seen| latest < seen) {
            c.timer_refreshes.fetch_add(1, Ordering::Relaxed);
            self.refresh()?;
        }
        *behind = (self.latest_ts() < published).then_some(published);
        Ok(())
    }

    /// Waits until the snapshot has reached `ts`. False if `timeout` passes first.
    pub fn wait_for_ts(&self, ts: Timestamp, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut guard = self.advanced.0.lock().expect("advanced");
        loop {
            if self.latest_ts() >= ts {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            // A short slice, so a refresh that lands between the check and the wait is
            // noticed without relying on the wakeup.
            let slice = (deadline - now).min(Duration::from_millis(20));
            guard = self
                .advanced
                .1
                .wait_timeout(guard, slice)
                .expect("advanced wait")
                .0;
        }
    }

    /// Wakes `listener` after a commit is durable and live queries have been invalidated.
    pub fn on_commit(&self, listener: UnboundedSender<Timestamp>) {
        self.commit_listeners
            .lock()
            .expect("commit listeners")
            .push(listener);
    }

    pub fn subscribe(
        &self,
        reads: ReadSet,
        ts: Timestamp,
        query_id: u64,
        tx: UnboundedSender<Invalidation>,
    ) -> Result<SubToken, SubscribeError> {
        let state = self.state.lock().expect("committer");
        if state.reads_are_stale(&self.log.read().expect("write log"), &reads, ts) {
            tracing::debug!(
                target: ENGINE,
                query_id,
                snapshot_ts = ts.as_u64(),
                latest_ts = state.snapshot.latest_ts().as_u64(),
                "subscribe rejected: read set stale"
            );
            return Err(SubscribeError::Stale);
        }
        let mut subscriptions = self.subscriptions.lock().expect("subscriptions");
        let token = subscriptions.insert(query_id, reads, ts, tx);
        self.live_subscriptions
            .store(subscriptions.len(), Ordering::SeqCst);
        Ok(token)
    }

    /// Whether a result that read `reads` at `ts` is still what a run now would read: no commit
    /// since `ts`, published or on its way, wrote what it read.
    pub fn is_current(&self, reads: &ReadSet, ts: Timestamp) -> bool {
        !self.state.lock().expect("committer").reads_are_stale(
            &self.log.read().expect("write log"),
            reads,
            ts,
        )
    }

    pub fn refresh_subscription(
        &self,
        token: SubToken,
        reads: ReadSet,
        ts: Timestamp,
    ) -> Result<(), SubscribeError> {
        let state = self.state.lock().expect("committer");
        let mut subscriptions = self.subscriptions.lock().expect("subscriptions");
        if !subscriptions.contains(token) {
            return Err(SubscribeError::Gone);
        }
        if state.reads_are_stale(&self.log.read().expect("write log"), &reads, ts) {
            tracing::debug!(
                target: ENGINE,
                sub_token = token.0,
                snapshot_ts = ts.as_u64(),
                latest_ts = state.snapshot.latest_ts().as_u64(),
                "subscription refresh rejected: read set stale"
            );
            return Err(SubscribeError::Stale);
        }
        if subscriptions.refresh(token, reads, ts) {
            Ok(())
        } else {
            Err(SubscribeError::Gone)
        }
    }

    pub fn unsubscribe(&self, token: SubToken) {
        let mut subscriptions = self.subscriptions.lock().expect("subscriptions");
        subscriptions.remove(token);
        self.live_subscriptions
            .store(subscriptions.len(), Ordering::SeqCst);
    }

    /// From now on, refuses (or takes again) every commit that writes a document. When this returns,
    /// no document is written by a commit that had begun: each was published, or is refused.
    /// Commits of index rows alone go on, as the server's own upkeep of the search indexes is not
    /// a write of anyone's records.
    pub fn refuse_writes(&self, refuse: bool) {
        let mut state = self.state.lock().expect("committer");
        self.writes_refused.store(refuse, Ordering::SeqCst);
        let Some(last) = state.pending.max_ts().filter(|_| refuse) else {
            return;
        };
        while state.pending.front_ts().is_some_and(|ts| ts <= last) {
            state = self.cv.wait(state).expect("committer wait");
        }
    }

    /// Whether commits that write a document are refused ([`Database::refuse_writes`]).
    pub fn writes_refused(&self) -> bool {
        self.writes_refused.load(Ordering::SeqCst)
    }

    /// Sets the work each commit does before it takes a timestamp. Only the first call counts.
    pub fn set_before_commit(&self, hook: Arc<dyn BeforeCommit>) {
        let _ = self.before_commit.set(hook);
    }

    /// Sets the limits of an API transaction. Only the first call counts.
    pub fn set_transaction_limits(&self, limits: TransactionLimits) {
        let _ = self.transaction_limits.set(limits);
    }

    /// The limits of an API transaction, if set.
    pub fn transaction_limits(&self) -> Option<TransactionLimits> {
        self.transaction_limits.get().copied()
    }

    /// Sets the limit on commits in progress. Only the first call counts.
    pub fn set_commit_limit(&self, limit: Arc<CommitLimit>) {
        let _ = self.commit_limit.set(limit);
    }

    /// The limit on commits in progress, if one is set.
    pub fn commit_limit(&self) -> Option<&Arc<CommitLimit>> {
        self.commit_limit.get()
    }

    /// Whether commits run work set with [`Database::set_before_commit`].
    pub fn has_before_commit(&self) -> bool {
        self.before_commit.get().is_some()
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn testing_fail_next_commits(&self, n: usize) {
        self.state.lock().expect("committer").occ_faults = n;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    use refhir_persistence::{
        ConflictStrategy, DocumentLogEntry, IndexScanRow, PersistError, Persistence,
        PersistenceGlobalKey, PersistenceIndexEntry, PersistenceReader, TimestampRange,
    };
    use refhir_sqlite::SqlitePersistence;
    use refhir_types::{exact_key, DocumentId, IndexId, Interval, Order, TabletId};
    use serde_json::json;

    mod commit_bus;

    fn memory_db() -> Database {
        Database::open(Arc::new(SqlitePersistence::open_in_memory().unwrap())).unwrap()
    }

    fn tablet() -> TabletId {
        TabletId::new("t")
    }

    fn by_id() -> IndexId {
        IndexId::new("t/by_id")
    }

    fn put_doc(tx: &mut Transaction, id: &str, body: &str, prev: Option<Timestamp>) {
        let key = (by_id(), exact_key(id));
        tx.stage_put(Put {
            tablet: tablet(),
            id: id.into(),
            json: json!({"id": id, "body": body}),
            new_keys: vec![key.clone()],
            old_keys: if prev.is_some() { vec![key] } else { vec![] },
            prev_ts: prev,
        })
        .unwrap();
    }

    /// A document staged without its search keys would be missing from every search, without a sign.
    #[test]
    fn a_document_without_its_search_keys_is_neither_searched_nor_committed() {
        let db = memory_db();
        let unindexed = || {
            let mut tx = db.begin();
            tx.stage_unindexed(Put {
                tablet: tablet(),
                id: "a".into(),
                json: json!({"id": "a"}),
                new_keys: vec![],
                old_keys: vec![],
                prev_ts: None,
            })
            .unwrap();
            tx
        };
        let mut tx = unindexed();
        assert!(tx.index_range(&by_id(), Interval::all()).is_err());
        assert!(tx.index_range_entries(&by_id(), Interval::all()).is_err());
        assert!(tx.index_ranges_text(&by_id(), &[Interval::all()]).is_err());
        assert!(matches!(db.commit(tx), Err(CommitError::Persist(_))));
        assert!(db.begin().get(&tablet(), "a", &by_id()).unwrap().is_none());

        let mut tx = unindexed();
        put_doc(&mut tx, "a", "x", None);
        assert_eq!(tx.index_range(&by_id(), Interval::all()).unwrap().len(), 1);
        db.commit(tx).unwrap();
        let mut tx = db.begin();
        assert_eq!(tx.index_range(&by_id(), Interval::all()).unwrap().len(), 1);
    }

    /// `begin` while commits run: `cargo test -p refhir-database --release -- --ignored
    /// --nocapture begin_cost`.
    #[test]
    #[ignore]
    fn begin_cost() {
        let db = Arc::new(memory_db());
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let writer = {
            let (db, stop) = (db.clone(), stop.clone());
            std::thread::spawn(move || {
                let mut n = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    let mut tx = db.begin();
                    put_doc(&mut tx, &format!("w{n}"), "x", None);
                    db.commit(tx).unwrap();
                    n += 1;
                }
                n
            })
        };
        let (threads, each) = (8, 500_000u32);
        let started = std::time::Instant::now();
        let readers: Vec<_> = (0..threads)
            .map(|_| {
                let db = db.clone();
                std::thread::spawn(move || {
                    for _ in 0..each {
                        std::hint::black_box(db.begin());
                    }
                })
            })
            .collect();
        for reader in readers {
            reader.join().unwrap();
        }
        let elapsed = started.elapsed();
        stop.store(true, Ordering::Relaxed);
        let commits = writer.join().unwrap();
        eprintln!(
            "begin: {:?} each across {threads} threads, {commits} commits meanwhile",
            elapsed / each
        );
    }

    /// Updates that move 20 index keys each, in memory: `cargo test -p refhir-database --release
    /// -- --ignored --nocapture commit_cost_in_memory`.
    #[test]
    #[ignore]
    fn commit_cost_in_memory() {
        let db = memory_db();
        let keys = |round: u32| -> Vec<(IndexId, Vec<u8>)> {
            (0..20)
                .map(|i| {
                    (
                        IndexId::new(format!("t/i{i}")),
                        format!("{round}-{i}").into_bytes(),
                    )
                })
                .collect()
        };
        let mut prev: Option<Timestamp> = None;
        let rounds = 5_000u32;
        let started = std::time::Instant::now();
        for round in 0..rounds {
            let mut tx = db.begin();
            tx.stage_put(Put {
                tablet: tablet(),
                id: "one".into(),
                json: json!({"id": "one", "round": round}),
                new_keys: keys(round),
                old_keys: if round == 0 {
                    Vec::new()
                } else {
                    keys(round - 1)
                },
                prev_ts: prev,
            })
            .unwrap();
            prev = Some(db.commit(tx).unwrap());
        }
        eprintln!("commit in memory: {:?} each", started.elapsed() / rounds);
    }

    /// One commit after another on a file: `cargo test -p refhir-database --release -- --ignored
    /// --nocapture commit_cost_on_a_file`.
    #[test]
    #[ignore]
    fn commit_cost_on_a_file() {
        let path = temp_path("commit-cost");
        let db = Database::open(Arc::new(SqlitePersistence::open(&path).unwrap())).unwrap();
        let commits = 2_000u32;
        let started = std::time::Instant::now();
        for n in 0..commits {
            let mut tx = db.begin();
            put_doc(&mut tx, &format!("c{n}"), "x", None);
            db.commit(tx).unwrap();
        }
        eprintln!("commit on a file: {:?} each", started.elapsed() / commits);
        drop(db);
        for suffix in ["", "-wal", "-shm", ".lock"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    #[test]
    fn a_commit_writes_its_index_rows_in_key_order() {
        let db = memory_db();
        let mut tx = db.begin();
        let code = IndexId::new("t/code");
        for id in ["m", "c", "x", "a"] {
            tx.stage_put(Put {
                tablet: tablet(),
                id: id.into(),
                json: json!({"id": id}),
                new_keys: vec![
                    (code.clone(), format!("{id}-code").into_bytes()),
                    (by_id(), exact_key(id)),
                ],
                old_keys: Vec::new(),
                prev_ts: None,
            })
            .unwrap();
        }
        let ts = Timestamp::from_u64(7).unwrap();
        let drafts = tx.index_drafts();
        let (documents, indexes) = tx.log_entries(ts, drafts);
        let keys: Vec<_> = indexes
            .iter()
            .map(|row| (row.index_id.clone(), row.key.clone()))
            .collect();
        let mut sorted = keys.clone();
        sorted.sort();
        assert_eq!(keys, sorted);
        assert_eq!(keys.len(), 8);
        let ids: Vec<_> = documents.iter().map(|row| row.id.id.clone()).collect();
        assert_eq!(
            ids,
            [b"a".to_vec(), b"c".to_vec(), b"m".to_vec(), b"x".to_vec()]
        );
    }

    #[test]
    fn a_commit_counts_what_it_read_and_wrote() {
        let db = memory_db();
        let mut tx = db.begin();
        put_doc(&mut tx, "a", "a1", None);
        db.commit(tx).unwrap();
        let before = work::snapshot();
        let mut tx = db.begin();
        assert!(tx.get(&tablet(), "b", &by_id()).unwrap().is_none());
        put_doc(&mut tx, "b", "b1", None);
        put_doc(&mut tx, "c", "c1", None);
        db.commit(tx).unwrap();
        let done = work::snapshot() - before;
        assert_eq!(done.documents_read, 0);
        assert_eq!(done.documents_written, 2);
        assert_eq!(done.index_rows_written, 2);
        // The `get` of b and the key of b merge into one. The key of c is the other.
        assert_eq!(done.read_intervals, 2);
        // The read of b, the write, and the watermark.
        assert_eq!(done.calls, 3);
    }

    #[test]
    fn a_transaction_at_an_older_commit_reads_what_it_left_and_still_conflicts() {
        let db = memory_db();
        let mut commits = vec![db.latest_ts()];
        let mut write = |id: &str, body: Option<&str>, prev: Option<Timestamp>| {
            let mut tx = db.begin();
            match (body, prev) {
                (Some(body), prev) => put_doc(&mut tx, id, body, prev),
                (None, prev) => tx
                    .stage_delete(Delete {
                        tablet: tablet(),
                        id: id.into(),
                        old_keys: vec![(by_id(), exact_key(id))],
                        prev_ts: prev.unwrap(),
                    })
                    .unwrap(),
            }
            let ts = db.commit(tx).unwrap();
            commits.push(ts);
            ts
        };
        let a1 = write("a", Some("a1"), None);
        let b2 = write("b", Some("b2"), None);
        let a3 = write("a", Some("a3"), Some(a1));
        write("b", None, Some(b2));
        write("a", Some("a5"), Some(a3));
        let expected: [&[&str]; 6] = [&[], &["a1"], &["a1", "b2"], &["a3", "b2"], &["a3"], &["a5"]];
        for (ts, expected) in commits.iter().zip(expected) {
            let mut tx = db.begin_at(*ts);
            assert_eq!(tx.begin_timestamp(), *ts);
            let rows = tx.index_range(&by_id(), Interval::all()).unwrap();
            let bodies: Vec<_> = rows.iter().map(|row| row.json["body"].clone()).collect();
            assert_eq!(bodies, expected, "the index at {ts:?}");
            let read: Vec<_> = ["a", "b"]
                .iter()
                .filter_map(|id| tx.get(&tablet(), id, &by_id()).unwrap())
                .map(|stored| stored.json["body"].clone())
                .collect();
            assert_eq!(read, expected, "by id at {ts:?}");
        }

        // One that has not been published is read as the newest that has.
        let ahead = Timestamp::from_u64(db.latest_ts().as_u64() + 5).unwrap();
        assert_eq!(db.begin_at(ahead).begin_timestamp(), db.latest_ts());

        // It is held to the conflict check like any other: `a` has changed since.
        let mut late = db.begin_at(a3);
        assert!(late.get(&tablet(), "a", &by_id()).unwrap().is_some());
        put_doc(&mut late, "c", "from an old read", None);
        assert!(db.commit(late).unwrap_err().is_occ());
    }

    /// Reading several ranges of an index at once gives each range what reading it alone does,
    /// the transaction's own staged writes included, and records every one as read.
    #[test]
    fn several_ranges_read_at_once_are_each_what_the_range_alone_is() {
        let by_name = IndexId::new("t/by_name");
        let put_named = |tx: &mut Transaction, id: &str, name: &str, prev: Option<Timestamp>| {
            let key = (by_name.clone(), format!("{name}|{id}").into_bytes());
            tx.stage_put(Put {
                tablet: tablet(),
                id: id.into(),
                json: json!({"id": id, "name": name}),
                new_keys: vec![key.clone()],
                old_keys: if prev.is_some() { vec![key] } else { vec![] },
                prev_ts: prev,
            })
            .unwrap();
        };
        let db = memory_db();
        let mut seed = db.begin();
        for (id, name) in [("d1", "ann"), ("d2", "bea"), ("d3", "cy"), ("d4", "dee")] {
            put_named(&mut seed, id, name, None);
        }
        db.commit(seed).unwrap();

        let ranges = [
            Interval::prefix(b"d".to_vec()),
            Interval::prefix(b"a".to_vec()),
            // Overlaps both of the others' neighbours, and holds a row of two intervals.
            Interval {
                start: b"b".to_vec(),
                end: Some(b"dee|d4\x01".to_vec()),
            },
            Interval::prefix(b"nobody".to_vec()),
        ];
        let ids = |lists: &[Vec<ScannedText>]| -> Vec<Vec<String>> {
            lists
                .iter()
                .map(|list| {
                    list.iter()
                        .map(|row| row.id.id_str().unwrap().to_string())
                        .collect()
                })
                .collect()
        };
        // First in transactions that have written nothing, then in ones that have staged documents
        // into two of the ranges. Each range alone is read in one transaction, and all at once in
        // another.
        let open = |staged: bool| {
            let mut tx = db.begin();
            if staged {
                put_named(&mut tx, "d5", "ann2", None);
                put_named(&mut tx, "d6", "dora", None);
            }
            tx
        };
        for staged in [false, true] {
            let mut alone = open(staged);
            let each: Vec<Vec<ScannedText>> = ranges
                .iter()
                .map(|range| alone.index_range_text(&by_name, range.clone()).unwrap())
                .collect();
            let mut at_once = open(staged);
            let together = at_once.index_ranges_text(&by_name, &ranges).unwrap();
            let keys = |lists: &[Vec<ScannedText>]| -> Vec<Vec<Vec<u8>>> {
                lists
                    .iter()
                    .map(|list| list.iter().map(|row| row.key.clone()).collect())
                    .collect()
            };
            assert_eq!(ids(&together), ids(&each), "staged {staged}");
            assert_eq!(keys(&together), keys(&each), "staged {staged}");
            // The same reads are recorded: a write into any of the ranges wakes a subscriber.
            assert_eq!(at_once.read_set(), alone.read_set());
            let found = ids(&together);
            assert!(found[3].is_empty());
            assert!(found[2].len() >= 2);
            // The staged documents are in the ranges that hold their keys, and in no other.
            assert_eq!(found[0].contains(&"d6".to_string()), staged);
            assert_eq!(found[1].contains(&"d5".to_string()), staged);
            assert!(!found[3].contains(&"d6".to_string()));
        }
        // A transaction that reads none reads nothing.
        let mut tx = db.begin();
        assert!(tx.index_ranges_text(&by_name, &[]).unwrap().is_empty());
        assert_eq!(*tx.read_set(), ReadSet::default());
    }

    #[test]
    fn readonly_commit_does_not_publish() {
        let db = memory_db();
        let mut tx = db.begin();
        assert!(tx.get(&tablet(), "a", &by_id()).unwrap().is_none());
        let begin = tx.begin_timestamp();
        assert_eq!(db.commit(tx).unwrap(), begin);
        assert_eq!(db.latest_ts(), Timestamp::ZERO);
    }

    #[test]
    fn commit_is_visible_only_at_the_new_timestamp() {
        let db = memory_db();
        let mut tx = db.begin();
        put_doc(&mut tx, "a", "one", None);
        let ts = db.commit(tx).unwrap();
        assert_eq!(ts.as_u64(), 1);
        assert_eq!(db.latest_ts(), ts);
        let rows_before = db
            .reader()
            .index_scan(&by_id(), Timestamp::ZERO, &Interval::all(), Order::Asc)
            .unwrap();
        assert!(rows_before.is_empty());
        let rows_after = db
            .reader()
            .index_scan(&by_id(), ts, &Interval::all(), Order::Asc)
            .unwrap();
        assert_eq!(rows_after.len(), 1);
        let mut snapshot = db.begin();
        let stored = snapshot.get(&tablet(), "a", &by_id()).unwrap().unwrap();
        assert_eq!(stored.ts, Some(ts));
        assert_eq!(stored.json["body"], "one");
    }

    #[test]
    fn overlapping_read_sets_abort_the_second_writer() {
        let db = memory_db();
        let mut seed = db.begin();
        put_doc(&mut seed, "a", "v1", None);
        db.commit(seed).unwrap();

        let mut first = db.begin();
        let current = first.get(&tablet(), "a", &by_id()).unwrap().unwrap();
        put_doc(&mut first, "a", "from-first", current.ts);

        let mut second = db.begin();
        let current = second.get(&tablet(), "a", &by_id()).unwrap().unwrap();
        put_doc(&mut second, "a", "from-second", current.ts);

        db.commit(first).unwrap();
        let err = db.commit(second).unwrap_err();
        assert!(err.is_occ(), "{err}");
    }

    #[test]
    fn disjoint_writes_both_commit() {
        let db = memory_db();
        let mut first = db.begin();
        put_doc(&mut first, "a", "a", None);
        let mut second = db.begin();
        put_doc(&mut second, "b", "b", None);
        db.commit(first).unwrap();
        db.commit(second).unwrap();
        let mut tx = db.begin();
        assert!(tx.get(&tablet(), "a", &by_id()).unwrap().is_some());
        assert!(tx.get(&tablet(), "b", &by_id()).unwrap().is_some());
    }

    #[test]
    fn pending_write_conflicts_before_publish() {
        let entered = Arc::new(Gate::new());
        let release = Arc::new(Gate::new());
        let _release_on_drop = SignalOnDrop(release.clone());
        let persistence = Arc::new(GatedPersistence {
            inner: SqlitePersistence::open_in_memory().unwrap(),
            writes: AtomicUsize::new(0),
            block_from: 1,
            block_until: usize::MAX,
            entered: entered.clone(),
            release,
            fail_published: AtomicUsize::new(0),
            fail_id: None,
        });
        let db = Arc::new(Database::open(persistence).unwrap());
        let mut seed = db.begin();
        put_doc(&mut seed, "a", "v1", None);
        db.commit(seed).unwrap();

        let mut blocked = db.begin();
        let current = blocked.get(&tablet(), "a", &by_id()).unwrap().unwrap();
        put_doc(&mut blocked, "a", "blocked", current.ts);
        let db_thread = db.clone();
        let handle = std::thread::spawn(move || db_thread.commit(blocked));
        assert!(
            entered.wait_timeout(Duration::from_secs(5)),
            "commit did not reach persistence"
        );

        let mut other = db.begin();
        let current = other.get(&tablet(), "a", &by_id()).unwrap().unwrap();
        put_doc(&mut other, "a", "other", current.ts);
        let err = db.commit(other).unwrap_err();
        assert!(err.is_occ(), "{err}");
        assert_eq!(db.latest_ts().as_u64(), 1);

        _release_on_drop.0.signal();
        let committed = handle.join().expect("thread").expect("commit");
        assert_eq!(committed.as_u64(), 2);
        assert_eq!(db.latest_ts(), committed);
    }

    #[test]
    fn live_queries_are_checked_outside_the_committer_lock() {
        let db = Arc::new(memory_db());
        let mut query = db.begin();
        assert!(query.get(&tablet(), "a", &by_id()).unwrap().is_none());
        assert!(query.get(&tablet(), "b", &by_id()).unwrap().is_none());
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        db.subscribe(query.read_set().clone(), query.begin_timestamp(), 9, sender)
            .unwrap();
        let held = db.subscriptions.lock().unwrap();
        let committer = {
            let db = db.clone();
            std::thread::spawn(move || {
                let mut tx = db.begin();
                put_doc(&mut tx, "a", "a1", None);
                put_doc(&mut tx, "b", "b1", None);
                db.commit(tx).unwrap()
            })
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        while db.latest_ts() == Timestamp::ZERO {
            assert!(
                Instant::now() < deadline,
                "the commit waited for the live queries"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        // Published, and the committer lock is free while the live queries wait.
        assert!(db.state.try_lock().is_ok());
        drop(held);
        let ts = committer.join().unwrap();
        // One commit of two keys the query read is one invalidation.
        assert_eq!(receiver.try_recv().unwrap().write_ts, ts);
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn a_commit_above_the_limit_is_refused_at_once() {
        let db = memory_db();
        let limit = Arc::new(CommitLimit::new(1));
        db.set_commit_limit(limit.clone());
        let held = limit.enter().unwrap();
        let mut tx = db.begin();
        put_doc(&mut tx, "a", "one", None);
        match db.commit(tx) {
            Err(CommitError::Unavailable(message)) => assert_eq!(message, COMMITS_FULL),
            other => panic!("{other:?}"),
        }
        assert_eq!(db.latest_ts(), Timestamp::ZERO);
        drop(held);
        let mut tx = db.begin();
        put_doc(&mut tx, "a", "one", None);
        db.commit(tx).unwrap();
        assert_eq!(limit.in_progress(), 0);
        // A read-only transaction takes no place.
        let _held = limit.enter().unwrap();
        db.commit(db.begin()).unwrap();
    }

    fn gated(
        block_from: usize,
        fail_id: Option<&'static [u8]>,
    ) -> (Arc<GatedPersistence>, Arc<Gate>, Arc<Gate>) {
        let (entered, release) = (Arc::new(Gate::new()), Arc::new(Gate::new()));
        let persistence = Arc::new(GatedPersistence {
            inner: SqlitePersistence::open_in_memory().unwrap(),
            writes: AtomicUsize::new(0),
            block_from,
            block_until: block_from + 1,
            entered: entered.clone(),
            release: release.clone(),
            fail_published: AtomicUsize::new(0),
            fail_id,
        });
        (persistence, entered, release)
    }

    /// Starts a commit of `id` on its own thread.
    fn commit_on_thread(
        db: &Arc<Database>,
        id: &'static str,
    ) -> std::thread::JoinHandle<Result<Timestamp, CommitError>> {
        let db = db.clone();
        std::thread::spawn(move || {
            let mut tx = db.begin();
            put_doc(&mut tx, id, "x", None);
            db.commit(tx)
        })
    }

    fn wait_for_queue(db: &Database, len: usize) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while db.batcher.queued() < len {
            assert!(Instant::now() < deadline, "commits did not queue");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn commits_that_wait_are_written_as_one_group_and_published_in_order() {
        let (persistence, entered, release) = gated(0, None);
        let db = Arc::new(Database::open(persistence).unwrap());
        let first = commit_on_thread(&db, "a");
        assert!(entered.wait_timeout(Duration::from_secs(5)));
        let rest: Vec<_> = ["b", "c", "d", "e", "f"]
            .into_iter()
            .map(|id| commit_on_thread(&db, id))
            .collect();
        wait_for_queue(&db, 5);
        release.signal();
        let mut stamps = vec![first.join().unwrap().unwrap()];
        for handle in rest {
            stamps.push(handle.join().unwrap().unwrap());
        }
        stamps.sort();
        assert_eq!(stamps.last().copied(), Some(db.latest_ts()));
        assert_eq!(db.latest_ts().as_u64(), 6);
        let stats = db.stats();
        assert_eq!((stats.group_writes, stats.group_commits), (2, 6));
        let mut tx = db.begin();
        for id in ["a", "b", "c", "d", "e", "f"] {
            assert!(tx.get(&tablet(), id, &by_id()).unwrap().is_some(), "{id}");
        }
    }

    #[test]
    fn a_group_that_fails_writes_each_commit_alone() {
        let (persistence, entered, release) = gated(0, Some(b"bad"));
        let db = Arc::new(Database::open(persistence).unwrap());
        let first = commit_on_thread(&db, "a");
        assert!(entered.wait_timeout(Duration::from_secs(5)));
        let good = commit_on_thread(&db, "b");
        let bad = commit_on_thread(&db, "bad");
        let other = commit_on_thread(&db, "c");
        wait_for_queue(&db, 3);
        release.signal();
        first.join().unwrap().unwrap();
        good.join().unwrap().unwrap();
        other.join().unwrap().unwrap();
        assert!(matches!(bad.join().unwrap(), Err(CommitError::Persist(_))));
        let mut tx = db.begin();
        assert!(tx.get(&tablet(), "bad", &by_id()).unwrap().is_none());
        for id in ["a", "b", "c"] {
            assert!(tx.get(&tablet(), id, &by_id()).unwrap().is_some(), "{id}");
        }
        // The published timestamps have no gap the failed commit left.
        let latest = db.latest_ts();
        let mut tx = db.begin();
        put_doc(&mut tx, "d", "x", None);
        assert!(db.commit(tx).unwrap() > latest);
    }

    #[test]
    fn under_the_lock_only_the_commits_after_the_precheck_are_checked() {
        let index = by_id();
        let key = exact_key("a");
        let ts = |n| Timestamp::from_u64(n).unwrap();
        let mut log = write_log::WriteLog::new(ts(0));
        log.append(ts(1), &[(index.clone(), key.clone())]);
        let mut committer = Committer::new(ts(1));
        let mut reads = ReadSet::default();
        reads.record(index.clone(), Interval::point(key.clone()));
        // The commit at 1 was checked before the lock: it is not checked again.
        assert!(committer
            .validate_commit(&log, &reads, ts(0), ts(1), &[])
            .is_ok());
        committer.pending.pop_front();
        committer.snapshot.push(ts(2));
        log.append(ts(2), &[(index.clone(), key.clone())]);
        // The commit at 2 came after the precheck: it is.
        let conflict = committer
            .validate_commit(&log, &reads, ts(0), ts(1), &[])
            .unwrap_err();
        assert!(conflict.is_occ());
    }

    #[test]
    fn a_conflict_published_before_the_commit_is_found_before_the_lock() {
        let db = memory_db();
        let mut stale = db.begin();
        assert!(stale.get(&tablet(), "a", &by_id()).unwrap().is_none());
        put_doc(&mut stale, "b", "b1", None);
        let mut first = db.begin();
        put_doc(&mut first, "a", "a1", None);
        db.commit(first).unwrap();
        let before = work::snapshot();
        assert!(db.commit(stale).unwrap_err().is_occ());
        let spent = work::snapshot() - before;
        assert_eq!(spent.check_ns, 0, "it never reached the committer lock");
        assert_eq!(db.stats().occ_conflicts, 1);
    }

    #[test]
    fn a_transaction_past_a_limit_fails_and_says_which() {
        let db = memory_db();
        let mut tx = db.begin();
        for id in ["a", "b", "c"] {
            put_doc(&mut tx, id, "x", None);
        }
        db.commit(tx).unwrap();
        let limits = TransactionLimits {
            max_rows_read: 2,
            ..TransactionLimits::default()
        };
        let mut tx = db.begin();
        tx.set_limits(limits);
        assert!(tx.index_range(&by_id(), Interval::all()).is_err());
        assert!(tx.limit_breach().unwrap().contains("rows"));
        // Every read after it fails too.
        assert!(tx.get(&tablet(), "a", &by_id()).is_err());

        let mut tx = db.begin();
        tx.set_limits(TransactionLimits {
            max_writes: 2,
            ..TransactionLimits::default()
        });
        put_doc(&mut tx, "d", "x", None);
        put_doc(&mut tx, "e", "x", None);
        // A second write of the same resource is not a new one.
        put_doc(&mut tx, "e", "y", None);
        assert!(tx.limit_breach().is_none());
        let staged = tx.stage_put(Put {
            tablet: tablet(),
            id: "f".into(),
            json: json!({"id": "f"}),
            new_keys: vec![(by_id(), exact_key("f"))],
            old_keys: vec![],
            prev_ts: None,
        });
        assert!(staged.is_err());
        assert!(tx.limit_breach().unwrap().contains("writes more than 2"));

        let mut tx = db.begin();
        tx.set_limits(TransactionLimits {
            max_read_ranges: 2,
            ..TransactionLimits::default()
        });
        for _ in 0..3 {
            tx.get(&tablet(), "a", &by_id()).unwrap();
        }
        tx.get(&tablet(), "b", &by_id()).unwrap();
        assert!(tx.limit_breach().is_none(), "the same range counts once");
        assert!(tx.get(&tablet(), "c", &by_id()).is_err());
        assert!(tx.limit_breach().unwrap().contains("index ranges"));
    }

    #[test]
    fn table_counts_follow_creates_and_deletes_and_match_storage() {
        let db = memory_db();
        let mut tx = db.begin();
        for id in ["a", "b", "c"] {
            put_doc(&mut tx, id, "x", None);
        }
        db.commit(tx).unwrap();
        // The first count is read from storage.
        let mut tx = db.begin();
        assert_eq!(tx.known_table_count(&tablet()), None);
        assert_eq!(tx.table_count(&tablet(), &by_id()).unwrap(), Some(3));
        let at_three = tx;
        // An update leaves it, a create adds one, a delete takes one.
        let mut tx = db.begin();
        let a = tx.get(&tablet(), "a", &by_id()).unwrap().unwrap();
        put_doc(&mut tx, "a", "y", a.ts);
        put_doc(&mut tx, "d", "x", None);
        put_doc(&mut tx, "e", "x", None);
        let b = tx.get(&tablet(), "b", &by_id()).unwrap().unwrap();
        tx.stage_delete(Delete {
            tablet: tablet(),
            id: "b".into(),
            old_keys: vec![(by_id(), exact_key("b"))],
            prev_ts: b.ts.unwrap(),
        })
        .unwrap();
        db.commit(tx).unwrap();
        let mut tx = db.begin();
        assert_eq!(tx.known_table_count(&tablet()), Some(4));
        assert_eq!(tx.table_count(&tablet(), &by_id()).unwrap(), Some(4));
        let in_storage = tx.index_range(&by_id(), Interval::all()).unwrap().len();
        assert_eq!(in_storage, 4);
        // An older snapshot still has its own count.
        assert_eq!(at_three.known_table_count(&tablet()), Some(3));
        // A transaction that wrote to the tablet gets none.
        let mut tx = db.begin();
        put_doc(&mut tx, "f", "x", None);
        assert_eq!(tx.table_count(&tablet(), &by_id()).unwrap(), None);
    }

    #[test]
    fn the_cache_answers_repeated_reads_and_a_commit_takes_out_what_it_wrote() {
        let db = memory_db();
        let mut tx = db.begin();
        put_doc(&mut tx, "a", "one", None);
        db.commit(tx).unwrap();
        let calls = || work::snapshot().calls;
        // The first read fills the cache, the second is answered from it.
        let mut tx = db.begin();
        let first = tx.get(&tablet(), "a", &by_id()).unwrap().unwrap();
        let at_one = db.begin();
        let before = calls();
        let mut tx = db.begin();
        assert_eq!(
            tx.get(&tablet(), "a", &by_id()).unwrap().unwrap().json,
            first.json
        );
        assert_eq!(calls(), before, "no call to storage");
        let rows = tx.index_range(&by_id(), Interval::all()).unwrap();
        assert_eq!(rows.len(), 1);
        let before = calls();
        let mut again = db.begin();
        assert_eq!(
            again.index_range(&by_id(), Interval::all()).unwrap().len(),
            1
        );
        assert_eq!(calls(), before, "the range came from the cache");
        // A commit to the document and the range takes both out.
        let mut tx = db.begin();
        put_doc(&mut tx, "a", "two", first.ts);
        put_doc(&mut tx, "b", "one", None);
        db.commit(tx).unwrap();
        let mut tx = db.begin();
        assert_eq!(
            tx.get(&tablet(), "a", &by_id()).unwrap().unwrap().json["body"],
            "two"
        );
        assert_eq!(tx.index_range(&by_id(), Interval::all()).unwrap().len(), 2);
        // An older snapshot still reads what it saw, never the newer state.
        let mut old = at_one;
        assert_eq!(
            old.get(&tablet(), "a", &by_id()).unwrap().unwrap().json["body"],
            "one"
        );
        assert_eq!(old.index_range(&by_id(), Interval::all()).unwrap().len(), 1);
        assert!(db.stats().cache_hits >= 2);
    }

    #[test]
    fn the_first_count_of_a_tablet_is_not_charged_to_the_limits() {
        let db = memory_db();
        let mut tx = db.begin();
        for id in ["a", "b", "c"] {
            put_doc(&mut tx, id, "x", None);
        }
        db.commit(tx).unwrap();
        let limits = TransactionLimits {
            max_rows_read: 2,
            ..TransactionLimits::default()
        };
        let mut tx = db.begin();
        tx.set_limits(limits);
        assert_eq!(tx.table_count(&tablet(), &by_id()).unwrap(), Some(3));
        assert!(tx.limit_breach().is_none());
        let mut tx = db.begin();
        tx.set_limits(limits);
        assert_eq!(tx.known_table_count(&tablet()), Some(3));
        // Past a limit, the count that reads storage fails as every read does.
        let db = memory_db();
        let mut tx = db.begin();
        for id in ["a", "b", "c"] {
            put_doc(&mut tx, id, "x", None);
        }
        db.commit(tx).unwrap();
        let mut tx = db.begin();
        tx.set_limits(limits);
        assert!(tx.index_range(&by_id(), Interval::all()).is_err());
        assert!(tx.table_count(&tablet(), &by_id()).is_err());
    }

    #[test]
    fn uncertain_persist_does_not_publish() {
        let persistence = Arc::new(UncertainPersistence {
            inner: SqlitePersistence::open_in_memory().unwrap(),
        });
        let db = Database::open(persistence.clone()).unwrap();
        let mut tx = db.begin();
        put_doc(&mut tx, "a", "nope", None);
        set_uncertain_hook(Some(|message| panic!("uncertain:{message}")));
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| db.commit(tx)));
        set_uncertain_hook(None);
        assert!(result.is_err());
        assert_eq!(db.latest_ts(), Timestamp::ZERO);
        assert!(persistence
            .latest_document(
                &DocumentId::new(tablet(), b"a".as_slice()),
                Timestamp::from_u64(10).unwrap(),
            )
            .unwrap()
            .is_none());
    }

    #[test]
    fn subscription_fires_when_write_overlaps() {
        let db = memory_db();
        let mut seed = db.begin();
        put_doc(&mut seed, "a", "v1", None);
        db.commit(seed).unwrap();

        let mut tx = db.begin();
        tx.get(&tablet(), "a", &by_id()).unwrap().unwrap();
        let reads = tx.read_set().clone();
        let ts = tx.begin_timestamp();
        db.commit(tx).unwrap();

        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        db.subscribe(reads, ts, 7, sender).unwrap();

        let mut quiet = db.begin();
        put_doc(&mut quiet, "b", "other", None);
        db.commit(quiet).unwrap();
        assert!(receiver.try_recv().is_err());

        let mut update = db.begin();
        let current = update.get(&tablet(), "a", &by_id()).unwrap().unwrap();
        put_doc(&mut update, "a", "v2", current.ts);
        db.commit(update).unwrap();
        let event = receiver.try_recv().expect("invalidation");
        assert_eq!(event.query_id, 7);
    }

    fn published(db: &Database) -> Option<u64> {
        db.reader()
            .get_persistence_global(PersistenceGlobalKey::PublishedTimestamp)
            .unwrap()
            .and_then(|value| value.as_u64())
    }

    fn temp_path(tag: &str) -> std::path::PathBuf {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        std::env::temp_dir().join(format!(
            "refhir-db-{tag}-{}-{}.sqlite",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ))
    }

    fn remove_db(path: &std::path::Path) {
        for suffix in ["", "-wal", "-shm", ".lock"] {
            let mut name = path.as_os_str().to_owned();
            name.push(suffix);
            let _ = std::fs::remove_file(name);
        }
    }

    #[test]
    fn the_watermark_never_covers_a_timestamp_with_a_pending_predecessor() {
        let entered = Arc::new(Gate::new());
        let release = Arc::new(Gate::new());
        let _release_on_drop = SignalOnDrop(release.clone());
        // Write 0 is the seed. Write 1 stalls in persistence while write 2 goes through.
        let persistence = Arc::new(GatedPersistence {
            inner: SqlitePersistence::open_in_memory().unwrap(),
            writes: AtomicUsize::new(0),
            block_from: 1,
            block_until: 2,
            entered: entered.clone(),
            release,
            fail_published: AtomicUsize::new(0),
            fail_id: None,
        });
        let db = Arc::new(Database::open(persistence).unwrap());
        assert_eq!(
            published(&db),
            Some(0),
            "a new database starts published at 0"
        );
        let mut seed = db.begin();
        put_doc(&mut seed, "seed", "s", None);
        let seeded = db.commit(seed).unwrap();
        assert_eq!(published(&db), Some(seeded.as_u64()));

        // Takes the next timestamp, then stalls.
        let mut slow = db.begin();
        put_doc(&mut slow, "slow", "s", None);
        let slow_db = db.clone();
        let slow_handle = std::thread::spawn(move || slow_db.commit(slow));
        assert!(entered.wait_timeout(Duration::from_secs(5)));

        // A later commit persists, but cannot publish ahead of the one still pending.
        let mut quick = db.begin();
        put_doc(&mut quick, "quick", "q", None);
        let quick_db = db.clone();
        let quick_handle = std::thread::spawn(move || quick_db.commit(quick));
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(
            published(&db),
            Some(seeded.as_u64()),
            "the watermark must stay behind the pending commit"
        );
        assert_eq!(db.latest_ts(), seeded);

        _release_on_drop.0.signal();
        let slow_ts = slow_handle.join().unwrap().unwrap();
        let quick_ts = quick_handle.join().unwrap().unwrap();
        assert!(slow_ts < quick_ts);
        assert_eq!(published(&db), Some(quick_ts.as_u64()));
        assert_eq!(db.latest_ts(), quick_ts);
    }

    #[test]
    fn a_watermark_that_could_not_be_recorded_is_retried_without_another_commit() {
        let persistence = Arc::new(GatedPersistence {
            inner: SqlitePersistence::open_in_memory().unwrap(),
            writes: AtomicUsize::new(0),
            block_from: usize::MAX,
            block_until: usize::MAX,
            entered: Arc::new(Gate::new()),
            release: Arc::new(Gate::new()),
            fail_published: AtomicUsize::new(0),
            fail_id: None,
        });
        let db = Arc::new(Database::open(persistence.clone()).unwrap());
        assert!(!db.watermark_failing());

        // The next two attempts to record it fail: the commit's own, and the first retry.
        persistence.fail_published.store(2, Ordering::SeqCst);
        let mut tx = db.begin();
        put_doc(&mut tx, "a", "v1", None);
        let ts = db
            .commit(tx)
            .expect("the commit is durable and acknowledged");
        assert!(db.watermark_failing(), "readers are not being told");
        assert_eq!(published(&db), Some(0), "the watermark did not move");

        // No further commit arrives, and the watermark is recorded anyway.
        let deadline = Instant::now() + Duration::from_secs(10);
        while published(&db) != Some(ts.as_u64()) {
            assert!(
                Instant::now() < deadline,
                "the watermark was never recorded"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!db.watermark_failing());
    }

    #[test]
    fn concurrent_commits_leave_the_watermark_at_the_newest_timestamp() {
        let path = temp_path("concurrent");
        let db =
            Arc::new(Database::open(Arc::new(SqlitePersistence::open(&path).unwrap())).unwrap());
        let handles: Vec<_> = (0..8)
            .map(|worker| {
                let db = db.clone();
                std::thread::spawn(move || {
                    for n in 0..10 {
                        let mut tx = db.begin();
                        put_doc(&mut tx, &format!("w{worker}-{n}"), "x", None);
                        db.commit(tx).unwrap();
                        // Never ahead of what readers may use.
                        assert!(published(&db).unwrap() <= db.latest_ts().as_u64());
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
        assert_eq!(db.latest_ts().as_u64(), 80);
        assert_eq!(published(&db), Some(80));
        assert_eq!(db.stats().commits, 80);
        remove_db(&path);
    }

    #[test]
    fn a_reader_follows_the_writer_after_a_refresh() {
        let path = temp_path("follow");
        let writer = Database::open(Arc::new(SqlitePersistence::open(&path).unwrap())).unwrap();
        let reader =
            Database::open_read_only(Arc::new(SqlitePersistence::open(&path).unwrap())).unwrap();
        assert!(reader.is_read_only() && !writer.is_read_only());

        let mut tx = writer.begin();
        put_doc(&mut tx, "a", "one", None);
        let ts = writer.commit(tx).unwrap();

        // Nothing moves until the reader refreshes.
        assert_eq!(reader.latest_ts(), Timestamp::ZERO);
        assert!(reader
            .begin()
            .get(&tablet(), "a", &by_id())
            .unwrap()
            .is_none());
        assert_eq!(reader.refresh().unwrap(), ts);
        let stored = reader
            .begin()
            .get(&tablet(), "a", &by_id())
            .unwrap()
            .unwrap();
        assert_eq!(stored.json["body"], "one");
        assert_eq!(reader.published_lag().unwrap(), Some(0));
        assert!(reader.refreshed_ago().is_some());

        // A write on the reader is refused; a read-only transaction is fine.
        let mut tx = reader.begin();
        put_doc(&mut tx, "b", "two", None);
        assert!(matches!(reader.commit(tx), Err(CommitError::ReadOnly)));
        assert!(reader.commit(reader.begin()).is_ok());
        remove_db(&path);
    }

    /// A database that refuses writes refuses documents, and still takes index rows alone; what was
    /// being committed when it was told is there once it has answered.
    #[test]
    fn a_database_told_to_refuse_writes_takes_index_rows_only() {
        let path = temp_path("refused");
        let db =
            Arc::new(Database::open(Arc::new(SqlitePersistence::open(&path).unwrap())).unwrap());
        let mut tx = db.begin();
        put_doc(&mut tx, "a", "one", None);
        db.commit(tx).unwrap();

        let writers: Vec<_> = (0..4)
            .map(|writer| {
                let db = db.clone();
                std::thread::spawn(move || {
                    let mut written = Vec::new();
                    for n in 0.. {
                        let id = format!("w{writer}-{n}");
                        let mut tx = db.begin();
                        put_doc(&mut tx, &id, "x", None);
                        match db.commit(tx) {
                            Ok(ts) => written.push(ts),
                            Err(CommitError::WritesRefused) => break,
                            Err(err) => panic!("{err}"),
                        }
                    }
                    written
                })
            })
            .collect();
        std::thread::sleep(Duration::from_millis(50));
        db.refuse_writes(true);
        let at = db.latest_ts();
        let last = writers
            .into_iter()
            .flat_map(|writer| writer.join().unwrap())
            .max();
        assert!(last.is_some_and(|last| last <= at), "{last:?} after {at:?}");
        assert!(db.writes_refused());

        let mut tx = db.begin();
        tx.stage_index(IndexPut {
            tablet: tablet(),
            id: "a".into(),
            keys: vec![(IndexId::new("t/late"), b"k".to_vec())],
            old_keys: vec![],
        })
        .unwrap();
        db.commit(tx).unwrap();
        db.refuse_writes(false);
        let mut tx = db.begin();
        put_doc(&mut tx, "b", "two", None);
        db.commit(tx).unwrap();
        remove_db(&path);
    }

    #[test]
    fn a_reader_needs_a_published_timestamp() {
        let path = temp_path("unpublished");
        // Created and written, but never opened by a writer.
        drop(SqlitePersistence::open(&path).unwrap());
        let err = Database::open_read_only(Arc::new(SqlitePersistence::open(&path).unwrap()))
            .err()
            .expect("no watermark yet");
        assert!(err.to_string().contains("start the primary"), "{err}");
        remove_db(&path);
    }

    #[test]
    fn a_reader_invalidates_live_queries_when_the_writer_commits() {
        let path = temp_path("invalidate");
        let writer = Database::open(Arc::new(SqlitePersistence::open(&path).unwrap())).unwrap();
        let reader =
            Database::open_read_only(Arc::new(SqlitePersistence::open(&path).unwrap())).unwrap();

        let mut seed = writer.begin();
        put_doc(&mut seed, "a", "v1", None);
        writer.commit(seed).unwrap();
        reader.refresh().unwrap();

        let mut query = reader.begin();
        query.get(&tablet(), "a", &by_id()).unwrap().unwrap();
        let reads = query.read_set().clone();
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        reader
            .subscribe(reads, query.begin_timestamp(), 11, sender)
            .unwrap();

        // An unrelated commit leaves the query alone.
        let mut quiet = writer.begin();
        put_doc(&mut quiet, "b", "other", None);
        writer.commit(quiet).unwrap();
        reader.refresh().unwrap();
        assert!(receiver.try_recv().is_err());

        // A commit to what the query read invalidates it, with that commit's timestamp.
        let mut update = writer.begin();
        let current = update.get(&tablet(), "a", &by_id()).unwrap().unwrap();
        put_doc(&mut update, "a", "v2", current.ts);
        let ts = writer.commit(update).unwrap();
        reader.refresh().unwrap();
        let event = receiver.try_recv().expect("invalidation");
        assert_eq!((event.query_id, event.write_ts), (11, ts));
        remove_db(&path);
    }

    #[test]
    fn without_a_notification_channel_a_reader_waits_for_its_timer() {
        // The control for the Postgres notification test: SQLite cannot announce a publish, so a
        // reader with a long timer does not catch up in the time a notification would take.
        let path = temp_path("no-notify");
        let writer = Database::open(Arc::new(SqlitePersistence::open(&path).unwrap())).unwrap();
        let store = Arc::new(SqlitePersistence::open(&path).unwrap());
        assert!(!store.publishes_notifications());
        let reader = Arc::new(Database::open_read_only(store).unwrap());
        reader.start_refresher(Duration::from_secs(30));
        let mut tx = writer.begin();
        put_doc(&mut tx, "a", "one", None);
        let ts = writer.commit(tx).unwrap();
        assert!(
            !reader.wait_for_ts(ts, Duration::from_millis(600)),
            "nothing woke the reader, so it must still be waiting for its timer"
        );
        // Refreshing by hand shows the data was there all along.
        reader.refresh().unwrap();
        assert!(reader.latest_ts() >= ts);
        remove_db(&path);
    }

    #[test]
    fn an_external_commit_can_be_applied_directly_and_only_in_order() {
        let path = temp_path("external");
        let writer = Database::open(Arc::new(SqlitePersistence::open(&path).unwrap())).unwrap();
        let reader =
            Database::open_read_only(Arc::new(SqlitePersistence::open(&path).unwrap())).unwrap();
        let key = (by_id(), exact_key("a"));
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let mut seed = reader.begin();
        seed.get(&tablet(), "a", &by_id()).unwrap();
        reader
            .subscribe(seed.read_set().clone(), seed.begin_timestamp(), 5, sender)
            .unwrap();
        let (commits, mut seen) = tokio::sync::mpsc::unbounded_channel();
        reader.on_commit(commits);

        let ts = Timestamp::from_u64(1).unwrap();
        assert!(reader.apply_external_commit(ts, std::slice::from_ref(&key)));
        assert_eq!(reader.latest_ts(), ts);
        assert_eq!(receiver.try_recv().expect("invalidation").write_ts, ts);
        assert_eq!(seen.try_recv().expect("commit listener"), ts);
        // An older or repeated commit changes nothing.
        assert!(!reader.apply_external_commit(ts, std::slice::from_ref(&key)));
        assert!(receiver.try_recv().is_err());
        // A writer takes no commits from elsewhere.
        assert!(!writer.apply_external_commit(Timestamp::from_u64(9).unwrap(), &[key]));
        assert_eq!(writer.latest_ts(), Timestamp::ZERO);
        remove_db(&path);
    }

    #[test]
    fn a_reader_applies_index_only_commits() {
        let path = temp_path("index-only");
        let writer = Database::open(Arc::new(SqlitePersistence::open(&path).unwrap())).unwrap();
        let reader =
            Database::open_read_only(Arc::new(SqlitePersistence::open(&path).unwrap())).unwrap();
        let mut seed = writer.begin();
        put_doc(&mut seed, "a", "v1", None);
        writer.commit(seed).unwrap();
        reader.refresh().unwrap();

        let mut query = reader.begin();
        query.get(&tablet(), "a", &by_id()).unwrap().unwrap();
        let reads = query.read_set().clone();
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        reader
            .subscribe(reads, query.begin_timestamp(), 3, sender)
            .unwrap();

        // A commit that only rewrites the index entry for `a`, with no document row.
        let mut tx = writer.begin();
        tx.stage_index(IndexPut {
            tablet: tablet(),
            id: "a".into(),
            keys: vec![(by_id(), exact_key("a"))],
            old_keys: vec![(by_id(), exact_key("a"))],
        })
        .unwrap();
        let ts = writer.commit(tx).unwrap();
        reader.refresh().unwrap();
        assert_eq!(reader.latest_ts(), ts);
        let event = receiver
            .try_recv()
            .expect("invalidation from an index-only commit");
        assert_eq!(event.write_ts, ts);
        remove_db(&path);
    }

    #[test]
    fn wait_for_ts_returns_once_the_refresher_catches_up() {
        let path = temp_path("wait");
        let writer = Database::open(Arc::new(SqlitePersistence::open(&path).unwrap())).unwrap();
        let reader = Arc::new(
            Database::open_read_only(Arc::new(SqlitePersistence::open(&path).unwrap())).unwrap(),
        );
        reader.start_refresher(Duration::from_millis(10));
        let mut tx = writer.begin();
        put_doc(&mut tx, "a", "one", None);
        let ts = writer.commit(tx).unwrap();
        assert!(reader.wait_for_ts(ts, Duration::from_secs(5)));
        assert!(reader.latest_ts() >= ts);
        // A timestamp nobody has published yet times out.
        let future = Timestamp::from_u64(ts.as_u64() + 100).unwrap();
        assert!(!reader.wait_for_ts(future, Duration::from_millis(100)));
        remove_db(&path);
    }

    #[test]
    fn a_panic_after_validation_does_not_wedge_later_commits() {
        let db = Arc::new(memory_db());
        let mut doomed = db.begin();
        put_doc(&mut doomed, "a", "boom", None);
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = db.commit_with(doomed, |_json, _ts| panic!("stamp failed"));
        }));
        assert!(panicked.is_err());

        // The abandoned timestamp left a pending entry. If it were still there, this commit
        // would wait for it forever.
        let (done, finished) = std::sync::mpsc::channel();
        let worker = db.clone();
        std::thread::spawn(move || {
            let mut tx = worker.begin();
            put_doc(&mut tx, "b", "fine", None);
            let _ = done.send(worker.commit(tx));
        });
        let ts = finished
            .recv_timeout(Duration::from_secs(5))
            .expect("commit is stuck behind an abandoned pending entry")
            .unwrap();
        assert_eq!(db.latest_ts(), ts);
    }

    #[test]
    fn stats_count_commits_and_report_the_pool() {
        let db = memory_db();
        let mut tx = db.begin();
        put_doc(&mut tx, "a", "one", None);
        db.commit(tx).unwrap();
        let stats = db.stats();
        assert_eq!(stats.commits, 1);
        assert_eq!(stats.occ_conflicts, 0);
        assert!(stats.pool.is_some());
    }

    #[test]
    fn a_commit_reports_its_time_by_cause() {
        let db = memory_db();
        let before = work::snapshot();
        let mut tx = db.begin();
        put_doc(&mut tx, "a", "one", None);
        db.commit(tx).unwrap();
        let spent = work::snapshot() - before;
        let stats = db.stats();
        assert!(stats.enter_wait_ns + stats.check_ns <= stats.validate_ns);
        assert!(stats.check_ns > 0);
        assert!(stats.persist_ns > 0);
        assert_eq!(spent.check_ns, stats.check_ns);
        assert_eq!(spent.persist_ns, stats.persist_ns);
        assert_eq!(spent.publish_wait_ns, stats.publish_wait_ns);
        assert_eq!(spent.enter_wait_ns, stats.enter_wait_ns);
    }

    #[test]
    fn elapsed_time_is_added_to_a_counter() {
        // A start time in the past, so the answer does not depend on the clock's resolution
        // or on how fast the work being timed happens to be.
        let counter = AtomicU64::new(0);
        add_ns(&counter, Instant::now() - Duration::from_millis(5));
        add_ns(&counter, Instant::now() - Duration::from_millis(5));
        assert!(counter.load(Ordering::Relaxed) >= 10_000_000);
    }

    struct SignalOnDrop(Arc<Gate>);

    impl Drop for SignalOnDrop {
        fn drop(&mut self) {
            self.0.signal();
        }
    }

    struct Gate {
        ready: Mutex<bool>,
        cv: Condvar,
    }

    impl Gate {
        fn new() -> Self {
            Self {
                ready: Mutex::new(false),
                cv: Condvar::new(),
            }
        }

        fn signal(&self) {
            let mut ready = self.ready.lock().expect("gate");
            *ready = true;
            self.cv.notify_all();
        }

        fn wait_timeout(&self, dur: Duration) -> bool {
            let mut ready = self.ready.lock().expect("gate");
            let start = std::time::Instant::now();
            while !*ready {
                let left = dur.saturating_sub(start.elapsed());
                if left.is_zero() {
                    return false;
                }
                let (guard, timeout) = self.cv.wait_timeout(ready, left).expect("gate");
                ready = guard;
                if timeout.timed_out() && !*ready {
                    return false;
                }
            }
            true
        }
    }

    struct GatedPersistence {
        inner: SqlitePersistence,
        writes: AtomicUsize,
        block_from: usize,
        /// Writes numbered `block_from..block_until` wait for `release`.
        block_until: usize,
        entered: Arc<Gate>,
        release: Arc<Gate>,
        /// The next this many `advance_published_ts` calls fail.
        fail_published: AtomicUsize,
        /// A write that holds a document with this id fails.
        fail_id: Option<&'static [u8]>,
    }

    impl PersistenceReader for GatedPersistence {
        fn load_documents(
            &self,
            range: TimestampRange,
            order: Order,
        ) -> Result<Vec<DocumentLogEntry>, PersistError> {
            self.inner.load_documents(range, order)
        }
        fn latest_document(
            &self,
            id: &DocumentId,
            snapshot: Timestamp,
        ) -> Result<Option<DocumentLogEntry>, PersistError> {
            self.inner.latest_document(id, snapshot)
        }
        fn previous_revision(
            &self,
            id: &DocumentId,
            at: Timestamp,
        ) -> Result<Option<DocumentLogEntry>, PersistError> {
            self.inner.previous_revision(id, at)
        }
        fn exact_revision(
            &self,
            id: &DocumentId,
            ts: Timestamp,
        ) -> Result<Option<DocumentLogEntry>, PersistError> {
            self.inner.exact_revision(id, ts)
        }
        fn document_history(
            &self,
            id: &DocumentId,
            snapshot: Timestamp,
        ) -> Result<Vec<DocumentLogEntry>, PersistError> {
            self.inner.document_history(id, snapshot)
        }
        fn index_scan(
            &self,
            index_id: &IndexId,
            read_timestamp: Timestamp,
            interval: &Interval,
            order: Order,
        ) -> Result<Vec<IndexScanRow>, PersistError> {
            self.inner
                .index_scan(index_id, read_timestamp, interval, order)
        }
        fn get_persistence_global(
            &self,
            key: PersistenceGlobalKey,
        ) -> Result<Option<serde_json::Value>, PersistError> {
            self.inner.get_persistence_global(key)
        }
        fn max_ts(&self) -> Result<Option<Timestamp>, PersistError> {
            self.inner.max_ts()
        }
        fn load_index_writes(
            &self,
            range: TimestampRange,
        ) -> Result<Vec<PersistenceIndexEntry>, PersistError> {
            self.inner.load_index_writes(range)
        }
    }

    impl Persistence for GatedPersistence {
        fn is_fresh(&self) -> bool {
            self.inner.is_fresh()
        }
        fn reader(&self) -> Arc<dyn PersistenceReader> {
            self.inner.reader()
        }
        fn write(
            &self,
            documents: &[DocumentLogEntry],
            indexes: &[PersistenceIndexEntry],
            conflict_strategy: ConflictStrategy,
        ) -> Result<(), PersistError> {
            let n = self.writes.fetch_add(1, Ordering::SeqCst);
            if n >= self.block_from && n < self.block_until {
                self.entered.signal();
                if !self.release.wait_timeout(Duration::from_secs(5)) {
                    return Err(PersistError::Definite("gate timeout".into()));
                }
            }
            if let Some(bad) = self.fail_id {
                if documents.iter().any(|document| document.id.id == bad) {
                    return Err(PersistError::Definite("refused".into()));
                }
            }
            self.inner.write(documents, indexes, conflict_strategy)
        }
        fn write_persistence_global(
            &self,
            key: PersistenceGlobalKey,
            value: &serde_json::Value,
        ) -> Result<(), PersistError> {
            self.inner.write_persistence_global(key, value)
        }
        fn advance_published_ts(&self, ts: Timestamp) -> Result<(), PersistError> {
            if self
                .fail_published
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                    left.checked_sub(1)
                })
                .is_ok()
            {
                return Err(PersistError::Definite("watermark write failed".into()));
            }
            self.inner.advance_published_ts(ts)
        }
    }

    struct UncertainPersistence {
        inner: SqlitePersistence,
    }

    impl PersistenceReader for UncertainPersistence {
        fn load_documents(
            &self,
            range: TimestampRange,
            order: Order,
        ) -> Result<Vec<DocumentLogEntry>, PersistError> {
            self.inner.load_documents(range, order)
        }
        fn latest_document(
            &self,
            id: &DocumentId,
            snapshot: Timestamp,
        ) -> Result<Option<DocumentLogEntry>, PersistError> {
            self.inner.latest_document(id, snapshot)
        }
        fn previous_revision(
            &self,
            id: &DocumentId,
            at: Timestamp,
        ) -> Result<Option<DocumentLogEntry>, PersistError> {
            self.inner.previous_revision(id, at)
        }
        fn exact_revision(
            &self,
            id: &DocumentId,
            ts: Timestamp,
        ) -> Result<Option<DocumentLogEntry>, PersistError> {
            self.inner.exact_revision(id, ts)
        }
        fn document_history(
            &self,
            id: &DocumentId,
            snapshot: Timestamp,
        ) -> Result<Vec<DocumentLogEntry>, PersistError> {
            self.inner.document_history(id, snapshot)
        }
        fn index_scan(
            &self,
            index_id: &IndexId,
            read_timestamp: Timestamp,
            interval: &Interval,
            order: Order,
        ) -> Result<Vec<IndexScanRow>, PersistError> {
            self.inner
                .index_scan(index_id, read_timestamp, interval, order)
        }
        fn get_persistence_global(
            &self,
            key: PersistenceGlobalKey,
        ) -> Result<Option<serde_json::Value>, PersistError> {
            self.inner.get_persistence_global(key)
        }
        fn max_ts(&self) -> Result<Option<Timestamp>, PersistError> {
            self.inner.max_ts()
        }
        fn load_index_writes(
            &self,
            range: TimestampRange,
        ) -> Result<Vec<PersistenceIndexEntry>, PersistError> {
            self.inner.load_index_writes(range)
        }
    }

    impl Persistence for UncertainPersistence {
        fn is_fresh(&self) -> bool {
            self.inner.is_fresh()
        }
        fn reader(&self) -> Arc<dyn PersistenceReader> {
            self.inner.reader()
        }
        fn write(
            &self,
            _documents: &[DocumentLogEntry],
            _indexes: &[PersistenceIndexEntry],
            _conflict_strategy: ConflictStrategy,
        ) -> Result<(), PersistError> {
            Err(PersistError::Uncertain("disk".into()))
        }
        fn write_persistence_global(
            &self,
            key: PersistenceGlobalKey,
            value: &serde_json::Value,
        ) -> Result<(), PersistError> {
            self.inner.write_persistence_global(key, value)
        }
    }

    /// A backend that answers a read of several ranges, or of several documents, with one too few.
    struct ShortRanges(Arc<dyn PersistenceReader>);

    impl PersistenceReader for ShortRanges {
        fn load_documents(
            &self,
            range: TimestampRange,
            order: Order,
        ) -> Result<Vec<DocumentLogEntry>, PersistError> {
            self.0.load_documents(range, order)
        }
        fn latest_document(
            &self,
            id: &DocumentId,
            snapshot: Timestamp,
        ) -> Result<Option<DocumentLogEntry>, PersistError> {
            self.0.latest_document(id, snapshot)
        }
        fn latest_documents(
            &self,
            ids: &[DocumentId],
            snapshot: Timestamp,
        ) -> Result<Vec<Option<DocumentLogEntry>>, PersistError> {
            let mut found = self.0.latest_documents(ids, snapshot)?;
            found.pop();
            Ok(found)
        }
        fn previous_revision(
            &self,
            id: &DocumentId,
            at: Timestamp,
        ) -> Result<Option<DocumentLogEntry>, PersistError> {
            self.0.previous_revision(id, at)
        }
        fn exact_revision(
            &self,
            id: &DocumentId,
            ts: Timestamp,
        ) -> Result<Option<DocumentLogEntry>, PersistError> {
            self.0.exact_revision(id, ts)
        }
        fn document_history(
            &self,
            id: &DocumentId,
            snapshot: Timestamp,
        ) -> Result<Vec<DocumentLogEntry>, PersistError> {
            self.0.document_history(id, snapshot)
        }
        fn index_scan(
            &self,
            index_id: &IndexId,
            read_timestamp: Timestamp,
            interval: &Interval,
            order: Order,
        ) -> Result<Vec<IndexScanRow>, PersistError> {
            self.0.index_scan(index_id, read_timestamp, interval, order)
        }
        fn index_scan_ranges(
            &self,
            index_id: &IndexId,
            read_timestamp: Timestamp,
            intervals: &[Interval],
        ) -> Result<Vec<Vec<IndexScanRow>>, PersistError> {
            let mut lists = self
                .0
                .index_scan_ranges(index_id, read_timestamp, intervals)?;
            lists.pop();
            Ok(lists)
        }
        fn get_persistence_global(
            &self,
            key: PersistenceGlobalKey,
        ) -> Result<Option<serde_json::Value>, PersistError> {
            self.0.get_persistence_global(key)
        }
        fn max_ts(&self) -> Result<Option<Timestamp>, PersistError> {
            self.0.max_ts()
        }
        fn load_index_writes(
            &self,
            range: TimestampRange,
        ) -> Result<Vec<PersistenceIndexEntry>, PersistError> {
            self.0.load_index_writes(range)
        }
    }

    /// The lists of a read of several ranges are the ranges' own, one each: a backend that gives
    /// one too few would lose the last range's rows without a sign, so it is an error.
    #[test]
    fn a_backend_that_answers_several_ranges_with_too_few_lists_is_refused() {
        let persistence = SqlitePersistence::open_in_memory().unwrap();
        let mut tx = Transaction::new(
            Timestamp::from_u64(1).unwrap(),
            Arc::new(ShortRanges(persistence.reader())),
        );
        let index = IndexId::new("t/by_name");
        let ranges = [
            Interval::prefix(b"a".to_vec()),
            Interval::prefix(b"b".to_vec()),
        ];
        let err = tx.index_ranges_text(&index, &ranges).unwrap_err();
        assert!(
            format!("{err:?}").contains("2 index ranges came back with 1 lists"),
            "{err:?}"
        );
        // No range asked, no list answered.
        assert!(tx.index_ranges_text(&index, &[]).unwrap().is_empty());
    }

    /// The documents of a page come in the order of the rows, those staged in this transaction from
    /// the transaction and the rest from storage, and the range is still all that is recorded as
    /// read.
    #[test]
    fn the_documents_of_index_rows_are_the_staged_and_the_stored_in_row_order() {
        let db = memory_db();
        let mut tx = db.begin();
        for id in ["a", "b", "c", "d"] {
            put_doc(&mut tx, id, "stored", None);
        }
        let seeded = db.commit(tx).unwrap();

        let mut tx = db.begin();
        put_doc(&mut tx, "b", "staged", Some(seeded));
        put_doc(&mut tx, "e", "staged", None);
        let rows = tx.index_range_entries(&by_id(), Interval::all()).unwrap();
        let reads = format!("{:?}", tx.read_set());
        let together = tx.entries_json(&rows).unwrap();
        let seen: Vec<_> = together
            .iter()
            .map(|(json, ts)| (json["id"].as_str().unwrap(), json["body"].as_str(), *ts))
            .collect();
        assert_eq!(
            seen,
            [
                ("a", Some("stored"), Some(seeded)),
                ("b", Some("staged"), None),
                ("c", Some("stored"), Some(seeded)),
                ("d", Some("stored"), Some(seeded)),
                ("e", Some("staged"), None),
            ]
        );
        assert_eq!(format!("{:?}", tx.read_set()), reads, "it records no read");
        assert!(tx.entries_json(&[]).unwrap().is_empty());
    }

    /// An index row says that its document is there. A page without it would be a wrong answer that
    /// looks like a right one, so it is an error, whether the store has no such document, has it
    /// deleted, or gives an answer too few.
    #[test]
    fn a_document_in_an_index_range_that_cannot_be_read_is_an_error() {
        let persistence = SqlitePersistence::open_in_memory().unwrap();
        let ts = Timestamp::from_u64(1).unwrap();
        let id = |id: &str| DocumentId::new(tablet(), id.as_bytes());
        let row = |name: &str| PersistenceIndexEntry {
            ts,
            index_id: by_id(),
            key: exact_key(name),
            value: Some(id(name)),
        };
        let document = |name: &str, value: Option<&str>| DocumentLogEntry {
            ts,
            id: id(name),
            value: value.map(str::to_string),
            prev_ts: None,
        };
        persistence
            .write(
                &[document("a", Some("{}")), document("deleted", None)],
                &[row("a"), row("deleted"), row("gone")],
                ConflictStrategy::Error,
            )
            .unwrap();
        let mut tx = Transaction::new(ts, persistence.reader());
        let rows = tx.index_range_entries(&by_id(), Interval::all()).unwrap();
        assert_eq!(rows.len(), 3);
        let named = |name: &str| {
            let found = rows.iter().find(|row| row.id.id_str() == Some(name));
            found.unwrap().clone()
        };
        assert_eq!(tx.entries_json(&[named("a")]).unwrap().len(), 1);
        for name in ["deleted", "gone"] {
            let err = tx.entries_json(&[named("a"), named(name)]);
            let want = format!("document {name} is in an index range but cannot be read");
            assert!(format!("{err:?}").contains(&want), "{err:?}");
        }

        let tx = Transaction::new(ts, Arc::new(ShortRanges(persistence.reader())));
        let err = tx.entries_json(&[named("a")]).unwrap_err();
        assert!(
            format!("{err:?}").contains("1 documents came back with 0 answers"),
            "{err:?}"
        );
    }
}
