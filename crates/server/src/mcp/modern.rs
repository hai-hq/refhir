//! MCP 2026-07-28 at `/mcp`. A request carries its protocol version and the client's
//! capabilities in `_meta`, and needs no session: it is answered with the caller's token alone.
//!
//! - **Watching.** `subscriptions/listen` watches the resources it names for as long as its stream
//!   is open, and says `notifications/resources/updated` on that stream when what one answers
//!   changes.
//! - **Events.** The events extension (`io.modelcontextprotocol/events`) offers one event type,
//!   `fhir.resource.changed`, for a client that hands an event to an agent. It is pushed on an
//!   `events/stream` stream or polled with `events/poll`. Its cursor is a digest of the basis the
//!   client last saw, so a poll needs nothing kept here.
//!
//! A stream is held as a session of its own: the same scopes, audit, watch limit and session
//! limits apply as to a session opened by `initialize`.

use std::collections::VecDeque;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use sha2::{Digest, Sha256};

use super::*;

/// The protocol version a request is answered in without a session.
pub(super) const VERSION: &str = "2026-07-28";

/// The events extension.
pub(super) const EVENTS: &str = "io.modelcontextprotocol/events";

/// The one event type: what a `fhir://` uri answers has changed.
const EVENT_NAME: &str = "fhir.resource.changed";

const META_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
const META_CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";
const META_SERVER: &str = "io.modelcontextprotocol/serverInfo";
const META_SUBSCRIPTION: &str = "io.modelcontextprotocol/subscriptionId";

const METHOD_HEADER: &str = "mcp-method";
const NAME_HEADER: &str = "mcp-name";

const HEADER_MISMATCH: i64 = -32020;
const NOT_FOUND: i64 = -32023;
const FORBIDDEN: i64 = -32024;

/// How long a client may keep a list or a discovery result.
const LIST_TTL_MS: u64 = 5 * 60 * 1000;

/// How often a client is asked to poll.
const POLL_INTERVAL_MS: u64 = 10_000;

/// The heartbeat of an event stream: 30 seconds unless the client asks, and never outside these.
const HEARTBEAT_DEFAULT: Duration = Duration::from_secs(30);
const HEARTBEAT_MIN: Duration = Duration::from_secs(5);
const HEARTBEAT_MAX: Duration = Duration::from_secs(60);

/// Whether a request is in this protocol version: its header says so, or, with no header, its
/// `_meta` names a version.
pub(super) fn asks_for(headers: &HeaderMap, params: &Value) -> bool {
    match header(headers, VERSION_HEADER) {
        Some(version) => version == VERSION,
        None => meta(params, META_VERSION).is_some(),
    }
}

/// One request in this protocol version.
pub(super) async fn post(
    app: &AppState,
    headers: &HeaderMap,
    query: Option<&str>,
    auth: SyncSession,
    id: Value,
    method: &str,
    params: &Value,
) -> Response {
    if let Err((status, error)) = check(headers, method, params) {
        return rpc(status, id, Err(error), None);
    }
    let result = match method {
        "server/discover" => Ok(complete(
            discover(query, &auth),
            Some((LIST_TTL_MS, "private")),
        )),
        "subscriptions/listen" => return listen(app, headers, query, auth, id, params).await,
        "events/stream" => return stream_events(app, headers, query, auth, id, params).await,
        "events/list" => Ok(complete(json!({"events": [event_type()]}), None)),
        "events/poll" => poll(app, headers, query, auth, params)
            .await
            .map(|result| complete(result, None)),
        "tools/list"
        | "tools/call"
        | "resources/list"
        | "resources/templates/list"
        | "resources/read" => {
            let (session, _) = new_session(app, headers, query, auth, true);
            handle(app, &session, &session.auth, method, params)
                .await
                .map(|result| complete(result, cache(method)))
                .map_err(|mut error| {
                    // A resource that is not there is "invalid params" in this version.
                    if error.code == -32002 {
                        error.code = -32602;
                    }
                    error
                })
        }
        other => {
            return rpc(
                StatusCode::NOT_FOUND,
                id,
                Err(RpcError::new(-32601, format!("unknown method {other}"))),
                None,
            )
        }
    };
    rpc(StatusCode::OK, id, result, None)
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

fn meta<'a>(params: &'a Value, key: &str) -> Option<&'a Value> {
    params.get("_meta").and_then(|meta| meta.get(key))
}

/// A header value, decoded where it is sent as `=?base64?...?=`.
fn decoded(value: &str) -> Option<String> {
    match value
        .strip_prefix("=?base64?")
        .and_then(|rest| rest.strip_suffix("?="))
    {
        Some(encoded) => base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .ok()
            .and_then(|bytes| String::from_utf8(bytes).ok()),
        None => Some(value.to_string()),
    }
}

/// The request names its version and the client's capabilities, and its headers say what its
/// body says.
fn check(headers: &HeaderMap, method: &str, params: &Value) -> Result<(), (StatusCode, RpcError)> {
    let bad = |code: i64, message: String| (StatusCode::BAD_REQUEST, RpcError::new(code, message));
    let Some(version) = meta(params, META_VERSION).and_then(Value::as_str) else {
        return Err(bad(-32602, format!("_meta {META_VERSION} is required")));
    };
    match header(headers, VERSION_HEADER) {
        None => {
            return Err(bad(
                HEADER_MISMATCH,
                "the MCP-Protocol-Version header is required".into(),
            ))
        }
        Some(sent) if sent != version => {
            return Err(bad(
                HEADER_MISMATCH,
                format!("MCP-Protocol-Version {sent} does not match _meta {version}"),
            ))
        }
        Some(_) => {}
    }
    if version != VERSION {
        return Err((StatusCode::BAD_REQUEST, unsupported_version(version)));
    }
    if meta(params, META_CAPABILITIES).is_none() {
        return Err(bad(
            -32602,
            format!("_meta {META_CAPABILITIES} is required"),
        ));
    }
    match header(headers, METHOD_HEADER) {
        Some(sent) if sent == method => {}
        Some(sent) => {
            return Err(bad(
                HEADER_MISMATCH,
                format!("Mcp-Method {sent} does not match method {method}"),
            ))
        }
        None => {
            return Err(bad(
                HEADER_MISMATCH,
                "the Mcp-Method header is required".into(),
            ))
        }
    }
    let named = match method {
        "tools/call" | "events/poll" | "events/stream" => params.get("name"),
        "resources/read" => params.get("uri"),
        _ => None,
    }
    .and_then(Value::as_str);
    if let Some(named) = named {
        match header(headers, NAME_HEADER).map(decoded) {
            Some(Some(sent)) if sent == named => {}
            Some(_) => {
                return Err(bad(
                    HEADER_MISMATCH,
                    format!("Mcp-Name does not match {named}"),
                ))
            }
            None => {
                return Err(bad(
                    HEADER_MISMATCH,
                    "the Mcp-Name header is required".into(),
                ))
            }
        }
    }
    Ok(())
}

/// A result as this version answers it: complete, naming the server, with how long it may be
/// kept where it may be.
fn complete(mut result: Value, cache: Option<(u64, &str)>) -> Value {
    if let Some(object) = result.as_object_mut() {
        object.insert("resultType".into(), json!("complete"));
        let meta = object.entry("_meta").or_insert_with(|| json!({}));
        if let Some(meta) = meta.as_object_mut() {
            meta.insert(META_SERVER.into(), server_info());
        }
        if let Some((ttl, scope)) = cache {
            object.insert("ttlMs".into(), json!(ttl));
            object.insert("cacheScope".into(), json!(scope));
        }
    }
    result
}

/// How long a result may be kept, and by whom. What depends on the token is private; what is
/// read is stale at once, since it is what a watch tells of.
fn cache(method: &str) -> Option<(u64, &'static str)> {
    match method {
        "tools/list" => Some((LIST_TTL_MS, "private")),
        "resources/list" | "resources/templates/list" => Some((LIST_TTL_MS, "public")),
        "resources/read" => Some((0, "private")),
        _ => None,
    }
}

fn discover(query: Option<&str>, auth: &SyncSession) -> Value {
    json!({
        "supportedVersions": [VERSION],
        "capabilities": capabilities(true),
        "instructions": instructions(deidentified(query, auth))
    })
}

/// A notification on the stream that `id` opened.
fn notification(method: &str, id: &Value, mut params: Value) -> Value {
    if let Some(object) = params.as_object_mut() {
        object.insert("_meta".into(), json!({META_SUBSCRIPTION: id}));
    }
    json!({"jsonrpc": "2.0", "method": method, "params": params})
}

/// A stream's own session, in the table and listened on from the start, so a change between a
/// watch and the stream is not lost.
fn open(
    app: &AppState,
    headers: &HeaderMap,
    query: Option<&str>,
    auth: SyncSession,
) -> Result<(Arc<Session>, Arc<Listener>), RpcError> {
    let (session, changes) = new_session(app, headers, query, auth, true);
    register(app, &session, true)?;
    let listener = Arc::new(Listener::default());
    *session.events.lock().expect("mcp session") = Some(listener.clone());
    spawn_watcher(app, &session, changes);
    Ok((session, listener))
}

fn close(app: &AppState, session: &Session) {
    app.mcp
        .sessions
        .lock()
        .expect("mcp sessions")
        .remove(&session.id);
    session.end();
}

/// A watch that could not be made, as this version says why: not allowed, or not there.
fn watch_error(mut error: RpcError) -> RpcError {
    let code = error
        .data
        .as_ref()
        .and_then(|outcome| outcome.pointer("/issue/0/code"))
        .and_then(Value::as_str);
    match code {
        Some("forbidden") => error.code = FORBIDDEN,
        Some("not-found" | "deleted") => error.code = -32602,
        _ => {}
    }
    error
}

/// `subscriptions/listen`: watch the resources it names while its stream is open.
async fn listen(
    app: &AppState,
    headers: &HeaderMap,
    query: Option<&str>,
    auth: SyncSession,
    id: Value,
    params: &Value,
) -> Response {
    let fail = |error: RpcError| rpc(StatusCode::OK, id.clone(), Err(error), None);
    let asked = params.pointer("/notifications/resourceSubscriptions");
    let mut uris: Vec<String> = Vec::new();
    match asked {
        None | Some(Value::Null) => {}
        Some(Value::Array(items)) => {
            for item in items {
                let Some(uri) = item.as_str() else {
                    return fail(RpcError::invalid_params(
                        "resourceSubscriptions is a list of uris",
                    ));
                };
                if !uris.iter().any(|seen| seen == uri) {
                    uris.push(uri.to_string());
                }
            }
        }
        Some(_) => {
            return fail(RpcError::invalid_params(
                "resourceSubscriptions is a list of uris",
            ))
        }
    }
    let cap = watch_cap(app);
    if uris.len() > cap {
        return fail(exhausted("watches", cap));
    }
    let (session, listener) = match open(app, headers, query, auth) {
        Ok(opened) => opened,
        Err(error) => return fail(error),
    };
    for uri in &uris {
        if let Err(error) = subscribe(app, &session, &session.auth, &json!({"uri": uri})).await {
            close(app, &session);
            return fail(watch_error(error));
        }
    }
    // Only resource updates are told here: the lists do not change while the server runs.
    let mut honored = Map::new();
    if asked.is_some_and(|asked| !asked.is_null()) {
        honored.insert("resourceSubscriptions".into(), json!(uris));
    }
    let ack = notification(
        "notifications/subscriptions/acknowledged",
        &id,
        json!({"notifications": honored}),
    );
    respond(app, session, listener, id, Kind::Listen, vec![ack])
}

/// The one event type, as `events/list` describes it.
fn event_type() -> Value {
    json!({
        "name": EVENT_NAME,
        "description": "Fires when what a fhir:// resource uri answers changes: a read \
            (fhir://Patient/123), a search (fhir://Observation?patient=123) or everything about a \
            patient (fhir://Patient/123/$everything). The event names the uri and the basis it \
            answers with now; read the uri again for what changed.",
        "delivery": ["push", "poll"],
        "inputSchema": {
            "type": "object",
            "properties": {
                "uri": {
                    "type": "string",
                    "description": "fhir://Type/id, fhir://Type?query or fhir://Patient/id/$everything"
                }
            },
            "required": ["uri"]
        },
        "payloadSchema": {
            "type": "object",
            "properties": {
                "uri": {"type": "string"},
                "basis": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "The Type/id@versionId of each resource the uri answers with now"
                }
            },
            "required": ["uri", "basis"]
        }
    })
}

/// The uri an event subscription watches.
fn subscription_uri(params: &Value) -> Result<String, RpcError> {
    let name = params.get("name").and_then(Value::as_str).unwrap_or("");
    if name != EVENT_NAME {
        let mut error = RpcError::new(NOT_FOUND, format!("no event {name}: there is {EVENT_NAME}"));
        error.data = Some(json!({"kind": "event"}));
        return Err(error);
    }
    let uri = params
        .pointer("/arguments/uri")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::invalid_params("arguments.uri is required"))?;
    parse_uri(uri)?;
    Ok(uri.to_string())
}

/// Where an event subscription stands: a digest of the basis, so the same answer is the same
/// cursor, and a cursor is never the same for two answers.
fn cursor(basis: &[String]) -> String {
    let digest = Sha256::digest(basis.join("\n").as_bytes());
    digest[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn occurrence(uri: &str, basis: &[String]) -> Value {
    let cursor = cursor(basis);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or_default();
    json!({
        // The basis is versioned, so an answer never comes back: its digest names this change.
        "eventId": cursor,
        "name": EVENT_NAME,
        "timestamp": refhir_types::rfc3339(now),
        "data": {"uri": uri, "basis": basis},
        "cursor": cursor
    })
}

/// `events/poll`: the uri is read now. A cursor that differs from what it answers is told as one
/// event.
async fn poll(
    app: &AppState,
    headers: &HeaderMap,
    query: Option<&str>,
    auth: SyncSession,
    params: &Value,
) -> Result<Value, RpcError> {
    let uri = subscription_uri(params)?;
    let (path, args) = parse_uri(&uri)?;
    let seen = params.get("cursor").and_then(Value::as_str);
    let (session, _) = new_session(app, headers, query, auth, true);
    // Polling is watching: the token must be one that may subscribe.
    let prepared = prepare(app, &session, &session.auth, &path, args, true).map_err(|outcome| {
        let mut error = RpcError::new(FORBIDDEN, format!("{uri} may not be watched"));
        error.data = Some(outcome);
        error
    })?;
    let basis = match run_prepared(app, &path, prepared, refhir_fhir::new_pseudonym_key()).await {
        Ok(result) => refhir_fhir::basis_tokens(&result.value),
        Err(outcome) => {
            let gone = outcome
                .pointer("/issue/0/code")
                .and_then(Value::as_str)
                .is_some_and(|code| matches!(code, "not-found" | "deleted"));
            // It was there when the client last looked: that it is gone is the change.
            if gone && seen.is_some() {
                Vec::new()
            } else {
                let mut error = if gone {
                    RpcError::invalid_params(format!("{uri} was not found"))
                } else {
                    RpcError::new(-32603, format!("{uri} could not be read"))
                };
                error.data = Some(outcome);
                return Err(error);
            }
        }
    };
    let now = cursor(&basis);
    let events = match seen {
        Some(seen) if seen != now => vec![occurrence(&uri, &basis)],
        _ => Vec::new(),
    };
    Ok(json!({
        "events": events,
        "cursor": now,
        "truncated": false,
        "hasMore": false,
        "nextPollMs": POLL_INTERVAL_MS
    }))
}

/// `events/stream`: one watched uri, told as events while the stream is open.
async fn stream_events(
    app: &AppState,
    headers: &HeaderMap,
    query: Option<&str>,
    auth: SyncSession,
    id: Value,
    params: &Value,
) -> Response {
    let fail = |error: RpcError| rpc(StatusCode::OK, id.clone(), Err(error), None);
    let uri = match subscription_uri(params) {
        Ok(uri) => uri,
        Err(error) => return fail(error),
    };
    let heartbeat = params
        .get("heartbeatMs")
        .and_then(Value::as_u64)
        .map_or(HEARTBEAT_DEFAULT, Duration::from_millis)
        .clamp(HEARTBEAT_MIN, HEARTBEAT_MAX);
    let (session, listener) = match open(app, headers, query, auth) {
        Ok(opened) => opened,
        Err(error) => return fail(error),
    };
    if let Err(error) = subscribe(app, &session, &session.auth, &json!({"uri": uri})).await {
        close(app, &session);
        return fail(watch_error(error));
    }
    let basis = watched_basis(&session, &uri).unwrap_or_default();
    let now = cursor(&basis);
    let mut first = vec![notification(
        "notifications/events/active",
        &id,
        json!({
            "cursor": now,
            "truncated": false,
            "heartbeatMs": heartbeat.as_millis() as u64
        }),
    )];
    // It changed while the client was away.
    if params
        .get("cursor")
        .and_then(Value::as_str)
        .is_some_and(|seen| seen != now)
    {
        first.push(notification(
            "notifications/events/event",
            &id,
            occurrence(&uri, &basis),
        ));
    }
    respond(
        app,
        session,
        listener,
        id,
        Kind::Events { heartbeat },
        first,
    )
}

/// The basis a watched uri answered with last, while it is watched.
fn watched_basis(session: &Session, uri: &str) -> Option<Vec<String>> {
    session
        .watches
        .lock()
        .expect("mcp session")
        .values()
        .find(|watch| watch.uri == uri)
        .map(|watch| watch.basis.clone())
}

enum Kind {
    Listen,
    Events { heartbeat: Duration },
}

/// An open stream: what it has yet to send, and what it is told of changes by.
struct Open {
    _hold: Listening,
    listener: Arc<Listener>,
    session: Arc<Session>,
    id: Value,
    kind: Kind,
    queue: VecDeque<Value>,
    done: bool,
    stop: crate::http::Stop,
}

impl Open {
    /// What a changed uri is told as.
    fn told(&mut self, uri: &str) {
        let id = self.id.clone();
        match self.kind {
            Kind::Listen => self.queue.push_back(notification(
                "notifications/resources/updated",
                &id,
                json!({"uri": uri}),
            )),
            Kind::Events { .. } => match watched_basis(&self.session, uri) {
                Some(basis) => self.queue.push_back(notification(
                    "notifications/events/event",
                    &id,
                    occurrence(uri, &basis),
                )),
                // It can no longer be read: that is the last change, and the subscription ends.
                None => {
                    self.queue.push_back(notification(
                        "notifications/events/event",
                        &id,
                        occurrence(uri, &[]),
                    ));
                    self.queue.push_back(notification(
                        "notifications/events/terminated",
                        &id,
                        json!({"error": {
                            "code": NOT_FOUND,
                            "message": "NotFound",
                            "data": {"kind": "subscription", "reason": format!("{uri} can no longer be read")}
                        }}),
                    ));
                    self.listener.end();
                }
            },
        }
    }

    /// What the server says as it ends the stream.
    fn closing(&mut self) {
        let id = self.id.clone();
        if matches!(self.kind, Kind::Events { .. }) && self.listener.revoked.load(Ordering::SeqCst)
        {
            self.queue.push_back(notification(
                "notifications/events/terminated",
                &id,
                json!({"error": {
                    "code": FORBIDDEN,
                    "message": "Forbidden",
                    "data": {"reason": "the token is no longer valid"}
                }}),
            ));
        }
        self.queue.push_back(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {"resultType": "complete", "_meta": {META_SUBSCRIPTION: id}}
        }));
    }

    fn heartbeat(&mut self) {
        let id = self.id.clone();
        let uri = self
            .session
            .watches
            .lock()
            .expect("mcp session")
            .values()
            .next()
            .map(|watch| watch.uri.clone());
        let basis = uri
            .and_then(|uri| watched_basis(&self.session, &uri))
            .unwrap_or_default();
        self.queue.push_back(notification(
            "notifications/events/heartbeat",
            &id,
            json!({"cursor": cursor(&basis)}),
        ));
    }
}

enum Woke {
    Told,
    Quiet,
    Stopped,
}

/// The stream a listen or an event subscription answers with. It ends when the client goes, when
/// the server stops, or when the session ends.
fn respond(
    app: &AppState,
    session: Arc<Session>,
    listener: Arc<Listener>,
    id: Value,
    kind: Kind,
    first: Vec<Value>,
) -> Response {
    let state = Open {
        _hold: Listening(listener.clone(), Some((app.mcp.clone(), session.clone()))),
        listener,
        session,
        id,
        kind,
        queue: first.into(),
        done: false,
        stop: app.stop.clone(),
    };
    let stream = futures_util::stream::unfold(state, |mut state| async move {
        loop {
            if let Some(message) = state.queue.pop_front() {
                let event = Event::default().event("message").data(message.to_string());
                return Some((Ok::<_, Infallible>(event), state));
            }
            if state.done {
                return None;
            }
            if state.listener.gone.load(Ordering::SeqCst) {
                state.done = true;
                state.closing();
                continue;
            }
            let next = state
                .listener
                .pending
                .lock()
                .expect("mcp listener")
                .pop_first();
            if let Some(uri) = next {
                state.told(&uri);
                continue;
            }
            let quiet = match state.kind {
                Kind::Events { heartbeat } => heartbeat,
                // A listen stream is kept alive by SSE comments alone.
                Kind::Listen => Duration::from_secs(24 * 60 * 60),
            };
            let woke = tokio::select! {
                _ = state.listener.wake.notified() => Woke::Told,
                _ = tokio::time::sleep(quiet) => Woke::Quiet,
                _ = state.stop.stopped() => Woke::Stopped,
            };
            match woke {
                Woke::Told => {}
                Woke::Quiet => {
                    if matches!(state.kind, Kind::Events { .. }) {
                        state.heartbeat();
                    }
                }
                Woke::Stopped => state.listener.end(),
            }
        }
    });
    let mut response = Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response();
    response
        .headers_mut()
        .insert("x-accel-buffering", HeaderValue::from_static("no"));
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_header_value_may_be_sent_as_base64() {
        assert_eq!(decoded("fhir_read").as_deref(), Some("fhir_read"));
        assert_eq!(
            decoded("=?base64?SGVsbG8sIOS4lueVjA==?=").as_deref(),
            Some("Hello, 世界")
        );
        assert_eq!(decoded("=?base64?not base64?="), None);
    }

    #[test]
    fn a_cursor_is_the_same_for_the_same_basis_only() {
        let one = vec!["Observation/o1@1".to_string()];
        let two = vec!["Observation/o1@2".to_string()];
        assert_eq!(cursor(&one), cursor(&one.clone()));
        assert_ne!(cursor(&one), cursor(&two));
        assert_ne!(cursor(&[]), cursor(&one));
    }
}
