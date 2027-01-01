//! A live query, or a resource watched over MCP, and a burst of commits that it reads.
//!
//! A commit can overtake a run of a live query in two ways. It can be published while the query
//! runs, or it can still be on its way to storage when the run ends: its timestamp is taken, and
//! no snapshot holds it yet. `Contended` makes each of them happen on every run, so these tests
//! do not depend on how fast anything is.

use std::cell::Cell;
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

use axum::body::Body;
use futures_util::{SinkExt, StreamExt};
use refhir_database::Database;
use refhir_fhir::{import_resource, install_package_dir, minir4_dir, Catalog};
use refhir_persistence::{
    ConflictStrategy, DocumentLogEntry, IndexScanEntry, IndexScanRow, PersistError, Persistence,
    PersistenceGlobalKey, PersistenceIndexEntry, PersistenceReader, TimestampRange,
};
use refhir_sqlite::SqlitePersistence;
use refhir_types::{DocumentId, IndexId, Interval, Order, Timestamp};
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tower::ServiceExt;

use crate::app;
use crate::mcp_tests::{Client, Events, Modern};
use crate::sync::HOLD_BACK;
use crate::tests::{connect, next_json, patient, send as send_http};

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// More than the server used to try before it gave a query up.
const COMMITS: usize = 12;

thread_local! {
    /// Set while this thread makes the commit that overtakes a run, whose own reads overtake
    /// nothing.
    static OVERTAKING: Cell<bool> = const { Cell::new(false) };
}

/// Makes a commit, if the snapshot it is given is still the newest.
type Overtake = Box<dyn Fn(Timestamp) + Send + Sync>;

/// SQLite, with commits that arrive at the worst moment.
#[derive(Clone)]
struct Contended {
    store: SqlitePersistence,
    /// Makes one more commit. It is called when a run reads a snapshot that nothing has overtaken
    /// yet, so each run is overtaken by exactly one commit.
    overtake: Arc<OnceLock<Overtake>>,
    /// The ids whose writes wait in storage until they are let go.
    held: Arc<(Mutex<Held>, Condvar)>,
    reads: Arc<AtomicUsize>,
}

#[derive(Default)]
struct Held {
    ids: BTreeSet<String>,
    waiting: BTreeSet<String>,
}

impl Contended {
    fn new() -> Self {
        Self {
            store: SqlitePersistence::open_in_memory().unwrap(),
            overtake: Arc::default(),
            held: Arc::default(),
            reads: Arc::default(),
        }
    }

    fn read_at(&self, snapshot: Timestamp) {
        self.reads.fetch_add(1, Ordering::SeqCst);
        let Some(overtake) = self.overtake.get() else {
            return;
        };
        if OVERTAKING.replace(true) {
            return;
        }
        overtake(snapshot);
        OVERTAKING.set(false);
    }

    fn hold(&self, id: &str) {
        self.held.0.lock().unwrap().ids.insert(id.into());
    }

    fn release(&self, id: &str) {
        self.held.0.lock().unwrap().ids.remove(id);
        self.held.1.notify_all();
    }

    /// Waits until the write of `id` has reached storage and is held there.
    async fn reached(&self, id: &str) {
        for _ in 0..1000 {
            if self.held.0.lock().unwrap().waiting.contains(id) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("the write of {id} did not reach storage");
    }

    /// Waits until nothing reads the store any more.
    async fn quiet(&self) {
        let mut before = self.reads.load(Ordering::SeqCst);
        for _ in 0..20 {
            tokio::time::sleep(Duration::from_millis(250)).await;
            let now = self.reads.load(Ordering::SeqCst);
            if now == before {
                return;
            }
            before = now;
        }
        panic!("the query is run again and again though nothing changes");
    }
}

impl PersistenceReader for Contended {
    fn load_documents(
        &self,
        range: TimestampRange,
        order: Order,
    ) -> Result<Vec<DocumentLogEntry>, PersistError> {
        self.store.load_documents(range, order)
    }
    fn latest_document(
        &self,
        id: &DocumentId,
        snapshot: Timestamp,
    ) -> Result<Option<DocumentLogEntry>, PersistError> {
        self.read_at(snapshot);
        self.store.latest_document(id, snapshot)
    }
    fn latest_documents(
        &self,
        ids: &[DocumentId],
        snapshot: Timestamp,
    ) -> Result<Vec<Option<DocumentLogEntry>>, PersistError> {
        self.read_at(snapshot);
        self.store.latest_documents(ids, snapshot)
    }
    fn previous_revision(
        &self,
        id: &DocumentId,
        at: Timestamp,
    ) -> Result<Option<DocumentLogEntry>, PersistError> {
        self.store.previous_revision(id, at)
    }
    fn exact_revision(
        &self,
        id: &DocumentId,
        ts: Timestamp,
    ) -> Result<Option<DocumentLogEntry>, PersistError> {
        self.store.exact_revision(id, ts)
    }
    fn document_history(
        &self,
        id: &DocumentId,
        snapshot: Timestamp,
    ) -> Result<Vec<DocumentLogEntry>, PersistError> {
        self.store.document_history(id, snapshot)
    }
    fn index_scan(
        &self,
        index_id: &IndexId,
        read_timestamp: Timestamp,
        interval: &Interval,
        order: Order,
    ) -> Result<Vec<IndexScanRow>, PersistError> {
        self.read_at(read_timestamp);
        self.store
            .index_scan(index_id, read_timestamp, interval, order)
    }
    fn index_scan_ranges(
        &self,
        index_id: &IndexId,
        read_timestamp: Timestamp,
        intervals: &[Interval],
    ) -> Result<Vec<Vec<IndexScanRow>>, PersistError> {
        self.read_at(read_timestamp);
        self.store
            .index_scan_ranges(index_id, read_timestamp, intervals)
    }
    fn index_scan_ids(
        &self,
        index_id: &IndexId,
        read_timestamp: Timestamp,
        interval: &Interval,
        order: Order,
        limit: Option<usize>,
    ) -> Result<Vec<IndexScanEntry>, PersistError> {
        self.read_at(read_timestamp);
        self.store
            .index_scan_ids(index_id, read_timestamp, interval, order, limit)
    }
    fn get_persistence_global(
        &self,
        key: PersistenceGlobalKey,
    ) -> Result<Option<Value>, PersistError> {
        self.store.get_persistence_global(key)
    }
    fn max_ts(&self) -> Result<Option<Timestamp>, PersistError> {
        self.store.max_ts()
    }
    fn load_index_writes(
        &self,
        range: TimestampRange,
    ) -> Result<Vec<PersistenceIndexEntry>, PersistError> {
        self.store.load_index_writes(range)
    }
}

impl Persistence for Contended {
    fn is_fresh(&self) -> bool {
        self.store.is_fresh()
    }
    fn advance_published_ts(&self, ts: Timestamp) -> Result<(), PersistError> {
        self.store.advance_published_ts(ts)
    }
    fn reader(&self) -> Arc<dyn PersistenceReader> {
        Arc::new(self.clone())
    }
    fn write(
        &self,
        documents: &[DocumentLogEntry],
        indexes: &[PersistenceIndexEntry],
        conflict_strategy: ConflictStrategy,
    ) -> Result<(), PersistError> {
        for id in documents.iter().filter_map(|entry| entry.id.id_str()) {
            let (held, changed) = &*self.held;
            let mut held = held.lock().unwrap();
            // Not for ever, so that a test that fails before it lets the write go still ends.
            while held.ids.contains(id) {
                held.waiting.insert(id.to_string());
                let (next, wait) = changed.wait_timeout(held, Duration::from_secs(20)).unwrap();
                held = next;
                if wait.timed_out() {
                    break;
                }
            }
        }
        self.store.write(documents, indexes, conflict_strategy)
    }
    fn write_persistence_global(
        &self,
        key: PersistenceGlobalKey,
        value: &Value,
    ) -> Result<(), PersistError> {
        self.store.write_persistence_global(key, value)
    }
    /// Writes wait here before SQLite's own lock, so several can be on their way at once.
    fn max_concurrent_writes(&self) -> usize {
        4
    }
}

/// A primary on contended storage.
fn primary() -> (Contended, Arc<Database>, Arc<RwLock<Catalog>>) {
    let store = Contended::new();
    let db = Arc::new(Database::open(Arc::new(store.clone())).unwrap());
    let catalog = Arc::new(RwLock::new(Catalog::empty()));
    install_package_dir(&store.store, &db, &catalog, minir4_dir()).unwrap();
    (store, db, catalog)
}

fn admit(db: &Database, catalog: &RwLock<Catalog>, id: &str) {
    import_resource(db, &catalog.read().unwrap(), &patient(id)).unwrap();
}

/// Changes a patient to one that is not active.
fn discharge(db: &Database, catalog: &RwLock<Catalog>, id: &str, family: &str) {
    let patient =
        json!({"resourceType": "Patient", "id": id, "active": false, "name": [{"family": family}]});
    let args = json!({"id": id, "resource": patient});
    refhir_fhir::run(db, &catalog.read().unwrap(), "Patient/update", &args).unwrap();
}

/// A connection to a server on `db`.
async fn serve(store: &Contended, db: &Arc<Database>, catalog: &Arc<RwLock<Catalog>>) -> Socket {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = app(db.clone(), catalog.clone(), Arc::new(store.store.clone()));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    connect(&format!("ws://{addr}/sync")).await.0
}

async fn send(socket: &mut Socket, message: Value) {
    socket
        .send(Message::Text(message.to_string().into()))
        .await
        .unwrap();
}

/// Opens a live query on the patients that are active.
async fn open(socket: &mut Socket) {
    open_with(socket, json!({"active": "true", "_count": "100"})).await;
}

async fn open_with(socket: &mut Socket, args: Value) {
    let add = json!({"type": "Add", "queryId": 1, "udfPath": "Patient/search", "args": args});
    send(
        socket,
        json!({"type": "ModifyQuerySet", "baseVersion": 0, "newVersion": 1, "modifications": [add]}),
    )
    .await;
}

/// The ids in the next result of the live query. Anything else, a `QueryFailed` first of all, is
/// a failure.
async fn next_view(socket: &mut Socket) -> BTreeSet<String> {
    let message = next_json(socket).await;
    assert_eq!(message["type"], "Transition", "{message}");
    let items = message["modifications"].as_array().unwrap();
    assert_eq!(items.len(), 1, "{message}");
    assert_eq!(items[0]["type"], "QueryUpdated", "{message}");
    items[0]["value"]["entry"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|entry| entry["resource"]["id"].as_str().unwrap().to_string())
        .collect()
}

/// The patients there are after `n` commits: each commit adds the next one.
fn after(n: usize) -> BTreeSet<String> {
    (0..n).map(|n| format!("p{n:02}")).collect()
}

/// Reads results until the one that holds every patient, and gives how many came. Each of them
/// has to be the true result after some commit, and none may be older than the one before it.
async fn follow(socket: &mut Socket, mut seen: usize, all: usize) -> usize {
    let mut updates = 0;
    while seen < all {
        let view = next_view(socket).await;
        updates += 1;
        assert_eq!(view, after(view.len()), "a result that no commit had");
        assert!(view.len() >= seen, "{} after {seen}", view.len());
        seen = view.len();
    }
    updates
}

/// A client is told at once, then no more often than `HOLD_BACK` while its query is overtaken, and
/// of the last commit. How many of a burst that is depends on how fast the machine runs the query.
fn assert_held_back(told: usize, began: Instant) {
    let took = began.elapsed();
    let most = 2 + took.as_millis() / HOLD_BACK.as_millis();
    assert!(told as u128 <= most, "told {told} times in {took:?}");
}

/// Has every run of a query on `served` overtaken by a commit on `primary`, as often as the
/// counter it gives back says. The commits add the patients of [`after`] in order.
fn overtake_every_run(
    store: &Contended,
    served: &Arc<Database>,
    primary: &Arc<Database>,
    catalog: &Arc<RwLock<Catalog>>,
) -> (Arc<AtomicUsize>, Arc<AtomicUsize>) {
    let (left, made) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let hook = {
        let (left, made) = (left.clone(), made.clone());
        let (served, primary) = (Arc::downgrade(served), Arc::downgrade(primary));
        let catalog = catalog.clone();
        move |snapshot| {
            let (Some(served), Some(primary)) = (served.upgrade(), primary.upgrade()) else {
                return;
            };
            if left.load(Ordering::SeqCst) == 0 || served.latest_ts() != snapshot {
                return;
            }
            left.fetch_sub(1, Ordering::SeqCst);
            let n = made.fetch_add(1, Ordering::SeqCst);
            admit(&primary, &catalog, &format!("p{n:02}"));
            if served.is_read_only() {
                served.refresh().unwrap();
            }
            assert!(served.latest_ts() > snapshot);
        }
    };
    assert!(store.overtake.set(Box::new(hook)).is_ok());
    (left, made)
}

/// Opens a query while a commit overtakes every run of it, and then does the same to the open
/// query. `served` is the database the connection is on.
async fn survives_a_burst(
    store: Contended,
    served: Arc<Database>,
    primary: Arc<Database>,
    catalog: Arc<RwLock<Catalog>>,
) {
    let mut socket = serve(&store, &served, &catalog).await;
    let (left, made) = overtake_every_run(&store, &served, &primary, &catalog);

    let began = Instant::now();
    left.store(COMMITS, Ordering::SeqCst);
    open(&mut socket).await;
    let updates = follow(&mut socket, 0, COMMITS).await;
    assert_held_back(updates, began);
    store.quiet().await;

    // One commit wakes the open query, and the rest overtake its runs.
    let began = Instant::now();
    let n = made.fetch_add(1, Ordering::SeqCst);
    left.store(COMMITS, Ordering::SeqCst);
    OVERTAKING.set(true);
    admit(&primary, &catalog, &format!("p{n:02}"));
    OVERTAKING.set(false);
    if served.is_read_only() {
        served.refresh().unwrap();
    }
    let updates = follow(&mut socket, COMMITS, 2 * COMMITS + 1).await;
    assert_held_back(updates, began);
    store.quiet().await;

    // It is a live query like any other again.
    let n = made.fetch_add(1, Ordering::SeqCst);
    admit(&primary, &catalog, &format!("p{n:02}"));
    if served.is_read_only() {
        served.refresh().unwrap();
    }
    assert_eq!(next_view(&mut socket).await, after(2 * COMMITS + 2));
}

/// A live query is opened, and stays open, while every run of it is overtaken by a commit. It
/// ends at the result after the last one.
#[tokio::test(flavor = "multi_thread")]
async fn a_live_query_survives_commits_that_overtake_every_run_of_it() {
    let (store, db, catalog) = primary();
    survives_a_burst(store, db.clone(), db, catalog).await;
}

/// The same on a replica, which applies the commits of a primary.
#[tokio::test(flavor = "multi_thread")]
async fn a_live_query_on_a_replica_survives_commits_that_overtake_every_run_of_it() {
    let (store, primary, catalog) = primary();
    let replica = Arc::new(Database::open_read_only(Arc::new(store.clone())).unwrap());
    survives_a_burst(store, replica, primary, catalog).await;
}

/// A patient leaves a kept search while one more write of the same patient is on its way. The result
/// without them is held back, and the next run finds nothing newer. The client is still told: it has
/// not had that result.
#[tokio::test(flavor = "multi_thread")]
async fn a_result_that_was_held_back_is_told_when_the_next_run_finds_nothing_newer() {
    let (store, db, catalog) = primary();
    let mut socket = serve(&store, &db, &catalog).await;
    admit(&db, &catalog, "p00");
    admit(&db, &catalog, "p01");
    let args = json!({"active": "true", "_sort": "name", "_count": "100"});
    open_with(&mut socket, args).await;
    assert_eq!(next_view(&mut socket).await, after(2));

    // The first run that reads the commit below is overtaken by a write that stays in storage.
    let before = db.latest_ts();
    let slow = Arc::new(Mutex::new(None));
    let hook = {
        let (store, slow) = (store.clone(), slow.clone());
        let (db, catalog) = (Arc::downgrade(&db), catalog.clone());
        let armed = AtomicBool::new(true);
        move |snapshot| {
            let Some(db) = db.upgrade() else { return };
            if snapshot <= before || !armed.swap(false, Ordering::SeqCst) {
                return;
            }
            store.hold("p01");
            let catalog = catalog.clone();
            *slow.lock().unwrap() = Some(std::thread::spawn(move || {
                discharge(&db, &catalog, "p01", "Hale");
            }));
            let (held, _) = &*store.held;
            let deadline = Instant::now() + Duration::from_secs(10);
            while !held.lock().unwrap().waiting.contains("p01") {
                assert!(Instant::now() < deadline, "the write did not reach storage");
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    };
    assert!(store.overtake.set(Box::new(hook)).is_ok());
    discharge(&db, &catalog, "p01", "Moss");

    let told = timeout(Duration::from_secs(5), next_view(&mut socket)).await;
    let slow = slow.lock().unwrap().take();
    store.release("p01");
    slow.expect("no write overtook the run").join().unwrap();
    assert_eq!(told.expect("the client still shows p01"), after(1));
    store.quiet().await;
}

/// A commit that is still on its way to storage overtakes every run until it arrives, however
/// often the query is run. The query shows what was true before it meanwhile, and the connection
/// answers other messages.
#[tokio::test(flavor = "multi_thread")]
async fn a_live_query_survives_a_commit_that_is_slow_to_reach_storage() {
    let (store, db, catalog) = primary();
    let mut socket = serve(&store, &db, &catalog).await;
    let commit = |id: &'static str| {
        let (db, catalog) = (db.clone(), catalog.clone());
        tokio::task::spawn_blocking(move || admit(&db, &catalog, id))
    };
    commit("p00").await.unwrap();

    // Opened while a commit is on its way.
    store.hold("p01");
    let slow = commit("p01");
    store.reached("p01").await;
    open(&mut socket).await;
    assert_eq!(next_view(&mut socket).await, after(1));
    store.release("p01");
    slow.await.unwrap();
    follow(&mut socket, 1, 2).await;
    store.quiet().await;

    // Open while one commit arrives and the next is on its way.
    store.hold("p02");
    store.hold("p03");
    let first = commit("p02");
    store.reached("p02").await;
    let second = commit("p03");
    store.reached("p03").await;
    store.release("p02");
    first.await.unwrap();
    // It is not known when the last commit arrives, so the one before it is not kept back.
    follow(&mut socket, 2, 3).await;
    send(
        &mut socket,
        json!({"type": "Mutation", "requestId": 7, "udfPath": "Patient/read", "args": {"id": "p02"}}),
    )
    .await;
    let answer = loop {
        let message = next_json(&mut socket).await;
        if message["type"] == "MutationResponse" {
            break message;
        }
        assert_eq!(
            message["modifications"][0]["type"], "QueryUpdated",
            "{message}"
        );
    };
    assert_eq!(answer["success"], true, "{answer}");
    store.release("p03");
    second.await.unwrap();
    follow(&mut socket, 3, 4).await;
    store.quiet().await;
    assert!(
        timeout(Duration::from_millis(100), next_json(&mut socket))
            .await
            .is_err(),
        "a result came though nothing changed"
    );
}

/// The patients that are active, as a resource to watch over MCP.
const ACTIVE: &str = "fhir://Patient?active=true&_count=100";

/// An event stream on [`ACTIVE`]. A refusal is a failure.
async fn events(client: &mut Modern) -> Events {
    let watch = json!({"name": "fhir.resource.changed", "arguments": {"uri": ACTIVE}});
    let mut events = client.open("events/stream", watch).await.1.unwrap();
    let active = events.next_told().await;
    assert_eq!(active["method"], "notifications/events/active", "{active}");
    events
}

/// Reads events until the one that names every patient, and gives how many came. Each has to name
/// the patients there were after some commit, and the end of the subscription is a failure.
async fn follow_events(events: &mut Events, mut seen: usize, all: usize) -> usize {
    let mut told = 0;
    while seen < all {
        let event = events.next_told().await;
        assert_eq!(event["method"], "notifications/events/event", "{event}");
        let basis: BTreeSet<String> = event["params"]["data"]["basis"]
            .as_array()
            .unwrap()
            .iter()
            .map(|token| token.as_str().unwrap())
            .map(|token| token["Patient/".len()..token.find('@').unwrap()].to_string())
            .collect();
        told += 1;
        assert_eq!(basis, after(basis.len()), "a result that no commit had");
        assert!(basis.len() > seen, "{} after {seen}", basis.len());
        seen = basis.len();
    }
    told
}

/// A resource is watched over MCP, and stays watched, while a commit overtakes every run of it.
/// The client is told of the last one.
#[tokio::test(flavor = "multi_thread")]
async fn a_watched_resource_survives_commits_that_overtake_every_run_of_it() {
    let (store, db, catalog) = primary();
    let app = app(db.clone(), catalog.clone(), Arc::new(store.store.clone()));
    let mut client = Modern::new(&app, None);
    let (left, made) = overtake_every_run(&store, &db, &db, &catalog);

    let began = Instant::now();
    left.store(COMMITS, Ordering::SeqCst);
    let mut events = events(&mut client).await;
    let told = follow_events(&mut events, 0, COMMITS).await;
    assert_held_back(told, began);
    store.quiet().await;

    let began = Instant::now();
    let n = made.fetch_add(1, Ordering::SeqCst);
    left.store(COMMITS, Ordering::SeqCst);
    OVERTAKING.set(true);
    admit(&db, &catalog, &format!("p{n:02}"));
    OVERTAKING.set(false);
    let told = follow_events(&mut events, COMMITS, 2 * COMMITS + 1).await;
    assert_held_back(told, began);
    store.quiet().await;
}

/// The same for a watch that was made before the commits came.
#[tokio::test(flavor = "multi_thread")]
async fn a_resource_that_is_watched_already_is_not_let_go_in_a_burst() {
    let (store, db, catalog) = primary();
    let app = app(db.clone(), catalog.clone(), Arc::new(store.store.clone()));
    let mut client = Modern::new(&app, None);
    let mut events = events(&mut client).await;
    let (left, made) = overtake_every_run(&store, &db, &db, &catalog);
    let n = made.fetch_add(1, Ordering::SeqCst);
    left.store(COMMITS, Ordering::SeqCst);
    OVERTAKING.set(true);
    admit(&db, &catalog, &format!("p{n:02}"));
    OVERTAKING.set(false);
    follow_events(&mut events, 0, COMMITS + 1).await;
}

/// The stream of a session.
async fn listen(app: &axum::Router, client: &Client) -> axum::body::BodyDataStream {
    let request = client.request("GET", "/mcp").body(Body::empty()).unwrap();
    let stream = app.clone().oneshot(request).await.unwrap();
    assert!(stream.status().is_success());
    stream.into_body().into_data_stream()
}

/// Whether the next thing the stream tells is that `uri` changed, within a few seconds.
async fn is_told(stream: &mut axum::body::BodyDataStream, uri: &str) -> bool {
    let told = timeout(Duration::from_secs(3), async {
        let mut seen = String::new();
        while !seen.contains("notifications/resources/updated") {
            seen.push_str(&String::from_utf8_lossy(
                &stream.next().await.unwrap().unwrap(),
            ));
        }
        seen
    });
    told.await.is_ok_and(|seen| seen.contains(uri))
}

/// A session watches a resource while a commit is on its way to storage, with no stream open.
/// Nothing is run for it until one opens, and then the client is told of the commit.
#[tokio::test(flavor = "multi_thread")]
async fn a_watch_that_was_overtaken_waits_for_a_stream() {
    let (store, db, catalog) = primary();
    let app = app(db.clone(), catalog.clone(), Arc::new(store.store.clone()));
    admit(&db, &catalog, "p00");
    let mut client = Client::new(&app, None);
    client.initialize("").await;

    store.hold("p01");
    let slow = {
        let (db, catalog) = (db.clone(), catalog.clone());
        tokio::task::spawn_blocking(move || admit(&db, &catalog, "p01"))
    };
    store.reached("p01").await;
    let watched = client
        .call("resources/subscribe", json!({"uri": ACTIVE}))
        .await;
    assert!(watched.get("error").is_none(), "{watched}");
    store.quiet().await;
    store.release("p01");
    slow.await.unwrap();

    let mut stream = listen(&app, &client).await;
    assert!(is_told(&mut stream, ACTIVE).await);
}

/// A session that watches `uris`, with one patient there.
async fn watching(
    app: &axum::Router,
    db: &Database,
    catalog: &RwLock<Catalog>,
    uris: &[&str],
) -> Client {
    admit(db, catalog, "p00");
    let mut client = Client::new(app, None);
    client.initialize("").await;
    for uri in uris {
        let watched = client
            .call("resources/subscribe", json!({"uri": uri}))
            .await;
        assert!(watched.get("error").is_none(), "{watched}");
    }
    client
}

/// The stream closes while the watch is run for a change. The change is told on the next one.
#[tokio::test(flavor = "multi_thread")]
async fn a_change_is_told_though_the_stream_closed_while_the_watch_was_run() {
    let (store, db, catalog) = primary();
    let app = app(db.clone(), catalog.clone(), Arc::new(store.store.clone()));
    let client = watching(&app, &db, &catalog, &[ACTIVE]).await;

    // The first read of the run closes the stream.
    let stream = Arc::new(Mutex::new(Some(listen(&app, &client).await)));
    let closing = stream.clone();
    let close = move |_| drop(closing.lock().unwrap().take());
    assert!(store.overtake.set(Box::new(close)).is_ok());
    OVERTAKING.set(true);
    admit(&db, &catalog, "p01");
    OVERTAKING.set(false);
    store.quiet().await;
    assert!(stream.lock().unwrap().is_none(), "the watch was not run");

    let mut next = listen(&app, &client).await;
    assert!(is_told(&mut next, ACTIVE).await);
}

/// The client goes without taking what waits, one of which is that a resource is gone and its
/// watch over. It is told on the next stream, once, and not of what it no longer watches.
#[tokio::test(flavor = "multi_thread")]
async fn a_change_that_waited_on_a_closed_stream_is_told_on_the_next() {
    let (store, db, catalog) = primary();
    let app = app(db.clone(), catalog.clone(), Arc::new(store.store.clone()));
    let one = "fhir://Patient/p00";
    let mut client = watching(&app, &db, &catalog, &[ACTIVE, one]).await;

    let stream = listen(&app, &client).await;
    let gone = send_http(&app, "DELETE", "/Patient/p00", None, None).await;
    assert!(gone.status.is_success());
    store.quiet().await;
    drop(stream);
    client
        .call("resources/unsubscribe", json!({"uri": ACTIVE}))
        .await;

    let mut next = listen(&app, &client).await;
    assert!(is_told(&mut next, one).await);
    assert!(!is_told(&mut next, "").await, "told twice, or of more");
}
