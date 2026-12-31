//! Group commit.
//!
//! A validated commit queues its rows here. A thread that finds no write running, or fewer than
//! the backend allows, takes the queue and writes it as one call to `Persistence::write`: one SQL
//! transaction for the whole group. The other threads wait for their result. Each commit then
//! publishes on its own thread, in commit order, as before.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use refhir_persistence::{
    ConflictStrategy, DocumentLogEntry, PersistError, Persistence, PersistenceIndexEntry,
};

/// A group starts once this many commits wait. Fewer wait at most `GATHER` for more.
pub(crate) const GROUP_AT: usize = 3;
/// The longest a write waits for more commits to join its group.
pub(crate) const GATHER: Duration = Duration::from_millis(1);
/// The most commits in one group.
pub(crate) const MAX_GROUP_COMMITS: usize = 128;
/// The most rows, documents and index rows together, in one group. One commit larger than this
/// is written alone.
pub(crate) const MAX_GROUP_ROWS: usize = 20_000;

struct Job {
    id: u64,
    documents: Vec<DocumentLogEntry>,
    indexes: Vec<PersistenceIndexEntry>,
}

impl Job {
    fn rows(&self) -> usize {
        self.documents.len() + self.indexes.len()
    }
}

/// The result of a commit's write, and its documents given back.
type Done = (Result<(), PersistError>, Vec<DocumentLogEntry>);

#[derive(Default)]
struct State {
    queue: Vec<Job>,
    writing: usize,
    next_id: u64,
    done: HashMap<u64, Done>,
}

#[derive(Default)]
pub(crate) struct WriteBatcher {
    state: Mutex<State>,
    cv: Condvar,
    /// Commits validated and not yet queued: the ones a short wait can gather.
    on_the_way: AtomicUsize,
    /// Calls to `Persistence::write` made for groups.
    pub(crate) writes: AtomicU64,
    /// Commits written by those calls.
    pub(crate) commits: AtomicU64,
}

/// Fails the group of a writer that leaves before it records the results, so its commits do not
/// wait forever.
struct Writing<'a> {
    batcher: &'a WriteBatcher,
    ids: Vec<u64>,
    armed: bool,
}

impl Drop for Writing<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut state = match self.batcher.state.lock() {
            Ok(state) => state,
            Err(poisoned) => poisoned.into_inner(),
        };
        state.writing -= 1;
        for id in self.ids.drain(..) {
            state.done.entry(id).or_insert_with(|| {
                (
                    Err(PersistError::Definite(
                        "the write of its group stopped".into(),
                    )),
                    Vec::new(),
                )
            });
        }
        self.batcher.cv.notify_all();
    }
}

/// A validated commit on its way to the queue. Dropped without `write`, it is no longer awaited.
pub(crate) struct Expected<'a> {
    batcher: &'a WriteBatcher,
    queued: bool,
}

impl<'a> Expected<'a> {
    pub(crate) fn new(batcher: &'a WriteBatcher) -> Self {
        batcher.on_the_way.fetch_add(1, Ordering::SeqCst);
        Self {
            batcher,
            queued: false,
        }
    }

    /// Writes the rows of the commit, alone or in a group, with at most `max_writing` groups
    /// written at once.
    pub(crate) fn write(
        mut self,
        persistence: &dyn Persistence,
        max_writing: usize,
        documents: Vec<DocumentLogEntry>,
        indexes: Vec<PersistenceIndexEntry>,
    ) -> Done {
        self.queued = true;
        self.batcher
            .write(persistence, max_writing, documents, indexes)
    }
}

impl Drop for Expected<'_> {
    fn drop(&mut self) {
        if !self.queued {
            self.batcher.on_the_way.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

impl WriteBatcher {
    /// Commits waiting for a write.
    #[cfg(test)]
    pub(crate) fn queued(&self) -> usize {
        self.state.lock().expect("batcher").queue.len()
    }

    fn write(
        &self,
        persistence: &dyn Persistence,
        max_writing: usize,
        documents: Vec<DocumentLogEntry>,
        indexes: Vec<PersistenceIndexEntry>,
    ) -> Done {
        let mut state = self.state.lock().expect("batcher");
        let id = state.next_id;
        state.next_id += 1;
        state.queue.push(Job {
            id,
            documents,
            indexes,
        });
        self.on_the_way.fetch_sub(1, Ordering::SeqCst);
        self.cv.notify_all();
        loop {
            if let Some(result) = state.done.remove(&id) {
                return result;
            }
            if state.writing >= max_writing.max(1) || state.queue.is_empty() {
                state = self.cv.wait(state).expect("batcher");
                continue;
            }
            // Gather: a short wait while fewer than `GROUP_AT` commits wait and more are coming.
            let deadline = Instant::now() + GATHER;
            while state.queue.len() < GROUP_AT && self.on_the_way.load(Ordering::SeqCst) > 0 {
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                state = self
                    .cv
                    .wait_timeout(state, deadline - now)
                    .expect("batcher")
                    .0;
            }
            if state.done.contains_key(&id) || state.queue.is_empty() {
                continue;
            }
            if state.writing >= max_writing.max(1) {
                continue;
            }
            let group = take_group(&mut state.queue);
            state.writing += 1;
            let mut writing = Writing {
                batcher: self,
                ids: group.iter().map(|job| job.id).collect(),
                armed: true,
            };
            drop(state);
            let results = self.write_group(persistence, group);
            state = self.state.lock().expect("batcher");
            for (job, done) in results {
                state.done.insert(job, done);
            }
            state.writing -= 1;
            writing.armed = false;
            self.cv.notify_all();
        }
    }

    fn write_group(&self, persistence: &dyn Persistence, group: Vec<Job>) -> Vec<(u64, Done)> {
        self.writes.fetch_add(1, Ordering::Relaxed);
        self.commits
            .fetch_add(group.len() as u64, Ordering::Relaxed);
        if group.len() == 1 {
            let job = group.into_iter().next().expect("one");
            let result = persistence.write(&job.documents, &job.indexes, ConflictStrategy::Error);
            return vec![(job.id, (result, job.documents))];
        }
        // The rows of every commit, moved into one write, and how many each gave.
        let mut sizes = Vec::with_capacity(group.len());
        let mut documents = Vec::new();
        let mut indexes = Vec::new();
        for job in group {
            sizes.push((job.id, job.documents.len(), job.indexes.len()));
            documents.extend(job.documents);
            indexes.extend(job.indexes);
        }
        let result = persistence.write(&documents, &indexes, ConflictStrategy::Error);
        let mut documents = documents.into_iter();
        let mut indexes = indexes.into_iter();
        let mut split = sizes.into_iter().map(|(id, document_count, index_count)| {
            let mine: Vec<DocumentLogEntry> = documents.by_ref().take(document_count).collect();
            let rows: Vec<PersistenceIndexEntry> = indexes.by_ref().take(index_count).collect();
            (id, mine, rows)
        });
        match result {
            Ok(()) => split
                .by_ref()
                .map(|(id, mine, _)| (id, (Ok(()), mine)))
                .collect(),
            // Nothing was written. One commit may be the cause, so each is written alone and
            // only the ones that fail by themselves fail.
            Err(PersistError::Definite(_)) => split
                .by_ref()
                .map(|(id, mine, rows)| {
                    self.writes.fetch_add(1, Ordering::Relaxed);
                    let result = persistence.write(&mine, &rows, ConflictStrategy::Error);
                    (id, (result, mine))
                })
                .collect(),
            Err(err) => {
                let message = err.to_string();
                split
                    .by_ref()
                    .map(|(id, mine, _)| (id, (Err(same_kind(&err, &message)), mine)))
                    .collect()
            }
        }
    }
}

/// The oldest commits that fit in one group, and always at least one.
fn take_group(queue: &mut Vec<Job>) -> Vec<Job> {
    queue.sort_by_key(|job| job.id);
    let mut rows = 0;
    let mut count = 0;
    for job in queue.iter() {
        if count > 0 && (count == MAX_GROUP_COMMITS || rows + job.rows() > MAX_GROUP_ROWS) {
            break;
        }
        rows += job.rows();
        count += 1;
    }
    queue.drain(..count).collect()
}

fn same_kind(err: &PersistError, message: &str) -> PersistError {
    let message = message.to_string();
    match err {
        PersistError::Definite(_) => PersistError::Definite(message),
        PersistError::Uncertain(_) => PersistError::Uncertain(message),
        PersistError::Fenced(_) => PersistError::Fenced(message),
        PersistError::Unavailable(_) => PersistError::Unavailable(message),
    }
}
