//! WebSocket subscribe / mutate / transition.
//!
//! The sync worker handles `ModifyQuerySet`, `Mutation` and `Transition` messages.
//! `udfPath` is a FHIR operation name such as `Patient/read`.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};

use axum::extract::ws::{Message, WebSocket};
use futures_util::{SinkExt, StreamExt};
use refhir_database::{CommitError, Database, SubToken};
use refhir_fhir::{Catalog, ConformanceStore, RunError, RunResult};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::auth::SyncSession;
use crate::governance::{classify_operation, json_len, Class, RequestScope, SyncMessage};
use crate::http::{self, execute, OperationError};

const ENGINE: &str = "refhir_engine";

/// Where a replica sends the mutations it cannot commit itself.
#[derive(Clone, Debug)]
pub struct Upstream {
    /// The primary's `/sync` URL, `ws://host:port/sync`.
    pub url: String,
    /// The caller's bearer token, so the primary applies the same scopes.
    pub bearer: Option<String>,
    /// The tenant this replica serves, which the primary checks against its own.
    pub tenant: Option<String>,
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

/// Runs one mutation on the primary over a connection of its own and returns its
/// `MutationResponse`. Per-mutation connections keep a replica's socket free of state to
/// reconnect, and a write is rare next to the reads a replica serves.
async fn forward_mutation(
    upstream: &Upstream,
    request_id: u64,
    udf_path: &str,
    args: &Value,
    assumptions: Option<&Value>,
) -> Result<Value, String> {
    use std::time::Duration;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use tokio_tungstenite::tungstenite::Message as Wire;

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
    // The primary's answer echoes what was written, so it is as large as the request may be.
    let config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig {
        max_message_size: Some(socket_cap(upstream.max_message)),
        max_frame_size: Some(socket_cap(upstream.max_message)),
        ..Default::default()
    };
    let (mut socket, _) = tokio::time::timeout(
        Duration::from_secs(10),
        tokio_tungstenite::connect_async_with_config(request, Some(config), false),
    )
    .await
    .map_err(|_| "connecting to the primary timed out".to_string())?
    .map_err(|err| format!("connecting to the primary: {err}"))?;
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
    socket
        .send(Wire::Text(message.to_string()))
        .await
        .map_err(|err| format!("sending to the primary: {err}"))?;
    loop {
        let next = tokio::time::timeout(Duration::from_secs(120), socket.next())
            .await
            .map_err(|_| "the primary did not answer".to_string())?;
        match next {
            Some(Ok(Wire::Text(text))) => {
                let value: Value = serde_json::from_str(&text).map_err(|err| err.to_string())?;
                if value["type"] == "MutationResponse" {
                    let _ = socket.close(None).await;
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
    upstream: &Upstream,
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
                    db.wait_for_ts(ts, std::time::Duration::from_millis(500))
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
    token: SubToken,
    path: String,
    args: Value,
    /// What its de-identified answers make pseudonyms with: the same on every push, so a client
    /// can follow a value from one push to the next, and another watch's differs.
    key: String,
}

/// Run `path` with `key` as the pseudonym key of a de-identified answer.
async fn execute_keyed(
    engine: &Engine,
    path: &str,
    args: Value,
    key: &str,
) -> Result<RunResult, RunError> {
    let view = crate::view::RequestView::with_key(None, key.to_string());
    crate::view::REQUEST_VIEW
        .scope(
            view,
            execute(&engine.db, &engine.catalog, &engine.store, path, args),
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
    db: Arc<Database>,
    catalog: Arc<RwLock<Catalog>>,
    store: Arc<dyn ConformanceStore>,
    cards: Cards,
    max_assumptions: usize,
    inv_tx: tokio::sync::mpsc::UnboundedSender<refhir_database::Invalidation>,
}

/// One socket's live queries, and the version it is at.
#[derive(Default)]
struct Live {
    queries: HashMap<u64, LiveQuery>,
    /// Where the socket is: a pushed `Transition` moves it on by one, and so does the answer to a
    /// `ModifyQuerySet`.
    version: u64,
    /// Where the last `ModifyQuerySet` left the socket. No later change can be based on less: the
    /// next one names this version, or a later one if pushes have moved the socket on since.
    floor: u64,
}

/// When an open socket looks at its token again: now and then, and when the token runs out of its
/// own accord. A socket with no token never does.
struct TokenWatch {
    every: Option<tokio::time::Interval>,
    expires: Option<tokio::time::Instant>,
}

/// A token that lives longer than this is not given a timer; the periodic check covers it.
const LONGEST_EXPIRY_TIMER: std::time::Duration = std::time::Duration::from_secs(10 * 365 * 86_400);

impl TokenWatch {
    fn new(session: Option<&SyncSession>) -> Self {
        let Some((every, remaining)) = session.and_then(SyncSession::token_checks) else {
            return Self {
                every: None,
                expires: None,
            };
        };
        let every = (!every.is_zero()).then(|| {
            let mut interval = tokio::time::interval_at(tokio::time::Instant::now() + every, every);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            interval
        });
        Self {
            every,
            expires: (remaining < LONGEST_EXPIRY_TIMER)
                .then(|| tokio::time::Instant::now() + remaining),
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
    } = served;
    let (mut sink, mut stream) = socket.split();
    let (inv_tx, mut inv_rx) = tokio::sync::mpsc::unbounded_channel();
    let engine = Engine {
        db,
        catalog,
        store,
        cards,
        max_assumptions,
        inv_tx,
    };
    let mut live = Live::default();
    let mut watch = TokenWatch::new(session.as_ref());

    loop {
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
                        if handle_text(&mut sink, &engine, &mut live, session.as_ref(), scope.as_ref(), upstream.as_ref(), &text).await.is_err() {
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
            Some(inv) = inv_rx.recv() => {
                let mut ids = HashSet::new();
                ids.insert(inv.query_id);
                while let Ok(more) = inv_rx.try_recv() {
                    ids.insert(more.query_id);
                }
                tracing::debug!(
                    target: ENGINE,
                    write_ts = inv.write_ts.as_u64(),
                    query_ids = ?ids,
                    "sync invalidation received, rerunning queries"
                );
                if push_updates(&mut sink, &engine, &mut live, session.as_ref(), scope.as_ref(), ids).await.is_err() {
                    break;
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

    for query in live.queries.values() {
        engine.db.unsubscribe(query.token);
    }
}

async fn handle_text(
    sink: &mut (impl SinkExt<Message, Error = axum::Error> + Unpin),
    engine: &Engine,
    live: &mut Live,
    session: Option<&SyncSession>,
    scope: Option<&Arc<RequestScope>>,
    upstream: Option<&Upstream>,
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
        db,
        catalog,
        store,
        cards,
        max_assumptions,
        ..
    } = engine;
    match message {
        ClientMessage::ModifyQuerySet {
            base_version,
            new_version,
            modifications,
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
                        // A live query is run again whenever a write overlaps it, so it is a
                        // cost that goes on after the message, and it is limited as one. The
                        // message is only the size of this one query, not of the whole frame.
                        let message = SyncMessage::begin(
                            scope,
                            Class::Sync,
                            &udf_path,
                            scope.map_or(0, |_| udf_path.len() + json_len(&args)),
                        );
                        if let Some(cap) =
                            scope.and_then(|scope| scope.governance().live_query_cap())
                        {
                            // Replacing a query is not holding another one.
                            let others = live.queries.len()
                                - usize::from(live.queries.contains_key(&query_id));
                            if others >= cap {
                                message.limit_reached();
                                transition.push(query_failed(
                                    query_id,
                                    QueryError::new(
                                        "too-costly",
                                        format!(
                                            "too many live queries: a connection may hold {cap}"
                                        ),
                                    ),
                                ));
                                continue;
                            }
                        }
                        if let Err(rejection) = message.admit().await {
                            transition.push(query_failed(
                                query_id,
                                QueryError::new("throttled", rejection.message()),
                            ));
                            continue;
                        }
                        // Each run of it signs a new card, so a subscription would issue one on
                        // every write the record sees. A card is issued when it is asked for. The
                        // name alone refuses it, so the query it would replace is kept.
                        if health_cards_issue(&udf_path).is_some() {
                            let reason = format!(
                                "{udf_path} signs a new card each time it runs and cannot be \
                                 subscribed: send it as a Mutation"
                            );
                            message.done(400, || 0);
                            transition.push(query_failed(
                                query_id,
                                QueryError::new("not-supported", reason),
                            ));
                            continue;
                        }
                        // Only now, with the new query let in, is the one it replaces let go: a
                        // client refused for going too fast keeps the subscription it had.
                        if let Some(old) = live.queries.remove(&query_id) {
                            db.unsubscribe(old.token);
                        }
                        let args = match authorize(session, db, catalog, &udf_path, &args, true) {
                            Ok(args) => args,
                            Err(err) => {
                                message.deny(&args, &err);
                                transition.push(query_failed(query_id, QueryError::refused(err)));
                                continue;
                            }
                        };
                        let key = refhir_fhir::new_pseudonym_key();
                        let added = message
                            .run(add_query(engine, query_id, &udf_path, args, &key))
                            .await;
                        match added {
                            Ok((value, token, args)) => {
                                message.done(200, || json_len(&value));
                                live.queries.insert(
                                    query_id,
                                    LiveQuery {
                                        token,
                                        path: udf_path,
                                        args,
                                        key,
                                    },
                                );
                                transition.push(json!({
                                    "type": "QueryUpdated",
                                    "queryId": query_id,
                                    "value": value,
                                    "logLines": []
                                }));
                            }
                            Err(err) => {
                                message.done(400, || 0);
                                transition.push(query_failed(query_id, err));
                            }
                        }
                    }
                    QueryModification::Remove { query_id } => {
                        if let Some(old) = live.queries.remove(&query_id) {
                            db.unsubscribe(old.token);
                        }
                        transition.push(json!({
                            "type": "QueryRemoved",
                            "queryId": query_id
                        }));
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
            send_transition(sink, start, live.version, transition).await
        }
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
            // Only a replica that can reach a primary may need the arguments again, to forward.
            let replay = upstream.map(|_| args.clone());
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
            message.done(status, || json_len(&response));
            send_json(sink, &response).await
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
    if path == "ImplementationGuide/$install" && session.is_none() {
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

async fn add_query(
    engine: &Engine,
    query_id: u64,
    path: &str,
    args: Value,
    key: &str,
) -> Result<(Value, SubToken, Value), QueryError> {
    let Engine { db, inv_tx, .. } = engine;
    for _ in 0..8 {
        let result = execute_keyed(engine, path, args.clone(), key)
            .await
            .map_err(|err| QueryError::from_run(&err))?;
        if result.wrote {
            return Err(QueryError::new(
                "invalid",
                format!("{path} writes and cannot be subscribed"),
            ));
        }
        match db.subscribe(result.reads, result.ts, query_id, inv_tx.clone()) {
            Ok(token) => {
                tracing::debug!(
                    target: ENGINE,
                    query_id,
                    operation = path,
                    snapshot_ts = result.ts.as_u64(),
                    sub_token = ?token,
                    "live query subscribed"
                );
                return Ok((result.value, token, args));
            }
            Err(_) => {
                tracing::debug!(
                    target: ENGINE,
                    query_id,
                    operation = path,
                    "live query subscribe stale, retrying operation"
                );
                continue;
            }
        }
    }
    Err(QueryError::new("transient", "query stayed stale"))
}

async fn push_updates(
    sink: &mut (impl SinkExt<Message, Error = axum::Error> + Unpin),
    engine: &Engine,
    live: &mut Live,
    session: Option<&SyncSession>,
    scope: Option<&Arc<RequestScope>>,
    ids: HashSet<u64>,
) -> Result<(), ()> {
    let start = live.version;
    live.version += 1;
    let end = live.version;
    let mut transition = Vec::new();
    for query_id in ids {
        let Some(query) = live.queries.get(&query_id) else {
            continue;
        };
        let path = query.path.clone();
        let args = query.args.clone();
        let token = query.token;
        let key = query.key.clone();
        match rerun(engine, token, query_id, &path, &args, &key).await {
            Ok((value, new_token)) => {
                if let Some(patient) = session.and_then(|session| session.patient()) {
                    let allowed = {
                        let loaded = engine.catalog.read().expect("catalog");
                        crate::auth::delivered_in_patient(&engine.db, &loaded, patient, &value)
                    };
                    if allowed != Ok(true) {
                        if let Some(old) = live.queries.remove(&query_id) {
                            engine.db.unsubscribe(old.token);
                        }
                        let reason = allowed
                            .err()
                            .unwrap_or_else(|| "token is limited to a different patient".into());
                        transition
                            .push(query_failed(query_id, QueryError::new("forbidden", reason)));
                        continue;
                    }
                }
                if let Some(query) = live.queries.get_mut(&query_id) {
                    query.token = new_token;
                }
                transition.push(json!({
                    "type": "QueryUpdated",
                    "queryId": query_id,
                    "value": value,
                    "logLines": []
                }));
            }
            Err(err) => {
                // A failed query is over for the client: both shipped clients drop it on
                // `QueryFailed`. The server lets it go too, or it would go on being run, and
                // counted against `max_live_queries`, for a query nobody is listening to.
                if let Some(old) = live.queries.remove(&query_id) {
                    engine.db.unsubscribe(old.token);
                }
                // A read answers "not found" for a resource that was deleted, as REST does. This
                // one was accepted when it was added, so the resource was there then: if it is
                // gone now, it was deleted, and a client should be told so.
                let err = if err.code == "not-found" && path.ends_with("/read") {
                    QueryError::new("deleted", err.message)
                } else {
                    err
                };
                transition.push(query_failed(query_id, err));
            }
        }
    }
    if transition.is_empty() {
        live.version = start;
        return Ok(());
    }
    tracing::debug!(
        target: ENGINE,
        start_version = start,
        end_version = end,
        updates = transition.len(),
        "sync Transition (invalidation)"
    );
    if let Some(scope) = scope {
        scope.governance().record_push(scope, json_len(&transition));
    }
    send_transition(sink, start, end, transition).await
}

async fn rerun(
    engine: &Engine,
    token: SubToken,
    query_id: u64,
    path: &str,
    args: &Value,
    key: &str,
) -> Result<(Value, SubToken), QueryError> {
    let Engine { db, inv_tx, .. } = engine;
    for _ in 0..8 {
        let RunResult {
            value, ts, reads, ..
        } = execute_keyed(engine, path, args.clone(), key)
            .await
            .map_err(|err| QueryError::from_run(&err))?;
        match db.refresh_subscription(token, reads.clone(), ts) {
            Ok(()) => {
                tracing::debug!(
                    target: ENGINE,
                    query_id,
                    operation = path,
                    commit_ts = ts.as_u64(),
                    sub_token = ?token,
                    "live query rerun complete (subscription refreshed)"
                );
                return Ok((value, token));
            }
            Err(refhir_database::SubscribeError::Stale) => {
                tracing::debug!(
                    target: ENGINE,
                    query_id,
                    operation = path,
                    "live query rerun stale, retrying"
                );
                continue;
            }
            Err(refhir_database::SubscribeError::Gone) => {
                tracing::debug!(
                    target: ENGINE,
                    query_id,
                    operation = path,
                    "subscription gone, re-subscribing"
                );
                match db.subscribe(reads, ts, query_id, inv_tx.clone()) {
                    Ok(new_token) => return Ok((value, new_token)),
                    Err(_) => continue,
                }
            }
        }
    }
    Err(QueryError::new("transient", "query stayed stale"))
}

async fn send_transition(
    sink: &mut (impl SinkExt<Message, Error = axum::Error> + Unpin),
    start: u64,
    end: u64,
    modifications: Vec<Value>,
) -> Result<(), ()> {
    send_json(
        sink,
        &json!({
            "type": "Transition",
            "startVersion": start,
            "endVersion": end,
            "modifications": modifications
        }),
    )
    .await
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
    sink.send(Message::Text(value.to_string()))
        .await
        .map_err(|_| ())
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
