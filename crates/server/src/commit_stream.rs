//! The commit stream: a primary sends a note for each commit to its replicas over one WebSocket
//! (`[cluster] commit_bus = "primary"`).
//!
//! A replica opens `GET /cluster/commits` on its `--primary-url` with the cluster secret in
//! `x-refhir-cluster-secret`, and sends one `Follow` message: the tenants it wants, or all of them.
//! The primary answers `Following` for each tenant whose writer it is, then a `Commit` for each
//! commit of that tenant, and `Dropped` when it stops being that tenant's writer. A note holds
//! index keys only, never a document.
//!
//! The primary sends a note only after it has recorded the watermark that covers the commit, so a
//! replica that applies notes never passes the published watermark. A replica applies a note only
//! if it follows the last commit it applied (`Database::apply_note`), and otherwise reads the log.
//! While every replica it knows of a tenant is connected, the primary stops announcing that
//! tenant's publishes with Postgres `NOTIFY`. A replica that loses the stream waits on `NOTIFY`
//! and its timer again, as with `commit_bus = "database"`, and reconnects with a growing wait.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::extract::ws::{Message, Utf8Bytes, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use base64::Engine as _;
use futures_util::{SinkExt, StreamExt};
use refhir_database::{
    CommitBus, CommitNote, CommitSource, Database, DatabaseSource, Heard, NoteQueue,
};
use refhir_types::{IndexId, Timestamp};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

/// Where a primary serves the stream.
pub const PATH: &str = "/cluster/commits";
/// The request header that carries the cluster secret.
pub const SECRET_HEADER: &str = "x-refhir-cluster-secret";
/// The fewest characters a cluster secret may have.
pub const MIN_SECRET_CHARS: usize = 16;

/// How often the primary pings a replica, and looks again whether to announce.
const PING: Duration = Duration::from_secs(10);
/// A replica that hears nothing for this long takes the connection for dead.
const SILENT: Duration = Duration::from_secs(30);
/// How long a replica has to say what it follows.
const HELLO: Duration = Duration::from_secs(10);
/// Frames that wait for one replica. A replica this far behind is disconnected, and reads the log.
const FOLLOWER_QUEUE: usize = 4096;
/// How long a replica that left still keeps the primary announcing with `NOTIFY`.
const FORGET: Duration = Duration::from_secs(300);
/// How often a feed looks for a watermark that a retry recorded.
const RELEASE_TICK: Duration = Duration::from_millis(50);
/// The wait before a replica connects again: the first, doubling up to the longest.
const RETRY_FIRST: Duration = Duration::from_millis(100);
const RETRY_LONGEST: Duration = Duration::from_secs(5);
/// The longest a replica without the stream waits before it looks whether the stream is back.
const FALLBACK_SLICE: Duration = Duration::from_millis(100);

fn digest(secret: &str) -> [u8; 32] {
    Sha256::digest(secret.as_bytes()).into()
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|age| age.as_millis() as u64)
        .unwrap_or(0)
}

fn tenant_json(tenant: &Option<String>) -> Value {
    tenant.as_deref().map_or(Value::Null, |name| json!(name))
}

/// Checks a cluster secret's length.
pub fn check_secret(secret: &str) -> Result<(), String> {
    if secret.chars().count() < MIN_SECRET_CHARS {
        return Err(format!(
            "the cluster secret (REFHIR_CLUSTER_SECRET) is shorter than {MIN_SECRET_CHARS} \
             characters; make one with `openssl rand -hex 32`"
        ));
    }
    Ok(())
}

// --- The primary -------------------------------------------------------------------------------

/// The primary's side: the feed of each tenant it writes, and the replicas that follow them.
pub struct CommitStream {
    secret: [u8; 32],
    feeds: RwLock<HashMap<Option<String>, Arc<Feed>>>,
    /// Every open connection, so a feed that opens later finds the replicas that want it.
    conns: Mutex<HashMap<u64, Arc<Conn>>>,
    next_conn: AtomicU64,
    stopped: AtomicBool,
}

/// One replica connection.
struct Conn {
    id: u64,
    follower: String,
    frames: tokio::sync::mpsc::Sender<Utf8Bytes>,
    /// Follows every tenant.
    all: AtomicBool,
    /// The tenants asked for by name.
    wants: Mutex<HashSet<Option<String>>>,
    /// Set when the primary drops the connection (it fell behind or the feed ended).
    kicked: tokio::sync::Notify,
    kick_reason: Mutex<Option<&'static str>>,
}

impl Conn {
    fn wants(&self, tenant: &Option<String>) -> bool {
        self.all.load(Ordering::SeqCst) || self.wants.lock().expect("wants").contains(tenant)
    }

    fn kick(&self, reason: &'static str) {
        *self.kick_reason.lock().expect("kick") = Some(reason);
        self.kicked.notify_one();
    }
}

/// One tenant's notes, from its database to the replicas that follow it.
pub struct Feed {
    tenant: Option<String>,
    notes: tokio::sync::mpsc::UnboundedSender<CommitNote>,
    conns: Mutex<Vec<Arc<Conn>>>,
    /// Each follower id the feed has seen: how many connections it has, and since when it has none.
    followers: Mutex<HashMap<String, Presence>>,
    announcing: AtomicBool,
    sent: AtomicU64,
    dropped: AtomicU64,
    db: Weak<Database>,
}

#[derive(Default)]
struct Presence {
    conns: usize,
    gone_since: Option<Instant>,
}

impl CommitBus for Feed {
    fn publish(&self, note: CommitNote) {
        let _ = self.notes.send(note);
    }

    fn status(&self) -> Value {
        let followers = self.followers.lock().expect("followers");
        json!({
            "role": "primary",
            "followers": followers.values().filter(|p| p.conns > 0).count(),
            "followers_away": followers.values().filter(|p| p.conns == 0).count(),
            "notes_sent": self.sent.load(Ordering::Relaxed),
            "followers_dropped": self.dropped.load(Ordering::Relaxed),
            "announcing": self.announcing.load(Ordering::Relaxed),
        })
    }
}

impl Feed {
    fn following_frame(&self) -> Utf8Bytes {
        json!({"type": "Following", "tenant": tenant_json(&self.tenant)})
            .to_string()
            .into()
    }

    fn join(&self, conn: &Arc<Conn>) {
        if self
            .conns
            .lock()
            .expect("conns")
            .iter()
            .any(|other| other.id == conn.id)
        {
            return;
        }
        if conn.frames.try_send(self.following_frame()).is_err() {
            conn.kick("too far behind");
            return;
        }
        self.conns.lock().expect("conns").push(conn.clone());
        self.followers
            .lock()
            .expect("followers")
            .entry(conn.follower.clone())
            .or_default()
            .conns += 1;
        self.decide_announcing();
    }

    fn leave(&self, conn: &Conn) {
        let removed = {
            let mut conns = self.conns.lock().expect("conns");
            let before = conns.len();
            conns.retain(|other| other.id != conn.id);
            before != conns.len()
        };
        if removed {
            let mut followers = self.followers.lock().expect("followers");
            if let Some(presence) = followers.get_mut(&conn.follower) {
                presence.conns = presence.conns.saturating_sub(1);
                if presence.conns == 0 {
                    presence.gone_since = Some(Instant::now());
                }
            }
        }
        self.decide_announcing();
    }

    /// Quiet while at least one replica follows and every one seen lately is connected.
    fn decide_announcing(&self) {
        let quiet = {
            let mut followers = self.followers.lock().expect("followers");
            followers
                .retain(|_, p| p.conns > 0 || p.gone_since.is_some_and(|at| at.elapsed() < FORGET));
            !followers.is_empty() && followers.values().all(|p| p.conns > 0)
        };
        let announcing = !quiet;
        if self.announcing.swap(announcing, Ordering::SeqCst) != announcing {
            if let Some(db) = self.db.upgrade() {
                db.set_announcing(announcing);
                tracing::info!(
                    tenant = self.tenant.as_deref().unwrap_or(""),
                    "commit stream: {} publishes with NOTIFY",
                    if announcing {
                        "announcing"
                    } else {
                        "no longer announcing"
                    }
                );
            }
        }
    }

    fn send(&self, frame: Utf8Bytes) {
        let mut conns = self.conns.lock().expect("conns");
        let mut behind = Vec::new();
        for conn in conns.iter() {
            if conn.frames.try_send(frame.clone()).is_err() {
                behind.push(conn.id);
                conn.kick("too far behind");
            }
        }
        if !behind.is_empty() {
            conns.retain(|conn| !behind.contains(&conn.id));
            self.dropped
                .fetch_add(behind.len() as u64, Ordering::Relaxed);
        }
        self.sent.fetch_add(1, Ordering::Relaxed);
    }
}

fn commit_frame(tenant: &Option<String>, note: &CommitNote) -> Utf8Bytes {
    let b64 = base64::engine::general_purpose::STANDARD;
    let keys: Vec<Value> = note
        .keys
        .iter()
        .map(|(index, key)| json!([index.as_str(), b64.encode(key)]))
        .collect();
    json!({
        "type": "Commit",
        "tenant": tenant_json(tenant),
        "ts": note.ts.as_u64(),
        "prev": note.prev_ts.as_u64(),
        "sent_ms": unix_ms(),
        "keys": keys,
    })
    .to_string()
    .into()
}

/// Moves a feed's notes to its replicas once the recorded watermark covers them, until the
/// database is gone.
async fn pump(
    feed: Weak<Feed>,
    db: Weak<Database>,
    mut notes: tokio::sync::mpsc::UnboundedReceiver<CommitNote>,
    mut commits: tokio::sync::mpsc::UnboundedReceiver<Timestamp>,
) {
    let mut waiting: VecDeque<CommitNote> = VecDeque::new();
    let mut tick = tokio::time::interval(RELEASE_TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut announce_check = Instant::now();
    loop {
        tokio::select! {
            note = notes.recv() => match note {
                Some(note) => waiting.push_back(note),
                None => return,
            },
            // A commit published, and its watermark recorded unless that failed.
            _ = commits.recv() => {}
            _ = tick.tick() => {}
        }
        let (Some(feed), Some(db)) = (feed.upgrade(), db.upgrade()) else {
            return;
        };
        let recorded = db.recorded_published();
        // With no replica connected, no frame is built. One that connects later catches up from
        // the log.
        let followed = !feed.conns.lock().expect("conns").is_empty();
        while waiting.front().is_some_and(|note| note.ts <= recorded) {
            let note = waiting.pop_front().expect("front");
            if followed {
                feed.send(commit_frame(&feed.tenant, &note));
            } else {
                feed.sent.fetch_add(1, Ordering::Relaxed);
            }
        }
        if announce_check.elapsed() >= PING {
            announce_check = Instant::now();
            feed.decide_announcing();
        }
    }
}

/// How a replica asks to follow.
enum Wants {
    All,
    Tenants(Vec<Option<String>>),
}

impl CommitStream {
    pub fn new(secret: &str) -> Arc<Self> {
        Arc::new(Self {
            secret: digest(secret),
            feeds: RwLock::new(HashMap::new()),
            conns: Mutex::new(HashMap::new()),
            next_conn: AtomicU64::new(1),
            stopped: AtomicBool::new(false),
        })
    }

    /// Streams the commits of `db`, the writer of `tenant` (`None` for a database of one
    /// deployment), to the replicas that follow it. Call from inside the runtime.
    pub fn attach(self: &Arc<Self>, tenant: Option<String>, db: &Arc<Database>) {
        let (notes_tx, notes_rx) = tokio::sync::mpsc::unbounded_channel();
        let (commits_tx, commits_rx) = tokio::sync::mpsc::unbounded_channel();
        let feed = Arc::new(Feed {
            tenant: tenant.clone(),
            notes: notes_tx,
            conns: Mutex::new(Vec::new()),
            followers: Mutex::new(HashMap::new()),
            announcing: AtomicBool::new(true),
            sent: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            db: Arc::downgrade(db),
        });
        if !db.set_commit_bus(feed.clone()) {
            tracing::warn!(
                tenant = tenant.as_deref().unwrap_or(""),
                "commit stream: this database already has a bus, or is a replica"
            );
            return;
        }
        db.on_commit(commits_tx);
        tokio::spawn(pump(
            Arc::downgrade(&feed),
            Arc::downgrade(db),
            notes_rx,
            commits_rx,
        ));
        let old = self
            .feeds
            .write()
            .expect("feeds")
            .insert(tenant.clone(), feed.clone());
        if let Some(old) = old {
            self.end_feed(&old);
        }
        for conn in self.conns_wanting(&tenant) {
            feed.join(&conn);
        }
    }

    fn conns_wanting(&self, tenant: &Option<String>) -> Vec<Arc<Conn>> {
        self.conns
            .lock()
            .expect("conns")
            .values()
            .filter(|conn| conn.wants(tenant))
            .cloned()
            .collect()
    }

    /// Stops streaming `tenant`: its replicas hear `Dropped` and read the log.
    pub fn detach(&self, tenant: &Option<String>) {
        let removed = self.feeds.write().expect("feeds").remove(tenant);
        if let Some(feed) = removed {
            self.end_feed(&feed);
        }
    }

    /// Ends every feed and connection: the replicas read the log until a primary streams again.
    pub fn shut_down(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        let feeds: Vec<Arc<Feed>> = self
            .feeds
            .write()
            .expect("feeds")
            .drain()
            .map(|(_, feed)| feed)
            .collect();
        for feed in feeds {
            self.end_feed(&feed);
        }
        let conns: Vec<Arc<Conn>> = self
            .conns
            .lock()
            .expect("conns")
            .values()
            .cloned()
            .collect();
        for conn in conns {
            conn.kick("the primary is stopping");
        }
    }

    fn end_feed(&self, feed: &Feed) {
        let frame: Utf8Bytes = json!({"type": "Dropped", "tenant": tenant_json(&feed.tenant)})
            .to_string()
            .into();
        // Replicas that followed it wait on `NOTIFY` again.
        if !feed.announcing.swap(true, Ordering::SeqCst) {
            if let Some(db) = feed.db.upgrade() {
                db.set_announcing(true);
            }
        }
        let conns = std::mem::take(&mut *feed.conns.lock().expect("conns"));
        for conn in conns {
            if conn.frames.try_send(frame.clone()).is_err() {
                conn.kick("too far behind");
            }
        }
    }

    /// The route to merge into the process's router, outside every other layer.
    pub fn router(self: &Arc<Self>) -> Router {
        Router::new()
            .route(PATH, get(upgrade))
            .with_state(self.clone())
    }

    fn admits(&self, headers: &HeaderMap) -> bool {
        headers
            .get(SECRET_HEADER)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|secret| digest(secret) == self.secret)
    }

    fn follow(&self, conn: &Arc<Conn>, wants: &Wants) {
        match wants {
            Wants::All => conn.all.store(true, Ordering::SeqCst),
            Wants::Tenants(names) => conn
                .wants
                .lock()
                .expect("wants")
                .extend(names.iter().cloned()),
        }
        // Registered before the feeds are read, so a feed attached meanwhile is joined by one
        // side or the other.
        self.conns
            .lock()
            .expect("conns")
            .insert(conn.id, conn.clone());
        let feeds: Vec<Arc<Feed>> = self
            .feeds
            .read()
            .expect("feeds")
            .iter()
            .filter(|(tenant, _)| conn.wants(tenant))
            .map(|(_, feed)| feed.clone())
            .collect();
        for feed in feeds {
            feed.join(conn);
        }
    }

    fn unfollow(&self, conn: &Conn) {
        self.conns.lock().expect("conns").remove(&conn.id);
        let feeds: Vec<Arc<Feed>> = self
            .feeds
            .read()
            .expect("feeds")
            .values()
            .cloned()
            .collect();
        for feed in feeds {
            feed.leave(conn);
        }
    }
}

fn refuse(status: StatusCode, message: &str) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        json!({"error": message}).to_string(),
    )
        .into_response()
}

async fn upgrade(
    State(stream): State<Arc<CommitStream>>,
    headers: HeaderMap,
    socket: Result<WebSocketUpgrade, axum::extract::ws::rejection::WebSocketUpgradeRejection>,
) -> Response {
    if stream.stopped.load(Ordering::SeqCst) {
        return refuse(StatusCode::SERVICE_UNAVAILABLE, "the primary is stopping");
    }
    if !stream.admits(&headers) {
        return refuse(
            StatusCode::UNAUTHORIZED,
            "the commit stream is for ReFHIR processes that hold the cluster secret",
        );
    }
    let Ok(socket) = socket else {
        return refuse(
            StatusCode::BAD_REQUEST,
            "open the commit stream as a WebSocket",
        );
    };
    socket.on_upgrade(move |socket| serve(stream, socket))
}

fn parse_follow(text: &str) -> Option<(String, Wants)> {
    let value: Value = serde_json::from_str(text).ok()?;
    if value["type"] != "Follow" {
        return None;
    }
    let follower = value["follower"].as_str()?.to_string();
    let wants = match &value["tenants"] {
        Value::String(all) if all == "*" => Wants::All,
        Value::Array(names) => Wants::Tenants(
            names
                .iter()
                .map(|name| name.as_str().map(str::to_string))
                .collect(),
        ),
        _ => return None,
    };
    Some((follower, wants))
}

async fn serve(stream: Arc<CommitStream>, socket: WebSocket) {
    let (mut sink, mut incoming) = socket.split();
    let hello = tokio::time::timeout(HELLO, incoming.next()).await;
    let Ok(Some(Ok(Message::Text(text)))) = hello else {
        return;
    };
    let Some((follower, wants)) = parse_follow(&text) else {
        let _ = sink
            .send(Message::Text(
                json!({"type": "FatalError", "message": "send Follow first"})
                    .to_string()
                    .into(),
            ))
            .await;
        return;
    };
    let (frames, mut queued) = tokio::sync::mpsc::channel(FOLLOWER_QUEUE);
    let conn = Arc::new(Conn {
        id: stream.next_conn.fetch_add(1, Ordering::SeqCst),
        follower,
        frames,
        all: AtomicBool::new(false),
        wants: Mutex::new(HashSet::new()),
        kicked: tokio::sync::Notify::new(),
        kick_reason: Mutex::new(None),
    });
    stream.follow(&conn, &wants);
    // Registered after `shut_down` gathered the connections.
    if stream.stopped.load(Ordering::SeqCst) {
        conn.kick("the primary is stopping");
    }
    let mut ping = tokio::time::interval(PING);
    loop {
        tokio::select! {
            frame = queued.recv() => {
                let Some(frame) = frame else { break };
                if sink.send(Message::Text(frame)).await.is_err() {
                    break;
                }
            }
            _ = conn.kicked.notified() => {
                let reason = conn.kick_reason.lock().expect("kick").unwrap_or("dropped");
                tracing::info!(follower = conn.follower.as_str(), "commit stream: dropping a replica: {reason}");
                let _ = sink.send(Message::Close(Some(axum::extract::ws::CloseFrame {
                    code: axum::extract::ws::close_code::AGAIN,
                    reason: reason.into(),
                }))).await;
                break;
            }
            message = incoming.next() => match message {
                None | Some(Err(_)) | Some(Ok(Message::Close(_))) => break,
                // A replica that serves another tenant now asks for it too.
                Some(Ok(Message::Text(text))) => {
                    if let Some((_, wants)) = parse_follow(&text) {
                        stream.follow(&conn, &wants);
                    }
                }
                Some(Ok(_)) => {}
            },
            _ = ping.tick() => {
                if sink.send(Message::Ping(axum::body::Bytes::new())).await.is_err() {
                    break;
                }
            }
        }
    }
    stream.unfollow(&conn);
}

// --- The replica -------------------------------------------------------------------------------

/// The replica's side: one connection to the primary, and a source for each tenant it serves.
pub struct CommitFollower {
    url: String,
    secret: String,
    gateway_tokens: Option<crate::GatewayTokens>,
    follower: String,
    all: bool,
    tenants: RwLock<HashSet<Option<String>>>,
    sources: RwLock<HashMap<Option<String>, Arc<StreamSource>>>,
    /// The tenants the primary said it streams on this connection.
    following: Mutex<HashSet<Option<String>>>,
    /// Tenants to ask the primary for on the open connection.
    asking: Mutex<Vec<Option<String>>>,
    asked: tokio::sync::Notify,
    link: Mutex<Link>,
    started: AtomicBool,
}

#[derive(Default)]
struct Link {
    connected_since: Option<Instant>,
    connects: u64,
    last_error: Option<String>,
}

/// What one tenant's database follows: the stream while it flows, the database otherwise.
pub struct StreamSource {
    queue: NoteQueue,
    streaming: AtomicBool,
    fallback: DatabaseSource,
    follower: Weak<CommitFollower>,
    received: AtomicU64,
    last_lag_ms: AtomicU64,
}

impl CommitSource for StreamSource {
    fn next(&self, timeout: Duration) -> Option<Heard> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(heard) = self.queue.try_pop() {
                return Some(heard);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if self.streaming.load(Ordering::SeqCst) {
                return self.queue.pop(left);
            }
            if left.is_zero() {
                return None;
            }
            // In slices, so a stream that comes back is followed at once.
            if let Some(heard) = self.fallback.next(left.min(FALLBACK_SLICE)) {
                return Some(heard);
            }
        }
    }

    fn streaming(&self) -> bool {
        self.streaming.load(Ordering::SeqCst)
    }

    fn status(&self) -> Value {
        let mut status = json!({
            "state": if self.streaming() { "streaming" } else { "fallback" },
            "notes_received": self.received.load(Ordering::Relaxed),
        });
        if self.received.load(Ordering::Relaxed) > 0 {
            status["lag_ms"] = json!(self.last_lag_ms.load(Ordering::Relaxed));
        }
        if let Some(follower) = self.follower.upgrade() {
            status["connection"] = follower.status();
        }
        status
    }
}

impl StreamSource {
    fn set_streaming(&self, on: bool) {
        if self.streaming.swap(on, Ordering::SeqCst) != on {
            if on {
                // Catches up on what was published while the stream was away.
                self.queue.push(Heard::Wake);
            } else {
                self.queue.interrupt();
            }
        }
    }
}

/// `ws://` or `wss://` for the stream on the primary at `primary_url`.
pub fn stream_url(primary_url: &str) -> Result<String, String> {
    let base = primary_url.trim_end_matches('/');
    let rest = if let Some(rest) = base.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = base.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        return Err(format!(
            "--primary-url {primary_url} is not an http or https URL"
        ));
    };
    Ok(format!("{rest}{PATH}"))
}

impl CommitFollower {
    /// A follower of the primary at `primary_url`: of every tenant (`all`), or of the tenants
    /// that [`CommitFollower::source`] is asked for.
    /// `gateway_tokens` are what the primary's listener asks for before the secret, if anything.
    pub fn new(
        primary_url: &str,
        secret: &str,
        gateway_tokens: Option<crate::GatewayTokens>,
        all: bool,
    ) -> Result<Arc<Self>, String> {
        Ok(Arc::new(Self {
            url: stream_url(primary_url)?,
            secret: secret.to_string(),
            gateway_tokens,
            follower: uuid::Uuid::new_v4().to_string(),
            all,
            tenants: RwLock::new(HashSet::new()),
            sources: RwLock::new(HashMap::new()),
            following: Mutex::new(HashSet::new()),
            asking: Mutex::new(Vec::new()),
            asked: tokio::sync::Notify::new(),
            link: Mutex::new(Link::default()),
            started: AtomicBool::new(false),
        }))
    }

    /// The source for `tenant`'s database, to pass to `Database::start_follower`. Starts the
    /// connection on first use; call from inside the runtime.
    pub fn source(
        self: &Arc<Self>,
        tenant: Option<String>,
        persistence: Arc<dyn refhir_persistence::Persistence>,
    ) -> Arc<StreamSource> {
        let source = Arc::new(StreamSource {
            queue: NoteQueue::default(),
            streaming: AtomicBool::new(false),
            fallback: DatabaseSource(persistence),
            follower: Arc::downgrade(self),
            received: AtomicU64::new(0),
            last_lag_ms: AtomicU64::new(0),
        });
        let streaming = self.following.lock().expect("following").contains(&tenant);
        let newly_wanted = self
            .tenants
            .write()
            .expect("tenants")
            .insert(tenant.clone());
        self.sources
            .write()
            .expect("sources")
            .insert(tenant.clone(), source.clone());
        source.set_streaming(streaming);
        if !self.started.swap(true, Ordering::SeqCst) {
            tokio::spawn(run(self.clone()));
        } else if newly_wanted && !self.all {
            self.asking.lock().expect("asking").push(tenant);
            self.asked.notify_one();
        }
        source
    }

    /// Forgets `tenant`, which this process no longer serves.
    pub fn forget(&self, tenant: &Option<String>) {
        self.tenants.write().expect("tenants").remove(tenant);
        if let Some(source) = self.sources.write().expect("sources").remove(tenant) {
            source.set_streaming(false);
        }
    }

    /// The connection's state, for `/healthz?verbose=1`.
    pub fn status(&self) -> Value {
        let link = self.link.lock().expect("link");
        json!({
            "state": if link.connected_since.is_some() { "connected" } else { "connecting" },
            "connected_ms": link.connected_since.map(|at| at.elapsed().as_millis() as u64),
            "connects": link.connects,
            "last_error": link.last_error,
        })
    }

    fn source_of(&self, tenant: &Option<String>) -> Option<Arc<StreamSource>> {
        self.sources.read().expect("sources").get(tenant).cloned()
    }

    fn set_following(&self, tenant: Option<String>, on: bool) {
        if on {
            self.following
                .lock()
                .expect("following")
                .insert(tenant.clone());
        } else {
            self.following.lock().expect("following").remove(&tenant);
        }
        if let Some(source) = self.source_of(&tenant) {
            source.set_streaming(on);
        }
    }

    fn lost(&self, error: String) {
        let names: Vec<Option<String>> =
            std::mem::take(&mut *self.following.lock().expect("following"))
                .into_iter()
                .collect();
        for name in names {
            if let Some(source) = self.source_of(&name) {
                source.set_streaming(false);
            }
        }
        let mut link = self.link.lock().expect("link");
        if link.connected_since.take().is_some() || link.last_error.as_deref() != Some(&error) {
            tracing::warn!(
                "commit stream to the primary: {error}; reading the log until it is back"
            );
        }
        link.last_error = Some(error);
    }

    fn follow_message(&self, tenants: Option<&[Option<String>]>) -> String {
        let tenants = match tenants {
            Some(names) => Value::Array(names.iter().map(tenant_json).collect()),
            None if self.all => json!("*"),
            None => Value::Array(
                self.tenants
                    .read()
                    .expect("tenants")
                    .iter()
                    .map(tenant_json)
                    .collect(),
            ),
        };
        json!({"type": "Follow", "follower": self.follower, "tenants": tenants}).to_string()
    }

    fn take(&self, text: &str) -> Result<(), String> {
        let value: Value = serde_json::from_str(text).map_err(|err| err.to_string())?;
        let tenant = value["tenant"].as_str().map(str::to_string);
        match value["type"].as_str() {
            Some("Following") => self.set_following(tenant, true),
            Some("Dropped") => self.set_following(tenant, false),
            Some("Commit") => {
                let Some(source) = self.source_of(&tenant) else {
                    return Ok(());
                };
                if !source.streaming() {
                    return Ok(());
                }
                let note = parse_note(&value).ok_or("a Commit the replica cannot read")?;
                if let Some(sent) = value["sent_ms"].as_u64() {
                    source
                        .last_lag_ms
                        .store(unix_ms().saturating_sub(sent), Ordering::Relaxed);
                }
                source.received.fetch_add(1, Ordering::Relaxed);
                source.queue.push(Heard::Note(note));
            }
            Some("FatalError") => {
                return Err(value["message"].as_str().unwrap_or("refused").to_string())
            }
            _ => {}
        }
        Ok(())
    }
}

fn parse_note(value: &Value) -> Option<CommitNote> {
    let b64 = base64::engine::general_purpose::STANDARD;
    let ts = Timestamp::from_u64(value["ts"].as_u64()?).ok()?;
    let prev_ts = Timestamp::from_u64(value["prev"].as_u64()?).ok()?;
    let keys = value["keys"]
        .as_array()?
        .iter()
        .map(|pair| {
            let index = pair.get(0)?.as_str()?;
            let key = b64.decode(pair.get(1)?.as_str()?).ok()?;
            Some((IndexId::new(index), key))
        })
        .collect::<Option<Vec<_>>>()?;
    Some(CommitNote { ts, prev_ts, keys })
}

/// Keeps a connection to the primary for the life of the process.
async fn run(follower: Arc<CommitFollower>) {
    let mut wait = RETRY_FIRST;
    loop {
        let connected_at = Instant::now();
        let error = match connect_once(&follower).await {
            Ok(()) => "the primary closed the stream".to_string(),
            Err(err) => err,
        };
        follower.lost(error);
        if connected_at.elapsed() > SILENT {
            wait = RETRY_FIRST;
        }
        // Up to a fifth more, so replicas that lost one primary do not all return at once.
        let spread = f64::from(uuid::Uuid::new_v4().as_bytes()[0] % 21) / 100.0;
        tokio::time::sleep(wait + wait.mul_f64(spread)).await;
        wait = (wait * 2).min(RETRY_LONGEST);
    }
}

async fn connect_once(follower: &CommitFollower) -> Result<(), String> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use tokio_tungstenite::tungstenite::Message as Wire;

    let mut request = follower
        .url
        .as_str()
        .into_client_request()
        .map_err(|err| err.to_string())?;
    request.headers_mut().insert(
        SECRET_HEADER,
        follower
            .secret
            .parse()
            .map_err(|_| "the cluster secret is not a valid header value".to_string())?,
    );
    if let Some(tokens) = &follower.gateway_tokens {
        request
            .headers_mut()
            .insert(crate::GATEWAY_HEADER, tokens.own().clone());
    }
    let (mut socket, _) = tokio::time::timeout(
        Duration::from_secs(10),
        tokio_tungstenite::connect_async(request),
    )
    .await
    .map_err(|_| "connecting timed out".to_string())?
    .map_err(|err| format!("connecting: {err}"))?;
    follower.asking.lock().expect("asking").clear();
    socket
        .send(Wire::Text(follower.follow_message(None).into()))
        .await
        .map_err(|err| err.to_string())?;
    {
        let mut link = follower.link.lock().expect("link");
        link.connected_since = Some(Instant::now());
        link.connects += 1;
        link.last_error = None;
        tracing::info!("commit stream to the primary: connected");
    }
    loop {
        let message = tokio::select! {
            message = tokio::time::timeout(SILENT, socket.next()) => {
                message.map_err(|_| "the primary has been silent too long".to_string())?
            }
            _ = follower.asked.notified() => {
                let names = std::mem::take(&mut *follower.asking.lock().expect("asking"));
                if !names.is_empty() {
                    socket
                        .send(Wire::Text(follower.follow_message(Some(&names)).into()))
                        .await
                        .map_err(|err| err.to_string())?;
                }
                continue;
            }
        };
        match message {
            None => return Ok(()),
            Some(Err(err)) => return Err(err.to_string()),
            Some(Ok(Wire::Text(text))) => follower.take(&text)?,
            Some(Ok(Wire::Close(frame))) => {
                return Err(match frame {
                    Some(frame) => format!("the primary closed the stream: {}", frame.reason),
                    None => "the primary closed the stream".into(),
                })
            }
            Some(Ok(_)) => {}
        }
    }
}

#[cfg(test)]
mod tests;
