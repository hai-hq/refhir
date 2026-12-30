//! The run behind a live query: one search, run again when a commit changes what it read, and told
//! to every socket that watches it.
//!
//! Sockets that watch the same query share one run when nothing that can change the result tells
//! them apart: the database, the operation, its arguments as authorized, and who asks. A run with
//! a de-identified view is never shared, since each watch has pseudonyms of its own.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, RwLock, Weak};

use refhir_database::{Database, Invalidation, ReadSet};
use refhir_fhir::{Catalog, ConformanceStore, RunResult};
use refhir_types::Timestamp;
use serde_json::Value;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::sync::{watch, Notify};
use tokio::time::Instant;

use super::incremental::{self, Kept, Plan};
use super::{execute_keyed, QueryError, Standing, ENGINE};

/// What a run reads from and runs against.
#[derive(Clone)]
pub(super) struct Source {
    pub db: Arc<Database>,
    pub catalog: Arc<RwLock<Catalog>>,
    pub store: Arc<dyn ConformanceStore>,
}

/// Everything a shared result depends on.
#[derive(Clone, PartialEq, Eq, Hash)]
struct ShareKey {
    db: usize,
    catalog: usize,
    store: usize,
    path: String,
    args: String,
    owner: String,
}

static RUNS: LazyLock<Mutex<HashMap<ShareKey, Weak<Run>>>> = LazyLock::new(Mutex::default);

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

pub(super) fn next_id() -> u64 {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

/// A result a run told its watchers.
pub(super) struct Told {
    /// Unset for a searchset made by a step until it is asked for.
    value: std::sync::OnceLock<Value>,
    /// `value` as JSON text, made once for every socket that sends it.
    pub text: String,
    pub ts: Timestamp,
    reads: ReadSet,
    fingerprint: std::sync::OnceLock<super::resume::Fingerprint>,
}

/// What [`Told::shape`] gives for a searchset that has not been parsed.
static SEARCHSET: LazyLock<Value> =
    LazyLock::new(|| serde_json::json!({"resourceType": "Bundle", "type": "searchset"}));

impl Told {
    pub(super) fn new(result: RunResult) -> Self {
        Self {
            text: result.value.to_string(),
            value: std::sync::OnceLock::from(result.value),
            ts: result.ts,
            reads: result.reads,
            fingerprint: std::sync::OnceLock::new(),
        }
    }

    /// A searchset Bundle known only by its text. The value is parsed from it when asked for.
    fn searchset(text: String, ts: Timestamp, reads: ReadSet) -> Self {
        Self {
            value: std::sync::OnceLock::new(),
            text,
            ts,
            reads,
            fingerprint: std::sync::OnceLock::new(),
        }
    }

    pub(super) fn value(&self) -> &Value {
        self.value
            .get_or_init(|| serde_json::from_str(&self.text).expect("text made from a JSON value"))
    }

    /// The value, or for a searchset not yet parsed, its `resourceType` and `type` only.
    pub(super) fn shape(&self) -> &Value {
        self.value.get().unwrap_or(&SEARCHSET)
    }

    /// Made once, for the sockets that keep what they told their client.
    pub(super) fn fingerprint(&self) -> super::resume::Fingerprint {
        *self
            .fingerprint
            .get_or_init(|| super::resume::fingerprint(&self.text))
    }
}

#[derive(Clone)]
pub(super) enum Outcome {
    Updated(Arc<Told>),
    /// The run is over. Each watcher drops its query.
    Failed(Arc<QueryError>),
}

/// The registry size at which runs that ended are pruned from it.
static PRUNE_AT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(64);

/// Re-runs of live queries that may run at once in the process. Each holds a blocking thread and
/// a database read; past this a re-run waits, and the commits it would see are coalesced.
fn reruns() -> &'static tokio::sync::Semaphore {
    static RERUNS: std::sync::OnceLock<tokio::sync::Semaphore> = std::sync::OnceLock::new();
    RERUNS.get_or_init(|| {
        let cores = std::thread::available_parallelism().map_or(4, usize::from);
        tokio::sync::Semaphore::new((cores * 4).max(8))
    })
}

/// One socket's watch of a run: told the query id when the run has a new outcome.
pub(super) struct Watcher {
    pub socket: u64,
    pub query: u64,
    pub tx: UnboundedSender<u64>,
}

pub(super) struct Run {
    id: u64,
    share: Option<ShareKey>,
    pub path: String,
    pub args: Value,
    pub pseudonym: String,
    outcome: watch::Sender<Option<Outcome>>,
    watchers: Mutex<Watchers>,
    stop: Notify,
}

#[derive(Default)]
struct Watchers {
    by_key: HashMap<(u64, u64), UnboundedSender<u64>>,
    ended: bool,
}

/// How a watch joined its run.
pub(super) enum Joined {
    /// Nobody runs the query yet: the caller runs it first, through [`Starting`].
    First(Starting),
    Existing(Arc<Run>),
}

/// Who asks, for a query whose result may be shared. `None` when it may not.
pub(super) fn owner(session: Option<&crate::auth::SyncSession>, args: &Value) -> Option<String> {
    let deidentified = args.get(refhir_fhir::DEIDENTIFY).is_some()
        || args
            .get("_readScopes")
            .and_then(Value::as_array)
            .is_some_and(|scopes| {
                scopes
                    .iter()
                    .any(|scope| scope.as_str() == Some(refhir_fhir::DEIDENTIFIED_SCOPE))
            });
    if deidentified {
        return None;
    }
    Some(session.map_or_else(|| "anonymous".to_string(), |session| session.share_owner()))
}

/// Joins the run of `path` with `args`, or makes a new one. `owner` `None` makes a run of its own.
pub(super) fn join(
    source: &Source,
    path: &str,
    args: &Value,
    owner: Option<String>,
    watcher: Watcher,
) -> Joined {
    let share = owner.map(|owner| ShareKey {
        db: Arc::as_ptr(&source.db) as usize,
        catalog: Arc::as_ptr(&source.catalog) as usize,
        store: Arc::as_ptr(&source.store) as *const () as usize,
        path: path.to_string(),
        args: args.to_string(),
        owner,
    });
    let mut runs = RUNS.lock().expect("runs");
    if let Some(share) = &share {
        if let Some(run) = runs.get(share).and_then(Weak::upgrade) {
            if run.watch(watcher.socket, watcher.query, watcher.tx.clone()) {
                return Joined::Existing(run);
            }
        }
    }
    let run = Arc::new(Run {
        id: next_id(),
        share: share.clone(),
        path: path.to_string(),
        args: args.clone(),
        pseudonym: refhir_fhir::new_pseudonym_key(),
        outcome: watch::Sender::new(None),
        watchers: Mutex::default(),
        stop: Notify::new(),
    });
    run.watch(watcher.socket, watcher.query, watcher.tx);
    if let Some(share) = share {
        // Now and then rather than on every new run: the registry is shared by every tenant.
        if runs.len() >= PRUNE_AT.load(std::sync::atomic::Ordering::Relaxed) {
            runs.retain(|_, run| run.strong_count() > 0);
            PRUNE_AT.store(
                (runs.len() * 2).max(64),
                std::sync::atomic::Ordering::Relaxed,
            );
        }
        runs.insert(share, Arc::downgrade(&run));
    }
    Joined::First(Starting { run: Some(run) })
}

impl Run {
    /// Adds a watcher. False when the run is over.
    fn watch(&self, socket: u64, query: u64, tx: UnboundedSender<u64>) -> bool {
        let mut watchers = self.watchers.lock().expect("watchers");
        if watchers.ended {
            return false;
        }
        watchers.by_key.insert((socket, query), tx);
        true
    }

    /// Takes a watcher away. The run ends with its last watcher.
    pub(super) fn leave(&self, socket: u64, query: u64) {
        let mut watchers = self.watchers.lock().expect("watchers");
        watchers.by_key.remove(&(socket, query));
        if watchers.by_key.is_empty() && !watchers.ended {
            watchers.ended = true;
            drop(watchers);
            self.forget();
            self.stop.notify_one();
        }
    }

    /// Takes the run out of the registry, so a new watch makes a new one.
    fn forget(&self) {
        let Some(share) = &self.share else {
            return;
        };
        let mut runs = RUNS.lock().expect("runs");
        let ours = runs
            .get(share)
            .and_then(Weak::upgrade)
            .is_some_and(|run| run.id == self.id);
        if ours {
            runs.remove(share);
        }
    }

    pub(super) fn latest(&self) -> Option<Outcome> {
        self.outcome.borrow().clone()
    }

    /// The first outcome, once there is one.
    pub(super) async fn first(&self) -> Outcome {
        let mut rx = self.outcome.subscribe();
        let outcome = rx
            .wait_for(Option::is_some)
            .await
            .expect("the run holds its sender");
        outcome.clone().expect("waited for one")
    }

    /// Whether `told` is still the result a run now would give.
    pub(super) fn is_current(db: &Database, told: &Told) -> bool {
        db.is_current(&told.reads, told.ts)
    }

    fn publish(&self, outcome: Outcome) {
        self.outcome.send_replace(Some(outcome));
        let mut watchers = self.watchers.lock().expect("watchers");
        watchers
            .by_key
            .retain(|(_, query), tx| tx.send(*query).is_ok());
        // Every socket that watched it is gone: the run ends, as with the last `leave`.
        if watchers.by_key.is_empty() && !watchers.ended {
            watchers.ended = true;
            drop(watchers);
            self.forget();
            self.stop.notify_one();
        }
    }

    /// A new result that tells the watchers nothing new: joiners get it, watchers are not woken.
    fn keep_quiet(&self, outcome: Outcome) {
        self.outcome.send_replace(Some(outcome));
    }

    /// Ends the run with `err`, told to each watcher.
    fn fail(&self, err: QueryError) {
        self.watchers.lock().expect("watchers").ended = true;
        self.forget();
        self.publish(Outcome::Failed(Arc::new(err)));
    }
}

/// A run whose first result is on its way. Dropped before it is started or failed, it fails the
/// run, so that no watch waits for it.
pub(super) struct Starting {
    run: Option<Arc<Run>>,
}

impl Starting {
    pub(super) fn run(&self) -> &Arc<Run> {
        self.run.as_ref().expect("until started or failed")
    }

    /// Tells the first result and runs the query from now on whenever a commit changes it.
    pub(super) fn start(
        mut self,
        source: &Source,
        result: RunResult,
        plan: Option<Plan>,
    ) -> Arc<Told> {
        let run = self.run.take().expect("until started or failed");
        let (inv_tx, inv_rx) = tokio::sync::mpsc::unbounded_channel();
        let kept = plan.as_ref().and_then(|plan| {
            Kept::from_run(
                plan,
                &source.catalog,
                &result.value,
                result.ts,
                &result.reads,
            )
        });
        let standing =
            Standing::first(&source.db, result.reads.clone(), result.ts, run.id, &inv_tx);
        tracing::debug!(
            target: ENGINE,
            run = run.id,
            operation = run.path.as_str(),
            snapshot_ts = result.ts.as_u64(),
            shared = run.share.is_some(),
            overtaken = matches!(standing, Standing::Behind(_)),
            "live query run started"
        );
        let told = Arc::new(Told::new(result));
        run.outcome
            .send_replace(Some(Outcome::Updated(told.clone())));
        let driver = Driver {
            run,
            source: source.clone(),
            inv_rx,
            inv_tx,
            standing,
            plan,
            kept,
            told: told.ts,
            held_back: false,
        };
        tokio::spawn(driver.drive());
        told
    }

    pub(super) fn fail(mut self, err: QueryError) {
        if let Some(run) = self.run.take() {
            run.fail(err);
        }
    }
}

impl Drop for Starting {
    fn drop(&mut self) {
        if let Some(run) = self.run.take() {
            run.fail(QueryError::new(
                "transient",
                "the query was not run: ask for it again",
            ));
        }
    }
}

/// Runs a query again whenever a commit changes it, and tells the watchers.
struct Driver {
    run: Arc<Run>,
    source: Source,
    inv_rx: UnboundedReceiver<Invalidation>,
    inv_tx: UnboundedSender<Invalidation>,
    standing: Standing,
    plan: Option<Plan>,
    kept: Option<Kept>,
    /// The snapshot of the last result told.
    told: Timestamp,
    /// The last run had news that was not told, because a commit overtook it.
    held_back: bool,
}

impl Driver {
    async fn drive(mut self) {
        loop {
            let due = self.standing.due();
            tokio::select! {
                () = self.run.stop.notified() => break,
                Some(_) = self.inv_rx.recv() => {
                    while self.inv_rx.try_recv().is_ok() {}
                    // A query that is behind is run when it is due, whatever is committed.
                    if self.standing.due().is_some() {
                        continue;
                    }
                }
                () = sleep_until(due) => {}
            }
            if !self.refresh().await {
                break;
            }
        }
        self.standing.end(&self.source.db);
    }

    /// Brings the result up to date and tells it when it is news. False when the run failed.
    async fn refresh(&mut self) -> bool {
        let Ok(_permit) = reruns().acquire().await else {
            return false;
        };
        let started = Instant::now();
        let run = self.run.clone();
        let stepped = match (self.plan.as_ref(), self.kept.as_mut()) {
            (Some(plan), Some(kept)) => {
                incremental::step(
                    &self.source,
                    plan,
                    kept,
                    &run.path,
                    &run.args,
                    &run.pseudonym,
                )
                .await
            }
            _ => None,
        };
        let incremental = stepped.is_some();
        let result = match stepped {
            Some(step) if !step.changed && !self.held_back => {
                // Nothing it reads changed, and the watchers have this result.
                self.standing = self.standing.renew(
                    &self.source.db,
                    step.reads,
                    step.ts,
                    run.id,
                    &self.inv_tx,
                    started,
                );
                return true;
            }
            // The value stays in `kept`, and the text is made from it when it is told.
            Some(step) => RunResult {
                value: Value::Null,
                ts: step.ts,
                reads: step.reads,
                wrote: false,
                writes: Vec::new(),
                status: 0,
            },
            None => {
                match execute_keyed(&self.source, &run.path, run.args.clone(), &run.pseudonym).await
                {
                    Ok(result) => {
                        self.kept = self.plan.as_ref().and_then(|plan| {
                            Kept::from_run(
                                plan,
                                &self.source.catalog,
                                &result.value,
                                result.ts,
                                &result.reads,
                            )
                        });
                        result
                    }
                    Err(err) => {
                        let err = QueryError::from_run(&err);
                        // A read answers "not found" for a resource that was deleted, as REST
                        // does. It was there when the query was added, so it was deleted.
                        let err = if err.code == "not-found" && run.path.ends_with("/read") {
                            QueryError::new("deleted", err.message)
                        } else {
                            err
                        };
                        run.fail(err);
                        return false;
                    }
                }
            }
        };
        self.standing = self.standing.renew(
            &self.source.db,
            result.reads.clone(),
            result.ts,
            run.id,
            &self.inv_tx,
            started,
        );
        tracing::debug!(
            target: ENGINE,
            run = run.id,
            operation = run.path.as_str(),
            snapshot_ts = result.ts.as_u64(),
            incremental,
            overtaken = matches!(self.standing, Standing::Behind(_)),
            "live query rerun"
        );
        // At the same snapshot it is the result the watchers have: the commit that overtook the
        // last run is not in a snapshot yet, or failed.
        let news = result.ts != self.told;
        let tells = self.standing.tells(news);
        self.held_back = news && !tells;
        if tells {
            self.told = result.ts;
            let told = match self.kept.as_ref().filter(|_| incremental) {
                Some(kept) => Told::searchset(kept.text(), result.ts, result.reads),
                None => Told::new(result),
            };
            let told = Arc::new(told);
            // A result the watchers already have is not sent again.
            let same =
                matches!(run.latest(), Some(Outcome::Updated(last)) if last.text == told.text);
            if same {
                run.keep_quiet(Outcome::Updated(told));
            } else {
                run.publish(Outcome::Updated(told));
            }
        }
        true
    }
}

async fn sleep_until(due: Option<Instant>) {
    match due {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// The shared runs on `db` and how many watch each, for tests.
#[cfg(test)]
pub(crate) fn shared_runs(db: &Arc<Database>) -> Vec<usize> {
    let db = Arc::as_ptr(db) as usize;
    let mut counts: Vec<usize> = RUNS
        .lock()
        .expect("runs")
        .iter()
        .filter(|(key, _)| key.db == db)
        .filter_map(|(_, run)| run.upgrade())
        .map(|run| run.watchers.lock().expect("watchers").by_key.len())
        .collect();
    counts.sort_unstable();
    counts
}
