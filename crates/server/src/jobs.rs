//! Work that runs after `publish_commit`: Subscription delivery, bulk export, remote terminology.
//!
//! It runs as a job after the commit, not as another transaction engine.
//!
//! Bulk export is a durable job. Its row lives in the database (the `jobs` table behind
//! [`JobStore`]), not in this process, so a client can ask for the outcome after a restart, and
//! a job the restart cut off is run again.
//!
//! Subscription delivery follows the change log from a checkpoint in `feed_checkpoints`. The log is
//! gap-free below the published watermark, so it is the outbox: a restart, or a new primary after a
//! failover, matches again what the old process had not sent. Delivery is at least once. What
//! delivery learns about a Subscription is written to it as `status` and `error`.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::ws::Utf8Bytes;
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use refhir_database::feed::{self, Change, ReadLimits};
use refhir_database::sink::Stored;
use refhir_database::{Database, Transaction};
use refhir_fhir::{Catalog, ConformanceStore, Criteria, FhirError, RunError};
use refhir_persistence::{
    DocumentLogEntry, JobLease, JobStatus, JobStore, MemoryJobStore, PersistError, StoredJob,
    TimestampRange,
};
use refhir_types::{rfc3339, IndexId, Interval, Order, Timestamp};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::http::{fhir_json_public, AppState, ServerConfig};

mod hooks;
mod outbox;

pub use hooks::HookOrigin;
pub use outbox::HookRetry;

use hooks::Hooks;
use outbox::Outbox;

/// `kind` of the rows written for `$export`.
const EXPORT_KIND: &str = "export";

/// A job that has been started this many times without finishing is not started again. Each
/// start is recorded before the work begins, so a job that keeps killing the process stops after
/// this many restarts instead of crash-looping the server.
const MAX_ATTEMPTS: u32 = 3;

/// How long a server holds a job without renewing it. A server that dies mid-job is out of the
/// way after this long; a live one renews three times in that time.
const LEASE: Duration = Duration::from_secs(30);

/// The most jobs the sweep leaves running at once. Each export holds the whole log in memory, so
/// a server that finds a long queue works through it a few at a time.
const MAX_RUNNING: usize = 4;

/// How many commits one read of the log covers during an export. The store's connection is held
/// for the length of a read, and the lease heartbeat needs it too, so no read may be long.
const EXPORT_SLICE: u64 = 5_000;

/// The database-backed job table, as passed in `ServerConfig::jobs`.
#[derive(Clone)]
pub struct SharedJobStore(Arc<dyn JobStore>);

impl SharedJobStore {
    pub fn new(store: Arc<dyn JobStore>) -> Self {
        Self(store)
    }
}

impl std::fmt::Debug for SharedJobStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SharedJobStore")
    }
}

/// Runs one kind of job. It runs on a blocking thread, and it runs again from the start if the
/// process stops before it finishes, so it must be safe to repeat.
pub trait JobHandler: Send + Sync {
    /// The job's `result` on success, or the text for its `error`.
    fn run(&self, job: &StoredJob) -> Result<Value, String>;
}

impl<F> JobHandler for F
where
    F: Fn(&StoredJob) -> Result<Value, String> + Send + Sync,
{
    fn run(&self, job: &StoredJob) -> Result<Value, String> {
        self(job)
    }
}

/// Accepts jobs, records them in the [`JobStore`], and runs the ones it holds through the
/// handler registered for their `kind`.
///
/// Any number of servers can share one job table. A job is worked on by the server that holds
/// its lease: this one takes jobs nobody holds, renews the lease while the work goes on, and
/// lets go of it when the work ends. A job a stopped server was holding is taken by whichever
/// server notices its lease has run out, which the periodic sweep makes sure happens without
/// waiting for a restart.
pub struct JobRunner {
    store: Arc<dyn JobStore>,
    handlers: BTreeMap<String, Arc<dyn JobHandler>>,
    /// Who holds a job, unique to this process: a restarted server is a new owner, so it does
    /// not mistake the job its previous self was running for its own.
    owner: String,
    lease: Duration,
    /// Jobs this process is running. A job in here is not started a second time, whatever the
    /// table says about its lease.
    running: Mutex<BTreeSet<String>>,
}

impl JobRunner {
    pub fn new(store: Arc<dyn JobStore>) -> Self {
        Self::with_lease(store, LEASE)
    }

    /// A runner whose leases last `lease`. Shorter than the default only makes sense in tests.
    pub fn with_lease(store: Arc<dyn JobStore>, lease: Duration) -> Self {
        Self {
            store,
            handlers: BTreeMap::new(),
            owner: format!("{}-{}", std::process::id(), Uuid::new_v4()),
            lease,
            running: Mutex::new(BTreeSet::new()),
        }
    }

    pub fn owner(&self) -> &str {
        &self.owner
    }

    /// Handle jobs of `kind`. A later call for the same kind replaces the earlier handler.
    pub fn register(&mut self, kind: &str, handler: Arc<dyn JobHandler>) {
        self.handlers.insert(kind.to_string(), handler);
    }

    pub(crate) fn store(&self) -> &Arc<dyn JobStore> {
        &self.store
    }

    fn lease_ms(&self) -> u64 {
        u64::try_from(self.lease.as_millis()).unwrap_or(u64::MAX)
    }

    /// The time leases are measured on: the store's clock when it has one all servers share,
    /// since a lease written by one server is judged by another. Blocks.
    fn now(&self) -> u64 {
        self.store.clock_ms().ok().flatten().unwrap_or_else(now_ms)
    }

    /// Record a new job, held by this server from the start, and run it in the background. The
    /// job is in the store before this returns, so the caller can hand out its id.
    pub async fn submit(
        self: &Arc<Self>,
        kind: &str,
        request: Value,
    ) -> Result<String, PersistError> {
        if !self.handlers.contains_key(kind) {
            return Err(PersistError::Definite(format!(
                "no handler is registered for job kind {kind}"
            )));
        }
        let id = Uuid::new_v4().to_string();
        // Past the limit the job waits in the table, unleased, for the sweep to take it.
        let room = self.running.lock().expect("running").len() < MAX_RUNNING;
        let (runner, row_id, row_kind) = (self.clone(), id.clone(), kind.to_string());
        let started = tokio::task::spawn_blocking(move || {
            let lease = room.then(|| JobLease {
                owner: &runner.owner,
                ms: runner.lease_ms(),
            });
            runner
                .store
                .job_create(&row_id, &row_kind, &request, runner.now(), lease)?;
            if !room {
                return Ok(None);
            }
            runner
                .store
                .job_start(&row_id, &runner.owner, runner.now(), runner.lease_ms())
        })
        .await
        .map_err(|_| PersistError::Definite("job store worker stopped".into()))??;
        if let Some(job) = started {
            self.running.lock().expect("running").insert(job.id.clone());
            let runner = self.clone();
            tokio::task::spawn_blocking(move || runner.execute(&job));
        }
        Ok(id)
    }

    /// Start sweeping: at once, and then every third of a lease, take the jobs of the kinds
    /// this server handles that nobody holds, and run them. This is what runs again a job the
    /// last process was cut off from, and a job another server stopped working on. Start-up
    /// does not wait for any of it.
    pub fn recover(self: &Arc<Self>) {
        if tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        let every = (self.lease / 3).max(Duration::from_millis(10));
        // The sweep does not keep the runner alive: once the server that owns it is dropped, the
        // sweep ends instead of going on claiming jobs for a server that is gone.
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(every);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                let Some(runner) = weak.upgrade() else {
                    break;
                };
                let claimer = runner.clone();
                let claimed = tokio::task::spawn_blocking(move || claimer.sweep()).await;
                let Ok(claimed) = claimed else { continue };
                for job in claimed {
                    tracing::info!(
                        job = %job.id,
                        kind = %job.kind,
                        attempt = job.attempts,
                        "running a job nobody was holding"
                    );
                    let runner = runner.clone();
                    tokio::task::spawn_blocking(move || runner.execute(&job));
                }
            }
        });
    }

    /// Take the jobs nobody holds, as many as this server has room to run. Blocks.
    fn sweep(&self) -> Vec<StoredJob> {
        let busy = self.running.lock().expect("running").len();
        let room = MAX_RUNNING.saturating_sub(busy);
        if room == 0 {
            return Vec::new();
        }
        let kinds: Vec<&str> = self.handlers.keys().map(String::as_str).collect();
        match self.store.job_claim(
            &self.owner,
            &kinds,
            self.now(),
            self.lease_ms(),
            room as u32,
        ) {
            Ok(jobs) => {
                // A job this server is already running can come back here when a slow read made
                // its lease lapse. Its heartbeat keeps the lease it just took, so it is left to
                // finish rather than started again beside itself.
                let mut running = self.running.lock().expect("running");
                jobs.into_iter()
                    .filter(|job| running.insert(job.id.clone()))
                    .collect()
            }
            Err(err) => {
                tracing::error!(error = %err, "could not claim jobs");
                Vec::new()
            }
        }
    }

    /// Run `job`, which this server holds, to the end and record how it went. Blocks.
    fn execute(&self, job: &StoredJob) {
        let _running = Running {
            runner: self,
            id: &job.id,
        };
        if job.attempts > MAX_ATTEMPTS {
            let message = format!("gave up after {} interrupted attempts", job.attempts - 1);
            self.finish(&job.id, JobStatus::Failed, None, Some(&message));
            return;
        }
        let Some(handler) = self.handlers.get(&job.kind) else {
            let message = format!("no handler for job kind {}", job.kind);
            self.finish(&job.id, JobStatus::Failed, None, Some(&message));
            return;
        };
        // The lease is renewed on its own thread for as long as the work goes on.
        let (outcome, still_held) = std::thread::scope(|scope| {
            let (stop, stopped) = std::sync::mpsc::channel::<()>();
            let beat = scope.spawn(|| self.hold(&job.id, stopped));
            let outcome = std::panic::catch_unwind(AssertUnwindSafe(|| handler.run(job)))
                .unwrap_or_else(|_| Err("job handler panicked".to_string()));
            drop(stop);
            (outcome, beat.join().unwrap_or(true))
        });
        if !still_held {
            tracing::warn!(
                job = %job.id,
                "lost the lease on a job while running it; another server holds it now"
            );
        }
        match outcome {
            Ok(result) => self.finish(&job.id, JobStatus::Completed, Some(&result), None),
            Err(message) => self.finish(&job.id, JobStatus::Failed, None, Some(&message)),
        }
    }

    /// Renew the lease on `id` every third of a lease until `stopped` closes. Returns whether
    /// it was still held when it stopped.
    fn hold(&self, id: &str, stopped: std::sync::mpsc::Receiver<()>) -> bool {
        loop {
            match stopped.recv_timeout(self.lease / 3) {
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    match self
                        .store
                        .job_renew(id, &self.owner, self.now(), self.lease_ms())
                    {
                        Ok(true) => {}
                        Ok(false) => return false,
                        // A failed renewal is tried again; the lease has time to spare.
                        Err(err) => {
                            tracing::warn!(job = %id, error = %err, "could not renew a job lease")
                        }
                    }
                }
                _ => return true,
            }
        }
    }

    fn finish(&self, id: &str, status: JobStatus, result: Option<&Value>, error: Option<&str>) {
        match self
            .store
            .job_finish(id, &self.owner, status, result, error, self.now())
        {
            Ok(true) => {}
            Ok(false) => tracing::warn!(
                job = %id,
                "not recording the outcome of a job this server no longer holds"
            ),
            // The lease runs out, and the job is run again.
            Err(err) => tracing::error!(job = %id, error = %err, "could not record job outcome"),
        }
    }
}

/// Takes a job off the running list when its execution ends, however it ends.
struct Running<'a> {
    runner: &'a JobRunner,
    id: &'a str,
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.runner.running.lock().expect("running").remove(self.id);
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// Build the runner for a server, register what it can run, and start sweeping for jobs.
pub(crate) fn start(
    db: &Arc<Database>,
    catalog: &Arc<std::sync::RwLock<Catalog>>,
    config: &ServerConfig,
) -> Arc<JobRunner> {
    let store = match &config.jobs {
        Some(shared) => shared.0.clone(),
        None => {
            tracing::warn!(
                "no durable job store configured: jobs live in memory and are lost on restart"
            );
            Arc::new(MemoryJobStore::default())
        }
    };
    let mut runner = JobRunner::new(store);
    runner.register(
        EXPORT_KIND,
        Arc::new(ExportHandler {
            db: db.clone(),
            catalog: catalog.clone(),
            dir: PathBuf::from(&config.export_dir),
            objects: config.objects.clone(),
        }),
    );
    let runner = Arc::new(runner);
    // Only the primary runs jobs, and sweeps for the ones another primary was cut off from. A
    // replica keeps no files of its own and hands every job request to the primary.
    if !db.is_read_only() {
        runner.recover();
        if let Some(objects) = &config.objects {
            start_object_sweep(objects);
        }
    }
    runner
}

/// How long to wait before the store is asked again for the objects that were in it already.
const RECORD_RETRY: std::time::Duration = std::time::Duration::from_secs(60);

/// Records the size of each `Binary` object that was in the store before sizes were recorded, once.
/// Then deletes orphaned objects every `sweep_interval`, until the tenant's objects are let go.
fn start_object_sweep(objects: &Arc<refhir_fhir::Objects>) {
    let schedule = objects.sweep_schedule();
    let objects = Arc::downgrade(objects);
    let spawned = std::thread::Builder::new()
        .name("refhir-object-sweep".into())
        .spawn(move || {
            loop {
                let Some(objects) = objects.upgrade() else {
                    return;
                };
                let Err(err) = objects.record_existing() else {
                    break;
                };
                tracing::warn!(
                    prefix = objects.prefix(),
                    error = %err,
                    "the size of the Binary objects in the store is not known yet; asking again \
                     later"
                );
                drop(objects);
                std::thread::sleep(RECORD_RETRY);
            }
            let Some((every, grace)) = schedule else {
                return;
            };
            loop {
                std::thread::sleep(every);
                let Some(objects) = objects.upgrade() else {
                    return;
                };
                match objects.sweep(grace) {
                    Ok(swept) if swept.deleted > 0 => tracing::info!(
                        prefix = objects.prefix(),
                        deleted = swept.deleted,
                        listed = swept.listed,
                        "deleted orphaned Binary objects"
                    ),
                    Ok(_) => {}
                    Err(err) => tracing::warn!(
                        prefix = objects.prefix(),
                        error = %err,
                        "the orphaned Binary object sweep failed; it runs again later"
                    ),
                }
            }
        });
    if let Err(err) = spawned {
        tracing::error!("could not start the object sweep: {err}");
    }
}

/// Runs what follows a commit (hooks, Subscription deliveries, terminology fetches) for one
/// server's database until `stop` says that server is no longer served.
#[allow(clippy::too_many_arguments)]
pub fn attach(
    db: Arc<Database>,
    catalog: Arc<std::sync::RwLock<Catalog>>,
    store: Arc<dyn ConformanceStore>,
    config: &ServerConfig,
    sockets: Arc<Sockets>,
    health: Arc<DeliveryHealth>,
    stop: crate::http::Stop,
) {
    // Read before the listener is there, so no commit falls between the two.
    let done = db.latest_ts();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    db.on_commit(tx);
    let urls = config.terminology_urls.clone();
    if tokio::runtime::Handle::try_current().is_err() {
        return;
    }
    let relay = Arc::new(Relay {
        db,
        catalog,
        store,
        sockets,
        progress: Mutex::new(Progress {
            done,
            watches: None,
            resumed: false,
        }),
        outbox: Outbox::default(),
        ended: AtomicBool::new(false),
        hooks: Hooks::new(
            config.subscription_private_endpoints,
            &config.subscription_allowed_endpoints,
        ),
        retry: config.subscription_retry,
        saved: Mutex::new(Saved::default()),
        health,
        terminology_seen: Mutex::new(BTreeMap::new()),
        terminology_at: Mutex::new(None),
        #[cfg(test)]
        commit_reads: AtomicUsize::new(0),
    });
    #[cfg(test)]
    let probe = config.delivery.clone();
    #[cfg(test)]
    probe.watch(&relay);
    tokio::spawn(async move {
        let _end = EndOnDrop(relay.clone());
        let mut ticker = tokio::time::interval(Duration::from_secs(2));
        // Whether the last step was one: there may be more to deliver, with no commit to say so.
        let mut more = false;
        loop {
            tokio::select! {
                // The relay holds the database, so this task, not the database, has to end it.
                _ = stop.stopped() => {
                    let relay = relay.clone();
                    let _ = tokio::task::spawn_blocking(move || save_progress(&relay, true)).await;
                    break;
                }
                // A step delivers whatever has been committed, and not only the commit that woke
                // it, so the others that are waiting say nothing new.
                Some(_) = rx.recv(), if !more => while rx.try_recv().is_ok() {},
                _ = std::future::ready(()), if more => {}
                _ = ticker.tick() => {}
            }
            let relay = relay.clone();
            let urls = urls.clone();
            #[cfg(test)]
            let probe = probe.clone();
            more = tokio::task::spawn_blocking(move || {
                #[cfg(test)]
                let _step = probe.steps.blocking_lock();
                if !resume(&relay) {
                    return false;
                }
                let delivered = deliver_subscriptions(&relay);
                #[cfg(test)]
                let sending = !probe.unsent.load(Ordering::Relaxed);
                #[cfg(not(test))]
                let sending = true;
                if sending {
                    outbox::run(&relay);
                }
                save_progress(&relay, false);
                if delivered && !urls.is_empty() {
                    fetch_terminology(&relay, &urls);
                }
                delivered
            })
            .await
            .unwrap_or(true);
        }
    });
}

/// Ends the sending of a relay with the task that runs it, however that ends: a thread between two
/// notifications sends no more, and lets go of the database.
struct EndOnDrop(Arc<Relay>);

impl Drop for EndOnDrop {
    fn drop(&mut self) {
        self.0.ended.store(true, Ordering::Relaxed);
    }
}

/// How a test holds delivery back, and knows when it is done.
#[cfg(test)]
#[derive(Clone, Default)]
pub struct DeliveryProbe {
    /// Held for each step. While a test has it, nothing is matched.
    steps: Arc<tokio::sync::Mutex<()>>,
    /// Whether what is matched is left waiting instead of sent.
    unsent: Arc<AtomicBool>,
    relay: Arc<std::sync::OnceLock<std::sync::Weak<Relay>>>,
}

#[cfg(test)]
impl std::fmt::Debug for DeliveryProbe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DeliveryProbe")
    }
}

#[cfg(test)]
impl DeliveryProbe {
    fn watch(&self, relay: &Arc<Relay>) {
        let _ = self.relay.set(Arc::downgrade(relay));
    }

    /// Matches nothing until what this returns is dropped.
    pub(crate) async fn hold(&self) -> tokio::sync::OwnedMutexGuard<()> {
        self.steps.clone().lock_owned().await
    }

    /// Sends nothing until it is called again with `false`.
    pub(crate) fn hold_sending(&self, held: bool) {
        self.unsent.store(held, Ordering::Relaxed);
    }

    /// Returns once `done` is true of the relay between two steps, with all commits matched.
    async fn until(&self, what: &str, done: impl Fn(&Relay) -> bool) {
        let relay = self.relay.get().and_then(std::sync::Weak::upgrade);
        let relay = relay.expect("delivery runs");
        for _ in 0..1_500 {
            {
                let _step = self.steps.lock().await;
                let matched = relay.progress.lock().expect("progress").done;
                if matched >= relay.db.latest_ts() && done(&relay) {
                    return;
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("delivery never {what}");
    }

    /// Returns once everything committed has been matched.
    pub(crate) async fn matched(&self) {
        self.until("matched every commit", |_| true).await;
    }

    /// Returns once everything committed has been matched and sent, and any status that was decided
    /// on is written. Notifications that wait for their next attempt are left waiting.
    pub(crate) async fn caught_up(&self) {
        self.until("caught up", |relay| relay.outbox.is_idle())
            .await;
    }

    /// How many delivery steps read commits from the log.
    pub(crate) fn commit_reads(&self) -> usize {
        let relay = self.relay.get().and_then(std::sync::Weak::upgrade);
        relay.map_or(0, |relay| relay.commit_reads.load(Ordering::Relaxed))
    }

    /// Whether some Subscription has more to be sent than is held for it.
    pub(crate) fn is_behind(&self) -> bool {
        let relay = self.relay.get().and_then(std::sync::Weak::upgrade);
        relay.is_some_and(|relay| relay.outbox.is_behind())
    }
}

/// Who asks for an export (see `http::export_caller`).
pub struct ExportCaller {
    /// The client and user of the token, as text; `None` where there is no token.
    pub owner: Option<String>,
    /// The scopes the caller is held to, by a token or `X-Refhir-Access`; `None` where neither is.
    pub scopes: Option<Vec<String>>,
}

/// How long a finished export's file is kept. Files older than this are removed when the next
/// export is asked for, so repeated exports do not fill the disk.
const EXPORT_RETENTION: Duration = Duration::from_secs(24 * 60 * 60);

/// How long a signed URL to an export file works. Each status request signs a new one.
const EXPORT_URL_TTL: Duration = Duration::from_secs(60 * 60);

pub async fn accept_export(
    app: &AppState,
    caller: &ExportCaller,
    type_name: Option<String>,
    id: Option<String>,
    body: &[u8],
) -> Response {
    let _ = body;
    // Export jobs are run, and their files kept, by the primary: a replica sends all of it there.
    if app.db.is_read_only() {
        return crate::cluster::read_only_response(crate::cluster::READ_ONLY_MESSAGE);
    }
    if !export_allowed(app.config.tenant.as_deref(), caller.owner.as_deref()) {
        let mut response = fhir_json_public(
            StatusCode::TOO_MANY_REQUESTS,
            json!({"resourceType": "OperationOutcome", "issue": [{"severity": "error", "code": "throttled", "diagnostics": format!("no more than {EXPORTS_PER_HOUR} exports an hour")}]}),
        );
        response.headers_mut().insert(
            header::RETRY_AFTER,
            axum::http::HeaderValue::from_static("600"),
        );
        return response;
    }
    // The job is in the database before the 202 goes out, so the id always resolves later. It
    // records who asked and what they may read, so that it holds only that, and only they see it.
    let request = json!({
        "type": type_name,
        "id": id,
        "owner": caller.owner,
        "scopes": caller.scopes,
    });
    let job_id = match app.jobs.submit(EXPORT_KIND, request).await {
        Ok(job_id) => job_id,
        Err(err) => {
            tracing::error!(error = %err, "could not record export job");
            return fhir_json_public(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"resourceType": "OperationOutcome", "issue": [{"severity": "error", "code": "exception", "diagnostics": "export could not be recorded"}]}),
            );
        }
    };
    let mut response = fhir_json_public(
        StatusCode::ACCEPTED,
        json!({
            "resourceType": "OperationOutcome",
            "issue": [{"severity": "information", "code": "informational", "diagnostics": "export accepted"}]
        }),
    );
    let base = app.public_url();
    let base = base.as_deref().unwrap_or("");
    if let Ok(location) = format!("{base}/export/{job_id}").parse() {
        response
            .headers_mut()
            .insert(header::CONTENT_LOCATION, location);
    }
    response
}

/// How many exports one caller may start in an hour. Each reads the whole store and writes a file,
/// so without a limit a client could keep the server busy and fill its disk.
const EXPORTS_PER_HOUR: usize = 20;

/// Whether the caller (the client and user, in this tenant) may start another export now, and
/// if so, counts this one. Kept in memory: a restart forgets it.
fn export_allowed(tenant: Option<&str>, owner: Option<&str>) -> bool {
    static STARTED: std::sync::OnceLock<Mutex<BTreeMap<String, Vec<std::time::Instant>>>> =
        std::sync::OnceLock::new();
    let key = format!("{}\u{0}{}", tenant.unwrap_or(""), owner.unwrap_or(""));
    let hour = Duration::from_secs(60 * 60);
    let now = std::time::Instant::now();
    let mut started = STARTED
        .get_or_init(Default::default)
        .lock()
        .expect("exports");
    started.retain(|_, times| {
        times.retain(|time| now.duration_since(*time) < hour);
        !times.is_empty()
    });
    let times = started.entry(key).or_default();
    if times.len() >= EXPORTS_PER_HOUR {
        return false;
    }
    times.push(now);
    true
}

/// Removes the finished export files in `dir` that are older than `age`.
fn remove_old_exports(dir: &Path, age: Duration) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("ndjson") {
            continue;
        }
        let old = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|elapsed| elapsed > age);
        if old {
            let _ = fs::remove_file(path);
        }
    }
}

pub async fn status(app: &AppState, caller: &ExportCaller, job: &str) -> Response {
    // Export jobs are run, and their files kept, by the primary: a replica sends all of it there.
    if app.db.is_read_only() {
        return crate::cluster::read_only_response(crate::cluster::READ_ONLY_MESSAGE);
    }
    match export_job(app, caller, job).await {
        Ok(job) => (
            StatusCode::OK,
            Json(status_body(&job, app.config.objects.as_deref())),
        )
            .into_response(),
        Err(response) => response,
    }
}

pub async fn file(app: &AppState, caller: &ExportCaller, job: &str) -> Response {
    // Export jobs are run, and their files kept, by the primary: a replica sends all of it there.
    if app.db.is_read_only() {
        return crate::cluster::read_only_response(crate::cluster::READ_ONLY_MESSAGE);
    }
    let Ok(job) = export_job(app, caller, job).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    // Only a completed job has a finished file, and its result names it. The directory is the
    // configured one, so this works after a restart.
    let Some(name) = job
        .result
        .as_ref()
        .filter(|_| job.status == JobStatus::Completed)
        .and_then(|result| result.get("file"))
        .and_then(Value::as_str)
        .and_then(|name| Path::new(name).file_name())
    else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if let Some(objects) = &app.config.objects {
        if let Some(key) = job
            .result
            .as_ref()
            .and_then(|result| result.get("object"))
            .and_then(Value::as_str)
        {
            return stored_file(objects.clone(), refhir_fhir::BlobKey::new(key)).await;
        }
    }
    let path = PathBuf::from(&app.config.export_dir).join(name);
    // Sent as it is read, so a large export is not held in memory whole.
    let Ok(file) = tokio::fs::File::open(path).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let chunks = futures_util::stream::unfold(file, |mut file| async move {
        let mut buffer = vec![0_u8; 64 * 1024];
        match tokio::io::AsyncReadExt::read(&mut file, &mut buffer).await {
            Ok(0) => None,
            Ok(read) => {
                buffer.truncate(read);
                Some((
                    Ok::<_, std::io::Error>(axum::body::Bytes::from(buffer)),
                    file,
                ))
            }
            Err(err) => Some((Err(err), file)),
        }
    });
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/fhir+ndjson")],
        axum::body::Body::from_stream(chunks),
    )
        .into_response()
}

/// An export file in the store: a redirect to a signed URL, or the bytes when the store cannot
/// sign one.
async fn stored_file(objects: Arc<refhir_fhir::Objects>, key: refhir_fhir::BlobKey) -> Response {
    let opened = tokio::task::spawn_blocking(move || {
        match objects.store().signed_url(&key, EXPORT_URL_TTL) {
            Some(url) => Ok(Err(url)),
            None => objects.store().get(&key).map(Ok),
        }
    })
    .await;
    let reader = match opened {
        Ok(Ok(Ok(reader))) => reader,
        Ok(Ok(Err(url))) => return redirect(&url),
        Ok(Err(refhir_fhir::BlobError::NotFound)) => return StatusCode::NOT_FOUND.into_response(),
        Ok(Err(err)) => {
            tracing::warn!(error = %err, "could not read an export file from the store");
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/fhir+ndjson")],
        axum::body::Body::from_stream(read_stream(reader)),
    )
        .into_response()
}

/// A `307` to `url`, which holds its own credentials and so is not cached.
pub(crate) fn redirect(url: &str) -> Response {
    let Ok(location) = axum::http::HeaderValue::from_str(url) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let mut response = StatusCode::TEMPORARY_REDIRECT.into_response();
    response.headers_mut().insert(header::LOCATION, location);
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    response
}

/// A blocking reader as a body stream, up to 256 KiB at a time, read on blocking threads.
pub(crate) fn read_stream(
    reader: Box<dyn std::io::Read + Send>,
) -> impl futures_util::Stream<Item = Result<axum::body::Bytes, std::io::Error>> {
    futures_util::stream::unfold(Some(reader), |reader| async move {
        let mut reader = reader?;
        let read = tokio::task::spawn_blocking(move || {
            use std::io::Read as _;
            let mut buffer = vec![0_u8; 256 * 1024];
            let read = reader.read(&mut buffer);
            (reader, buffer, read)
        })
        .await;
        match read {
            Ok((_, _, Ok(0))) => None,
            Ok((reader, mut buffer, Ok(read))) => {
                buffer.truncate(read);
                Some((Ok(axum::body::Bytes::from(buffer)), Some(reader)))
            }
            Ok((_, _, Err(err))) => Some((Err(err), None)),
            Err(err) => Some((Err(std::io::Error::other(err.to_string())), None)),
        }
    })
}

/// The export job with this id, or the response to send when there is none. A job someone else
/// asked for is not there, as far as the caller can tell.
async fn export_job(
    app: &AppState,
    caller: &ExportCaller,
    id: &str,
) -> Result<StoredJob, Response> {
    let runner = app.jobs.clone();
    let id = id.to_string();
    let found = tokio::task::spawn_blocking(move || runner.store().job_get(&id))
        .await
        .map_err(|_| PersistError::Definite("job store worker stopped".into()))
        .and_then(|found| found);
    let owner = |job: &StoredJob| {
        job.request
            .get("owner")
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    // An export holds what the caller who asked could read. One held to fewer scopes, by a token or
    // by `X-Refhir-Access`, does not get it, and one that records no scopes holds everything.
    let covered = |job: &StoredJob| {
        let asked = job.request.get("scopes").and_then(Value::as_array);
        match (&caller.scopes, asked) {
            (None, _) => true,
            (Some(_), None) => false,
            (Some(held), Some(asked)) => asked.iter().all(|scope| {
                held.iter()
                    .any(|held| scope.as_str() == Some(held.as_str()))
            }),
        }
    };
    match found {
        Ok(Some(job))
            if job.kind == EXPORT_KIND && owner(&job) == caller.owner && covered(&job) =>
        {
            Ok(job)
        }
        Ok(_) => Err(fhir_json_public(
            StatusCode::NOT_FOUND,
            json!({"resourceType": "OperationOutcome", "issue": [{"severity": "error", "code": "not-found", "diagnostics": "export job was not found"}]}),
        )),
        Err(err) => {
            tracing::error!(error = %err, "could not read export job");
            Err(fhir_json_public(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"resourceType": "OperationOutcome", "issue": [{"severity": "error", "code": "exception", "diagnostics": "export job could not be read"}]}),
            ))
        }
    }
}

/// `status` is `accepted`, `running`, `completed` or `error`. The table calls a failed job
/// `failed`; the API keeps the word it has always used for it.
///
/// A completed export in a store that signs URLs also lists its file as a signed URL, which
/// needs no access token (`requiresAccessToken: false` in the bulk data specification).
fn status_body(job: &StoredJob, objects: Option<&refhir_fhir::Objects>) -> Value {
    let status = match job.status {
        JobStatus::Failed => "error",
        other => other.as_str(),
    };
    let mut body = json!({
        "id": job.id,
        "status": status,
        "error": job.error,
        "kind": job.kind,
        "createdAt": rfc3339(job.created_ms),
        "completedAt": job.completed_ms.map(rfc3339),
    });
    if let Some(objects) = objects {
        let signed = job
            .result
            .as_ref()
            .filter(|_| job.status == JobStatus::Completed)
            .and_then(|result| result.get("object"))
            .and_then(Value::as_str)
            .and_then(|key| {
                objects
                    .store()
                    .signed_url(&refhir_fhir::BlobKey::new(key), EXPORT_URL_TTL)
            });
        if let Some(url) = signed {
            let mut file = json!({"url": url});
            if let Some(type_name) = job.request.get("type").and_then(Value::as_str) {
                file["type"] = json!(type_name);
            }
            body["requiresAccessToken"] = json!(false);
            body["output"] = json!([file]);
        }
    }
    body
}

/// Writes `{job id}.ndjson` under the export directory. It rewrites the file from scratch, so
/// running it again after an interruption is safe.
struct ExportHandler {
    db: Arc<Database>,
    catalog: Arc<std::sync::RwLock<Catalog>>,
    dir: PathBuf,
    /// When set, the finished file goes to the store instead of `dir`.
    objects: Option<Arc<refhir_fhir::Objects>>,
}

impl JobHandler for ExportHandler {
    fn run(&self, job: &StoredJob) -> Result<Value, String> {
        let type_name = job.request.get("type").and_then(Value::as_str);
        let id = job.request.get("id").and_then(Value::as_str);
        let scopes: Option<Vec<String>> =
            job.request
                .get("scopes")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|item| item.as_str().map(str::to_string))
                        .collect()
                });
        fs::create_dir_all(&self.dir).map_err(|err| err.to_string())?;
        match &self.objects {
            None => remove_old_exports(&self.dir, EXPORT_RETENTION),
            Some(objects) => {
                if let Err(err) = objects.remove_old_exports(EXPORT_RETENTION) {
                    tracing::warn!(error = %err, "could not remove old export files from the store");
                }
            }
        }
        let file = format!("{}.ndjson", job.id);
        // Each attempt writes a file of its own and moves it into place when it is whole, so an
        // attempt that lost its lease cannot interleave with the one that took over, and a
        // reader never sees a half-written export.
        let part = self.dir.join(format!("{}.{}.part", job.id, job.attempts));
        let written = write_export(
            &self.db,
            &self.catalog,
            type_name,
            id,
            scopes.as_deref(),
            &part,
        );
        let placed = match &self.objects {
            None => written
                .and_then(|()| {
                    fs::rename(&part, self.dir.join(&file)).map_err(|err| err.to_string())
                })
                .map(|()| None),
            Some(objects) => written.and_then(|()| store_export(objects, &part, &file)),
        };
        if placed.is_err() {
            let _ = fs::remove_file(&part);
        }
        match placed? {
            None => Ok(json!({"file": file})),
            Some(key) => Ok(json!({"file": file, "object": key})),
        }
    }
}

/// How many times an export file is sent to the store before the job fails, and how long it waits
/// first. The job keeps its lease while it waits.
const STORE_ATTEMPTS: u32 = 5;
const STORE_BACKOFF: Duration = Duration::from_secs(1);

/// Sends the finished file at `part` to the store as `file`. The job is completed only after this
/// returns. Returns the object's key.
fn store_export(
    objects: &refhir_fhir::Objects,
    part: &Path,
    file: &str,
) -> Result<Option<String>, String> {
    let key = objects.export_key(file);
    let mut wait = STORE_BACKOFF;
    for attempt in 1..=STORE_ATTEMPTS {
        match objects.put_file(&key, part, "application/fhir+ndjson") {
            Ok(()) => {
                let _ = fs::remove_file(part);
                return Ok(Some(key.as_str().to_string()));
            }
            Err(err) if attempt == STORE_ATTEMPTS => {
                return Err(format!("the export file could not be stored: {err}"))
            }
            Err(err) => {
                tracing::warn!(error = %err, attempt, "could not store an export file; trying again");
                std::thread::sleep(wait);
                wait *= 2;
            }
        }
    }
    unreachable!("the last attempt returns")
}

/// Writes every resource `db` holds now, its current version, one per line, to `path`: what a
/// system-level `$export` writes. For a tenant that is about to be deleted.
pub fn export_everything(
    db: &Database,
    catalog: &std::sync::RwLock<Catalog>,
    path: &Path,
) -> Result<(), String> {
    write_export(db, catalog, None, None, None, path)
}

/// How many documents the second pass of an export reads at once.
const EXPORT_BATCH: usize = 500;

/// The first pass finds the current version of each document the export may hold, keeping only
/// its key. The second reads those documents again in batches and writes them as it goes, so no
/// more than one batch of bodies is held at a time.
fn write_export(
    db: &Database,
    catalog: &std::sync::RwLock<Catalog>,
    type_name: Option<&str>,
    id: Option<&str>,
    scopes: Option<&[String]>,
    path: &Path,
) -> Result<(), String> {
    let snapshot = db.latest_ts();
    let end = snapshot
        .succ()
        .map_err(|_| "timestamp overflow".to_string())?;
    let mut kept = BTreeSet::new();
    let mut allowed = BTreeMap::<String, bool>::new();
    // The log is read a slice of commits at a time rather than in one query: the store holds its
    // connection for the length of a read, and the lease heartbeat needs it between slices.
    // Binary content stays in the object store: only the keys are wanted here.
    let mut start = Timestamp::ZERO;
    while start < end {
        let stop = Timestamp::from_u64(start.as_u64().saturating_add(EXPORT_SLICE))
            .map_or(end, |next| next.min(end));
        let rows = refhir_fhir::with_object_references(|| {
            db.reader().load_documents(
                TimestampRange {
                    start_inclusive: start,
                    end_exclusive: stop,
                },
                Order::Asc,
            )
        })
        .map_err(|err| err.to_string())?;
        let catalog = catalog.read().expect("catalog");
        for row in rows {
            let tablet = row.id.tablet.as_str();
            let may = match allowed.get(tablet) {
                Some(may) => *may,
                None => {
                    let may = export_may_hold(&catalog, tablet, type_name, id, scopes);
                    allowed.insert(tablet.to_string(), may);
                    may
                }
            };
            if !may {
                continue;
            }
            if row.value.is_none() {
                kept.remove(&row.id);
            } else {
                kept.insert(row.id);
            }
        }
        start = stop;
    }
    let reader = db.reader();
    let members = match (type_name, id) {
        (Some("Group"), Some(id)) => {
            let group = kept
                .iter()
                .find(|doc| doc.tablet.as_str() == "Group" && doc.id_str() == Some(id))
                .cloned();
            let text = match group {
                Some(group) => reader
                    .latest_documents(&[group], snapshot)
                    .map_err(|err| err.to_string())?
                    .into_iter()
                    .flatten()
                    .next()
                    .and_then(|entry| entry.value),
                None => None,
            };
            group_members(text.as_deref())
        }
        _ => Vec::new(),
    };
    let mut file = create_private(path).map_err(|err| err.to_string())?;
    // A Binary with a `securityContext` is read as the resource it names is; that is looked up
    // when the export first meets one.
    let mut lookup = None;
    let kept: Vec<_> = kept.into_iter().collect();
    for batch in kept.chunks(EXPORT_BATCH) {
        let found = reader
            .latest_documents(batch, snapshot)
            .map_err(|err| err.to_string())?;
        let catalog = catalog.read().expect("catalog");
        for entry in found.into_iter().flatten() {
            let Some(text) = entry.value.as_deref() else {
                continue;
            };
            let tablet = entry.id.tablet.as_str();
            if !export_keeps(
                &catalog,
                tablet,
                entry.id.id_str().unwrap_or(""),
                text,
                type_name,
                id,
                &members,
            ) {
                continue;
            }
            // Base64 content has no quotes, so a Binary without the field is not parsed to find out.
            if let Some(scopes) =
                scopes.filter(|_| tablet == "Binary" && text.contains("\"securityContext\""))
            {
                let resource: serde_json::Value =
                    serde_json::from_str(text).map_err(|err| err.to_string())?;
                let tx = lookup.get_or_insert_with(|| db.begin());
                if !refhir_fhir::binary_readable(tx, &catalog, scopes, &resource)
                    .map_err(|err| err.to_string())?
                {
                    continue;
                }
            }
            writeln!(file, "{text}").map_err(|err| err.to_string())?;
        }
    }
    // The job is recorded as completed next; the file must not lag behind that.
    file.sync_all().map_err(|err| err.to_string())?;
    Ok(())
}

/// A new file that only this server's user can read: an export holds clinical records.
fn create_private(path: &Path) -> std::io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

/// Whether an export may hold documents of `tablet` at all, before any is read. Only the types
/// the caller may read all of: a scope limited by a search is not applied to an export, so it
/// does not let one hold that type.
fn export_may_hold(
    catalog: &Catalog,
    tablet: &str,
    type_name: Option<&str>,
    focus: Option<&str>,
    scopes: Option<&[String]>,
) -> bool {
    if let Some(scopes) = scopes {
        if !scopes
            .iter()
            .any(|scope| !scope.contains('?') && refhir_fhir::scope_allows(scope, tablet, "read"))
        {
            return false;
        }
    }
    if catalog.sdc_archiver() && tablet == "QuestionnaireResponse" {
        return false;
    }
    match (type_name, focus) {
        (None, _) => true,
        (Some("Group"), None) => tablet == "Group",
        (Some("Group" | "Patient"), _) => {
            tablet == "Group" || tablet == "Patient" || in_patient_compartment(catalog, tablet)
        }
        (Some(type_name), _) => tablet == type_name,
    }
}

/// The ids of the patients a Group's `member` entries name.
fn group_members(text: Option<&str>) -> Vec<String> {
    let Some(text) = text else {
        return Vec::new();
    };
    let Ok(group) = serde_json::from_str::<Value>(text) else {
        return Vec::new();
    };
    let mut patients = Vec::new();
    let Some(members) = group.get("member").and_then(|value| value.as_array()) else {
        return patients;
    };
    for member in members {
        let Some(reference) = member
            .pointer("/entity/reference")
            .and_then(|value| value.as_str())
        else {
            continue;
        };
        if let Some(patient) = reference
            .rsplit_once('/')
            .filter(|(type_name, _)| *type_name == "Patient" || type_name.ends_with("/Patient"))
            .map(|(_, id)| id.to_string())
        {
            patients.push(patient);
        }
    }
    patients
}

fn export_keeps(
    catalog: &Catalog,
    tablet: &str,
    id: &str,
    text: &str,
    type_name: Option<&str>,
    focus: Option<&str>,
    group_patients: &[String],
) -> bool {
    if catalog.sdc_archiver() && tablet == "QuestionnaireResponse" {
        return false;
    }
    let Some(type_name) = type_name else {
        return true;
    };
    if type_name == "Group" {
        if focus.is_none() {
            return tablet == "Group";
        }
        if tablet == "Group" && Some(id) == focus {
            return true;
        }
        return group_patients
            .iter()
            .any(|patient| patient_export(catalog, tablet, id, text, patient));
    }
    if type_name == "Patient" {
        let Some(patient) = focus else {
            return tablet == "Patient" || in_patient_compartment(catalog, tablet);
        };
        return patient_export(catalog, tablet, id, text, patient);
    }
    tablet == type_name
}

fn patient_export(catalog: &Catalog, tablet: &str, id: &str, text: &str, patient: &str) -> bool {
    if tablet == "Patient" {
        return id == patient;
    }
    if !in_patient_compartment(catalog, tablet) {
        return false;
    }
    let Ok(resource) = serde_json::from_str::<Value>(text) else {
        return false;
    };
    let Some(compartment) = catalog.compartment("Patient") else {
        return false;
    };
    let Some(params) = compartment.params_for(tablet) else {
        return false;
    };
    params
        .iter()
        .any(|name| field_references(resource.get(name), patient))
}

fn in_patient_compartment(catalog: &Catalog, tablet: &str) -> bool {
    catalog
        .compartment("Patient")
        .is_some_and(|compartment| compartment.params_for(tablet).is_some())
}

fn field_references(value: Option<&Value>, patient: &str) -> bool {
    match value {
        Some(Value::Array(items)) => items
            .iter()
            .any(|item| field_references(Some(item), patient)),
        Some(Value::Object(map)) => map
            .get("reference")
            .and_then(|item| item.as_str())
            .is_some_and(|reference| {
                reference == format!("Patient/{patient}")
                    || reference.ends_with(&format!("/Patient/{patient}"))
            }),
        _ => false,
    }
}

/// Where delivery has got to in the log of commits.
struct Progress {
    /// Everything committed up to here has been matched, and its notifications sent or put in a
    /// lane.
    done: Timestamp,
    /// Whether `done` and the lanes were read back from `feed_checkpoints`.
    resumed: bool,
    /// The Subscriptions as they were at `done`, once they have been read. The commits that come
    /// after keep them up to date, so they are not read again.
    watches: Option<Watches>,
}

/// The Subscriptions at one commit, by id.
type Watches = BTreeMap<String, Watch>;

/// What a Subscription asks for.
struct Watch {
    /// The type its `criteria` name.
    type_name: String,
    criteria: String,
    /// What is stored, for its channel.
    subscription: Value,
    /// [`channel_of`] the Subscription.
    channel: u64,
}

/// Where a Subscription's notifications go and what it matches. A notification made under one
/// value is not sent once the Subscription has another.
fn channel_of(subscription: &Value) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    let text = |pointer: &str| subscription.pointer(pointer).and_then(Value::as_str);
    text("/channel/type").hash(&mut hasher);
    text("/channel/endpoint").hash(&mut hasher);
    text("/criteria").hash(&mut hasher);
    hasher.finish()
}

/// Most commits a lane that is behind matches again in one turn.
const DELIVERY_STEP: u64 = 64;

/// The most resources one step reads from the log. A commit is never split.
const STEP_DOCUMENTS: usize = 1000;

/// One notification: the commit it comes from, its event id, and the resource it carries.
#[derive(Clone)]
pub(super) struct Note {
    ts: Timestamp,
    /// The same however often it is sent: the commit, and the version of the resource.
    event: Arc<str>,
    body: Utf8Bytes,
    /// When it was matched.
    at: Instant,
    /// [`channel_of`] the Subscription at the commit.
    channel: u64,
}

/// The header that carries a rest-hook notification's event id.
pub const EVENT_HEADER: &str = "X-Refhir-Event-Id";

/// The sink name delivery keeps its checkpoint under in `feed_checkpoints`.
const SINK: &str = "subscriptions";

/// The least time between two writes of the checkpoint.
const SAVE_EVERY: Duration = Duration::from_secs(1);

/// The notifications of a step, by Subscription id, each Subscription's in commit order.
type Notifications = BTreeMap<String, Vec<Note>>;

/// A Subscription as it is now, and what it is sent.
type Sending = (Value, Vec<Note>);

/// The Subscriptions whose criteria the server cannot search by, by id: each as it was when that
/// was found, and why.
type Refused = BTreeMap<String, (Value, String)>;

/// Whether the resource of a Subscription says it is not to be delivered.
fn is_off(subscription: &Value) -> bool {
    subscription.get("status").and_then(Value::as_str) == Some("off")
}

/// Whether its last notification failed for good.
fn is_in_error(subscription: &Value) -> bool {
    subscription.get("status").and_then(Value::as_str) == Some("error")
}

/// Whether its `error` already gives `reason`, after the time [`failure`] puts before it. It may
/// have been cut short.
fn says(subscription: &Value, reason: &str) -> bool {
    is_in_error(subscription)
        && subscription
            .get("error")
            .and_then(Value::as_str)
            .and_then(|error| error.split_once(": "))
            .is_some_and(|(_, said)| !said.is_empty() && reason.starts_with(said))
}

fn channel_type(subscription: &Value) -> Option<&str> {
    subscription
        .pointer("/channel/type")
        .and_then(Value::as_str)
}

/// Keeps `watches` as the Subscription `id` was written, or deleted (`None`).
fn watch(watches: &mut Watches, id: &str, subscription: Option<Value>) {
    let wanted = subscription.filter(|subscription| {
        !is_off(subscription)
            && matches!(channel_type(subscription), Some("rest-hook" | "websocket"))
    });
    let Some(subscription) = wanted else {
        watches.remove(id);
        return;
    };
    let criteria = subscription
        .get("criteria")
        .and_then(Value::as_str)
        .unwrap_or("");
    let watch = Watch {
        type_name: refhir_fhir::read_criteria(criteria).0.to_string(),
        criteria: criteria.to_string(),
        channel: channel_of(&subscription),
        subscription,
    };
    watches.insert(id.to_string(), watch);
}

/// Delivers the next step of the commits that have not been, in the order they were made. Says
/// whether there was anything to do and it was done: there may be more.
///
/// What a commit is notified to is decided as it was at that commit, however late this runs: the
/// Subscriptions there were, the version of each resource it wrote, and what their chains and
/// `_has` reach. Where a notification goes, and whether it still goes, is decided on the
/// Subscription as it is now, as it is for a retry.
fn deliver_subscriptions(relay: &Relay) -> bool {
    let latest = relay.db.latest_ts();
    let (from, none_watched) = {
        let progress = relay.progress.lock().expect("progress");
        if progress.done >= latest {
            return false;
        }
        let none_watched = progress.watches.as_ref().is_some_and(BTreeMap::is_empty);
        (progress.done, none_watched)
    };
    // No Subscription before, and none written since: nothing to match, so no body is read.
    if none_watched && no_subscription_written(relay, from, latest) {
        relay.progress.lock().expect("progress").done = latest;
        return true;
    }
    let watches = relay.progress.lock().expect("progress").watches.take();
    #[cfg(test)]
    relay.commit_reads.fetch_add(1, Ordering::Relaxed);
    let (changes, to) = match read_commits(&relay.db, from, latest) {
        Ok(read) => read,
        Err(error) => {
            tracing::warn!(%error, "could not read the change log; trying again");
            relay.progress.lock().expect("progress").watches = watches;
            return false;
        }
    };
    // Taken as done before it is, so that a step that panics is not run again for ever.
    relay.progress.lock().expect("progress").done = to;
    match notifications(relay, from, to, &changes, watches) {
        Ok((watches, due)) => {
            relay.progress.lock().expect("progress").watches = watches;
            send_notifications(relay, due, from, to);
            true
        }
        Err(error) => {
            // Nothing of this step was sent. It is tried again at the next commit or tick.
            tracing::warn!(%error, "could not read what to notify Subscriptions of; trying again");
            relay.progress.lock().expect("progress").done = from;
            false
        }
    }
}

/// Whether the commits in `(from, to]` are known to write no Subscription.
fn no_subscription_written(relay: &Relay, from: Timestamp, to: Timestamp) -> bool {
    let tablet = match relay.catalog.read().expect("catalog").get("Subscription") {
        Ok(model) => model.tablet(),
        Err(_) => return false,
    };
    relay
        .db
        .changed_ids(&tablet, from, to)
        .is_some_and(|ids| ids.is_empty())
}

/// Reads back, once, where delivery got to before this process: the commit it had matched, and
/// each Subscription that had notifications still to send. Says whether delivery may go on: it
/// does not start until this is read, or it would store a checkpoint past what it never sent.
fn resume(relay: &Relay) -> bool {
    if relay.progress.lock().expect("progress").resumed {
        return true;
    }
    let stored = match Stored::load(&relay.db, SINK) {
        Ok(stored) => stored,
        Err(error) => {
            tracing::warn!(%error, "could not read where Subscription delivery got to; trying again");
            return false;
        }
    };
    if let Err(error) = refuse_stored(relay) {
        tracing::warn!(%error, "could not read the Subscriptions; trying again");
        return false;
    }
    let mut progress = relay.progress.lock().expect("progress");
    if let Some(checkpoint) = stored.checkpoint {
        if checkpoint < progress.done {
            progress.done = checkpoint;
            progress.watches = None;
        }
        for (id, after) in &stored.parts {
            relay.outbox.resume(id, *after, progress.done);
        }
        tracing::info!(
            checkpoint = %checkpoint,
            behind = stored.parts.len(),
            "Subscription delivery resumes from its checkpoint"
        );
    }
    progress.resumed = true;
    drop(progress);
    relay.saved.lock().expect("saved").stored = stored;
    true
}

/// Says so in each stored Subscription whose criteria the server cannot search by. Run once, when
/// delivery starts: the release before this one may have taken criteria that this one refuses. A
/// package that changes what a parameter means is noticed when something of the type is written
/// (see [`notify_commit`]).
fn refuse_stored(relay: &Relay) -> Result<(), FhirError> {
    let refused = {
        let catalog = relay.catalog.read().expect("catalog");
        let Ok(model) = catalog.get("Subscription") else {
            return Ok(());
        };
        watches_at(relay.db.begin(), &model.by_id())?
            .into_iter()
            .filter_map(|(id, watch)| {
                let error = Criteria::of_subscription(&catalog, &watch.criteria).err()?;
                Some((id, (watch.subscription, error.to_string())))
            })
            .collect()
    };
    relay.refuse(refused);
    Ok(())
}

/// The Subscriptions that are to be told of something, as `tx` sees them. `by_id` is the index of
/// their ids.
fn watches_at(mut tx: Transaction, by_id: &IndexId) -> Result<Watches, FhirError> {
    let mut watches = Watches::new();
    for row in tx.index_range(by_id, Interval::all())? {
        watch(&mut watches, row.id.id_str().unwrap_or(""), Some(row.json));
    }
    Ok(watches)
}

/// Stores where delivery has got to: the commit it has matched, and for each Subscription with
/// notifications still to send, the commit before the oldest of them. Written at most once each
/// [`SAVE_EVERY`] unless `force`, and only when it changed, in one small transaction. A crash
/// sends again what was delivered since the last write. Also updates what `/healthz` shows.
fn save_progress(relay: &Relay, force: bool) {
    let (done, resumed) = {
        let progress = relay.progress.lock().expect("progress");
        (progress.done, progress.resumed)
    };
    if !resumed {
        return;
    }
    let pending = relay.outbox.pending();
    let mut saved = relay.saved.lock().expect("saved");
    relay
        .health
        .set(health_report(relay, done, &pending, &saved.stored));
    if !force && saved.at.is_some_and(|at| at.elapsed() < SAVE_EVERY) {
        return;
    }
    let stored = Stored {
        checkpoint: Some(done),
        parts: pending
            .iter()
            .map(|lane| (lane.id.clone(), before(lane.oldest).min(done)))
            .collect(),
    };
    if stored == saved.stored {
        return;
    }
    match stored.save(&relay.db, SINK, &saved.stored) {
        Ok(()) => {
            saved.stored = stored;
            saved.at = Some(Instant::now());
        }
        Err(error) => {
            tracing::warn!(%error, "could not store where Subscription delivery got to; trying again")
        }
    }
}

fn before(ts: Timestamp) -> Timestamp {
    Timestamp::from_u64(ts.as_u64().saturating_sub(1)).unwrap_or(Timestamp::ZERO)
}

/// The most failing Subscriptions `/healthz?verbose=1` names.
const HEALTH_FAILING: usize = 20;

fn health_report(
    relay: &Relay,
    done: Timestamp,
    pending: &[outbox::Pending],
    stored: &Stored,
) -> Value {
    let latest = relay.db.latest_ts();
    let delivered = pending
        .iter()
        .map(|lane| before(lane.oldest))
        .fold(done, Timestamp::min);
    let mut failing: Vec<&outbox::Pending> = pending.iter().filter(|lane| lane.failing).collect();
    failing.sort_by_key(|lane| std::cmp::Reverse(lane.waiting_ms));
    json!({
        "matched_ts": done.to_string(),
        "checkpoint_ts": stored.checkpoint.map(|ts| ts.to_string()),
        "lag_ts": latest.as_u64().saturating_sub(delivered.as_u64()),
        "pending": pending.len(),
        "oldest_pending_ms": pending.iter().map(|lane| lane.waiting_ms).max().unwrap_or(0),
        "failing_count": failing.len(),
        "failing": failing
            .iter()
            .take(HEALTH_FAILING)
            .map(|lane| json!({
                "id": lane.id,
                "attempts": lane.attempts,
                "pending_ms": lane.waiting_ms,
            }))
            .collect::<Vec<_>>(),
    })
}

/// How Subscription delivery is doing, as `/healthz?verbose=1` shows it. Kept in memory by the
/// delivery loop, so the endpoint reads no database.
#[derive(Default)]
pub struct DeliveryHealth(Mutex<Option<Value>>);

impl DeliveryHealth {
    pub(crate) fn report(&self) -> Option<Value> {
        self.0.lock().expect("delivery health").clone()
    }

    fn set(&self, report: Value) {
        *self.0.lock().expect("delivery health") = Some(report);
    }
}

/// What the commits after `from` and up to `to` notify, each Subscription with its notifications,
/// and the Subscriptions at `to`. An error means the database could not be read.
fn notifications(
    relay: &Relay,
    from: Timestamp,
    to: Timestamp,
    changes: &[Change],
    watches: Option<Watches>,
) -> Result<(Option<Watches>, Vec<Sending>), FhirError> {
    let mut refused = Refused::new();
    let found = matched(relay, from, changes, watches, None, &mut refused)?;
    relay.refuse(refused);
    let Some((watches, due)) = found else {
        return Ok((None, Vec::new()));
    };
    if due.is_empty() {
        return Ok((Some(watches), Vec::new()));
    }
    let db = &*relay.db;
    let catalog = relay.catalog.read().expect("catalog");
    let Ok(model) = catalog.get("Subscription") else {
        return Ok((None, Vec::new()));
    };
    // Read after the commits were matched, so what a client did to a Subscription in the meantime
    // counts: one that is gone or `off` is not sent what waited for it.
    let mut now = db.begin();
    let ids: Vec<_> = due.keys().map(|id| (model.tablet(), id.clone())).collect();
    if now.begin_timestamp() > to {
        now.prefetch(&ids)?;
    }
    let mut sends = Vec::with_capacity(due.len());
    for (id, bodies) in due {
        let subscription = if now.begin_timestamp() > to {
            now.get(&model.tablet(), &id, &model.by_id())?
                .map(|stored| stored.json)
        } else {
            watches.get(&id).map(|watch| watch.subscription.clone())
        };
        if let Some(subscription) = subscription.filter(|subscription| !is_off(subscription)) {
            sends.push((subscription, bodies));
        }
    }
    Ok((Some(watches), sends))
}

/// The commits after `from` and up to `to`, or fewer, from the change feed, and the last commit
/// they cover.
fn read_commits(
    db: &Database,
    from: Timestamp,
    to: Timestamp,
) -> Result<(Vec<Change>, Timestamp), FhirError> {
    let limits = ReadLimits {
        max_documents: STEP_DOCUMENTS,
        index_writes: false,
    };
    let batch =
        feed::read(db, from, limits).map_err(|error| FhirError::Storage(error.to_string()))?;
    let through = batch.through.min(to);
    let mut changes = batch.changes;
    changes.retain(|change| change.ts <= through);
    Ok((changes, through))
}

/// What the commits after `from` and up to `to`, or fewer, notify the Subscription `id` of: the
/// same as when they were first matched, for one whose lane is behind. Also the last commit read.
fn notifications_of(
    relay: &Relay,
    id: &str,
    from: Timestamp,
    to: Timestamp,
) -> Result<(Vec<Note>, Timestamp), FhirError> {
    let (changes, through) = read_commits(&relay.db, from, to)?;
    let mut refused = Refused::new();
    let found = matched(relay, from, &changes, None, Some(id), &mut refused)?;
    relay.refuse(refused);
    let notes = found
        .and_then(|(_, mut due)| due.remove(id))
        .unwrap_or_default();
    Ok((notes, through))
}

/// The notifications `changes` make, which are the commits after `from`, and the Subscriptions at
/// the last of them. `watches` are the Subscriptions at `from`, if they are known. With `only`,
/// the others are left out of it all. Those that would be told something and cannot be, for their
/// criteria, go to `refused`. `None` is a server without the type.
fn matched(
    relay: &Relay,
    from: Timestamp,
    changes: &[Change],
    watches: Option<Watches>,
    only: Option<&str>,
    refused: &mut Refused,
) -> Result<Option<(Watches, Notifications)>, FhirError> {
    let db = &*relay.db;
    let catalog = relay.catalog.read().expect("catalog");
    // A server without the type has no Subscriptions. They are read when it gets it.
    let Ok(model) = catalog.get("Subscription") else {
        return Ok(None);
    };
    let mut watches = match (watches, only) {
        (Some(watches), _) => watches,
        (None, Some(id)) => {
            let mut watches = Watches::new();
            let stored = db.begin_at(from).get(&model.tablet(), id, &model.by_id())?;
            watch(&mut watches, id, stored.map(|stored| stored.json));
            watches
        }
        (None, None) => watches_at(db.begin_at(from), &model.by_id())?,
    };
    let mut due = Notifications::new();
    let mut parsed = ParsedCriteria::new();
    for change in changes {
        let commit = change.documents.as_slice();
        if commit.is_empty() {
            continue;
        }
        for row in commit {
            let id = row.id.id_str().unwrap_or("");
            if row.id.tablet.as_str() == "Subscription" && only.is_none_or(|only| only == id) {
                let subscription = row
                    .value
                    .as_deref()
                    .and_then(|text| serde_json::from_str(text).ok());
                watch(&mut watches, id, subscription);
            }
        }
        notify_commit(
            db,
            &catalog,
            &watches,
            commit,
            &mut parsed,
            &mut due,
            refused,
        )?;
    }
    Ok(Some((watches, due)))
}

/// The criteria of the Subscriptions of a step, read against the catalog once, or why the server
/// cannot search by them.
type ParsedCriteria = BTreeMap<String, Result<Criteria, String>>;

/// Adds to `due` what one commit notifies, and to `refused` the Subscriptions to a type it wrote
/// whose criteria match nothing because the server cannot search by them. The Subscriptions with
/// the same criteria share the answer, so a list that many clients watch is matched once.
fn notify_commit(
    db: &Database,
    catalog: &Catalog,
    watches: &Watches,
    commit: &[DocumentLogEntry],
    parsed: &mut ParsedCriteria,
    due: &mut Notifications,
    refused: &mut Refused,
) -> Result<(), FhirError> {
    let mut written = BTreeMap::<&str, Vec<(Value, Note)>>::new();
    let mut matched = BTreeMap::<&str, Result<Vec<Note>, String>>::new();
    let mut tx = None;
    for (id, watch) in watches {
        let type_name = watch.type_name.as_str();
        let written = match written.entry(type_name) {
            Entry::Occupied(known) => known.into_mut(),
            Entry::Vacant(unknown) => unknown.insert(written_of(commit, type_name)),
        };
        if written.is_empty() {
            continue;
        }
        let bodies = match matched.entry(&watch.criteria) {
            Entry::Occupied(known) => known.into_mut(),
            Entry::Vacant(unknown) => {
                let criteria = parsed.entry(watch.criteria.clone()).or_insert_with(|| {
                    Criteria::of_subscription(catalog, &watch.criteria)
                        .map_err(|error| error.to_string())
                });
                let bodies = match criteria {
                    Err(reason) => Err(reason.clone()),
                    // Every resource of the type, which needs no look at any of them.
                    Ok(_) if !watch.criteria.contains('?') => {
                        Ok(written.iter().map(|(_, body)| body.clone()).collect())
                    }
                    Ok(criteria) => {
                        // The database as the commit left it.
                        let tx = tx.get_or_insert_with(|| db.begin_at(commit[0].ts));
                        let mut bodies = Vec::new();
                        for (resource, body) in written.iter() {
                            match criteria.matches(tx, catalog, type_name, resource) {
                                Ok(true) => bodies.push(body.clone()),
                                Err(error @ FhirError::Storage(_)) => return Err(error),
                                Ok(false) | Err(_) => {}
                            }
                        }
                        Ok(bodies)
                    }
                };
                unknown.insert(bodies)
            }
        };
        let bodies = match bodies {
            Ok(bodies) => bodies,
            Err(reason) => {
                if !says(&watch.subscription, reason) {
                    refused.insert(id.clone(), (watch.subscription.clone(), reason.clone()));
                }
                continue;
            }
        };
        if !bodies.is_empty() {
            due.entry(id.clone())
                .or_default()
                .extend(bodies.iter().map(|note| Note {
                    channel: watch.channel,
                    ..note.clone()
                }));
        }
    }
    Ok(())
}

/// The resources of a type that a commit created or updated, each with what a notification of it
/// carries.
fn written_of(commit: &[DocumentLogEntry], type_name: &str) -> Vec<(Value, Note)> {
    let at = Instant::now();
    commit
        .iter()
        .filter(|row| row.id.tablet.as_str() == type_name)
        .filter_map(|row| {
            let text = row.value.as_deref()?;
            let resource = serde_json::from_str::<Value>(text).ok()?;
            let body = notification_body(type_name, &resource, text);
            let event = event_id(row.ts, type_name, &resource);
            Some((
                resource,
                Note {
                    ts: row.ts,
                    event,
                    body,
                    at,
                    channel: 0,
                },
            ))
        })
        .collect()
}

/// `{commit}/{type}/{id}/_history/{version}`: the commit and the version of the resource, which
/// stay the same when a notification is sent again.
fn event_id(ts: Timestamp, type_name: &str, resource: &Value) -> Arc<str> {
    let id = resource.get("id").and_then(Value::as_str).unwrap_or("");
    let version = resource
        .pointer("/meta/versionId")
        .and_then(Value::as_str)
        .map_or_else(|| ts.to_string(), str::to_string);
    format!("{ts}/{type_name}/{id}/_history/{version}").into()
}

/// Sends the notifications of a step, which is the commits after `from` and up to `to`, or leaves
/// them to be sent: those of each Subscription in order.
fn send_notifications(relay: &Relay, sends: Vec<Sending>, from: Timestamp, to: Timestamp) {
    for (subscription, notes) in sends {
        let id = subscription.get("id").and_then(Value::as_str).unwrap_or("");
        match channel_type(&subscription) {
            Some("websocket") => {
                // Only criteria the server could not search by put this channel in error.
                if relay.sockets.notify(id, &notes) && is_in_error(&subscription) {
                    relay.record(&Target::of(&subscription), Outcome::Delivered);
                }
            }
            Some("rest-hook") => relay
                .outbox
                .add(id, is_in_error(&subscription), notes, from, to),
            _ => {}
        }
    }
}

/// The text a notification carries for `resource`, which is the stored text unless the resource
/// is a Subscription. Its `channel.header` entries are credentials for its own receiver, so they
/// are left out of what another Subscription's receiver is sent (a Subscription whose criteria
/// are `Subscription` is notified of every other one).
fn notification_body(type_name: &str, resource: &Value, text: &str) -> Utf8Bytes {
    if type_name != "Subscription" {
        return text.to_owned().into();
    }
    let mut resource = resource.clone();
    if let Some(channel) = resource.get_mut("channel").and_then(Value::as_object_mut) {
        channel.remove("header");
    }
    resource.to_string().into()
}

/// The open `$websocket` sockets of one server's Subscriptions, by Subscription id. Each server
/// (each tenant of a process that serves many) has its own, so a Subscription is only ever told
/// about the commits of the server it belongs to, whatever id another tenant gives its own.
#[derive(Default)]
pub struct Sockets(Mutex<BTreeMap<String, Vec<SocketSender>>>);

/// How many notifications may wait for a `$websocket` client that is slow to read them. A client
/// this far behind when more are made is let go: its socket closes, and it may open another.
/// Delivery never waits for a client.
const SOCKET_QUEUE: usize = 1024;

/// Where delivery puts one listener's notifications.
struct SocketSender {
    tx: tokio::sync::mpsc::UnboundedSender<Utf8Bytes>,
    waiting: Arc<AtomicUsize>,
}

/// One `$websocket` client's notifications, in order.
pub struct SocketListener {
    rx: tokio::sync::mpsc::UnboundedReceiver<Utf8Bytes>,
    waiting: Arc<AtomicUsize>,
}

impl SocketListener {
    /// The next notification; `None` once the listener has been let go.
    pub async fn recv(&mut self) -> Option<Utf8Bytes> {
        let next = self.rx.recv().await;
        if next.is_some() {
            self.waiting.fetch_sub(1, Ordering::Relaxed);
        }
        next
    }

    #[cfg(test)]
    fn try_recv(&mut self) -> Option<Utf8Bytes> {
        let next = self.rx.try_recv().ok();
        if next.is_some() {
            self.waiting.fetch_sub(1, Ordering::Relaxed);
        }
        next
    }
}

impl Sockets {
    pub fn register(&self, id: String) -> SocketListener {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let waiting = Arc::new(AtomicUsize::new(0));
        let mut sockets = self.0.lock().expect("sockets");
        let listeners = sockets.entry(id).or_default();
        listeners.retain(|sender| !sender.tx.is_closed());
        listeners.push(SocketSender {
            tx,
            waiting: waiting.clone(),
        });
        SocketListener { rx, waiting }
    }

    /// Whether anyone was listening.
    fn notify(&self, id: &str, notes: &[Note]) -> bool {
        let mut sockets = self.0.lock().expect("sockets");
        let Some(listeners) = sockets.get_mut(id) else {
            return false;
        };
        // Closed, or too far behind: either way not listening, and what would wait for it must
        // not grow without end.
        listeners.retain(|sender| Self::deliver(sender, notes));
        let heard = !listeners.is_empty();
        if !heard {
            sockets.remove(id);
        }
        heard
    }

    /// Queues `notes` for one listener without waiting. `false` when it is not listening.
    fn deliver(sender: &SocketSender, notes: &[Note]) -> bool {
        if sender.tx.is_closed() || sender.waiting.load(Ordering::Relaxed) >= SOCKET_QUEUE {
            return false;
        }
        sender.waiting.fetch_add(notes.len(), Ordering::Relaxed);
        notes
            .iter()
            .all(|note| sender.tx.send(note.body.clone()).is_ok())
    }
}

#[cfg(test)]
mod sockets_tests;

/// The least time between two fetches of the terminology URLs.
const TERMINOLOGY_EVERY: Duration = Duration::from_secs(60);

/// Stores what each URL answers, and repairs the conformance resources once if any answer changed.
/// Runs at most once each [`TERMINOLOGY_EVERY`].
fn fetch_terminology(relay: &Relay, urls: &[String]) {
    {
        let mut at = relay.terminology_at.lock().expect("terminology");
        if at.is_some_and(|at| at.elapsed() < TERMINOLOGY_EVERY) {
            return;
        }
        *at = Some(Instant::now());
    }
    let store = relay.store.as_ref();
    let mut changed = false;
    for url in urls {
        let Ok(body) = http_get(url) else {
            continue;
        };
        let hash = {
            use std::hash::{Hash, Hasher};
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            body.hash(&mut hasher);
            hasher.finish()
        };
        if relay.terminology_seen.lock().expect("terminology").get(url) == Some(&hash) {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(&body) else {
            continue;
        };
        let Some(resource_url) = value.get("url").and_then(|item| item.as_str()) else {
            continue;
        };
        let Some(resource_type) = value.get("resourceType").and_then(|item| item.as_str()) else {
            continue;
        };
        let Ok(package_id) = store.ensure_local_package("4.0.1") else {
            continue;
        };
        let row = refhir_persistence::NewTerminology {
            resource_type: resource_type.to_string(),
            url: resource_url.to_string(),
            json: value.to_string(),
        };
        if store.upsert_terminology(package_id, &row).is_err() {
            continue;
        }
        relay
            .terminology_seen
            .lock()
            .expect("terminology")
            .insert(url.clone(), hash);
        changed = true;
    }
    if changed && refhir_fhir::repair_conformance(store, &relay.db, &relay.catalog).is_err() {
        // Fetched again, and repaired, at the next fetch.
        relay.terminology_seen.lock().expect("terminology").clear();
    }
}

/// The longest `Subscription.error` the server writes.
const ERROR_CHARS: usize = 500;

/// Headers a `channel.header` entry cannot set. The request's framing and connection handling are
/// the server's, and `Cookie` and `Proxy-*` carry an identity that is not the Subscription's to
/// assert.
const CONTROLLED_HEADERS: [&str; 11] = [
    "host",
    "content-length",
    "transfer-encoding",
    "connection",
    "keep-alive",
    "upgrade",
    "te",
    "trailer",
    "expect",
    "cookie",
    "x-refhir-event-id",
];

fn controlled_header(name: &str) -> bool {
    CONTROLLED_HEADERS
        .iter()
        .any(|controlled| name.eq_ignore_ascii_case(controlled))
        || name.to_ascii_lowercase().starts_with("proxy-")
}

/// What the delivery loop needs to send notifications and to record how they went.
struct Relay {
    db: Arc<Database>,
    catalog: Arc<std::sync::RwLock<Catalog>>,
    store: Arc<dyn ConformanceStore>,
    sockets: Arc<Sockets>,
    progress: Mutex<Progress>,
    /// The rest-hook notifications that are still to be sent, or to be tried again. They are held
    /// in memory only: a restart loses them.
    outbox: Outbox,
    /// Whether the server these belong to is no longer served.
    ended: AtomicBool,
    /// What sends the notifications.
    hooks: Hooks,
    retry: HookRetry,
    /// What was last written to `feed_checkpoints`, and when.
    saved: Mutex<Saved>,
    health: Arc<DeliveryHealth>,
    /// A hash of what each terminology URL last answered.
    terminology_seen: Mutex<BTreeMap<String, u64>>,
    /// When the terminology URLs were last fetched.
    terminology_at: Mutex<Option<Instant>>,
    /// How many steps read commits from the log.
    #[cfg(test)]
    commit_reads: AtomicUsize,
}

#[derive(Default)]
struct Saved {
    stored: Stored,
    at: Option<Instant>,
}

/// The Subscription a rest-hook notification is for, as it was when the notification was sent.
struct Target {
    id: String,
    status: Option<String>,
    endpoint: String,
    /// `channel.header` as (name, value), or why an entry cannot be sent. These are credentials:
    /// they are never logged, and never put in an error message.
    headers: Result<Vec<(String, String)>, String>,
    /// Whether `channel.payload` asks for the resource. Without it the body is empty, as R4 says.
    payload: bool,
    /// [`channel_of`] the Subscription.
    channel: u64,
}

impl Target {
    fn of(subscription: &Value) -> Target {
        Target {
            id: subscription
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            status: subscription
                .get("status")
                .and_then(Value::as_str)
                .map(str::to_string),
            endpoint: subscription
                .pointer("/channel/endpoint")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            headers: channel_headers(subscription),
            channel: channel_of(subscription),
            payload: subscription
                .pointer("/channel/payload")
                .and_then(Value::as_str)
                .is_some_and(|payload| !payload.trim().is_empty()),
        }
    }

    fn is_in_error(&self) -> bool {
        self.status.as_deref() == Some("error")
    }
}

/// How a notification ended.
enum Outcome {
    Delivered,
    Failed(String),
    /// There was none: the server cannot search by the criteria, for this reason.
    Refused(String),
}

/// A failure that is recorded as it is: stamped with the time.
fn failure(message: &str) -> Outcome {
    Outcome::Failed(stamped(message))
}

fn stamped(message: &str) -> String {
    format!("{}: {message}", rfc3339(now_ms()))
}

/// R4 `channel.header`: each entry is `Name: value`, and a name appears once.
fn channel_headers(subscription: &Value) -> Result<Vec<(String, String)>, String> {
    let Some(entries) = subscription
        .pointer("/channel/header")
        .and_then(Value::as_array)
    else {
        return Ok(Vec::new());
    };
    let mut headers = Vec::<(String, String)>::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        let number = index + 1;
        let invalid =
            || format!("channel.header entry {number} is not a valid \"Name: value\" HTTP header");
        let (name, value) = entry
            .as_str()
            .and_then(|line| line.split_once(':'))
            .ok_or_else(invalid)?;
        let (name, value) = (name.trim(), value.trim());
        if header::HeaderName::from_bytes(name.as_bytes()).is_err()
            || header::HeaderValue::from_str(value).is_err()
        {
            return Err(invalid());
        }
        if controlled_header(name) {
            return Err(format!(
                "channel.header entry {number} sets a header the server controls"
            ));
        }
        // The HTTP client treats names as case-sensitive, so a repeat would be sent twice or
        // would replace the first, depending on how it is spelt.
        if headers
            .iter()
            .any(|(seen, _)| seen.eq_ignore_ascii_case(name))
        {
            return Err(format!(
                "channel.header entry {number} repeats the name of an earlier entry"
            ));
        }
        headers.push((name.to_string(), value.to_string()));
    }
    Ok(headers)
}

impl Relay {
    fn has_ended(&self) -> bool {
        self.ended.load(Ordering::Relaxed)
    }

    /// The Subscription as it is stored now, or `None` if there is none.
    fn subscription(&self, id: &str) -> Result<Option<Value>, FhirError> {
        let catalog = self.catalog.read().expect("catalog");
        let Ok(model) = catalog.get("Subscription") else {
            return Ok(None);
        };
        let stored = self.db.begin().get(&model.tablet(), id, &model.by_id())?;
        Ok(stored.map(|stored| stored.json))
    }

    /// Where the Subscription's notifications go now, or `None` when they should not go out any
    /// more: it is gone, is `off`, or is no `rest-hook`.
    fn current(&self, id: &str) -> Result<Option<Target>, FhirError> {
        let live = self.subscription(id)?.filter(|subscription| {
            !is_off(subscription) && channel_type(subscription) == Some("rest-hook")
        });
        Ok(live.map(|subscription| Target::of(&subscription)))
    }

    /// Writes into each Subscription that the server cannot search by its criteria, and why.
    fn refuse(&self, refused: Refused) {
        for (subscription, reason) in refused.into_values() {
            self.record(&Target::of(&subscription), Outcome::Refused(reason));
        }
    }

    /// Whether the server can search by the criteria of `subscription`.
    fn can_match(&self, subscription: &Value) -> bool {
        let criteria = subscription.get("criteria").and_then(Value::as_str);
        let catalog = self.catalog.read().expect("catalog");
        Criteria::of_subscription(&catalog, criteria.unwrap_or("")).is_ok()
    }

    /// Write how deliveries are going into the Subscription, as R4 intends: `status` becomes
    /// `error` and `error` says why when a notification fails for good, or when the server cannot
    /// search by the criteria, and `status` returns to `active` when a notification gets through
    /// after that. One that was matched while the server still could says nothing of the next.
    ///
    /// What is stored now decides, not what it was when the notification was made. `off` is the
    /// client's to set and is never changed, and neither is a Subscription whose endpoint has
    /// moved. A write follows only a result that disagrees with the stored status, so an endpoint
    /// that stays down costs one write, not one for each notification, and a Subscription whose
    /// criteria match Subscriptions cannot keep waking itself. The patch tests the status and
    /// endpoint it was decided on, so an edit made in the moment between reading and writing wins
    /// and nothing is written.
    fn record(&self, target: &Target, outcome: Outcome) {
        // Nothing to undo for a delivery to a Subscription that was not in error when it was sent.
        if matches!(outcome, Outcome::Delivered) && !target.is_in_error() {
            return;
        }
        let Ok(Some(subscription)) = self.subscription(&target.id) else {
            return;
        };
        let status = subscription.get("status").and_then(Value::as_str);
        let endpoint = subscription
            .pointer("/channel/endpoint")
            .and_then(Value::as_str)
            .unwrap_or("");
        if status == Some("off") || endpoint != target.endpoint {
            return;
        }
        let in_error = status == Some("error");
        let failed = |message: String| {
            let message: String = message.chars().take(ERROR_CHARS).collect();
            (
                "error",
                vec![
                    json!({"op": "add", "path": "/status", "value": "error"}),
                    json!({"op": "add", "path": "/error", "value": message}),
                ],
            )
        };
        let mut patch = Vec::new();
        let (new_status, change) = match outcome {
            Outcome::Failed(message) if !in_error => failed(message),
            // An edit may have given it criteria that the server can search by.
            Outcome::Refused(reason)
                if channel_of(&subscription) == target.channel && !says(&subscription, &reason) =>
            {
                if let Some(criteria) = subscription.get("criteria") {
                    patch.push(json!({"op": "test", "path": "/criteria", "value": criteria}));
                }
                failed(stamped(&reason))
            }
            Outcome::Delivered if in_error && self.can_match(&subscription) => (
                "active",
                vec![
                    json!({"op": "add", "path": "/status", "value": "active"}),
                    json!({"op": "remove", "path": "/error"}),
                ],
            ),
            _ => return,
        };
        if let Some(status) = status {
            patch.push(json!({"op": "test", "path": "/status", "value": status}));
        }
        if !endpoint.is_empty() {
            patch.push(json!({"op": "test", "path": "/channel/endpoint", "value": endpoint}));
        }
        patch.extend(change);
        let args = json!({"id": target.id, "patch": patch, refhir_fhir::DELIVERY_STATUS: true});
        match refhir_fhir::commit_operation(
            self.store.as_ref(),
            &self.db,
            &self.catalog,
            "Subscription/patch",
            &args,
        ) {
            Ok(_) => {
                tracing::info!(subscription = %target.id, status = new_status, "subscription status changed")
            }
            // Edited, or gone, in the moment since it was read.
            Err(RunError::Fhir(FhirError::Conflict(_) | FhirError::NotFound(_))) => {
                tracing::debug!(subscription = %target.id, "subscription changed; status left as it is")
            }
            Err(err) => {
                tracing::warn!(subscription = %target.id, error = %err, "could not update subscription status")
            }
        }
    }
}

const HTTP_TIMEOUT: Duration = Duration::from_secs(5);

fn agent(redirects: u32) -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout(HTTP_TIMEOUT)
        .redirects(redirects)
        .build()
}

fn http_agent() -> &'static ureq::Agent {
    static AGENT: std::sync::OnceLock<ureq::Agent> = std::sync::OnceLock::new();
    AGENT.get_or_init(|| agent(5))
}

/// Resolves a name to its public addresses only, and fails where it has none.
struct PublicOnly;

impl ureq::Resolver for PublicOnly {
    fn resolve(&self, netloc: &str) -> std::io::Result<Vec<std::net::SocketAddr>> {
        let addresses: Vec<std::net::SocketAddr> =
            std::net::ToSocketAddrs::to_socket_addrs(netloc)?
                .filter(|address| is_public(address.ip()))
                .collect();
        if addresses.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                NOT_PUBLIC,
            ));
        }
        Ok(addresses)
    }
}

const NOT_PUBLIC: &str = "the endpoint is not a public address";

/// Whether `ip` is an address on the public internet: not loopback, private, link-local, shared,
/// reserved, multicast, documentation or unspecified, and not one of those inside an IPv6 form.
pub(crate) fn is_public(ip: std::net::IpAddr) -> bool {
    use std::net::IpAddr;
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, c, _] = v4.octets();
            !(v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_documentation()
                || v4.is_unspecified()
                || v4.is_multicast()
                || a == 0
                || a >= 240
                || (a == 100 && (64..128).contains(&b))
                || (a == 192 && b == 0 && c == 0)
                || (a == 198 && (18..20).contains(&b)))
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public(IpAddr::V4(v4));
            }
            let segments = v6.segments();
            // NAT64 (64:ff9b::/96) carries an IPv4 address in its last 32 bits.
            if segments[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
                let [_, _, _, _, _, _, high, low] = segments;
                let v4 = std::net::Ipv4Addr::new(
                    (high >> 8) as u8,
                    high as u8,
                    (low >> 8) as u8,
                    low as u8,
                );
                return is_public(IpAddr::V4(v4));
            }
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (segments[0] & 0xfe00) == 0xfc00
                || (segments[0] & 0xffc0) == 0xfe80
                || (segments[0] == 0x2001 && segments[1] == 0x0db8)
                || segments[..6] == [0, 0, 0, 0, 0, 0])
        }
    }
}

fn http_post(
    hooks: &Hooks,
    url: &str,
    headers: &[(String, String)],
    event: &str,
    body: &str,
) -> Result<(), String> {
    let Some(request) = hooks.post(url) else {
        return Err("the endpoint is not an http or https URL".to_string());
    };
    let mut request = request.set(EVENT_HEADER, event);
    // The client compares header names case-sensitively, so a `content-type` entry would not
    // replace this one and both would be sent.
    if !body.is_empty()
        && !headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("content-type"))
    {
        request = request.set("Content-Type", "application/fhir+json");
    }
    for (name, value) in headers {
        request = request.set(name, value);
    }
    let response = request.send_string(body).map_err(|err| match err.kind() {
        // The text of this one repeats the header line, and the line is a credential.
        ureq::ErrorKind::BadHeader => {
            "a channel.header entry is not a valid HTTP header".to_string()
        }
        ureq::ErrorKind::HTTP => match err {
            ureq::Error::Status(status, _) => format!("hook status {status}"),
            _ => "the endpoint did not answer as HTTP".to_string(),
        },
        // What the client says of a connection that failed (refused, timed out, reset, no such
        // name) tells whoever reads the Subscription what is listening where, so it says only
        // that the endpoint was not reached.
        _ if format!("{err:?}").contains(NOT_PUBLIC) => NOT_PUBLIC.to_string(),
        _ => "the endpoint could not be reached".to_string(),
    })?;
    if (200..300).contains(&response.status()) {
        Ok(())
    } else {
        Err(format!("hook status {}", response.status()))
    }
}

fn http_get(url: &str) -> Result<String, String> {
    http_agent()
        .get(url)
        .call()
        .map_err(|err| err.to_string())?
        .into_string()
        .map_err(|err| err.to_string())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[test]
    fn https_endpoints_are_attempted() {
        let err = http_post(
            &Hooks::new(true, &[]),
            "https://127.0.0.1:1/hook",
            &[],
            "1/Patient/p/_history/1",
            "{}",
        )
        .unwrap_err();
        assert!(!err.contains("only http"), "{err}");
    }

    #[test]
    fn a_hook_does_not_reach_a_private_address_and_says_little() {
        for url in [
            "http://127.0.0.1:1/hook",
            "http://169.254.169.254/latest/meta-data/",
            "http://10.0.0.1/",
            "http://[::1]:1/",
            "http://[::ffff:127.0.0.1]:1/",
            "http://localhost:1/",
        ] {
            let err = http_post(
                &Hooks::new(false, &[]),
                url,
                &[],
                "1/Patient/p/_history/1",
                "{}",
            )
            .unwrap_err();
            assert_eq!(err, NOT_PUBLIC, "{url}");
        }
        // Where private addresses are allowed, a port nobody listens on is only "not reached".
        let err = http_post(
            &Hooks::new(true, &[]),
            "http://127.0.0.1:1/hook",
            &[],
            "1/Patient/p/_history/1",
            "{}",
        )
        .unwrap_err();
        assert_eq!(err, "the endpoint could not be reached");
    }

    #[test]
    fn public_addresses_are_told_from_the_rest() {
        for public in [
            "8.8.8.8",
            "1.1.1.1",
            "2606:4700:4700::1111",
            "64:ff9b::808:808",
        ] {
            assert!(is_public(public.parse().unwrap()), "{public}");
        }
        for private in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "224.0.0.1",
            "255.255.255.255",
            "198.18.0.1",
            "::1",
            "::",
            "fd00::1",
            "fe80::1",
            "::ffff:10.0.0.1",
            "64:ff9b::a00:1",
            "2001:db8::1",
        ] {
            assert!(!is_public(private.parse().unwrap()), "{private}");
        }
    }

    fn headers_of(entries: Value) -> Result<Vec<(String, String)>, String> {
        channel_headers(&json!({"channel": {"type": "rest-hook", "header": entries}}))
    }

    #[test]
    fn channel_headers_are_name_colon_value() {
        assert_eq!(channel_headers(&json!({"channel": {}})), Ok(Vec::new()));
        assert_eq!(
            headers_of(json!(["Authorization: Bearer a:b", "X-Tenant:acme"])),
            Ok(vec![
                ("Authorization".to_string(), "Bearer a:b".to_string()),
                ("X-Tenant".to_string(), "acme".to_string()),
            ])
        );
        for bad in [
            "no colon",
            ": value",
            "Bad Name: value",
            "X-A: line\r\nX-B: smuggled",
        ] {
            let err = headers_of(json!(["X-Ok: 1", bad])).unwrap_err();
            assert!(err.contains("entry 2"), "{bad}: {err}");
            // The entry is a credential, so what is wrong with it is said without repeating it.
            assert!(!err.contains("smuggled"), "{bad}: {err}");
        }
        // The request's framing, its connection handling and a cookie or proxy identity are not
        // the Subscription's to set.
        for controlled in [
            "Host: elsewhere",
            "content-length: 0",
            "Transfer-Encoding: chunked",
            "Keep-Alive: timeout=5",
            "Upgrade: websocket",
            "TE: trailers",
            "Trailer: Expires",
            "Expect: 100-continue",
            "Cookie: session=1",
            "Proxy-Authorization: Basic abc",
        ] {
            assert!(
                headers_of(json!([controlled]))
                    .unwrap_err()
                    .contains("controls"),
                "{controlled}"
            );
        }
        // A name is given once, whatever its case: the client would send both or keep one
        // depending on how it is spelt.
        for repeated in ["x-tenant: other", "X-TENANT: other", "X-Tenant: acme"] {
            let err = headers_of(json!(["X-Tenant: acme", repeated])).unwrap_err();
            assert!(err.contains("entry 2") && err.contains("repeats"), "{err}");
        }
    }

    #[test]
    fn a_redirected_notification_is_not_delivered() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let url = format!("{origin}/hook");
        std::thread::spawn(move || {
            // Answers every connection, so a client that followed the redirect would find one.
            while let Ok((mut stream, _)) = listener.accept() {
                stream
                    .set_read_timeout(Some(Duration::from_millis(200)))
                    .ok();
                // The headers and the body can arrive apart. Reading until the client has nothing
                // more to say keeps the close from resetting the connection under its answer.
                let mut buffer = [0_u8; 2048];
                while matches!(std::io::Read::read(&mut stream, &mut buffer), Ok(n) if n > 0) {}
                let _ = stream.write_all(
                    b"HTTP/1.1 302 Found\r\nLocation: /elsewhere\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
                let _ = stream.flush();
            }
        });
        let headers = [("X-Api-Key".to_string(), "secret".to_string())];
        let err = http_post(
            &Hooks::new(false, &[HookOrigin::parse(&origin).unwrap()]),
            &url,
            &headers,
            "1/Patient/p/_history/1",
            "{}",
        )
        .unwrap_err();
        assert!(err.contains("302"), "{err}");
    }

    /// Poll the store until the job has finished.
    async fn settled(store: &dyn JobStore, id: &str) -> StoredJob {
        for _ in 0..6_000 {
            let job = store.job_get(id).unwrap().expect("job exists");
            if job.status.finished() {
                return job;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("job {id} never finished");
    }

    const SHORT: Duration = Duration::from_millis(150);

    /// What a server that died mid-job leaves: running, held by an owner whose lease has run out.
    fn left_by_a_dead_server(store: &dyn JobStore, id: &str, kind: &str, starts: u32) {
        let lease = JobLease {
            owner: "dead-server",
            ms: 1,
        };
        store
            .job_create(id, kind, &json!({}), 1, Some(lease))
            .unwrap();
        for _ in 0..starts {
            store.job_start(id, "dead-server", 1, 1).unwrap();
        }
    }

    #[tokio::test]
    async fn a_job_goes_to_the_handler_for_its_kind() {
        let store = Arc::new(MemoryJobStore::default());
        let mut runner = JobRunner::new(store.clone());
        runner.register(
            "echo",
            Arc::new(|job: &StoredJob| Ok(json!({"saw": job.request.clone()}))),
        );
        runner.register(
            "refuse",
            Arc::new(|_: &StoredJob| Err("no thanks".to_string())),
        );
        runner.register(
            "explode",
            Arc::new(|_: &StoredJob| -> Result<Value, String> { panic!("a bug in a handler") }),
        );
        let runner = Arc::new(runner);

        let echo = runner.submit("echo", json!({"n": 1})).await.unwrap();
        // Persisted before submit returns, whatever the handler goes on to do.
        assert!(store.job_get(&echo).unwrap().is_some());
        let done = settled(store.as_ref(), &echo).await;
        assert_eq!(done.status, JobStatus::Completed);
        assert_eq!(done.result, Some(json!({"saw": {"n": 1}})));
        assert_eq!(done.attempts, 1);
        assert_eq!(
            done.lease_owner, None,
            "the lease is let go when the work ends"
        );

        let refused = runner.submit("refuse", json!({})).await.unwrap();
        let done = settled(store.as_ref(), &refused).await;
        assert_eq!(done.status, JobStatus::Failed);
        assert_eq!(done.error.as_deref(), Some("no thanks"));

        let exploded = runner.submit("explode", json!({})).await.unwrap();
        let done = settled(store.as_ref(), &exploded).await;
        assert_eq!(done.status, JobStatus::Failed);
        assert_eq!(done.error.as_deref(), Some("job handler panicked"));

        // A kind this server cannot run is refused up front, not left to fail later.
        let err = runner
            .submit("nobody-handles-this", json!({}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("nobody-handles-this"), "{err}");
    }

    #[tokio::test]
    async fn a_restart_runs_what_the_dead_server_left_and_nothing_else() {
        let store = Arc::new(MemoryJobStore::default());
        let runs = Arc::new(AtomicUsize::new(0));
        let mut runner = JobRunner::with_lease(store.clone(), SHORT);
        let counted = runs.clone();
        runner.register(
            "count",
            Arc::new(move |job: &StoredJob| {
                counted.fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(50));
                Ok(json!({"attempts_seen": job.attempts}))
            }),
        );
        let runner = Arc::new(runner);

        left_by_a_dead_server(store.as_ref(), "cut-off", "count", 1);
        store
            .job_create("queued", "count", &json!({}), 3, None)
            .unwrap();
        let holder = JobLease {
            owner: "finished-by",
            ms: 1000,
        };
        store
            .job_create("done", "count", &json!({}), 4, Some(holder))
            .unwrap();
        store
            .job_finish(
                "done",
                "finished-by",
                JobStatus::Completed,
                Some(&json!("kept")),
                None,
                6,
            )
            .unwrap();

        // A job being run by this process is not picked up a second time by the sweep.
        let live = runner.submit("count", json!({})).await.unwrap();
        runner.recover();
        for id in ["cut-off", "queued", live.as_str()] {
            let job = settled(store.as_ref(), id).await;
            assert_eq!(job.status, JobStatus::Completed, "{id}");
        }
        assert_eq!(
            runs.load(Ordering::SeqCst),
            3,
            "cut-off, the waiting one and the live one"
        );
        assert_eq!(
            store.job_get("cut-off").unwrap().unwrap().result,
            Some(json!({"attempts_seen": 2})),
            "the handler sees that this is the second attempt"
        );
        assert_eq!(
            store.job_get("done").unwrap().unwrap().result,
            Some(json!("kept"))
        );
    }

    #[tokio::test]
    async fn two_servers_sharing_a_table_run_a_job_once() {
        let store = Arc::new(MemoryJobStore::default());
        let runs = Arc::new(AtomicUsize::new(0));
        // The lease is not a short one: that runs out when a busy machine is late to renew it, and
        // the job is then run twice as it should be.
        let server = |store: &Arc<MemoryJobStore>| {
            let mut runner = JobRunner::new(store.clone());
            let counted = runs.clone();
            runner.register(
                "count",
                Arc::new(move |_: &StoredJob| {
                    counted.fetch_add(1, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(400));
                    Ok(json!({}))
                }),
            );
            Arc::new(runner)
        };
        let (a, b) = (server(&store), server(&store));
        assert_ne!(a.owner(), b.owner());
        for n in 0..6 {
            store
                .job_create(&format!("job-{n}"), "count", &json!({}), n, None)
                .unwrap();
        }
        // Both sweep while the jobs run, and not only before.
        for _ in 0..10 {
            a.recover();
            b.recover();
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        for n in 0..6 {
            settled(store.as_ref(), &format!("job-{n}")).await;
        }
        assert_eq!(
            runs.load(Ordering::SeqCst),
            6,
            "each job ran once, between the two servers"
        );
        for n in 0..6 {
            assert_eq!(
                store
                    .job_get(&format!("job-{n}"))
                    .unwrap()
                    .unwrap()
                    .attempts,
                1
            );
        }
    }

    #[tokio::test]
    async fn a_long_job_keeps_its_lease_and_is_not_taken_by_another_server() {
        // A busy machine can be late to renew a short lease, and the job is then taken as it should
        // be. A longer lease leaves more time for that. A job that is taken whatever the lease was
        // not renewed.
        let mut taken = Vec::new();
        for lease in [SHORT, SHORT * 4, SHORT * 16] {
            let store = Arc::new(MemoryJobStore::default());
            let runs = Arc::new(AtomicUsize::new(0));
            let server = |store: &Arc<MemoryJobStore>| {
                let mut runner = JobRunner::with_lease(store.clone(), lease);
                let counted = runs.clone();
                runner.register(
                    "slow",
                    Arc::new(move |_: &StoredJob| {
                        counted.fetch_add(1, Ordering::SeqCst);
                        // Five times the lease: only renewing keeps it.
                        std::thread::sleep(lease * 5);
                        Ok(json!({}))
                    }),
                );
                Arc::new(runner)
            };
            let (a, b) = (server(&store), server(&store));
            b.recover();
            let id = a.submit("slow", json!({})).await.unwrap();
            let done = settled(store.as_ref(), &id).await;
            assert_eq!(done.status, JobStatus::Completed);
            if done.attempts == 1 {
                assert_eq!(runs.load(Ordering::SeqCst), 1);
                return;
            }
            taken.push((lease, done.attempts));
        }
        panic!("taken from the server that was working on it: {taken:?}");
    }

    #[tokio::test]
    async fn a_job_held_by_a_dead_server_is_taken_only_after_its_lease_runs_out() {
        let store = Arc::new(MemoryJobStore::default());
        let ran_at = Arc::new(Mutex::new(Vec::new()));
        let mut runner = JobRunner::with_lease(store.clone(), SHORT);
        let noted = ran_at.clone();
        runner.register(
            "count",
            Arc::new(move |_: &StoredJob| {
                noted.lock().unwrap().push(now_ms());
                Ok(json!({}))
            }),
        );
        let runner = Arc::new(runner);
        // Held by a server that has not renewed, for another 400 ms.
        let lease = JobLease {
            owner: "dead-server",
            ms: 400,
        };
        store
            .job_create("held", "count", &json!({}), now_ms(), Some(lease))
            .unwrap();
        store
            .job_start("held", "dead-server", now_ms(), 400)
            .unwrap();
        let held_until = store.job_get("held").unwrap().unwrap().lease_until_ms;
        runner.recover();
        let done = settled(store.as_ref(), "held").await;
        assert_eq!((done.status, done.attempts), (JobStatus::Completed, 2));
        let ran_at = ran_at.lock().unwrap();
        assert_eq!(ran_at.len(), 1);
        assert!(ran_at[0] >= held_until.unwrap(), "taken while it was held");
    }

    #[tokio::test]
    async fn a_server_that_lost_its_lease_does_not_overwrite_the_new_holders_result() {
        let store = Arc::new(MemoryJobStore::default());
        let mut runner = JobRunner::with_lease(store.clone(), SHORT);
        let (finish, told_to) = std::sync::mpsc::channel::<()>();
        let told_to = Mutex::new(told_to);
        runner.register(
            "slow",
            Arc::new(move |_: &StoredJob| {
                let _ = told_to.lock().unwrap().recv();
                Ok(json!({"from": "the server that lost it"}))
            }),
        );
        let runner = Arc::new(runner);
        let id = runner.submit("slow", json!({})).await.unwrap();
        // Another server decides this one is gone, as it would if the renewals stopped getting
        // through, and takes the job.
        let far_future = now_ms() + 60_000;
        let taken = store
            .job_claim("thief", &["slow"], far_future, 60_000, 1)
            .unwrap();
        assert_eq!(taken.len(), 1, "an unrenewed lease can be taken");
        // The first server finishes its work and tries to record it.
        finish.send(()).unwrap();
        while !runner.running.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let row = store.job_get(&id).unwrap().unwrap();
        assert_eq!(
            (row.status, row.result, row.lease_owner.as_deref()),
            (JobStatus::Running, None, Some("thief")),
            "the loser's result was not recorded"
        );
        assert!(store
            .job_finish(
                &id,
                "thief",
                JobStatus::Completed,
                Some(&json!({"from": "thief"})),
                None,
                far_future
            )
            .unwrap());
        assert_eq!(
            store.job_get(&id).unwrap().unwrap().result,
            Some(json!({"from": "thief"}))
        );
    }

    #[tokio::test]
    async fn a_job_that_keeps_being_cut_off_is_given_up_on() {
        let store = Arc::new(MemoryJobStore::default());
        let mut runner = JobRunner::with_lease(store.clone(), SHORT);
        runner.register("count", Arc::new(|_: &StoredJob| Ok(json!({}))));
        let runner = Arc::new(runner);
        left_by_a_dead_server(store.as_ref(), "stuck", "count", MAX_ATTEMPTS);
        runner.recover();
        let done = settled(store.as_ref(), "stuck").await;
        assert_eq!(done.status, JobStatus::Failed);
        assert!(done.error.unwrap().contains("gave up"));
    }

    #[tokio::test]
    async fn a_kind_this_server_does_not_handle_is_left_for_one_that_does() {
        let store = Arc::new(MemoryJobStore::default());
        let mut old = JobRunner::with_lease(store.clone(), SHORT);
        old.register("export", Arc::new(|_: &StoredJob| Ok(json!({}))));
        let old = Arc::new(old);
        store
            .job_create("new-kind", "from-the-future", &json!({}), 1, None)
            .unwrap();
        old.recover();
        tokio::time::sleep(SHORT).await;
        let row = store.job_get("new-kind").unwrap().unwrap();
        assert_eq!(
            (row.status, row.attempts, row.lease_owner),
            (JobStatus::Accepted, 0, None),
            "an older server does not fail a job it has never heard of"
        );
        let mut newer = JobRunner::with_lease(store.clone(), SHORT);
        newer.register(
            "from-the-future",
            Arc::new(|_: &StoredJob| Ok(json!({"ok": true}))),
        );
        let newer = Arc::new(newer);
        newer.recover();
        let done = settled(store.as_ref(), "new-kind").await;
        assert_eq!(done.status, JobStatus::Completed);
    }

    #[tokio::test]
    async fn a_dropped_runner_stops_sweeping() {
        let store = Arc::new(MemoryJobStore::default());
        let mut runner = JobRunner::with_lease(store.clone(), SHORT);
        runner.register("export", Arc::new(|_: &StoredJob| Ok(json!({}))));
        let runner = Arc::new(runner);
        runner.recover();
        drop(runner);
        tokio::time::sleep(SHORT).await;
        store
            .job_create("after-the-drop", "export", &json!({}), 1, None)
            .unwrap();
        tokio::time::sleep(SHORT * 2).await;
        let row = store.job_get("after-the-drop").unwrap().unwrap();
        assert_eq!(
            (row.status, row.attempts),
            (JobStatus::Accepted, 0),
            "nobody is left to take it"
        );
    }
}
