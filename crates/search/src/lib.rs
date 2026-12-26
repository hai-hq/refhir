//! The Tantivy search index: one index for each tenant, in a directory of its own, kept by a
//! thread that follows the commits this process applies.
//!
//! The follower reads the change feed after the index watermark, applies each batch in commit
//! order, and makes it visible (a Tantivy commit and a reader reload) before it moves the
//! watermark. It reads the log and nothing else, so the writer never waits for it.
//!
//! A first start, or a change to the search definitions, builds a new copy from the start of the
//! log. Searches use the database path until the copy has caught up.

mod store;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock, Weak};
use std::time::{Duration, Instant};

use refhir_database::Database;
use refhir_fhir::search_index::{IdPage, SearchIndex, SearchIndexError, SearchPlan};
use refhir_fhir::Catalog;
use refhir_types::Timestamp;

pub use store::{Commit, Generation, Meta, StoreError};

/// Documents the follower reads in one batch.
const BATCH_DOCUMENTS: usize = 2000;

/// How long the follower waits for a commit before it looks again.
const IDLE_WAIT: Duration = Duration::from_millis(250);

/// How long the follower waits after an error.
const ERROR_WAIT: Duration = Duration::from_secs(1);

/// The index of one tenant.
pub struct TantivyIndex {
    root: PathBuf,
    generation: RwLock<Option<Arc<Generation>>>,
    /// When the index last held every commit of the database snapshot. `None` until it has.
    caught_up_at: Mutex<Option<Instant>>,
    opened_at: Instant,
    built_in: OnceLock<Duration>,
    /// The catalog that plans may be made with: its definitions are the ones the index holds.
    validated: Mutex<Option<Catalog>>,
    advanced: (Mutex<()>, Condvar),
}

impl TantivyIndex {
    /// Opens the index under `root` and starts its follower. It serves no search until it has
    /// caught up with `db`.
    pub fn start(
        root: &Path,
        db: &Arc<Database>,
        catalog: Arc<RwLock<Catalog>>,
    ) -> std::io::Result<Arc<TantivyIndex>> {
        std::fs::create_dir_all(root)?;
        let index = Arc::new(TantivyIndex {
            root: root.to_path_buf(),
            generation: RwLock::new(None),
            caught_up_at: Mutex::new(None),
            opened_at: Instant::now(),
            built_in: OnceLock::new(),
            validated: Mutex::new(None),
            advanced: (Mutex::new(()), Condvar::new()),
        });
        let weak_index = Arc::downgrade(&index);
        let weak_db = Arc::downgrade(db);
        std::thread::Builder::new()
            .name("refhir-search-index".into())
            .spawn(move || follow(weak_index, weak_db, catalog))?;
        Ok(index)
    }

    fn current(&self) -> Option<Arc<Generation>> {
        self.generation.read().expect("generation").clone()
    }

    fn caught_up_at(&self) -> Option<Instant> {
        *self.caught_up_at.lock().expect("caught up")
    }

    fn notify(&self) {
        let _guard = self.advanced.0.lock().expect("advanced");
        self.advanced.1.notify_all();
    }

    /// The copies under the root, newest last.
    fn generations(&self) -> Vec<(u64, PathBuf)> {
        let mut found: Vec<(u64, PathBuf)> = std::fs::read_dir(&self.root)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| {
                let number = entry.file_name().to_str()?.parse::<u64>().ok()?;
                Some((number, entry.path()))
            })
            .collect();
        found.sort();
        found
    }

    /// The copy for `fingerprint`: the newest one on disk if it was built for it and is not
    /// ahead of the log, else a new one. Every other copy is removed.
    fn open_generation(
        &self,
        fingerprint: u64,
        log_max: Timestamp,
    ) -> Result<Generation, StoreError> {
        let found = self.generations();
        let next = found.last().map_or(1, |(number, _)| number + 1);
        let mut opened = None;
        if let Some((_, dir)) = found.last() {
            match Generation::open(dir, fingerprint) {
                Ok(Some(generation)) if generation.watermark() <= log_max => {
                    opened = Some(generation)
                }
                Ok(_) => {}
                Err(err) => {
                    tracing::warn!("search index in {} is unreadable: {err}", dir.display())
                }
            }
        }
        let generation = match opened {
            Some(generation) => generation,
            None => {
                tracing::info!(dir = %self.root.display(), "building the search index");
                Generation::create(&self.root.join(next.to_string()), fingerprint)?
            }
        };
        for (_, dir) in found.iter().filter(|(_, dir)| *dir != generation.dir) {
            if let Err(err) = std::fs::remove_dir_all(dir) {
                tracing::warn!("could not remove old search index {}: {err}", dir.display());
            }
        }
        Ok(generation)
    }
}

impl SearchIndex for TantivyIndex {
    fn watermark(&self) -> Option<Timestamp> {
        self.caught_up_at()?;
        Some(self.current()?.watermark())
    }

    fn lag(&self, snapshot: Timestamp) -> Option<Duration> {
        let caught_up_at = self.caught_up_at()?;
        if self.current()?.watermark() >= snapshot {
            return Some(Duration::ZERO);
        }
        Some(caught_up_at.elapsed())
    }

    fn wait_for(&self, ts: Timestamp, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut guard = self.advanced.0.lock().expect("advanced");
        loop {
            if self.watermark().is_some_and(|watermark| watermark >= ts) {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            guard = self
                .advanced
                .1
                .wait_timeout(guard, (deadline - now).min(Duration::from_millis(20)))
                .expect("advanced wait")
                .0;
        }
    }

    fn can_answer(&self, plan: &SearchPlan) -> bool {
        self.caught_up_at().is_some()
            && self
                .validated
                .lock()
                .expect("validated")
                .as_ref()
                .is_some_and(|catalog| catalog.search_id() == plan.catalog)
    }

    fn built_in(&self) -> Option<Duration> {
        self.built_in.get().copied()
    }

    fn search(&self, plan: &SearchPlan) -> Result<IdPage, SearchIndexError> {
        let generation = self
            .current()
            .ok_or_else(|| SearchIndexError("the search index is not open".into()))?;
        generation
            .search(plan)
            .map_err(|err| SearchIndexError(err.to_string()))
    }
}

/// The follower: reads the log after the watermark and applies it, until the index or the
/// database is dropped.
fn follow(index: Weak<TantivyIndex>, db: Weak<Database>, catalog: Arc<RwLock<Catalog>>) {
    loop {
        let (Some(index), Some(db)) = (index.upgrade(), db.upgrade()) else {
            return;
        };
        match step(&index, &db, &catalog) {
            Ok(true) => {}
            Ok(false) => {
                let next = index
                    .current()
                    .and_then(|generation| generation.watermark().succ().ok());
                drop(index);
                if let Some(next) = next {
                    db.wait_for_ts(next, IDLE_WAIT);
                }
            }
            Err(err) => {
                tracing::warn!("search index follower: {err}");
                drop((index, db));
                std::thread::sleep(ERROR_WAIT);
            }
        }
    }
}

/// One batch. Returns whether there may be more to read now.
fn step(
    index: &TantivyIndex,
    db: &Database,
    catalog: &RwLock<Catalog>,
) -> Result<bool, StoreError> {
    let catalog = catalog.read().expect("catalog").clone();
    let validated = index
        .validated
        .lock()
        .expect("validated")
        .as_ref()
        .map(Catalog::search_id);
    let mut generation = index.current();
    if validated != Some(catalog.search_id()) {
        let fingerprint = catalog.search_fingerprint();
        if generation
            .as_ref()
            .is_none_or(|current| current.fingerprint != fingerprint)
        {
            // Plans made with the new definitions wait for a copy that holds them.
            *index.validated.lock().expect("validated") = None;
            *index.caught_up_at.lock().expect("caught up") = None;
            let log_max = db
                .reader()
                .max_ts()
                .map_err(|err| StoreError::SystemError(err.to_string()))?
                .unwrap_or(Timestamp::ZERO);
            let opened = Arc::new(index.open_generation(fingerprint, log_max)?);
            *index.generation.write().expect("generation") = Some(opened.clone());
            generation = Some(opened);
        }
    }
    let generation = generation.expect("a generation is open");
    let started = Instant::now();
    let (commits, through, caught_up) = read_log(db, generation.watermark())
        .map_err(|err| StoreError::SystemError(err.to_string()))?;
    generation.apply(&catalog, &commits, through)?;
    if caught_up {
        *index.caught_up_at.lock().expect("caught up") = Some(started);
        index.built_in.get_or_init(|| index.opened_at.elapsed());
        let mut validated = index.validated.lock().expect("validated");
        if validated.as_ref().map(Catalog::search_id) != Some(catalog.search_id()) {
            *validated = Some(catalog);
        }
    }
    index.notify();
    Ok(!caught_up)
}

/// The next batch of the change feed, as the store applies it.
fn read_log(
    db: &Database,
    after: Timestamp,
) -> Result<(Vec<Commit>, Timestamp, bool), refhir_persistence::PersistError> {
    // Stored `Binary` content has no search terms, so the index reads the reference.
    let batch = refhir_fhir::with_object_references(|| {
        refhir_database::feed::read(
            db,
            after,
            refhir_database::feed::ReadLimits {
                max_documents: BATCH_DOCUMENTS,
                index_writes: true,
            },
        )
    })?;
    let caught_up = batch.caught_up();
    let commits = batch
        .changes
        .into_iter()
        .map(|change| Commit {
            ts: change.ts,
            documents: change.documents,
            index_writes: change.index_writes,
        })
        .collect();
    Ok((commits, batch.through, caught_up))
}
