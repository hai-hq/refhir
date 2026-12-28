//! WebSocket subscribe / mutate / transition.
//!
//! The sync worker handles `ModifyQuerySet`, `Mutation` and `Transition` messages.
//! `udfPath` is a FHIR operation name such as `Patient/read`.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::{Arc, RwLock};

use axum::extract::ws::{Message, WebSocket};
use futures_util::{SinkExt, StreamExt};
use refhir_database::{CommitError, Database, Invalidation, ReadSet, SubToken, SubscribeError};
use refhir_fhir::{Catalog, ConformanceStore, RunError, RunResult};
use refhir_types::Timestamp;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::mpsc::UnboundedSender;
use tokio::time::{Duration, Instant};

use crate::auth::SyncSession;
use crate::governance::{classify_operation, json_len, Class, RequestScope, SyncMessage};
use crate::http::{self, execute, OperationError};
use crate::tenancy::StorageLimit;

pub(crate) mod incremental;
mod resume;
pub(crate) mod shared;

use shared::{Joined, Outcome, Run, Source, Told, Watcher};

const ENGINE: &str = "refhir_engine";

/// Where a replica sends the mutations it cannot commit itself.
#[derive(Clone, Debug)]
pub struct Upstream {
    /// The primary's `/sync` URL, `ws://host:port/sync`.
    pub url: String,
    /// The caller's bearer token, so the primary applies the same scopes.
    pub bearer: Option<String>,
    /// What a gateway holds the caller to ([`crate::auth::ACCESS_HEADER`]), so the primary holds
    /// them to it too.
    pub access: Option<axum::http::HeaderValue>,
    /// The tenant this replica serves, which the primary checks against its own.
    pub tenant: Option<String>,
    /// The tokens this replica holds, the first of which the primary asks for too.
    pub gateway_tokens: Option<crate::GatewayTokens>,
    /// The largest message this replica's own socket takes, and so the largest answer it reads
    /// from the primary's (see [`socket_cap`]).
    pub max_message: usize,
}

/// The largest message a `/sync` socket reads, for a request limit of `limit` bytes. A message up
/// to the limit is run; one between the limit and twice it is read, so that it can be answered
/// with a `too-costly` outcome like a REST request; a larger one closes the socket (1009, message
/// too big), as reading it to answer would cost what the limit is there to spare.
pub(crate) fn socket_cap(limit: usize) -> usize {
    limit.saturating_mul(2)
}

type UpstreamSocket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// How long a client socket keeps its connection to the primary open with no mutation to send.
const UPSTREAM_IDLE: Duration = Duration::from_secs(30);

/// A client socket's connection to the primary: opened for its first mutation that has to go
/// there, used for the ones after it, and closed when idle or when the client socket ends.
pub(crate) struct UpstreamLink {
    upstream: Upstream,
    socket: Option<UpstreamSocket>,
    used: Instant,
}

impl UpstreamLink {
    fn new(upstream: Upstream) -> Self {
        Self {
            upstream,
            socket: None,
            used: Instant::now(),
        }
    }

    /// When the open connection has been idle too long.
    fn idle_at(&self) -> Option<Instant> {
        self.socket.as_ref().map(|_| self.used + UPSTREAM_IDLE)
    }

    async fn close(&mut self) {
        if let Some(mut socket) = self.socket.take() {
            let _ = tokio::time::timeout(Duration::from_secs(1), socket.close(None)).await;
        }
    }

    async fn connect(&self) -> Result<UpstreamSocket, String> {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;

        let upstream = &self.upstream;
        let mut request = upstream
            .url
            .as_str()
            .into_client_request()
            .map_err(|err| err.to_string())?;
        if let Some(token) = &upstream.bearer {
            let value = format!("Bearer {token}")
                .parse()
                .map_err(|_| "the bearer token is not a valid header value".to_string())?;
            request.headers_mut().insert("Authorization", value);
        }
        if let Some(access) = &upstream.access {
            request
                .headers_mut()
                .insert(crate::auth::ACCESS_HEADER, access.clone());
        }
        // Says that a replica is asking and which tenant it serves, as a forwarded request does.
        request.headers_mut().insert(
            crate::cluster::FORWARDED,
            "1".parse().expect("a valid header value"),
        );
        if let Some(tenant) = &upstream.tenant {
            if let Ok(value) = tenant.parse() {
                request.headers_mut().insert(crate::cluster::TENANT, value);
            }
        }
        if let Some(tokens) = &upstream.gateway_tokens {
            request
                .headers_mut()
                .insert(crate::GATEWAY_HEADER, tokens.own().clone());
        }
        // The primary's answer echoes what was written, so it is as large as the request may be.
        let config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
            .max_message_size(Some(socket_cap(upstream.max_message)))
            .max_frame_size(Some(socket_cap(upstream.max_message)));
        let (socket, _) = tokio::time::timeout(
            Duration::from_secs(10),
            tokio_tungstenite::connect_async_with_config(request, Some(config), false),
        )
        .await
        .map_err(|_| "connecting to the primary timed out".to_string())?
        .map_err(|err| format!("connecting to the primary: {err}"))?;
        Ok(socket)
    }

    /// The open connection, unless the primary ended it while it was idle.
    fn reusable(&mut self) -> Option<UpstreamSocket> {
        use futures_util::FutureExt as _;
        use tokio_tungstenite::tungstenite::Message as Wire;

        let mut socket = self.socket.take()?;
        loop {
            match socket.next().now_or_never() {
                None => return Some(socket),
                Some(Some(Ok(Wire::Ping(_) | Wire::Pong(_)))) => {}
                Some(Some(Ok(Wire::Text(text)))) if !text.contains("FatalError") => {}
                Some(_) => return None,
            }
        }
    }
}

/// Runs one mutation on the primary over the client socket's connection there, and returns its
/// `MutationResponse`.
async fn forward_mutation(
    link: &mut UpstreamLink,
    request_id: u64,
    udf_path: &str,
    args: &Value,
    assumptions: Option<&Value>,
) -> Result<Value, String> {
    use tokio_tungstenite::tungstenite::Message as Wire;

    let mut message = json!({
        "type": "Mutation",
        "requestId": request_id,
        "udfPath": udf_path,
        "args": args,
    });
    // The primary checks them again, in the transaction that commits.
    if let Some(assumptions) = assumptions {
        message["assumptions"] = assumptions.clone();
    }
    let text = message.to_string();
    link.used = Instant::now();
    let mut socket = match link.reusable() {
        Some(mut socket) => {
            // A send that fails did not reach the primary, so it is sent again on a new one.
            if socket.send(Wire::Text(text.clone().into())).await.is_ok() {
                socket
            } else {
                let mut fresh = link.connect().await?;
                fresh
                    .send(Wire::Text(text.into()))
                    .await
                    .map_err(|err| format!("sending to the primary: {err}"))?;
                fresh
            }
        }
        None => {
            let mut fresh = link.connect().await?;
            fresh
                .send(Wire::Text(text.into()))
                .await
                .map_err(|err| format!("sending to the primary: {err}"))?;
            fresh
        }
    };
    loop {
        let next = tokio::time::timeout(Duration::from_secs(120), socket.next())
            .await
            .map_err(|_| "the primary did not answer".to_string())?;
        match next {
            Some(Ok(Wire::Text(text))) => {
                let value: Value = serde_json::from_str(&text).map_err(|err| err.to_string())?;
                if value["type"] == "MutationResponse" && value["requestId"] == request_id {
                    link.socket = Some(socket);
                    link.used = Instant::now();
                    return Ok(value);
                }
                if value["type"] == "FatalError" {
                    return Err(value["message"]
                        .as_str()
                        .unwrap_or("fatal error")
                        .to_string());
                }
            }
            Some(Ok(_)) => {}
            Some(Err(err)) => return Err(format!("the primary's connection failed: {err}")),
            None => return Err("the primary closed the connection".to_string()),
        }
    }
}

/// The reply to a mutation a replica sent to the primary. Before answering, it waits for its own
/// snapshot to include the commit, so a live query on this socket reflects the write by the time
/// the caller hears it succeeded.
async fn forwarded_response(
    db: &Arc<Database>,
    upstream: &mut UpstreamLink,
    request_id: u64,
    udf_path: &str,
    args: &Value,
    assumptions: Option<&Value>,
) -> Value {
    match forward_mutation(upstream, request_id, udf_path, args, assumptions).await {
        Ok(response) => {
            let committed = response["ts"]
                .as_str()
                .and_then(|text| text.parse::<u64>().ok())
                .and_then(|ts| refhir_types::Timestamp::from_u64(ts).ok());
            if let Some(ts) = committed {
                let db = db.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    db.wait_for_ts(ts, Duration::from_millis(500))
                })
                .await;
            }
            response
        }
        Err(message) => json!({
            "type": "MutationResponse",
            "requestId": request_id,
            "success": false,
            "result": {
                "resourceType": "OperationOutcome",
                "issue": [{
                    "severity": "error",
                    "code": "transient",
                    "diagnostics": format!("could not reach the primary: {message}")
                }]
            },
            "ts": Value::Null
        }),
    }
}

struct LiveQuery {
    run: Arc<Run>,
    /// The snapshot of the result the client has.
    shown: Timestamp,
    path: String,
    /// The arguments as the client sent them.
    asked: Value,
}

/// How the server learns that a live query, or a resource watched over MCP, has to be run again.
/// Each has one or the other, so the last change to what it reads always reaches the client.
#[derive(Clone, Copy)]
pub(crate) enum Standing {
    /// The last run is the newest result, and the database tells of a commit that changes it.
    Current(SubToken),
    /// A commit overtook the last run, so there is nothing to subscribe to yet. The query is run
    /// again when it is due.
    Behind(Behind),
}

/// A run that a commit overtook is still the result at its own snapshot, so nothing is wrong with
/// it but its age. Running it again at once, until no commit gets in between, is a race that a
/// burst wins; and when the commit is still on its way to storage, every run reads the same
/// snapshot and loses to the same commit. So the query is run again a little later, and later
/// each time, which also folds a burst into few results. Writers never wait for any of this.
#[derive(Clone, Copy)]
pub(crate) struct Behind {
    /// Since when the client may have been without the newest result.
    since: Instant,
    /// How long the last wait was.
    wait: Duration,
    due: Instant,
}

/// The first wait before a query that was overtaken is run again. Each one after it is twice as
/// long, up to `LONGEST_CATCH_UP`.
const FIRST_CATCH_UP: Duration = Duration::from_millis(5);
/// The longest wait: a query that is overtaken every time is run this often, and the last commit
/// of a burst is waited for no longer than this.
const LONGEST_CATCH_UP: Duration = Duration::from_millis(100);
/// How long a client waits for the newest result before it is sent one that was overtaken.
/// Within it, a burst is one result.
const HOLD_BACK: Duration = Duration::from_millis(250);

impl Standing {
    /// After the first run of a query, which read `reads` at `ts`.
    pub(crate) fn first(
        db: &Database,
        reads: ReadSet,
        ts: Timestamp,
        query_id: u64,
        tx: &UnboundedSender<Invalidation>,
    ) -> Self {
        match db.subscribe(reads, ts, query_id, tx.clone()) {
            Ok(token) => Self::Current(token),
            Err(_) => Self::Behind(Behind::new(Instant::now())),
        }
    }

    /// After one more run, which began at `started` and read `reads` at `ts`. A run that a commit
    /// overtook leaves no subscription: the query is run again whatever is committed.
    pub(crate) fn renew(
        self,
        db: &Database,
        reads: ReadSet,
        ts: Timestamp,
        query_id: u64,
        tx: &UnboundedSender<Invalidation>,
        started: Instant,
    ) -> Self {
        let subscribe = |reads| db.subscribe(reads, ts, query_id, tx.clone());
        let subscribed = match self {
            Self::Current(token) => match db.refresh_subscription(token, reads.clone(), ts) {
                Ok(()) => Ok(token),
                Err(SubscribeError::Gone) => subscribe(reads),
                Err(SubscribeError::Stale) => {
                    db.unsubscribe(token);
                    Err(SubscribeError::Stale)
                }
            },
            Self::Behind(_) => subscribe(reads),
        };
        match (subscribed, self) {
            (Ok(token), _) => Self::Current(token),
            (Err(_), Self::Current(_)) => Self::Behind(Behind::new(started)),
            (Err(_), Self::Behind(behind)) => Self::Behind(behind.again()),
        }
    }

    /// Whether to tell the client of the last run now. `news` says whether it differs from what
    /// the client was told last. While commits keep coming, the client is not left with an old
    /// result for longer than `HOLD_BACK`, and is not told of every run either.
    pub(crate) fn tells(&mut self, news: bool) -> bool {
        if let Self::Behind(behind) = self {
            if news && behind.since.elapsed() < HOLD_BACK {
                return false;
            }
            behind.since = Instant::now();
        }
        news
    }

    /// When the query is to be run again whatever is committed. A query that is current is not.
    pub(crate) fn due(self) -> Option<Instant> {
        match self {
            Self::Current(_) => None,
            Self::Behind(behind) => Some(behind.due),
        }
    }

    /// The query is over.
    pub(crate) fn end(self, db: &Database) {
        if let Self::Current(token) = self {
            db.unsubscribe(token);
        }
    }
}

impl Behind {
    /// Overtaken for the first time since the query was current.
    fn new(since: Instant) -> Self {
        Self {
            since,
            wait: FIRST_CATCH_UP,
            due: Instant::now() + FIRST_CATCH_UP,
        }
    }

    /// Overtaken once more.
    fn again(self) -> Self {
        let wait = (self.wait * 2).min(LONGEST_CATCH_UP);
        Self {
            since: self.since,
            wait,
            due: Instant::now() + wait,
        }
    }
}

/// Run `path` with `key` as the pseudonym key of a de-identified answer.
async fn execute_keyed(
    source: &Source,
    path: &str,
    args: Value,
    key: &str,
) -> Result<RunResult, RunError> {
    let view = crate::view::RequestView::with_key(None, key.to_string());
    crate::view::REQUEST_VIEW
        .scope(
            view,
            execute(&source.db, &source.catalog, &source.store, path, args),
        )
        .await
}

/// What a socket signs SMART Health Cards with: the key of the server (or tenant) it was opened
/// on, and that server's address, which a card's `iss` names when the key names no issuer of its
/// own and its `resourceLink`s point into. The key and the address are the server's own, so an
/// issuer set, a key rotated or an address changed while the socket is open applies to the next
/// card it issues.
pub struct Cards {
    pub key: Option<Arc<crate::health_cards::IssuerKey>>,
    pub(crate) public_url: crate::http::PublicUrl,
    /// The address when the server has none set: the one the socket's request arrived at.
    pub fallback: String,
}

impl Cards {
    /// The server's address now.
    fn base(&self) -> String {
        self.public_url
            .get()
            .map_or_else(|| self.fallback.clone(), |url| url.to_string())
    }
}

/// The operation that answers signed cards. It is run as REST runs it, never as a live query.
const HEALTH_CARDS_ISSUE: &str = "$health-cards-issue";

/// The resource type a `udfPath` names, when the operation is `$health-cards-issue`.
fn health_cards_issue(path: &str) -> Option<&str> {
    path.split_once('/')
        .filter(|(_, op)| *op == HEALTH_CARDS_ISSUE)
        .map(|(resource_type, _)| resource_type)
}

/// What a socket needs from the server to run its queries and be told when they change.
struct Engine {
    source: Source,
    cards: Cards,
    max_assumptions: usize,
    storage: Option<StorageLimit>,
}

/// One socket's live queries, and the version it is at.
struct Live {
    queries: HashMap<u64, LiveQuery>,
    /// Where the socket is: a pushed `Transition` moves it on by one, and so does the answer to a
    /// `ModifyQuerySet`.
    version: u64,
    /// Where the last `ModifyQuerySet` left the socket. No later change can be based on less: the
    /// next one names this version, or a later one if pushes have moved the socket on since.
    floor: u64,
    /// This socket, as the runs it watches know it.
    socket: u64,
    /// Where the runs it watches send the id of a query with a new outcome.
    notices: UnboundedSender<u64>,
    /// The name a client resumes this connection by, once it asked for one.
    session: Option<String>,
    /// What the client was told, kept while there is a session.
    record: resume::Record,
}

impl Live {
    fn new(notices: UnboundedSender<u64>) -> Self {
        Self {
            queries: HashMap::new(),
            version: 0,
            floor: 0,
            socket: shared::next_id(),
            notices,
            session: None,
            record: resume::Record::default(),
        }
    }

    /// Remembers what a `Transition` that ends at `version` told the client.
    fn record(&mut self, version: u64, items: &[Item]) {
        if self.session.is_none() {
            return;
        }
        for item in items {
            match item {
                Item::Updated { query_id, told } => {
                    if let Some(query) = self.queries.get(query_id) {
                        self.record.updated(
                            *query_id,
                            &query.path,
                            &query.asked,
                            version,
                            told.fingerprint(),
                        );
                    }
                }
                Item::Json(value) => {
                    if let Some(query_id) = value["queryId"].as_u64() {
                        self.record.forget(query_id);
                    }
                }
            }
        }
    }

    fn watcher(&self, query: u64) -> Watcher {
        Watcher {
            socket: self.socket,
            query,
            tx: self.notices.clone(),
        }
    }

    /// Let a query go.
    fn drop_query(&mut self, id: u64) {
        if let Some(query) = self.queries.remove(&id) {
            query.run.leave(self.socket, id);
        }
    }
}

/// A socket that ends, also one whose server stops while it waits, leaves every run it watches.
impl Drop for Live {
    fn drop(&mut self) {
        for (id, query) in self.queries.drain() {
            query.run.leave(self.socket, id);
        }
    }
}

/// When an open socket looks at its token again: now and then, and when the token runs out of its
/// own accord. A socket with no token never does.
struct TokenWatch {
    every: Option<tokio::time::Interval>,
    expires: Option<Instant>,
}

/// A token that lives longer than this is not given a timer; the periodic check covers it.
const LONGEST_EXPIRY_TIMER: Duration = Duration::from_secs(10 * 365 * 86_400);

impl TokenWatch {
    fn new(session: Option<&SyncSession>) -> Self {
        let Some((every, remaining)) = session.and_then(SyncSession::token_checks) else {
            return Self {
                every: None,
                expires: None,
            };
        };
        let every = (!every.is_zero()).then(|| {
            let mut interval = tokio::time::interval_at(Instant::now() + every, every);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            interval
        });
        Self {
            every,
            expires: (remaining < LONGEST_EXPIRY_TIMER).then(|| Instant::now() + remaining),
        }
    }

    /// Resolves when the token is due to be looked at again, and never for a socket with none.
    async fn due(&mut self) {
        let expires = self.expires;
        let expiry = async {
            match expires {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        let tick = async {
            match self.every.as_mut() {
                Some(every) => {
                    every.tick().await;
                }
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            _ = expiry => {
                // Once. If the token is somehow still good, the periodic check carries on.
                self.expires = None;
            }
            _ = tick => {}
        }
    }
}

/// What a socket is told when it is closed because its token no longer stands.
const TOKEN_ENDED: &str = "the token expired or was revoked";

/// What a socket is served from: the server's (or tenant's) records and definitions, and the key
/// it signs Health Cards with.
pub struct Served {
    pub db: Arc<Database>,
    pub catalog: Arc<RwLock<Catalog>>,
    pub store: Arc<dyn ConformanceStore>,
    pub cards: Cards,
    /// The server's request limit ([`crate::ServerConfig::max_request_bytes`]), which each
    /// message is held to.
    pub max_message: usize,
    /// The most assumptions one `Mutation` may carry ([`crate::ServerConfig::max_assumptions`]).
    pub max_assumptions: usize,
    /// The storage limit of the tenant, on a process that serves many.
    pub(crate) storage: Option<StorageLimit>,
}

pub async fn handle_socket(
    socket: WebSocket,
    served: Served,
    session: Option<SyncSession>,
    scope: Option<Arc<RequestScope>>,
    upstream: Option<Upstream>,
) {
    let Served {
        db,
        catalog,
        store,
        cards,
        max_message,
        max_assumptions,
        storage,
    } = served;
    let (mut sink, mut stream) = socket.split();
    let (notice_tx, mut notice_rx) = tokio::sync::mpsc::unbounded_channel();
    let engine = Engine {
        source: Source { db, catalog, store },
        cards,
        max_assumptions,
        storage,
    };
    let mut live = Live::new(notice_tx);
    let mut watch = TokenWatch::new(session.as_ref());
    let mut upstream = upstream.map(UpstreamLink::new);

    loop {
        let idle_at = upstream.as_ref().and_then(UpstreamLink::idle_at);
        tokio::select! {
            incoming = stream.next() => {
                match incoming {
                    None => break,
                    Some(Ok(Message::Close(_))) => break,
                    Some(Ok(Message::Ping(payload))) => {
                        if sink.send(Message::Pong(payload)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Pong(_))) => {}
                    Some(Ok(Message::Text(text))) => {
                        // The token was checked when the socket opened. It is looked at again
                        // before anything it asks for is run, so a revoked one does nothing more.
                        if let Some(session) = session.as_ref() {
                            if !session.is_live().await {
                                let _ = fatal(&mut sink, TOKEN_ENDED).await;
                                break;
                            }
                        }
                        if text.len() > max_message {
                            if too_large(&mut sink, scope.as_ref(), &text, max_message).await.is_err() {
                                break;
                            }
                            continue;
                        }
                        if handle_text(&mut sink, &engine, &mut live, session.as_ref(), scope.as_ref(), upstream.as_mut(), &text).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(_)) => {}
                    Some(Err(err)) => {
                        tracing::debug!(target: ENGINE, "sync socket read failed: {err}");
                        // A message larger than the socket reads (`socket_cap`) is said to be so,
                        // where the connection still takes a frame.
                        if is_too_big(&err) {
                            let _ = sink
                                .send(Message::Close(Some(axum::extract::ws::CloseFrame {
                                    code: axum::extract::ws::close_code::SIZE,
                                    reason: "message too big".into(),
                                })))
                                .await;
                        }
                        break;
                    }
                }
            }
            Some(id) = notice_rx.recv() => {
                let mut ids = HashSet::new();
                ids.insert(id);
                while let Ok(more) = notice_rx.try_recv() {
                    ids.insert(more);
                }
                if push_updates(&mut sink, &engine, &mut live, session.as_ref(), scope.as_ref(), ids).await.is_err() {
                    break;
                }
            }
            () = sleep_until(idle_at) => {
                if let Some(link) = upstream.as_mut() {
                    link.close().await;
                }
            }
            // A socket that only listens sends nothing to check the token on, so it is also
            // looked at on a timer, and when the token's own lifetime ends.
            () = watch.due() => {
                if let Some(session) = session.as_ref() {
                    if !session.is_live().await {
                        let _ = fatal(&mut sink, TOKEN_ENDED).await;
                        break;
                    }
                }
            }
        }
    }

    if let Some(link) = upstream.as_mut() {
        link.close().await;
    }
    for (id, query) in live.queries.drain() {
        query.run.leave(live.socket, id);
    }
    if let Some(name) = live.session.take() {
        let parked = resume::Parked::new(
            Arc::as_ptr(&engine.source.db) as usize,
            caller(session.as_ref()),
            live.version,
            std::mem::take(&mut live.record),
        );
        resume::park(name, parked);
    }
}

async fn sleep_until(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// Who asks, as a resume checks it.
fn caller(session: Option<&SyncSession>) -> String {
    session.map_or_else(|| "anonymous".to_string(), SyncSession::share_owner)
}

async fn handle_text(
    sink: &mut (impl SinkExt<Message, Error = axum::Error> + Unpin),
    engine: &Engine,
    live: &mut Live,
    session: Option<&SyncSession>,
    scope: Option<&Arc<RequestScope>>,
    upstream: Option<&mut UpstreamLink>,
    text: &str,
) -> Result<(), ()> {
    let message: ClientMessage = match serde_json::from_str(text) {
        Ok(message) => message,
        Err(err) => {
            fatal(sink, &err.to_string()).await?;
            return Err(());
        }
    };
    let Engine {
        source: Source { db, catalog, store },
        cards,
        max_assumptions,
        storage,
    } = engine;
    match message {
        ClientMessage::ModifyQuerySet {
            base_version,
            new_version,
            modifications,
            resumable,
        } => {
            tracing::debug!(
                target: ENGINE,
                base_version,
                new_version,
                modifications = modifications.len(),
                "sync ModifyQuerySet"
            );
            // The base is normally the version the socket is at. It can be an earlier one: a push
            // moved the socket on after the client sent this, and the client has not read it yet.
            // Anything from where the last change left the socket up to where it is now can only
            // be that, so it is taken. Anything else is a client that has lost its place.
            if base_version > live.version || base_version < live.floor {
                fatal(
                    sink,
                    &format!("baseVersion {base_version} does not match {}", live.version),
                )
                .await?;
                return Err(());
            }
            let start = live.version;
            // In step, the client names the next version. Out of step, it would name one the
            // pushes have already used, so the answer carries on from where the socket is.
            live.version = if base_version == start {
                new_version
            } else {
                start + 1
            };
            live.floor = live.version;
            let mut transition = Vec::new();
            for modification in modifications {
                match modification {
                    QueryModification::Add {
                        query_id,
                        udf_path,
                        args,
                    } => {
                        let item =
                            watch_query(engine, live, session, scope, query_id, udf_path, args)
                                .await;
                        transition.push(item);
                    }
                    QueryModification::Remove { query_id } => {
                        live.drop_query(query_id);
                        transition.push(Item::Json(json!({
                            "type": "QueryRemoved",
                            "queryId": query_id
                        })));
                    }
                }
            }
            tracing::debug!(
                target: ENGINE,
                start_version = start,
                end_version = live.version,
                updates = transition.len(),
                "sync Transition (query set change)"
            );
            if resumable && live.session.is_none() {
                live.session = Some(resume::new_session());
            }
            live.record(live.version, &transition);
            let extra = live
                .session
                .as_ref()
                .filter(|_| resumable)
                .map(|session| json!({"session": session}));
            send_transition(sink, start, live.version, transition, extra).await
        }
        ClientMessage::Resume {
            session: name,
            version,
            queries,
        } => resume_session(sink, engine, live, session, scope, name, version, queries).await,
        ClientMessage::Mutation {
            request_id,
            udf_path,
            args,
            assumptions,
        } => {
            tracing::debug!(
                target: ENGINE,
                request_id,
                operation = udf_path.as_str(),
                "sync Mutation"
            );
            let message =
                SyncMessage::begin(scope, classify_operation(&udf_path), &udf_path, text.len());
            if let Err(rejection) = message.admit().await {
                return send_json(
                    sink,
                    &json!({
                        "type": "MutationResponse",
                        "requestId": request_id,
                        "success": false,
                        "result": throttled_outcome(rejection.message()),
                        "retryAfterSeconds": rejection.retry_after_secs(),
                        "ts": Value::Null
                    }),
                )
                .await;
            }
            let args = match authorize(session, db, catalog, &udf_path, &args, false) {
                Ok(args) => args,
                Err(reason) => {
                    message.deny(&args, &reason);
                    return send_json(
                        sink,
                        &json!({
                            "type": "MutationResponse",
                            "requestId": request_id,
                            "success": false,
                            "result": json!({
                                "resourceType": "OperationOutcome",
                                "issue": [{
                                    "severity": "error",
                                    "code": "forbidden",
                                    "diagnostics": reason
                                }]
                            }),
                            "ts": Value::Null
                        }),
                    )
                    .await;
                }
            };
            // As the host refuses a REST write, but once the caller is known to be allowed it.
            if let Some(why) = storage
                .as_ref()
                .and_then(|storage| storage.refuse(&udf_path))
            {
                let response = json!({
                    "type": "MutationResponse",
                    "requestId": request_id,
                    "success": false,
                    "result": http::outcome_json("too-costly", &why),
                    "ts": Value::Null
                });
                message.done(507, || json_len(&response));
                return send_json(sink, &response).await;
            }
            // Only a replica that can reach a primary may need the arguments again, to forward.
            let replay = upstream.is_some().then(|| args.clone());
            // A batch has no commit of its own to be refused: each entry commits, or fails, by
            // itself, so a replica would report its refusals one entry at a time inside a
            // success. A batch that writes belongs to the primary, like any other write.
            let outcome = if udf_path == "Bundle/batch" && db.is_read_only() && batch_writes(&args)
            {
                Err(OperationError::Run(RunError::Commit(CommitError::ReadOnly)))
            } else if let Some(resource_type) = health_cards_issue(&udf_path) {
                // Signed as REST signs it, by the same function, with this server's key.
                message
                    .run(http::issue_health_cards(
                        db,
                        catalog,
                        store,
                        cards.key.as_deref(),
                        &cards.base(),
                        resource_type,
                        args,
                    ))
                    .await
            } else {
                message
                    .run(http::execute_assuming(
                        db,
                        catalog,
                        store,
                        &udf_path,
                        args,
                        assumptions.clone(),
                        *max_assumptions,
                    ))
                    .await
                    .map_err(OperationError::Run)
            };
            if let (Ok(result), Some(storage)) = (&outcome, storage.as_ref()) {
                if result.wrote {
                    storage.note(&udf_path, text.len());
                }
            }
            let (response, status) = match outcome {
                Ok(result) => (
                    json!({
                        "type": "MutationResponse",
                        "requestId": request_id,
                        "success": true,
                        "result": result.value,
                        "ts": result.ts.to_string()
                    }),
                    if result.status == 0 {
                        200
                    } else {
                        result.status
                    },
                ),
                // A replica cannot commit. The primary can, so ask it. The primary limits,
                // meters and audits the mutation as a message of its own, so it is not counted
                // here as well.
                Err(OperationError::Run(RunError::Commit(CommitError::ReadOnly)))
                    if replay.is_some() =>
                {
                    let (upstream, args) = (upstream.expect("checked"), replay.expect("checked"));
                    message.forwarded();
                    let response = forwarded_response(
                        db,
                        upstream,
                        request_id,
                        &udf_path,
                        &args,
                        assumptions.as_ref(),
                    )
                    .await;
                    let status = if response["success"] == true {
                        200
                    } else {
                        400
                    };
                    (response, status)
                }
                Err(err) => (
                    json!({
                        "type": "MutationResponse",
                        "requestId": request_id,
                        "success": false,
                        "result": err.outcome(),
                        "ts": Value::Null
                    }),
                    err.status().as_u16(),
                ),
            };
            let text = response.to_string();
            message.done(status, || text.len());
            send_text(sink, text).await
        }
    }
}

/// Whether a batch has an entry that is not a read.
fn batch_writes(args: &Value) -> bool {
    let bundle = args.get("resource").unwrap_or(args);
    bundle
        .get("entry")
        .and_then(Value::as_array)
        .is_some_and(|entries| {
            entries.iter().any(|entry| {
                entry
                    .pointer("/request/method")
                    .and_then(Value::as_str)
                    .is_none_or(|method| !method.eq_ignore_ascii_case("GET"))
            })
        })
}

/// Why a query could not be run, or run again: the plain text a person reads, and the FHIR
/// IssueType a program can switch on. The text is not a contract; the code is.
struct QueryError {
    code: String,
    message: String,
}

impl QueryError {
    fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_string(),
            message: message.into(),
        }
    }

    /// The code the same failure carries when a mutation hits it, so a client sees one vocabulary.
    fn from_run(err: &RunError) -> Self {
        let outcome = http::outcome_value(err);
        let code = outcome
            .pointer("/issue/0/code")
            .and_then(Value::as_str)
            .unwrap_or("exception");
        Self::new(code, err.to_string())
    }

    /// A refusal from the scope check, which says why in a sentence. Scope and patient refusals
    /// are `forbidden`; the rest say the operation is not one that can be subscribed to.
    fn refused(reason: String) -> Self {
        let forbidden = reason.starts_with("scope does not allow")
            || reason.starts_with("token is limited")
            || reason.ends_with("requires authentication");
        Self::new(if forbidden { "forbidden" } else { "invalid" }, reason)
    }
}

fn query_failed(query_id: u64, error: QueryError) -> Value {
    json!({
        "type": "QueryFailed",
        "queryId": query_id,
        "error": error.message,
        "code": error.code,
        "logLines": []
    })
}

fn throttled_outcome(message: &str) -> Value {
    http::outcome_json("throttled", message)
}

fn authorize(
    session: Option<&SyncSession>,
    db: &Database,
    catalog: &Arc<RwLock<Catalog>>,
    path: &str,
    args: &Value,
    subscribe: bool,
) -> Result<Value, String> {
    if path == "ImplementationGuide/$install"
        && !session.is_some_and(crate::auth::SyncSession::authenticated)
    {
        return Err("ImplementationGuide/$install requires authentication".into());
    }
    let Some(session) = session else {
        if subscribe {
            crate::auth::refuse_subscribed_write(path)?;
        }
        let mut args = args.clone();
        crate::auth::strip_sdc_controls(&mut args);
        return Ok(args);
    };
    let args = session.prepare(path, args, subscribe)?;
    if let Some(patient) = session.patient() {
        let catalog = catalog.read().expect("catalog");
        crate::auth::guard_patient_operation(db, &catalog, patient, path, &args)?;
    }
    Ok(args)
}

/// Add one live query, or replace the one with its id. The item is its first result, or why it
/// failed.
async fn watch_query(
    engine: &Engine,
    live: &mut Live,
    session: Option<&SyncSession>,
    scope: Option<&Arc<RequestScope>>,
    query_id: u64,
    udf_path: String,
    args: Value,
) -> Item {
    let Source { db, catalog, .. } = &engine.source;
    // A live query is run again whenever a write overlaps it, so it is a cost that goes on after
    // the message, and it is limited as one. The message is only the size of this one query, not
    // of the whole frame.
    let message = SyncMessage::begin(
        scope,
        Class::Sync,
        &udf_path,
        scope.map_or(0, |_| udf_path.len() + json_len(&args)),
    );
    // Held whether or not the rate limiter is on: each query is work the server repeats.
    let cap = match scope {
        Some(scope) => scope.governance().live_query_cap(),
        None => Some(crate::governance::DEFAULT_LIVE_QUERIES),
    };
    if let Some(cap) = cap {
        // Replacing a query is not holding another one.
        let others = live.queries.len() - usize::from(live.queries.contains_key(&query_id));
        if others >= cap {
            message.limit_reached();
            return failed(
                query_id,
                QueryError::new(
                    "too-costly",
                    format!("too many live queries: a connection may hold {cap}"),
                ),
            );
        }
    }
    if let Err(rejection) = message.admit().await {
        return failed(query_id, QueryError::new("throttled", rejection.message()));
    }
    // Each run of it signs a new card, so a subscription would issue one on every write the record
    // sees. A card is issued when it is asked for. The name alone refuses it, so the query it
    // would replace is kept.
    if health_cards_issue(&udf_path).is_some() {
        let reason = format!(
            "{udf_path} signs a new card each time it runs and cannot be subscribed: send it as \
             a Mutation"
        );
        message.done(400, || 0);
        return failed(query_id, QueryError::new("not-supported", reason));
    }
    // Only now, with the new query let in, is the one it replaces let go: a client refused for
    // going too fast keeps the subscription it had.
    live.drop_query(query_id);
    live.record.forget(query_id);
    let authorized = match authorize(session, db, catalog, &udf_path, &args, true) {
        Ok(authorized) => authorized,
        Err(err) => {
            message.deny(&args, &err);
            return failed(query_id, QueryError::refused(err));
        }
    };
    let added = message
        .run(add_query(
            engine,
            live,
            session,
            query_id,
            &udf_path,
            &authorized,
        ))
        .await;
    match added {
        Ok((told, run)) => {
            message.done(200, || told.text.len());
            live.queries.insert(
                query_id,
                LiveQuery {
                    run,
                    shown: told.ts,
                    path: udf_path,
                    asked: args,
                },
            );
            Item::Updated { query_id, told }
        }
        Err(err) => {
            message.done(400, || 0);
            failed(query_id, err)
        }
    }
}

/// Carry on a connection that ended: watch the client's queries again, and send only the results
/// that differ from what it had at `version`. When the server cannot tell what it had, it says so
/// with `ResumeFailed`, and the connection stays open at version 0 for a full start.
#[allow(clippy::too_many_arguments)]
async fn resume_session(
    sink: &mut (impl SinkExt<Message, Error = axum::Error> + Unpin),
    engine: &Engine,
    live: &mut Live,
    session: Option<&SyncSession>,
    scope: Option<&Arc<RequestScope>>,
    name: String,
    version: u64,
    mut queries: Vec<ResumedQuery>,
) -> Result<(), ()> {
    if live.version != 0 || !live.queries.is_empty() || live.session.is_some() {
        fatal(sink, "Resume must be the first message of a connection").await?;
        return Err(());
    }
    let db = Arc::as_ptr(&engine.source.db) as usize;
    let parked = resume::take(&name).filter(|parked| {
        parked.db == db && parked.owner == caller(session) && version <= parked.version
    });
    let parked = match parked {
        Some(parked) if version < parked.record.oldest => Err("too-old"),
        Some(parked) => Ok(parked),
        None => Err("unknown"),
    };
    let parked = match parked {
        Ok(parked) => parked,
        Err(reason) => {
            tracing::debug!(target: ENGINE, version, reason, "sync Resume refused");
            return send_json(sink, &json!({"type": "ResumeFailed", "reason": reason})).await;
        }
    };
    let end = version + 1;
    live.version = end;
    live.floor = end;
    live.session = Some(resume::new_session());
    queries.sort_by_key(|query| query.query_id);
    let mut sent = Vec::new();
    let mut unchanged = 0usize;
    for query in queries {
        let had = parked
            .record
            .queries
            .get(&query.query_id)
            .filter(|history| history.path == query.udf_path && history.args == query.args)
            .and_then(|history| history.at(version));
        let item = watch_query(
            engine,
            live,
            session,
            scope,
            query.query_id,
            query.udf_path,
            query.args,
        )
        .await;
        if let Item::Updated { query_id, told } = &item {
            if had == Some(told.fingerprint()) {
                // The client has this result. It is remembered as told at `end`.
                live.record(
                    end,
                    &[Item::Updated {
                        query_id: *query_id,
                        told: told.clone(),
                    }],
                );
                unchanged += 1;
                continue;
            }
        }
        sent.push(item);
    }
    tracing::debug!(
        target: ENGINE,
        start_version = version,
        end_version = end,
        updates = sent.len(),
        unchanged,
        "sync Transition (resume)"
    );
    live.record(end, &sent);
    let extra = json!({"resumed": true, "session": live.session});
    send_transition(sink, version, end, sent, Some(extra)).await
}

/// Watch a query: join the run that other sockets share, or start one. The answer is the state
/// after some commit, no older than the last one when the server took the `Add`.
async fn add_query(
    engine: &Engine,
    live: &Live,
    session: Option<&SyncSession>,
    query_id: u64,
    path: &str,
    args: &Value,
) -> Result<(Arc<Told>, Arc<Run>), QueryError> {
    let source = &engine.source;
    let owner = shared::owner(session, args);
    match shared::join(source, path, args, owner, live.watcher(query_id)) {
        Joined::First(starting) => {
            let pseudonym = starting.run().pseudonym.clone();
            let result = match first_run(source, path, args, &pseudonym).await {
                Ok(result) => result,
                Err(err) => {
                    starting.fail(QueryError::new(&err.code, err.message.clone()));
                    return Err(err);
                }
            };
            let run = starting.run().clone();
            let plan = incremental::Plan::new(&source.catalog.read().expect("catalog"), path, args);
            let told = starting.start(source, result, plan);
            Ok((told, run))
        }
        Joined::Existing(run) => {
            let told = match run.first().await {
                Outcome::Updated(told) => told,
                Outcome::Failed(err) => {
                    run.leave(live.socket, query_id);
                    return Err(QueryError::new(&err.code, err.message.clone()));
                }
            };
            if Run::is_current(&source.db, &told) {
                // Served without the engine, so recorded here.
                if let Some(scope) = crate::governance::current() {
                    crate::governance::audit_joined_read(&scope, path, args, || told.value());
                }
                tracing::debug!(
                    target: ENGINE,
                    query_id,
                    operation = path,
                    snapshot_ts = told.ts.as_u64(),
                    "live query joined a shared run"
                );
                return Ok((told, run));
            }
            // A commit since the run's last result: this answer is run now, and the run follows.
            match first_run(source, path, args, &run.pseudonym).await {
                Ok(result) => Ok((Arc::new(Told::new(result)), run)),
                Err(err) => {
                    run.leave(live.socket, query_id);
                    Err(err)
                }
            }
        }
    }
}

/// Run a query that is being added. A commit may overtake it: it was taken after the client
/// asked, and the newer result follows.
async fn first_run(
    source: &Source,
    path: &str,
    args: &Value,
    key: &str,
) -> Result<RunResult, QueryError> {
    let result = execute_keyed(source, path, args.clone(), key)
        .await
        .map_err(|err| QueryError::from_run(&err))?;
    if result.wrote {
        return Err(QueryError::new(
            "invalid",
            format!("{path} writes and cannot be subscribed"),
        ));
    }
    Ok(result)
}

/// Tell the client the new outcomes of the queries `ids`.
async fn push_updates(
    sink: &mut (impl SinkExt<Message, Error = axum::Error> + Unpin),
    engine: &Engine,
    live: &mut Live,
    session: Option<&SyncSession>,
    scope: Option<&Arc<RequestScope>>,
    ids: HashSet<u64>,
) -> Result<(), ()> {
    let start = live.version;
    let mut transition = Vec::new();
    for query_id in ids {
        let Some(query) = live.queries.get_mut(&query_id) else {
            continue;
        };
        match query.run.latest() {
            Some(Outcome::Updated(told)) => {
                // Never older than what the client has, and not the same result again.
                if told.ts <= query.shown {
                    continue;
                }
                query.shown = told.ts;
                if let Some(patient) = session.and_then(|session| session.patient()) {
                    let allowed = {
                        let loaded = engine.source.catalog.read().expect("catalog");
                        crate::auth::delivered_in_patient(
                            &engine.source.db,
                            &loaded,
                            patient,
                            told.shape(),
                        )
                    };
                    if allowed != Ok(true) {
                        live.drop_query(query_id);
                        let reason = allowed
                            .err()
                            .unwrap_or_else(|| "token is limited to a different patient".into());
                        transition.push(failed(query_id, QueryError::new("forbidden", reason)));
                        continue;
                    }
                }
                transition.push(Item::Updated { query_id, told });
            }
            // A failed query is over for the client: both shipped clients drop it on
            // `QueryFailed`. The socket lets it go too, so it is not counted against
            // `max_live_queries`.
            Some(Outcome::Failed(err)) => {
                live.drop_query(query_id);
                transition.push(failed(
                    query_id,
                    QueryError::new(&err.code, err.message.clone()),
                ));
            }
            None => {}
        }
    }
    if transition.is_empty() {
        return Ok(());
    }
    live.version += 1;
    let end = live.version;
    tracing::debug!(
        target: ENGINE,
        start_version = start,
        end_version = end,
        updates = transition.len(),
        "sync Transition (invalidation)"
    );
    live.record(end, &transition);
    let text = transition_text(start, end, &transition, None);
    if let Some(scope) = scope {
        scope.governance().record_push(scope, text.len());
    }
    send_text(sink, text).await
}

/// One item of a `Transition`.
enum Item {
    Json(Value),
    /// A `QueryUpdated`, whose value is sent as the run made its text.
    Updated {
        query_id: u64,
        told: Arc<Told>,
    },
}

fn failed(query_id: u64, error: QueryError) -> Item {
    Item::Json(query_failed(query_id, error))
}

fn transition_text(start: u64, end: u64, items: &[Item], extra: Option<Value>) -> String {
    let mut text = format!(
        r#"{{"type":"Transition","startVersion":{start},"endVersion":{end},"modifications":["#
    );
    for (at, item) in items.iter().enumerate() {
        if at > 0 {
            text.push(',');
        }
        match item {
            Item::Json(value) => text.push_str(&value.to_string()),
            Item::Updated { query_id, told } => {
                text.reserve(told.text.len() + 64);
                let _ = write!(
                    text,
                    r#"{{"type":"QueryUpdated","queryId":{query_id},"value":"#
                );
                text.push_str(&told.text);
                text.push_str(r#","logLines":[]}"#);
            }
        }
    }
    text.push(']');
    if let Some(Value::Object(extra)) = extra {
        for (name, value) in extra {
            text.push_str(&format!(",{}:{value}", Value::String(name)));
        }
    }
    text.push('}');
    text
}

async fn send_transition(
    sink: &mut (impl SinkExt<Message, Error = axum::Error> + Unpin),
    start: u64,
    end: u64,
    items: Vec<Item>,
    extra: Option<Value>,
) -> Result<(), ()> {
    send_text(sink, transition_text(start, end, &items, extra)).await
}

/// Whether a socket read failed on a message or frame larger than the socket reads.
fn is_too_big(err: &axum::Error) -> bool {
    use tokio_tungstenite::tungstenite::Error as Wire;
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(cause) = source {
        if matches!(cause.downcast_ref::<Wire>(), Some(Wire::Capacity(_))) {
            return true;
        }
        source = cause.source();
    }
    false
}

/// The answer to a message larger than the server's request limit, which is not run: for a
/// mutation, a failed `MutationResponse` with a `too-costly` outcome, as REST answers 413; for
/// anything else, a fatal error. `Err` when the socket is to close. It is counted, with the bytes
/// it brought, as a message of the class it asked for.
async fn too_large(
    sink: &mut (impl SinkExt<Message, Error = axum::Error> + Unpin),
    scope: Option<&Arc<RequestScope>>,
    text: &str,
    limit: usize,
) -> Result<(), ()> {
    #[derive(Deserialize)]
    struct Envelope {
        #[serde(rename = "type")]
        kind: Option<String>,
        #[serde(rename = "requestId")]
        request_id: Option<u64>,
        #[serde(rename = "udfPath")]
        udf_path: Option<String>,
    }
    let diagnostics = http::too_large_text(limit);
    let envelope = serde_json::from_str::<Envelope>(text).ok();
    let path = envelope
        .as_ref()
        .and_then(|envelope| envelope.udf_path.clone())
        .unwrap_or_else(|| "sync".to_string());
    let class = envelope
        .as_ref()
        .and_then(|envelope| envelope.udf_path.as_deref())
        .map_or(Class::Sync, classify_operation);
    let message = SyncMessage::begin(scope, class, &path, text.len());
    match envelope {
        Some(Envelope {
            kind: Some(kind),
            request_id: Some(request_id),
            ..
        }) if kind == "Mutation" => {
            tracing::warn!(target: ENGINE, bytes = text.len(), limit, "sync Mutation refused: too large");
            let response = json!({
                "type": "MutationResponse",
                "requestId": request_id,
                "success": false,
                "result": http::outcome_json("too-costly", &diagnostics),
                "ts": Value::Null
            });
            message.done(413, || json_len(&response));
            send_json(sink, &response).await
        }
        _ => {
            message.done(413, || 0);
            fatal(sink, &diagnostics).await?;
            Err(())
        }
    }
}

/// Tell the client why the connection is about to end. The caller then drops it.
async fn fatal(
    sink: &mut (impl SinkExt<Message, Error = axum::Error> + Unpin),
    message: &str,
) -> Result<(), ()> {
    send_json(sink, &json!({"type": "FatalError", "message": message})).await
}

async fn send_json(
    sink: &mut (impl SinkExt<Message, Error = axum::Error> + Unpin),
    value: &Value,
) -> Result<(), ()> {
    send_text(sink, value.to_string()).await
}

async fn send_text(
    sink: &mut (impl SinkExt<Message, Error = axum::Error> + Unpin),
    text: String,
) -> Result<(), ()> {
    sink.send(Message::Text(text.into())).await.map_err(|_| ())
}

#[derive(Deserialize)]
#[serde(tag = "type")]
enum ClientMessage {
    ModifyQuerySet {
        #[serde(rename = "baseVersion")]
        base_version: u64,
        #[serde(rename = "newVersion")]
        new_version: u64,
        modifications: Vec<QueryModification>,
        /// Asks for a session name, to resume the connection by after it ends.
        #[serde(default)]
        resumable: bool,
    },
    /// The first message of a connection that carries on one that ended.
    Resume {
        session: String,
        /// The `endVersion` of the last `Transition` the client applied.
        version: u64,
        queries: Vec<ResumedQuery>,
    },
    Mutation {
        #[serde(rename = "requestId")]
        request_id: u64,
        #[serde(rename = "udfPath")]
        udf_path: String,
        args: Value,
        /// The queries the mutation rests on and the fingerprints of their results: the mutation
        /// is refused if one has changed by the time it commits.
        #[serde(default)]
        assumptions: Option<Value>,
    },
}

#[derive(Deserialize)]
struct ResumedQuery {
    #[serde(rename = "queryId")]
    query_id: u64,
    #[serde(rename = "udfPath")]
    udf_path: String,
    args: Value,
}

#[derive(Deserialize)]
#[serde(tag = "type")]
enum QueryModification {
    Add {
        #[serde(rename = "queryId")]
        query_id: u64,
        #[serde(rename = "udfPath")]
        udf_path: String,
        args: Value,
    },
    Remove {
        #[serde(rename = "queryId")]
        query_id: u64,
    },
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, RwLock};

    use refhir_database::Database;
    use refhir_fhir::Catalog;
    use refhir_sqlite::SqlitePersistence;
    use serde_json::json;

    use super::{authorize, QueryError};

    #[test]
    fn a_scope_refusal_is_forbidden_and_a_write_to_subscribe_is_invalid() {
        for reason in [
            "scope does not allow Observation/search",
            "token is limited to a different patient",
            "ImplementationGuide/$install requires authentication",
        ] {
            assert_eq!(
                QueryError::refused(reason.into()).code,
                "forbidden",
                "{reason}"
            );
        }
        for reason in [
            "bundle cannot be subscribed",
            "Patient/update writes and cannot be subscribed",
            "bad operation frobnicate",
            "unsupported operation Patient/frobnicate",
        ] {
            assert_eq!(
                QueryError::refused(reason.into()).code,
                "invalid",
                "{reason}"
            );
        }
    }

    #[test]
    fn a_failed_run_carries_the_code_a_mutation_would() {
        use refhir_fhir::{FhirError, RunError};
        let gone = QueryError::from_run(&RunError::Fhir(FhirError::Gone("Patient/p1".into())));
        assert_eq!(gone.code, "deleted");
        let missing = QueryError::from_run(&RunError::Fhir(FhirError::NotFound("x".into())));
        assert_eq!(missing.code, "not-found");
        // An error that is itself an OperationOutcome gives the code it carries.
        let costly = QueryError::from_run(&RunError::Fhir(FhirError::Unprocessable(json!({
            "resourceType": "OperationOutcome",
            "issue": [{"severity": "error", "code": "too-costly", "diagnostics": "too many"}]
        }))));
        assert_eq!(costly.code, "too-costly");
        assert_eq!(costly.message, "too many");
    }

    #[test]
    fn unauthenticated_sync_drops_client_controls() {
        let store = Arc::new(SqlitePersistence::open_in_memory().unwrap());
        let db = Database::open(store).unwrap();
        let catalog = Arc::new(RwLock::new(Catalog::empty()));
        let args = json!({"_readScopes": ["user/*.*"], "_sdcArchiver": true, "id": "qr1"});
        let got = authorize(
            None,
            &db,
            &catalog,
            "QuestionnaireResponse/read",
            &args,
            false,
        )
        .unwrap();
        assert!(got.get("_readScopes").is_none());
        assert!(got.get("_sdcArchiver").is_none());
        assert_eq!(got["id"], "qr1");
    }
}
