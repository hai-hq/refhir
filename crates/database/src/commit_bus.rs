//! How a reader in another process hears of the writer's commits.
//!
//! The writer gives each commit it publishes to its [`CommitBus`] as a [`CommitNote`]. A reader
//! takes what it hears from a [`CommitSource`] and follows it with `Database::start_follower`.
//!
//! A note is a hint. A reader applies a note only when its `prev_ts` is the last commit the reader
//! applied, and otherwise reads the log (`Database::refresh`). It also reads the watermark on a
//! timer. So a lost, repeated or reordered note delays a reader and never changes what it shows.
//! The writer gives a note only for a commit at or below the watermark it recorded, so a reader
//! that applies notes never passes the published watermark.
//!
//! Without a bus (`commit_bus = "database"`) a reader uses `Database::start_refresher`, which
//! waits on the database's own announcements ([`DatabaseSource`] is the same wait).

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use refhir_persistence::Persistence;
use refhir_types::{IndexId, Timestamp};
use serde_json::Value;

/// What one commit wrote, for a reader in another process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitNote {
    pub ts: Timestamp,
    /// The commit the writer published before this one.
    pub prev_ts: Timestamp,
    /// The index keys the commit wrote: the rows `load_index_writes` returns for `ts`.
    pub keys: Vec<(IndexId, Vec<u8>)>,
}

/// What a [`CommitSource`] heard.
#[derive(Debug)]
pub enum Heard {
    Note(CommitNote),
    /// Something was published, and the reader must read the log to learn what.
    Wake,
}

/// Where the writer sends a note for each commit it publishes.
pub trait CommitBus: Send + Sync {
    /// Called in commit order, with the committer's lock held: it must not block.
    fn publish(&self, note: CommitNote);

    /// What the bus reports on `/healthz?verbose=1`.
    fn status(&self) -> Value {
        Value::Null
    }
}

/// Where a reader hears of the writer's commits.
pub trait CommitSource: Send + Sync {
    /// Waits up to `timeout` for the next note or wake-up.
    fn next(&self, timeout: Duration) -> Option<Heard>;

    /// Whether notes arrive now. While they do not, the reader reads the log on every timer tick.
    fn streaming(&self) -> bool;

    /// What the source reports on `/healthz?verbose=1`.
    fn status(&self) -> Value {
        Value::Null
    }
}

/// The database's own announcements: Postgres `NOTIFY`, or a timer on SQLite.
pub struct DatabaseSource(pub Arc<dyn Persistence>);

impl CommitSource for DatabaseSource {
    fn next(&self, timeout: Duration) -> Option<Heard> {
        self.0.wait_for_publish(timeout).then_some(Heard::Wake)
    }

    fn streaming(&self) -> bool {
        false
    }
}

/// Notes waiting for a reader. Past this many, they are dropped for one wake-up, which reads the
/// log instead.
const MAX_QUEUED: usize = 65_536;

/// Notes that wait for a reader, in the order they came.
#[derive(Default)]
pub struct NoteQueue {
    queue: Mutex<VecDeque<Heard>>,
    ready: Condvar,
}

impl NoteQueue {
    pub fn push(&self, heard: Heard) {
        let mut queue = self.queue.lock().unwrap_or_else(|p| p.into_inner());
        if queue.len() >= MAX_QUEUED {
            queue.clear();
            queue.push_back(Heard::Wake);
        } else {
            queue.push_back(heard);
        }
        self.ready.notify_one();
    }

    /// The next one, waiting up to `timeout`.
    pub fn pop(&self, timeout: Duration) -> Option<Heard> {
        let deadline = Instant::now() + timeout;
        let mut queue = self.queue.lock().unwrap_or_else(|p| p.into_inner());
        loop {
            if let Some(heard) = queue.pop_front() {
                return Some(heard);
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            queue = self
                .ready
                .wait_timeout(queue, deadline - now)
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
    }

    /// The next one if there is one.
    pub fn try_pop(&self) -> Option<Heard> {
        self.queue
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .pop_front()
    }

    /// Wakes a reader that waits in [`NoteQueue::pop`], with nothing to take.
    pub fn interrupt(&self) {
        self.ready.notify_all();
    }

    pub fn len(&self) -> usize {
        self.queue.lock().unwrap_or_else(|p| p.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// A bus inside one process: a writer and a reader that share a SQLite file, or tests.
#[derive(Default)]
pub struct InProcessBus {
    queue: NoteQueue,
}

impl InProcessBus {
    pub fn new() -> Arc<Self> {
        Arc::default()
    }
}

impl CommitBus for InProcessBus {
    fn publish(&self, note: CommitNote) {
        self.queue.push(Heard::Note(note));
    }
}

impl CommitSource for InProcessBus {
    fn next(&self, timeout: Duration) -> Option<Heard> {
        self.queue.pop(timeout)
    }

    fn streaming(&self) -> bool {
        true
    }
}
