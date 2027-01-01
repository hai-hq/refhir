//! An MCP (Model Context Protocol) endpoint at `/mcp`, over streamable HTTP, so an MCP client
//! can use the server as tools and resources.
//!
//! Every tool and resource is an engine operation, run as REST runs it: the token's scopes and
//! patient compartment are checked by the same `SyncSession` a `/sync` socket uses, and a token
//! limited to the de-identified view is served only that view. A connection opened at
//! `/mcp?_deidentify=true` asks for that view for everything it does.
//!
//! - **Reads.** `fhir_read`, `fhir_search` and `fhir_everything`, and resources named
//!   `fhir://Patient/123`, `fhir://Observation?patient=123` or `fhir://Patient/123/$everything`. A
//!   resource can be subscribed to: the server says `notifications/resources/updated` when what it
//!   answers changes, from the same database invalidations that drive `/sync` live queries.
//! - **Basis.** Every read answers with the version of each resource it returned
//!   (`Patient/123@7`). A write names the versions its decision rested on, and is refused if any
//!   has changed since (see `refhir_fhir`'s `basis`).
//! - **Writes** are off unless the server turns them on ([`McpConfig::writes`]), only for the types
//!   it lists, and only for a token that may write. Each is validated before it is stored (or only
//!   validated, as a dry run), is labelled as written by an AI client (`AIAST`), and is stored
//!   with a Provenance naming the connection, in the same transaction.
//!
//! A client that speaks protocol 2025-11-25, 2025-06-18 or 2025-03-26 opens a session with
//! `initialize`. A client that speaks 2026-07-28 needs no session: see [`modern`].

use std::collections::{BTreeSet, HashMap, HashSet};
use std::convert::Infallible;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::{Extension, RawQuery, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures_util::StreamExt;
use refhir_database::{Database, Invalidation};
use refhir_fhir::{Catalog, ConformanceStore, FhirError, RunError, RunResult};
use serde_json::{json, Map, Value};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
use tokio::sync::Notify;

use crate::auth::SyncSession;
use crate::http::{execute, AppState};
use crate::sync::Standing;
use crate::tenancy::StorageLimit;
use crate::view::{RequestView, REQUEST_VIEW};

mod modern;

/// The protocol versions a session is opened in, newest first.
const PROTOCOL_VERSIONS: [&str; 3] = ["2025-11-25", "2025-06-18", "2025-03-26"];

/// The header a session is named by.
const SESSION_HEADER: &str = "mcp-session-id";

/// The header a client names the protocol version it uses in, after it has initialized.
const VERSION_HEADER: &str = "mcp-protocol-version";

/// The security label of a resource written by an AI client (HL7 `AIAST`, "artificial
/// intelligence asserted").
const AI_ASSERTED: &str = "AIAST";

/// What a search tool returns at most on one page, and when it names no `_count`.
const MAX_SEARCH_COUNT: u64 = 100;
const DEFAULT_SEARCH_COUNT: u64 = 20;

/// The MCP endpoint's settings. Reads are on; writes are off until a server lists what may be
/// written.
#[derive(Clone, Debug)]
pub struct McpConfig {
    /// Whether `/mcp` is served.
    pub enabled: bool,
    /// Whether the write tools exist. Even on, a tool is offered only to a token that may write,
    /// and writes only the types in `write_types`.
    pub writes: bool,
    /// The resource types a write tool may create, update or delete. Empty is none.
    pub write_types: Vec<String>,
    /// Whether every write must say what it rested on (`basis`). On by default, so an agent cannot
    /// write blind; an update or a delete must name the version of the resource it changes.
    pub require_basis: bool,
    /// Whether the write tools say that a person should approve each call, in their description
    /// and in `_meta`, for a client that asks before it runs one.
    pub approval: bool,
    /// The most sessions open at once. An idle one is let go to make room.
    pub max_sessions: usize,
    /// The most sessions one client and user may hold. Past it, their own session idle longest
    /// is let go, so one caller cannot push everyone else's out. Not applied where SMART is off,
    /// where every caller is the same one.
    pub max_sessions_per_caller: usize,
    /// The most resources one session may watch at once (lower where `max_live_queries` is).
    pub max_watches: usize,
    /// How long a session that is not used, and has no stream open, is kept.
    pub session_idle: Duration,
}

impl Default for McpConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            writes: false,
            write_types: Vec::new(),
            require_basis: true,
            approval: true,
            max_sessions: 1000,
            max_sessions_per_caller: 16,
            max_watches: 100,
            session_idle: Duration::from_secs(30 * 60),
        }
    }
}

/// The open sessions of one server.
#[derive(Default)]
pub(crate) struct McpState {
    sessions: Mutex<HashMap<String, Arc<Session>>>,
}

/// One MCP connection: who opened it, what it watches, and where its notifications go.
struct Session {
    id: String,
    /// Opened for one 2026-07-28 request or stream, not by `initialize`.
    modern: bool,
    /// The client (and user) whose token opened it. A request with another's token is not let
    /// into it.
    owner: Option<String>,
    /// Asked for the de-identified view for everything it does.
    deidentify: bool,
    /// The token that opened it, to look at again before a watched resource is re-run.
    auth: SyncSession,
    last_used: Mutex<Instant>,
    /// The stream a `GET` holds open, while it is.
    events: Mutex<Option<Arc<Listener>>>,
    untold: Untold,
    watches: Mutex<HashMap<u64, Watch>>,
    next_query: AtomicU64,
    inv_tx: UnboundedSender<Invalidation>,
    db: Arc<Database>,
}

/// A subscribed resource: the operation it stands for, the key its pseudonyms are made with, and
/// the versions it answered with last, which a change is told by.
#[derive(Clone)]
struct Watch {
    uri: String,
    path: String,
    args: Value,
    key: String,
    /// How the watcher learns that it has to be run again.
    standing: Standing,
    basis: Vec<String>,
    /// Something it read changed while no stream was open to tell the client. It is run again,
    /// and the client told, when a stream opens.
    dirty: bool,
}

/// The uris that changed and that no stream has taken yet. It is a set, not a queue:
/// `notifications/resources/updated` says only "read this again", so a uri that changes twice
/// before the client takes it is told once. It is the session's, so what a stream did not take
/// before it closed is told on the next one.
type Untold = Arc<Mutex<BTreeSet<String>>>;

/// The open `GET /mcp` stream of a session.
struct Listener {
    untold: Untold,
    wake: Notify,
    gone: AtomicBool,
    /// The token that opened the session no longer holds.
    revoked: AtomicBool,
}

impl Listener {
    fn new(session: &Session) -> Self {
        Self {
            untold: session.untold.clone(),
            wake: Notify::new(),
            gone: AtomicBool::new(false),
            revoked: AtomicBool::new(false),
        }
    }

    /// The next uri to tell the client of.
    fn take(&self) -> Option<String> {
        self.untold.lock().expect("mcp session").pop_first()
    }

    fn end(&self) {
        self.gone.store(true, Ordering::SeqCst);
        self.wake.notify_one();
    }
}

/// The stream's hold on its listener: when the client goes, the listener is gone too, and a
/// session that lives only as long as its stream is let go.
struct Listening(Arc<Listener>, Option<(Arc<McpState>, Arc<Session>)>);

impl Drop for Listening {
    fn drop(&mut self) {
        self.0.gone.store(true, Ordering::SeqCst);
        if let Some((state, session)) = self.1.take() {
            state
                .sessions
                .lock()
                .expect("mcp sessions")
                .remove(&session.id);
            session.end();
        }
    }
}

impl Session {
    fn touch(&self) {
        *self.last_used.lock().expect("mcp session") = Instant::now();
    }

    fn idle_for(&self) -> Duration {
        if self.listener().is_some() {
            return Duration::ZERO;
        }
        self.last_used.lock().expect("mcp session").elapsed()
    }

    /// The stream the client is listening on, if one is open.
    fn listener(&self) -> Option<Arc<Listener>> {
        let mut events = self.events.lock().expect("mcp session");
        if events
            .as_ref()
            .is_some_and(|listener| listener.gone.load(Ordering::SeqCst))
        {
            *events = None;
        }
        events.clone()
    }

    /// Tell the client `uri` changed: on the open stream, or on the next one when it is closed. It
    /// is noted before the stream is looked for, so a stream that opens meanwhile finds it.
    fn notify(&self, uri: &str) {
        self.untold
            .lock()
            .expect("mcp session")
            .insert(uri.to_string());
        if let Some(listener) = self.listener() {
            listener.wake.notify_one();
        }
    }

    /// Have the watcher look at a watch, though no commit is known to have changed it.
    fn recheck(&self, id: u64) {
        let _ = self.inv_tx.send(Invalidation {
            query_id: id,
            write_ts: refhir_types::Timestamp::ZERO,
        });
    }

    /// When the first watch that a commit overtook is to be run again. One that is noted for when
    /// a stream opens is not run before that.
    fn due(&self) -> Option<tokio::time::Instant> {
        let watches = self.watches.lock().expect("mcp session");
        let waiting = watches.values().filter(|watch| !watch.dirty);
        waiting.filter_map(|watch| watch.standing.due()).min()
    }

    /// The watches to run now: those of `told`, which a commit changed, and those that are due. A
    /// watch that is behind is run when it is due, whatever is committed until then.
    fn to_run(&self, told: HashSet<u64>) -> Vec<u64> {
        let now = tokio::time::Instant::now();
        let watches = self.watches.lock().expect("mcp session");
        watches
            .iter()
            .filter(|(id, watch)| match watch.standing.due() {
                Some(due) => !watch.dirty && due <= now,
                None => told.contains(id),
            })
            .map(|(id, _)| *id)
            .collect()
    }

    /// The session is over: its watches stop and its stream closes.
    fn end(&self) {
        self.end_watches();
        if let Some(listener) = self.events.lock().expect("mcp session").take() {
            listener.end();
        }
    }

    fn end_watches(&self) {
        for (_, watch) in self.watches.lock().expect("mcp session").drain() {
            watch.standing.end(&self.db);
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.end();
    }
}

/// A JSON-RPC error.
#[derive(Debug)]
struct RpcError {
    code: i64,
    message: String,
    data: Option<Value>,
}

impl RpcError {
    fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    fn invalid_params(message: impl Into<String>) -> Self {
        Self::new(-32602, message)
    }
}

/// Without a token, a page that rebinds its own name to this server could reach it. Its `Host`
/// is its own name, which is not this server's.
fn foreign_host(
    app: &AppState,
    headers: &HeaderMap,
    query: Option<&str>,
    known: bool,
) -> Option<Response> {
    // A page can send `X-Refhir-Access` itself, so only a token that is checked will do.
    if known || crate::auth::checks_token(app, headers, query) {
        return None;
    }
    let host = headers.get(header::HOST)?;
    match host.to_str() {
        Ok(host) if crate::auth::host_is_ours(app, host) => None,
        _ => Some(crate::http::forbidden_response(
            "this request's Host is not this server's: set public_url to the address clients use",
        )),
    }
}

/// `POST /mcp`: one JSON-RPC message from the client.
pub(crate) async fn post(
    State(app): State<AppState>,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
    auth: Option<Extension<SyncSession>>,
    known: Option<Extension<crate::tenancy::KnownHost>>,
    body: Bytes,
) -> Response {
    if !app.config.mcp.enabled {
        return StatusCode::NOT_FOUND.into_response();
    }
    if let Some(refusal) = crate::http::foreign_browser(&app, &headers).await {
        return refusal;
    }
    if let Some(refusal) = foreign_host(&app, &headers, query.as_deref(), known.is_some()) {
        return refusal;
    }
    let auth = match caller(&app, &headers, query.as_deref(), auth) {
        Ok(auth) => auth,
        Err(response) => return response,
    };
    let message: Value = match serde_json::from_slice(&body) {
        Ok(message) => message,
        Err(err) => {
            return rpc(
                StatusCode::BAD_REQUEST,
                Value::Null,
                Err(RpcError::new(-32700, format!("not JSON: {err}"))),
                None,
            )
        }
    };
    if message.is_array() {
        return rpc(
            StatusCode::BAD_REQUEST,
            Value::Null,
            Err(RpcError::new(
                -32600,
                "a batch of messages is not supported",
            )),
            None,
        );
    }
    let method = message.get("method").and_then(Value::as_str);
    let id = message.get("id").cloned();
    let params = message.get("params").cloned().unwrap_or(Value::Null);
    let (Some(method), Some(id)) = (method, id) else {
        // A notification, or the client's answer to something: nothing to answer.
        return StatusCode::ACCEPTED.into_response();
    };
    if method == "initialize" {
        return initialize(&app, &headers, query.as_deref(), auth, id, &params);
    }
    if modern::asks_for(&headers, &params) {
        return modern::post(&app, &headers, query.as_deref(), auth, id, method, &params).await;
    }
    if let Some(refusal) = check_version(&headers) {
        return refusal;
    }
    let session = match find_session(&app, &headers, query.as_deref()) {
        Ok(session) => session,
        Err(response) => return response,
    };
    session.touch();
    let result = handle(&app, &session, &auth, method, &params).await;
    rpc(StatusCode::OK, id, result, None)
}

/// `GET /mcp`: the stream the server's notifications reach the client on.
pub(crate) async fn get(
    State(app): State<AppState>,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
    auth: Option<Extension<SyncSession>>,
    known: Option<Extension<crate::tenancy::KnownHost>>,
) -> Response {
    if !app.config.mcp.enabled {
        return StatusCode::NOT_FOUND.into_response();
    }
    if let Some(refusal) = crate::http::foreign_browser(&app, &headers).await {
        return refusal;
    }
    if let Some(refusal) = foreign_host(&app, &headers, query.as_deref(), known.is_some()) {
        return refusal;
    }
    if let Err(response) = caller(&app, &headers, query.as_deref(), auth) {
        return response;
    }
    let session = match find_session(&app, &headers, query.as_deref()) {
        Ok(session) => session,
        Err(response) => return response,
    };
    session.touch();
    let listener = Arc::new(Listener::new(&session));
    // The watches are held while the stream is put in place, so a change the watcher is marking
    // as unheard is either marked before the loop below or sees the new stream.
    let mut watches = session.watches.lock().expect("mcp session");
    // A session has one stream: a new one ends the one before.
    if let Some(previous) = session
        .events
        .lock()
        .expect("mcp session")
        .replace(listener.clone())
    {
        previous.end();
    }
    // What may have changed while nobody listened is run again now: the client is told of each
    // whose answer did change (against the versions it last answered with), and it is watched
    // again.
    for (id, watch) in watches.iter_mut() {
        if watch.dirty {
            watch.dirty = false;
            session.recheck(*id);
        }
    }
    drop(watches);
    let stop = app.stop.clone();
    let stream = futures_util::stream::unfold(Listening(listener, None), |state| async move {
        loop {
            if state.0.gone.load(Ordering::SeqCst) {
                return None;
            }
            let next = state.0.take();
            if let Some(uri) = next {
                let message = json!({
                    "jsonrpc": "2.0",
                    "method": "notifications/resources/updated",
                    "params": {"uri": uri}
                });
                let event = Event::default().event("message").data(message.to_string());
                return Some((Ok::<_, Infallible>(event), state));
            }
            state.0.wake.notified().await;
        }
    })
    .take_until(Box::pin(async move { stop.stopped().await }));
    Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response()
}

/// `DELETE /mcp`: the client is done with its session.
pub(crate) async fn delete(
    State(app): State<AppState>,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
    auth: Option<Extension<SyncSession>>,
    known: Option<Extension<crate::tenancy::KnownHost>>,
) -> Response {
    if !app.config.mcp.enabled {
        return StatusCode::NOT_FOUND.into_response();
    }
    if let Some(refusal) = crate::http::foreign_browser(&app, &headers).await {
        return refusal;
    }
    if let Some(refusal) = foreign_host(&app, &headers, query.as_deref(), known.is_some()) {
        return refusal;
    }
    if let Err(response) = caller(&app, &headers, query.as_deref(), auth) {
        return response;
    }
    let session = match find_session(&app, &headers, query.as_deref()) {
        Ok(session) => session,
        Err(response) => return response,
    };
    app.mcp
        .sessions
        .lock()
        .expect("mcp sessions")
        .remove(&session.id);
    session.end();
    StatusCode::NO_CONTENT.into_response()
}

/// `/.well-known/oauth-protected-resource` (RFC 9728): where an MCP client gets a token for
/// `/mcp`. It is this server's own authorization server, the one SMART apps use.
pub(crate) async fn protected_resource(
    State(app): State<AppState>,
    headers: HeaderMap,
) -> Response {
    if !crate::auth::advertised(&app) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let base = crate::auth::issuer(&app, &headers);
    // Where another server issues the tokens, it is the one a client is sent to.
    let authorization_server = app
        .trust
        .get()
        .map_or_else(|| base.clone(), |trusted| trusted.settings.issuer.clone());
    Json(json!({
        "resource": format!("{base}/mcp"),
        "authorization_servers": [authorization_server],
        "bearer_methods_supported": ["header"],
        "scopes_supported": [
            "system/*.rs",
            "user/*.rs",
            "patient/*.rs",
            refhir_fhir::DEIDENTIFIED_SCOPE
        ],
        "resource_name": "ReFHIR MCP"
    }))
    .into_response()
}

/// A 401 for `/mcp`, saying where a token is got (RFC 9728 section 5.1).
pub(crate) fn unauthorized(
    app: &AppState,
    headers: &HeaderMap,
    mut response: Response,
) -> Response {
    if response.status() == StatusCode::UNAUTHORIZED {
        let base = crate::auth::issuer(app, headers);
        if let Ok(value) = HeaderValue::from_str(&format!(
            "Bearer resource_metadata=\"{base}/.well-known/oauth-protected-resource\""
        )) {
            response
                .headers_mut()
                .insert(header::WWW_AUTHENTICATE, value);
        }
    }
    response
}

/// Who is asking: the session the guard opened from their token, or, where SMART is off, one
/// that may do anything, as REST may.
fn caller(
    app: &AppState,
    headers: &HeaderMap,
    query: Option<&str>,
    auth: Option<Extension<SyncSession>>,
) -> Result<SyncSession, Response> {
    match auth {
        Some(Extension(session)) => Ok(session),
        None if !crate::auth::enforced(app, headers, query) => {
            crate::auth::open_sync_session(app, headers, query)
        }
        None => Err(unauthorized(
            app,
            headers,
            StatusCode::UNAUTHORIZED.into_response(),
        )),
    }
}

fn check_version(headers: &HeaderMap) -> Option<Response> {
    let version = headers.get(VERSION_HEADER)?.to_str().ok()?;
    if PROTOCOL_VERSIONS.contains(&version) {
        return None;
    }
    Some(rpc(
        StatusCode::BAD_REQUEST,
        Value::Null,
        Err(unsupported_version(version)),
        None,
    ))
}

/// `UnsupportedProtocolVersion`: what a client asked for, and every version spoken here.
fn unsupported_version(requested: &str) -> RpcError {
    let mut supported = vec![modern::VERSION];
    supported.extend(PROTOCOL_VERSIONS);
    let mut error = RpcError::new(
        -32022,
        format!("protocol version {requested} is not supported"),
    );
    error.data = Some(json!({"supported": supported, "requested": requested}));
    error
}

/// The client and user a token belongs to, which a session is bound to.
fn owner(app: &AppState, headers: &HeaderMap, query: Option<&str>) -> Option<String> {
    let identity = crate::auth::identity(app, headers, query)?;
    Some(format!(
        "{}|{}",
        identity.client_id,
        identity.user.unwrap_or_default()
    ))
}

fn find_session(
    app: &AppState,
    headers: &HeaderMap,
    query: Option<&str>,
) -> Result<Arc<Session>, Response> {
    let Some(id) = headers
        .get(SESSION_HEADER)
        .and_then(|value| value.to_str().ok())
    else {
        return Err(rpc(
            StatusCode::BAD_REQUEST,
            Value::Null,
            Err(RpcError::new(
                -32600,
                "no Mcp-Session-Id: send initialize first",
            )),
            None,
        ));
    };
    let session = app
        .mcp
        .sessions
        .lock()
        .expect("mcp sessions")
        .get(id)
        .cloned();
    // One that is gone, and one that is another caller's, are both unknown here: the client
    // starts a new one.
    match session {
        Some(session) if session.idle_for() >= app.config.mcp.session_idle => {
            app.mcp
                .sessions
                .lock()
                .expect("mcp sessions")
                .remove(&session.id);
            session.end();
            Err(rpc(
                StatusCode::NOT_FOUND,
                Value::Null,
                Err(RpcError::new(-32001, "the session ended: initialize again")),
                None,
            ))
        }
        Some(session) if !session.modern && session.owner == owner(app, headers, query) => {
            Ok(session)
        }
        _ => Err(rpc(
            StatusCode::NOT_FOUND,
            Value::Null,
            Err(RpcError::new(-32001, "unknown session: initialize again")),
            None,
        )),
    }
}

fn initialize(
    app: &AppState,
    headers: &HeaderMap,
    query: Option<&str>,
    auth: SyncSession,
    id: Value,
    params: &Value,
) -> Response {
    let asked = params
        .get("protocolVersion")
        .and_then(Value::as_str)
        .unwrap_or(PROTOCOL_VERSIONS[2]);
    let version = if PROTOCOL_VERSIONS.contains(&asked) {
        asked
    } else {
        PROTOCOL_VERSIONS[0]
    };
    let (session, changes) = new_session(app, headers, query, auth, false);
    if let Err(error) = register(app, &session, false) {
        return rpc(StatusCode::SERVICE_UNAVAILABLE, id, Err(error), None);
    }
    spawn_watcher(app, &session, changes);
    let result = json!({
        "protocolVersion": version,
        "capabilities": capabilities(false),
        "serverInfo": server_info(),
        "instructions": instructions(session.deidentify)
    });
    rpc(StatusCode::OK, id, Ok(result), Some(&session.id))
}

/// A session for the caller, not yet in the table, and the channel its watches are told of
/// changes on.
fn new_session(
    app: &AppState,
    headers: &HeaderMap,
    query: Option<&str>,
    auth: SyncSession,
    modern: bool,
) -> (Arc<Session>, UnboundedReceiver<Invalidation>) {
    let deidentify = deidentified(query, &auth);
    let (inv_tx, inv_rx) = unbounded_channel();
    let session = Arc::new(Session {
        id: uuid::Uuid::new_v4().to_string(),
        modern,
        owner: owner(app, headers, query),
        deidentify,
        auth,
        last_used: Mutex::new(Instant::now()),
        events: Mutex::new(None),
        untold: Untold::default(),
        watches: Mutex::new(HashMap::new()),
        next_query: AtomicU64::new(1),
        inv_tx,
        db: app.db.clone(),
    });
    (session, inv_rx)
}

/// Whether the caller sees the de-identified view: they asked for it (`?_deidentify=true`), or
/// their token allows only it.
fn deidentified(query: Option<&str>, auth: &SyncSession) -> bool {
    let asked = !matches!(
        crate::view::query_flag(query).as_deref(),
        None | Some("false")
    );
    asked || crate::view::is_deidentified(auth.scopes())
}

/// Put a session in the table, making room as the limits say. A session opened by `initialize`
/// makes room from the caller's own, idle longest first. A stream never ends another that is in
/// use: where no session is idle to let go, it is refused.
fn register(app: &AppState, session: &Arc<Session>, stream: bool) -> Result<(), RpcError> {
    let mut sessions = app.mcp.sessions.lock().expect("mcp sessions");
    let idle = app.config.mcp.session_idle;
    sessions.retain(|_, session| session.idle_for() < idle);
    // A caller past their own limit makes room from their own sessions, idle longest first.
    if let Some(caller) = session.owner.as_deref() {
        let theirs: Vec<(String, Duration)> = sessions
            .iter()
            .filter(|(_, other)| other.owner.as_deref() == Some(caller))
            .map(|(id, other)| (id.clone(), other.idle_for()))
            .filter(|(_, idle)| !stream || *idle > Duration::ZERO)
            .collect();
        let limit = app.config.mcp.max_sessions_per_caller;
        let held = sessions
            .values()
            .filter(|other| other.owner.as_deref() == Some(caller))
            .count();
        if held >= limit {
            match theirs.into_iter().max_by_key(|(_, idle)| *idle) {
                Some((oldest, _)) => {
                    if let Some(ended) = sessions.remove(&oldest) {
                        ended.end();
                    }
                }
                None if stream => return Err(exhausted("sessions", limit)),
                None => {}
            }
        }
    }
    if sessions.len() >= app.config.mcp.max_sessions {
        // Room is made by letting the one idle longest go.
        let oldest = sessions
            .iter()
            .filter(|(_, session)| session.idle_for() > Duration::ZERO)
            .max_by_key(|(_, session)| session.idle_for())
            .map(|(id, _)| id.clone());
        match oldest {
            Some(oldest) => {
                sessions.remove(&oldest);
            }
            None if stream => return Err(exhausted("sessions", app.config.mcp.max_sessions)),
            None => return Err(RpcError::new(-32000, "too many MCP sessions are open")),
        }
    }
    sessions.insert(session.id.clone(), session.clone());
    Ok(())
}

/// `ResourceExhausted`: a limit of this server was reached.
fn exhausted(limit: &str, max: usize) -> RpcError {
    let mut error = RpcError::new(-32025, format!("too many {limit}: at most {max}"));
    error.data = Some(json!({"limit": limit, "max": max}));
    error
}

fn spawn_watcher(app: &AppState, session: &Arc<Session>, changes: UnboundedReceiver<Invalidation>) {
    tokio::spawn(watch_changes(
        Arc::downgrade(session),
        changes,
        Served {
            db: app.db.clone(),
            catalog: app.catalog.clone(),
            store: app.store.clone(),
        },
        app.stop.clone(),
    ));
}

fn server_info() -> Value {
    json!({
        "name": "refhir",
        "title": "ReFHIR",
        "version": env!("CARGO_PKG_VERSION")
    })
}

fn capabilities(modern: bool) -> Value {
    let mut capabilities = json!({
        "tools": {"listChanged": false},
        "resources": {"subscribe": true, "listChanged": false}
    });
    if modern {
        capabilities["extensions"] = json!({modern::EVENTS: {}});
    }
    capabilities
}

fn instructions(deidentify: bool) -> String {
    let mut instructions = String::from(
        "Tools and resources over a FHIR R4 server. Search with FHIR search parameters. Every \
         read returns `basis`: the Type/id@versionId of each resource it returned. Pass the basis \
         of what a decision rested on to a write tool; the write is refused if any of it has \
         changed since, and you should read again and decide on what is there now.",
    );
    if deidentify {
        instructions.push_str(
            " This connection sees the de-identified view: names, contact details, addresses \
             and identifiers are removed, generalised or replaced by pseudonyms, and free text is \
             left out. A pseudonym is the same for the same value within one call only.",
        );
    }
    instructions
}

/// A JSON-RPC answer as an HTTP response, with the session's id where one was just made.
fn rpc(
    status: StatusCode,
    id: Value,
    result: Result<Value, RpcError>,
    session: Option<&str>,
) -> Response {
    let body = match result {
        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
        Err(error) => {
            let mut object = json!({"code": error.code, "message": error.message});
            if let Some(data) = error.data {
                object["data"] = data;
            }
            json!({"jsonrpc": "2.0", "id": id, "error": object})
        }
    };
    let mut response = (status, Json(body)).into_response();
    if let Some(session) = session.and_then(|id| HeaderValue::from_str(id).ok()) {
        response.headers_mut().insert(SESSION_HEADER, session);
    }
    response
}

async fn handle(
    app: &AppState,
    session: &Arc<Session>,
    auth: &SyncSession,
    method: &str,
    params: &Value,
) -> Result<Value, RpcError> {
    match method {
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({"tools": tools(app, session, auth)})),
        "tools/call" => call_tool(app, session, auth, params).await,
        "resources/list" => Ok(json!({"resources": []})),
        "resources/templates/list" => Ok(json!({"resourceTemplates": resource_templates()})),
        "resources/read" => read_resource(app, session, auth, params).await,
        "resources/subscribe" => subscribe(app, session, auth, params).await,
        "resources/unsubscribe" => {
            let uri = uri_param(params)?;
            let mut watches = session.watches.lock().expect("mcp session");
            let ids: Vec<u64> = watches
                .iter()
                .filter(|(_, watch)| watch.uri == uri)
                .map(|(id, _)| *id)
                .collect();
            for id in ids {
                if let Some(watch) = watches.remove(&id) {
                    watch.standing.end(&app.db);
                }
            }
            session.untold.lock().expect("mcp session").remove(&uri);
            Ok(json!({}))
        }
        other => Err(RpcError::new(-32601, format!("unknown method {other}"))),
    }
}

/// The resource types a write tool may write here, for a token that may write: those of the
/// server's list the token may perform `interaction` on.
fn writable(app: &AppState, auth: &SyncSession, interaction: &str) -> Vec<String> {
    let config = &app.config.mcp;
    if !config.writes || app.db.is_read_only() || app.db.writes_refused() {
        return Vec::new();
    }
    config
        .write_types
        .iter()
        .filter(|type_name| auth.may(type_name, interaction))
        .cloned()
        .collect()
}

const BASIS_DESCRIPTION: &str = "The basis: the Type/id@versionId tokens of every resource this \
    decision rested on, as the read and search tools returned them (for an update or a delete, \
    including the resource changed). The write is refused if any of them has changed since.";

fn tools(app: &AppState, session: &Session, auth: &SyncSession) -> Vec<Value> {
    let view = if session.deidentify {
        " Answers are de-identified."
    } else {
        ""
    };
    let read_only = json!({"readOnlyHint": true, "openWorldHint": false});
    let mut tools = vec![
        json!({
            "name": "fhir_read",
            "title": "Read a FHIR resource",
            "description": format!(
                "Read one FHIR resource by type and id. Returns the resource and its basis \
                 token.{view}"
            ),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "resourceType": {"type": "string", "description": "e.g. Patient"},
                    "id": {"type": "string"}
                },
                "required": ["resourceType", "id"]
            },
            "annotations": read_only.clone()
        }),
        json!({
            "name": "fhir_search",
            "title": "Search FHIR resources",
            "description": format!(
                "Search one resource type with FHIR R4 search parameters, given as a query \
                 string (`patient=123&code=http://loinc.org|8867-4&_sort=-date`). Returns a \
                 searchset Bundle of at most {MAX_SEARCH_COUNT} matches (`_count`, default \
                 {DEFAULT_SEARCH_COUNT}) and the basis token of each resource.{view}"
            ),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "resourceType": {"type": "string"},
                    "query": {"type": "string", "description": "FHIR search parameters, URL-encoded as in a query string"}
                },
                "required": ["resourceType"]
            },
            "annotations": read_only.clone()
        }),
        json!({
            "name": "fhir_everything",
            "title": "Everything about a patient or encounter",
            "description": format!(
                "Patient/$everything or Encounter/$everything: the resource and everything in its \
                 compartment, as a Bundle, with the basis token of each resource.{view}"
            ),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "resourceType": {"type": "string", "enum": ["Patient", "Encounter"]},
                    "id": {"type": "string"}
                },
                "required": ["resourceType", "id"]
            },
            "annotations": read_only
        }),
    ];
    let config = &app.config.mcp;
    let approval = if config.approval {
        " A person should approve each call before it runs."
    } else {
        ""
    };
    let basis = if config.require_basis {
        format!("{BASIS_DESCRIPTION} Required.")
    } else {
        BASIS_DESCRIPTION.to_string()
    };
    let required = |names: &[&str]| -> Value {
        let mut names: Vec<&str> = names.to_vec();
        if config.require_basis {
            names.push("basis");
        }
        json!(names)
    };
    let meta = json!({"io.refhir/requiresApproval": config.approval});
    let writes = [
        (
            "fhir_create",
            "create",
            "Create a FHIR resource",
            false,
            false,
        ),
        (
            "fhir_update",
            "update",
            "Update a FHIR resource",
            true,
            true,
        ),
        (
            "fhir_delete",
            "delete",
            "Delete a FHIR resource",
            true,
            true,
        ),
    ];
    for (name, interaction, title, destructive, idempotent) in writes {
        let types = writable(app, auth, interaction);
        if types.is_empty() {
            continue;
        }
        let (properties, needed): (Value, Value) = match interaction {
            "create" => (
                json!({
                    "resource": {"type": "object", "description": "The resource to create"},
                    "basis": {"type": "array", "items": {"type": "string"}, "description": basis},
                    "dryRun": {"type": "boolean", "description": "Validate only; store nothing"}
                }),
                required(&["resource"]),
            ),
            "update" => (
                json!({
                    "resource": {"type": "object", "description": "The whole resource as it is to be stored, with its id"},
                    "basis": {"type": "array", "items": {"type": "string"}, "description": basis},
                    "dryRun": {"type": "boolean", "description": "Validate only; store nothing"}
                }),
                required(&["resource"]),
            ),
            _ => (
                json!({
                    "resourceType": {"type": "string"},
                    "id": {"type": "string"},
                    "basis": {"type": "array", "items": {"type": "string"}, "description": basis}
                }),
                required(&["resourceType", "id"]),
            ),
        };
        tools.push(json!({
            "name": name,
            "title": title,
            "description": format!(
                "{title} ({}). It is validated before it is stored, labelled as written by an AI \
                 client, and recorded with a Provenance naming this connection.{approval}",
                types.join(", ")
            ),
            "inputSchema": {"type": "object", "properties": properties, "required": needed},
            "annotations": {
                "title": title,
                "readOnlyHint": false,
                "destructiveHint": destructive,
                "idempotentHint": idempotent,
                "openWorldHint": false
            },
            "_meta": meta
        }));
    }
    tools
}

fn resource_templates() -> Value {
    json!([
        {
            "uriTemplate": "fhir://{resourceType}/{id}",
            "name": "fhir-resource",
            "title": "A FHIR resource",
            "mimeType": "application/fhir+json"
        },
        {
            "uriTemplate": "fhir://{resourceType}{?query*}",
            "name": "fhir-search",
            "title": "A FHIR search (fhir://Observation?patient=123&code=...)",
            "mimeType": "application/fhir+json"
        },
        {
            "uriTemplate": "fhir://Patient/{id}/$everything",
            "name": "fhir-patient-everything",
            "title": "Everything in a patient's record",
            "mimeType": "application/fhir+json"
        }
    ])
}

fn string_arg<'a>(arguments: &'a Value, name: &str) -> Result<&'a str, RpcError> {
    arguments
        .get(name)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| RpcError::invalid_params(format!("{name} is required")))
}

/// A resource type as a tool was given it: a name, not a path.
fn type_arg<'a>(arguments: &'a Value, name: &str) -> Result<&'a str, RpcError> {
    let type_name = string_arg(arguments, name)?;
    if !type_name.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Err(RpcError::invalid_params(format!(
            "{name} is a resource type such as Patient"
        )));
    }
    Ok(type_name)
}

fn id_arg<'a>(arguments: &'a Value, name: &str) -> Result<&'a str, RpcError> {
    let id = string_arg(arguments, name)?;
    if id.contains('/') {
        return Err(RpcError::invalid_params(format!(
            "{name} is an id, not a path"
        )));
    }
    Ok(id)
}

async fn call_tool(
    app: &AppState,
    session: &Arc<Session>,
    auth: &SyncSession,
    params: &Value,
) -> Result<Value, RpcError> {
    let name = string_arg(params, "name")?;
    let arguments = params.get("arguments").cloned().unwrap_or(json!({}));
    let outcome = match name {
        "fhir_read" => {
            let type_name = type_arg(&arguments, "resourceType")?;
            let id = id_arg(&arguments, "id")?;
            let mut args = Map::new();
            args.insert("id".into(), json!(id));
            run(app, session, auth, &format!("{type_name}/read"), args, None).await
        }
        "fhir_search" => {
            let type_name = type_arg(&arguments, "resourceType")?;
            let query = arguments.get("query").and_then(Value::as_str).unwrap_or("");
            let args = search_args(query)?;
            run(
                app,
                session,
                auth,
                &format!("{type_name}/search"),
                args,
                None,
            )
            .await
        }
        "fhir_everything" => {
            let type_name = type_arg(&arguments, "resourceType")?;
            if !matches!(type_name, "Patient" | "Encounter") {
                return Err(RpcError::invalid_params(
                    "resourceType is Patient or Encounter",
                ));
            }
            let id = id_arg(&arguments, "id")?;
            let mut args = Map::new();
            args.insert("id".into(), json!(id));
            run(
                app,
                session,
                auth,
                &format!("{type_name}/$everything"),
                args,
                None,
            )
            .await
        }
        "fhir_create" | "fhir_update" | "fhir_delete" => {
            let interaction = name.trim_start_matches("fhir_");
            if writable(app, auth, interaction).is_empty() {
                return Err(RpcError::invalid_params(format!("unknown tool {name}")));
            }
            return write(app, session, auth, interaction, &arguments).await;
        }
        other => return Err(RpcError::invalid_params(format!("unknown tool {other}"))),
    };
    Ok(match outcome {
        Ok(result) => tool_result(result.value),
        Err(outcome) => tool_error(outcome),
    })
}

/// A search's arguments from its query string, with its page held to what a tool returns.
fn search_args(query: &str) -> Result<Map<String, Value>, RpcError> {
    let mut folded = std::collections::BTreeMap::new();
    for pair in query.trim_start_matches('?').split('&') {
        if pair.is_empty() {
            continue;
        }
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        let name = percent_decode(name)
            .ok_or_else(|| RpcError::invalid_params("query is not URL-encoded text"))?;
        let value = percent_decode(value)
            .ok_or_else(|| RpcError::invalid_params("query is not URL-encoded text"))?;
        refhir_fhir::add_param(&mut folded, name, value);
    }
    let count = match folded.get("_count") {
        Some(count) => count
            .parse::<u64>()
            .map_err(|_| RpcError::invalid_params("_count is a number"))?
            .min(MAX_SEARCH_COUNT),
        None => DEFAULT_SEARCH_COUNT,
    };
    folded.insert("_count".into(), count.to_string());
    Ok(folded
        .into_iter()
        .map(|(name, value)| (name, Value::String(value)))
        .collect())
}

fn percent_decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' => {
                let hex = text.get(index + 1..index + 3)?;
                out.push(u8::from_str_radix(hex, 16).ok()?);
                index += 3;
            }
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

/// Run `path` as the caller, in the connection's view, with a pseudonym key of its own (or
/// `key`), and with `provenance` recorded for a write. A refusal or a failure is the
/// OperationOutcome that says why.
async fn run(
    app: &AppState,
    session: &Session,
    auth: &SyncSession,
    path: &str,
    args: Map<String, Value>,
    provenance: Option<Value>,
) -> Result<RunResult, Value> {
    let mut args = prepare(app, session, auth, path, args, false)?;
    if let Some(why) = StorageLimit::current().and_then(|limit| limit.refuse(path)) {
        return Err(outcome("too-costly", &why));
    }
    if let (Some(provenance), Some(object)) = (provenance, args.as_object_mut()) {
        object.insert(refhir_fhir::PROVENANCE.into(), provenance);
    }
    run_prepared(app, path, args, refhir_fhir::new_pseudonym_key()).await
}

/// Check `path` against the caller's token and stamp the controls that say who is asking.
fn prepare(
    app: &AppState,
    session: &Session,
    auth: &SyncSession,
    path: &str,
    mut args: Map<String, Value>,
    subscribe: bool,
) -> Result<Value, Value> {
    if session.deidentify {
        args.insert(refhir_fhir::DEIDENTIFY.into(), json!("true"));
    }
    let asked = Value::Object(args);
    let args = auth
        .prepare(path, &asked, subscribe)
        .map_err(|why| refused(path, &asked, &why))?;
    if let Some(patient) = auth.patient() {
        let catalog = app.catalog.read().expect("catalog");
        crate::auth::guard_patient_operation(&app.db, &catalog, patient, path, &args)
            .map_err(|why| refused(path, &asked, &why))?;
    }
    Ok(args)
}

/// A call the caller's token does not allow: recorded in the audit trail as a refusal, as a
/// `/sync` message's is, and answered with the reason.
fn refused(path: &str, args: &Value, why: &str) -> Value {
    if let Some(scope) = crate::governance::current() {
        crate::governance::audit_denied(&scope, path, args, 403, why);
    }
    outcome("forbidden", why)
}

async fn run_prepared(
    app: &AppState,
    path: &str,
    args: Value,
    key: String,
) -> Result<RunResult, Value> {
    let view = RequestView::with_key(None, key);
    REQUEST_VIEW
        .scope(view, execute(&app.db, &app.catalog, &app.store, path, args))
        .await
        .map_err(|err| run_outcome(&err))
}

fn outcome(code: &str, diagnostics: &str) -> Value {
    json!({
        "resourceType": "OperationOutcome",
        "issue": [{"severity": "error", "code": code, "diagnostics": diagnostics}]
    })
}

fn run_outcome(err: &RunError) -> Value {
    match err {
        RunError::Fhir(FhirError::Outcome(value) | FhirError::Unprocessable(value)) => {
            value.clone()
        }
        RunError::Fhir(fhir) => outcome(refhir_fhir::outcome_code(fhir), &fhir.to_string()),
        RunError::Commit(_) => crate::http::outcome_value(err),
    }
}

/// What a tool returns: the resource or Bundle, and the basis tokens of what it holds, both as
/// text a model reads and as structured content.
fn tool_result(value: Value) -> Value {
    let basis = refhir_fhir::basis_tokens(&value);
    let mut content = vec![json!({"type": "text", "text": value.to_string()})];
    if !basis.is_empty() {
        content.push(json!({"type": "text", "text": format!("basis: {}", basis.join(" "))}));
    }
    json!({
        "content": content,
        "structuredContent": {"result": value, "basis": basis},
        "isError": false
    })
}

fn tool_error(outcome: Value) -> Value {
    json!({
        "content": [{"type": "text", "text": outcome.to_string()}],
        "structuredContent": {"outcome": outcome},
        "isError": true
    })
}

fn basis_param(arguments: &Value) -> Result<Option<Vec<String>>, RpcError> {
    refhir_fhir::basis_arg(&json!({refhir_fhir::BASIS: arguments.get("basis").cloned()}))
        .map_err(|err| RpcError::invalid_params(err.to_string()))
}

async fn write(
    app: &AppState,
    session: &Session,
    auth: &SyncSession,
    interaction: &str,
    arguments: &Value,
) -> Result<Value, RpcError> {
    let config = &app.config.mcp;
    let (type_name, id, resource) = if interaction == "delete" {
        (
            type_arg(arguments, "resourceType")?.to_string(),
            Some(id_arg(arguments, "id")?.to_string()),
            None,
        )
    } else {
        let resource = arguments
            .get("resource")
            .filter(|resource| resource.is_object())
            .cloned()
            .ok_or_else(|| RpcError::invalid_params("resource is required"))?;
        let type_name = type_arg(&resource, "resourceType")?.to_string();
        let id = if interaction == "update" {
            Some(id_arg(&resource, "id")?.to_string())
        } else {
            None
        };
        (type_name, id, Some(resource))
    };
    if !config.write_types.contains(&type_name) {
        let why = format!(
            "this server lets MCP clients write only {}",
            if config.write_types.is_empty() {
                "nothing".to_string()
            } else {
                config.write_types.join(", ")
            }
        );
        let mut asked = Map::new();
        if let Some(id) = &id {
            asked.insert("id".into(), json!(id));
        }
        return Ok(tool_error(refused(
            &format!("{type_name}/{interaction}"),
            &Value::Object(asked),
            &why,
        )));
    }
    let dry_run = arguments
        .get("dryRun")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if dry_run {
        let Some(resource) = resource else {
            return Err(RpcError::invalid_params("a delete has no dry run"));
        };
        let mut args = Map::new();
        args.insert("resource".into(), resource);
        let path = format!("{type_name}/$validate");
        return Ok(match run(app, session, auth, &path, args, None).await {
            Ok(result) => {
                let failed = result
                    .value
                    .get("issue")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .any(|issue| {
                        matches!(
                            issue.get("severity").and_then(Value::as_str),
                            Some("error" | "fatal")
                        )
                    });
                json!({
                    "content": [{"type": "text", "text": format!(
                        "dry run: nothing was stored. {}",
                        result.value
                    )}],
                    "structuredContent": {"outcome": result.value, "stored": false},
                    "isError": failed
                })
            }
            Err(outcome) => tool_error(outcome),
        });
    }
    let basis = basis_param(arguments)?;
    if config.require_basis {
        let Some(basis) = &basis else {
            return Ok(tool_error(outcome(
                "required",
                "basis is required: pass the Type/id@versionId tokens of what this write rests \
                 on, as the read and search tools returned them",
            )));
        };
        if let Some(id) = &id {
            let target = format!("{type_name}/{id}@");
            if !basis.iter().any(|token| token.starts_with(&target)) {
                return Ok(tool_error(outcome(
                    "required",
                    &format!(
                        "basis must name the version of {type_name}/{id} this {interaction} \
                         was decided on"
                    ),
                )));
            }
        }
    }
    let mut args = Map::new();
    if let Some(id) = &id {
        args.insert("id".into(), json!(id));
    }
    if let Some(mut resource) = resource {
        label_ai_asserted(&mut resource);
        args.insert("resource".into(), resource);
    }
    if let Some(basis) = basis {
        args.insert(refhir_fhir::BASIS.into(), json!(basis));
    }
    let path = format!("{type_name}/{interaction}");
    let provenance = provenance(session);
    Ok(
        match run(app, session, auth, &path, args, Some(provenance)).await {
            Ok(_) if interaction == "delete" => json!({
                "content": [{"type": "text", "text": format!("deleted {type_name}/{}", id.unwrap_or_default())}],
                "structuredContent": {"deleted": true},
                "isError": false
            }),
            Ok(result) => tool_result(result.value),
            Err(outcome) => tool_error(outcome),
        },
    )
}

/// Say on a resource that an AI client wrote it.
fn label_ai_asserted(resource: &mut Value) {
    let Some(object) = resource.as_object_mut() else {
        return;
    };
    let meta = object.entry("meta").or_insert_with(|| json!({}));
    let Some(meta) = meta.as_object_mut() else {
        return;
    };
    let security = meta.entry("security").or_insert_with(|| json!([]));
    let Some(security) = security.as_array_mut() else {
        return;
    };
    let present = security.iter().any(|coding| {
        coding.get("system").and_then(Value::as_str) == Some(refhir_fhir::OBSERVATION_VALUE)
            && coding.get("code").and_then(Value::as_str) == Some(AI_ASSERTED)
    });
    if !present {
        security.push(json!({
            "system": refhir_fhir::OBSERVATION_VALUE,
            "code": AI_ASSERTED,
            "display": "artificial intelligence asserted"
        }));
    }
}

/// The Provenance a write through this connection is stored with: the connection is its author.
fn provenance(session: &Session) -> Value {
    let kind = if session.modern {
        "request"
    } else {
        "connection"
    };
    let client = session
        .owner
        .as_deref()
        .and_then(|owner| owner.split('|').next())
        .filter(|client| !client.is_empty())
        .unwrap_or("unauthenticated");
    json!({
        "agent": [{
            "type": {"coding": [{
                "system": "http://terminology.hl7.org/CodeSystem/provenance-participant-type",
                "code": "author",
                "display": "Author"
            }]},
            "who": {
                "identifier": {
                    "system": "urn:ietf:rfc:3986",
                    "value": format!("urn:uuid:{}", session.id)
                },
                "display": format!("MCP {kind} {} of client {client}", session.id)
            }
        }]
    })
}

/// The operation a resource's uri stands for.
fn parse_uri(uri: &str) -> Result<(String, Map<String, Value>), RpcError> {
    let bad = || {
        RpcError::invalid_params(format!(
            "{uri} is not fhir://Type/id, fhir://Type?query or fhir://Patient/id/$everything"
        ))
    };
    let rest = uri.strip_prefix("fhir://").ok_or_else(bad)?;
    let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
    let segments: Vec<&str> = path.trim_matches('/').split('/').collect();
    let valid_type =
        |name: &str| !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric());
    match segments.as_slice() {
        [type_name] if valid_type(type_name) => {
            Ok((format!("{type_name}/search"), search_args(query)?))
        }
        [type_name, id] if valid_type(type_name) && query.is_empty() => {
            let mut args = Map::new();
            args.insert("id".into(), json!(id));
            Ok((format!("{type_name}/read"), args))
        }
        [type_name, id, "$everything"] if matches!(*type_name, "Patient" | "Encounter") => {
            let mut args = Map::new();
            args.insert("id".into(), json!(id));
            Ok((format!("{type_name}/$everything"), args))
        }
        _ => Err(bad()),
    }
}

fn uri_param(params: &Value) -> Result<String, RpcError> {
    params
        .get("uri")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| RpcError::invalid_params("uri is required"))
}

async fn read_resource(
    app: &AppState,
    session: &Session,
    auth: &SyncSession,
    params: &Value,
) -> Result<Value, RpcError> {
    let uri = uri_param(params)?;
    let (path, args) = parse_uri(&uri)?;
    match run(app, session, auth, &path, args, None).await {
        Ok(result) => {
            let basis = refhir_fhir::basis_tokens(&result.value);
            Ok(json!({"contents": [{
                "uri": uri,
                "mimeType": "application/fhir+json",
                "text": result.value.to_string(),
                "_meta": {"basis": basis}
            }]}))
        }
        Err(outcome) => {
            let not_found = outcome
                .pointer("/issue/0/code")
                .and_then(Value::as_str)
                .is_some_and(|code| matches!(code, "not-found" | "deleted"));
            let mut error = if not_found {
                RpcError::new(-32002, format!("{uri} was not found"))
            } else {
                RpcError::new(-32603, format!("{uri} could not be read"))
            };
            error.data = Some(outcome);
            Err(error)
        }
    }
}

async fn subscribe(
    app: &AppState,
    session: &Arc<Session>,
    auth: &SyncSession,
    params: &Value,
) -> Result<Value, RpcError> {
    let uri = uri_param(params)?;
    let (path, args) = parse_uri(&uri)?;
    if session
        .watches
        .lock()
        .expect("mcp session")
        .values()
        .any(|watch| watch.uri == uri)
    {
        return Ok(json!({}));
    }
    let cap = watch_cap(app);
    if session.watches.lock().expect("mcp session").len() >= cap {
        return Err(RpcError::new(
            -32000,
            format!(
                "too many watched resources: a session may watch {cap}; unsubscribe from one first"
            ),
        ));
    }
    let failed = |outcome: Value| {
        let mut error = RpcError::new(-32603, format!("{uri} cannot be watched"));
        error.data = Some(outcome);
        error
    };
    let args = prepare(app, session, auth, &path, args, true).map_err(failed)?;
    // One key for as long as it is watched, so a pseudonym stays the same from one change to the
    // next.
    let key = refhir_fhir::new_pseudonym_key();
    let query_id = session.next_query.fetch_add(1, Ordering::Relaxed);
    let result = run_prepared(app, &path, args.clone(), key.clone())
        .await
        .map_err(failed)?;
    if result.wrote {
        return Err(RpcError::invalid_params(format!("{uri} writes")));
    }
    let basis = refhir_fhir::basis_tokens(&result.value);
    // Held until the watch is in place, so the watcher does not look for it before it is there when
    // a commit changes it at once.
    let mut watches = session.watches.lock().expect("mcp session");
    let standing = Standing::first(&app.db, result.reads, result.ts, query_id, &session.inv_tx);
    watches.insert(
        query_id,
        Watch {
            uri,
            path,
            args,
            key,
            standing,
            basis,
            dirty: false,
        },
    );
    // A commit overtook the run: the watcher is told of the watch, to run it again when it is due.
    if standing.due().is_some() {
        session.recheck(query_id);
    }
    Ok(json!({}))
}

/// The most resources one session may watch: the server's limit, or the tenant's live query
/// limit where that is lower.
fn watch_cap(app: &AppState) -> usize {
    crate::governance::current()
        .and_then(|scope| scope.governance().live_query_cap())
        .map_or(app.config.mcp.max_watches, |cap| {
            cap.min(app.config.mcp.max_watches)
        })
}

/// What a session's watcher runs its queries against.
struct Served {
    db: Arc<Database>,
    catalog: Arc<RwLock<Catalog>>,
    store: Arc<dyn ConformanceStore>,
}

/// Run a session's watched resources again when a write touches what they read, and tell the
/// client of each whose answer changed.
async fn watch_changes(
    session: Weak<Session>,
    mut changes: UnboundedReceiver<Invalidation>,
    served: Served,
    stop: crate::http::Stop,
) {
    loop {
        let due = session.upgrade().and_then(|session| session.due());
        let overtaken = async {
            match due {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        let mut ids = HashSet::new();
        tokio::select! {
            change = changes.recv() => match change {
                Some(change) => {
                    ids.insert(change.query_id);
                }
                None => return,
            },
            () = overtaken => {}
            _ = stop.stopped() => return,
        };
        while let Ok(more) = changes.try_recv() {
            ids.insert(more.query_id);
        }
        let Some(session) = session.upgrade() else {
            return;
        };
        let ids = session.to_run(ids);
        if ids.is_empty() {
            continue;
        }
        if !session.auth.is_live().await {
            if let Some(listener) = session.listener() {
                listener.revoked.store(true, Ordering::SeqCst);
            }
            session.end();
            continue;
        }
        for id in ids {
            let watch = {
                let mut watches = session.watches.lock().expect("mcp session");
                let Some(watch) = watches.get_mut(&id) else {
                    continue;
                };
                // Nobody is listening: running it again would be work nobody hears of. It is
                // marked, and run when a stream opens (the watches lock keeps that from racing).
                if session.listener().is_none() {
                    watch.dirty = true;
                    continue;
                }
                watch.clone()
            };
            let changed = match rerun(&served, &session, id, &watch).await {
                Some((basis, standing)) => {
                    let mut watches = session.watches.lock().expect("mcp session");
                    let Some(current) = watches.get_mut(&id) else {
                        // It was let go while it ran.
                        standing.end(&served.db);
                        continue;
                    };
                    current.standing = standing;
                    let changed = current.standing.tells(current.basis != basis);
                    if changed {
                        current.basis = basis;
                    }
                    changed
                }
                // It can no longer be answered (it was deleted, say): the client is told it
                // changed, and finds out what happened when it reads it.
                None => {
                    let gone = session.watches.lock().expect("mcp session").remove(&id);
                    if let Some(gone) = &gone {
                        gone.standing.end(&served.db);
                    }
                    gone.is_some()
                }
            };
            if changed {
                session.notify(&watch.uri);
            }
        }
    }
}

/// Run a watched resource again and renew its subscription. The basis of what it answers now and
/// how the next change is learnt of, or `None` when it cannot be answered.
async fn rerun(
    served: &Served,
    session: &Session,
    id: u64,
    watch: &Watch,
) -> Option<(Vec<String>, Standing)> {
    let started = tokio::time::Instant::now();
    let view = RequestView::with_key(None, watch.key.clone());
    let result = REQUEST_VIEW
        .scope(
            view,
            execute(
                &served.db,
                &served.catalog,
                &served.store,
                &watch.path,
                watch.args.clone(),
            ),
        )
        .await
        .ok()?;
    let standing = watch.standing.renew(
        &served.db,
        result.reads,
        result.ts,
        id,
        &session.inv_tx,
        started,
    );
    Some((refhir_fhir::basis_tokens(&result.value), standing))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_uri_names_a_read_a_search_or_everything() {
        let (path, args) = parse_uri("fhir://Patient/123").unwrap();
        assert_eq!(path, "Patient/read");
        assert_eq!(args["id"], "123");
        let (path, args) = parse_uri("fhir://Observation?patient=123&code=a%7Cb").unwrap();
        assert_eq!(path, "Observation/search");
        assert_eq!(args["patient"], "123");
        assert_eq!(args["code"], "a|b");
        assert_eq!(args["_count"], "20");
        let (path, _) = parse_uri("fhir://Patient/1/$everything").unwrap();
        assert_eq!(path, "Patient/$everything");
        assert!(parse_uri("http://Patient/1").is_err());
        assert!(parse_uri("fhir://Patient/1/2/3").is_err());
    }

    #[test]
    fn a_search_page_is_held_to_what_a_tool_returns() {
        assert_eq!(search_args("_count=5000").unwrap()["_count"], "100");
        assert_eq!(search_args("name=a+b").unwrap()["name"], "a b");
        assert!(search_args("name=%zz").is_err());
    }

    #[test]
    fn a_written_resource_is_labelled_once() {
        let mut resource = json!({"resourceType": "Observation"});
        label_ai_asserted(&mut resource);
        label_ai_asserted(&mut resource);
        assert_eq!(resource["meta"]["security"].as_array().unwrap().len(), 1);
        assert_eq!(resource["meta"]["security"][0]["code"], "AIAST");
    }
}
