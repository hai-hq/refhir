//! What a process needs to run next to others: `/healthz`, the commit-timestamp headers,
//! and forwarding from a replica to the primary.
//!
//! A replica cannot write, but a client should not have to know that. When a request would
//! write (the commit fails with `CommitError::ReadOnly`) or needs data the replica has not
//! caught up to (`X-Refhir-Min-Ts`), the replica sends the same request to the primary and
//! returns its answer, so the load balancer only has to spread traffic.

use std::cell::Cell;
use std::collections::HashMap;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, Method, Request, StatusCode, Uri};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use futures_util::StreamExt as _;
use refhir_types::Timestamp;
use serde_json::{json, Value};

use crate::http::AppState;

/// Response header: the timestamp of the commit (for a write) or of the snapshot (for a read).
/// A client sends the largest value it has seen back as `MIN_TS`.
pub const COMMIT_TS: &str = "x-refhir-commit-ts";
/// Request header: do not answer from a snapshot older than this timestamp.
pub const MIN_TS: &str = "x-refhir-min-ts";
/// Marks a response that says "this process cannot do that, the primary can".
pub const READ_ONLY: &str = "x-refhir-read-only";
/// Response header: which kind of process answered. A forwarded answer says `primary`.
pub const ROLE: &str = "x-refhir-role";
/// Set on a request a replica forwarded, so a misconfigured pair cannot bounce it forever.
pub const FORWARDED: &str = "x-refhir-forwarded";
/// Set on what a replica forwards when it serves a tenant: the tenant's name. A primary of another
/// tenant (or of no tenant) refuses it.
pub const TENANT: &str = "x-refhir-tenant";

tokio::task_local! {
    /// The highest timestamp an operation reported while serving this request.
    static REPORTED_TS: Cell<u64>;
}

/// Called by `execute` with the timestamp an operation ran at or committed at.
pub(crate) fn report_ts(ts: Timestamp) {
    let _ = REPORTED_TS.try_with(|cell| cell.set(cell.get().max(ts.as_u64())));
}

fn header_name(name: &'static str) -> HeaderName {
    HeaderName::from_static(name)
}

/// The response for a write this process cannot perform.
pub(crate) fn read_only_response(diagnostics: &str) -> Response {
    let mut response = (
        StatusCode::SERVICE_UNAVAILABLE,
        [(header::CONTENT_TYPE, "application/fhir+json")],
        json!({
            "resourceType": "OperationOutcome",
            "issue": [{
                "severity": "error",
                "code": "transient",
                "diagnostics": diagnostics
            }]
        })
        .to_string(),
    )
        .into_response();
    response
        .headers_mut()
        .insert(header_name(READ_ONLY), HeaderValue::from_static("1"));
    response
}

/// A replica that has not reached the timestamp a caller asked for and cannot ask the primary.
fn not_caught_up_response(min: u64) -> Response {
    let mut response = (
        StatusCode::SERVICE_UNAVAILABLE,
        [(header::CONTENT_TYPE, "application/fhir+json")],
        json!({
            "resourceType": "OperationOutcome",
            "issue": [{
                "severity": "error",
                "code": "transient",
                "diagnostics": format!(
                    "this replica has not reached timestamp {min} yet (X-Refhir-Min-Ts) and has \
                     no --primary-url to ask; retry shortly"
                )
            }]
        })
        .to_string(),
    )
        .into_response();
    response
        .headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
    response
}

pub(crate) const READ_ONLY_MESSAGE: &str =
    "this server is a read-only replica; send writes to the primary";

/// Refuses a request that a replica of another tenant sent. What a replica forwards carries the
/// tenant it serves (and says it was forwarded); a process that serves a different tenant, or none,
/// must not act on it, or a replica pointed at the wrong primary would write into a tenant that is
/// not its own. A client that calls this process directly sends neither header and is not checked.
pub(crate) fn tenant_mismatch(app: &AppState, headers: &HeaderMap) -> Option<Response> {
    let theirs = headers.get(TENANT).and_then(|value| value.to_str().ok());
    if theirs.is_none() && !headers.contains_key(FORWARDED) {
        return None;
    }
    let ours = app.config.tenant.as_deref();
    if theirs == ours {
        return None;
    }
    let name = |tenant: Option<&str>| match tenant {
        Some(tenant) => format!("tenant `{tenant}`"),
        None => "no tenant".to_string(),
    };
    Some(
        (
            StatusCode::MISDIRECTED_REQUEST,
            [(header::CONTENT_TYPE, "application/fhir+json")],
            json!({
                "resourceType": "OperationOutcome",
                "issue": [{
                    "severity": "error",
                    "code": "invalid",
                    "diagnostics": format!(
                        "this server serves {}, and the request comes from a replica of {}: \
                         check that --primary-url points at a primary of the same tenant",
                        name(ours),
                        name(theirs)
                    )
                }]
            })
            .to_string(),
        )
            .into_response(),
    )
}

/// Why this process should get no traffic although it is up, from what it already knows
/// (nothing is queried). Shared by `/healthz` and `/readyz` so they agree: a replica that has not
/// refreshed within `max_staleness`, or a writer that cannot record its published watermark.
pub(crate) fn not_following(app: &AppState) -> Option<&'static str> {
    if app.db.is_read_only() {
        let stale = app
            .db
            .refreshed_ago()
            .is_none_or(|age| age > app.config.max_staleness);
        stale.then_some("replica has stopped following the primary")
    } else {
        app.db
            .watermark_failing()
            .then_some("cannot record the published watermark")
    }
}

/// `/healthz`. A primary is healthy while it runs. A replica is healthy while it keeps
/// refreshing; one that has not refreshed within `max_staleness` is out of rotation.
pub(crate) async fn healthz(
    State(app): State<AppState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let verbose = query.contains_key("verbose");
    let replica = app.db.is_read_only();
    let problem = not_following(&app);
    let healthy = problem.is_none();
    let mut body = json!({
        "role": if replica { "replica" } else { "primary" },
        "latest_ts": app.db.latest_ts().to_string(),
    });
    if let Some(tenant) = &app.config.tenant {
        body["tenant"] = json!(tenant);
    }
    if replica {
        body["refreshed_ms_ago"] = match app.db.refreshed_ago() {
            Some(age) => json!(age.as_millis() as u64),
            None => Value::Null,
        };
        // How far behind the writer's watermark, in timestamps, as of the last refresh. From
        // memory: this endpoint is open, so it must not cost a database query per call.
        if let Ok(Some(lag)) = app.db.published_lag() {
            body["lag_ts"] = json!(lag);
        }
    } else if let Some(detail) = problem {
        // It is committing but cannot tell the readers, who fall behind without knowing it.
        body["detail"] = json!(detail);
    }
    body["status"] = json!(if healthy { "ok" } else { "unhealthy" });
    if verbose {
        let stats = app.db.stats();
        body["commits"] = json!(stats.commits);
        body["occ_conflicts"] = json!(stats.occ_conflicts);
        body["refreshes"] = json!(stats.refreshes);
        body["log_reads"] = json!(stats.log_reads);
        body["time_ns"] = json!({
            "validate": stats.validate_ns,
            "enter_wait": stats.enter_wait_ns,
            "check": stats.check_ns,
            "precheck": stats.precheck_ns,
            "persist": stats.persist_ns,
            "publish_wait": stats.publish_wait_ns,
            "watermark": stats.watermark_ns,
        });
        body["cache"] = json!({
            "hits": stats.cache_hits,
            "misses": stats.cache_misses,
        });
        body["group_commit"] = json!({
            "writes": stats.group_writes,
            "commits": stats.group_commits,
        });
        if let Some(limit) = app.db.commit_limit() {
            body["commit_limit"] = json!({
                "max": limit.max(),
                "in_progress": limit.in_progress(),
                "refused": limit.refused(),
            });
        }
        if let Some(delivery) = app.delivery_health.report() {
            body["subscriptions"] = delivery;
        }
        if let Some(pool) = stats.pool {
            body["pool"] = json!({
                "max": pool.max,
                "open": pool.open,
                "in_use": pool.in_use,
                "peak_in_use": pool.peak_in_use,
                "acquires": pool.acquires,
                "waits": pool.waits,
                "wait_ns": pool.wait_ns,
            });
        }
        if let Some(stream) = app.db.commit_stream_status() {
            body["commit_stream"] = stream;
        }
        if let Some(search) = &app.search {
            body["search"] = search.report(app.db.latest_ts());
        }
    }
    let status = if healthy {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        body.to_string(),
    )
        .into_response()
}

/// What a process serves while it starts, waits to become the primary, or waits for a replica's
/// schema and catalog to appear: `/healthz` and `/readyz` say 503 (`starting`), `/livez` says
/// 200 because the process is up, and nothing else is available.
pub fn bootstrap_router(role: &'static str, detail: &'static str) -> Router {
    let answer = move || async move {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            [
                (header::CONTENT_TYPE, "application/json"),
                (header::RETRY_AFTER, "2"),
            ],
            json!({"status": "starting", "role": role, "detail": detail}).to_string(),
        )
    };
    Router::new()
        .route("/healthz", get(answer))
        .route("/livez", get(crate::health::livez))
        .route(
            "/readyz",
            get(move || async move { crate::health::not_ready("starting", detail) }),
        )
        .fallback(answer)
}

/// A running bootstrap server. Stop it right before the real server takes over the port.
pub struct Bootstrap {
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<()>,
}

impl Bootstrap {
    pub async fn stop(mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if tokio::time::timeout(Duration::from_secs(3), &mut self.task)
            .await
            .is_err()
        {
            self.task.abort();
        }
    }
}

/// Serves `bootstrap_router` on `listener`, a clone of the socket the real server will use.
/// The kernel keeps the socket's backlog while this stops and the real server starts, so no
/// connection is refused in between.
pub fn serve_bootstrap(
    listener: std::net::TcpListener,
    role: &'static str,
    detail: &'static str,
) -> std::io::Result<Bootstrap> {
    listener.set_nonblocking(true)?;
    let listener = tokio::net::TcpListener::from_std(listener)?;
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let router = bootstrap_router(role, detail);
    let task = tokio::spawn(async move {
        let served = axum::serve(listener, router).with_graceful_shutdown(async move {
            let _ = stopped.await;
        });
        if let Err(err) = served.await {
            tracing::warn!("bootstrap server stopped: {err}");
        }
    });
    Ok(Bootstrap {
        stop: Some(stop),
        task,
    })
}

/// Innermost layer. Reports the commit timestamp, makes a replica wait for `X-Refhir-Min-Ts`,
/// and sends what a replica cannot do to the primary.
pub(crate) async fn cluster_layer(
    State(app): State<AppState>,
    request: Request<Body>,
    next: Next,
) -> Response {
    let path = request.uri().path();
    // A socket or an MCP session is answered here, as a long-lived connection is.
    if path == "/healthz" || path == "/sync" || path == "/mcp" {
        return next.run(request).await;
    }
    if let Some(refusal) = tenant_mismatch(&app, request.headers()) {
        return refusal;
    }
    let replica = app.db.is_read_only();
    let role = if replica { "replica" } else { "primary" };
    let min_ts = request
        .headers()
        .get(header_name(MIN_TS))
        .and_then(|value| value.to_str().ok())
        .and_then(|text| text.trim().parse::<u64>().ok());

    if !replica {
        return finish(
            REPORTED_TS
                .scope(Cell::new(0), run_reporting(request, next))
                .await,
            role,
        );
    }

    // Replica: buffer the request so it can be replayed on the primary. It holds as much as the
    // primary takes (the one `max_request_bytes`), and refuses more as the primary would.
    let (parts, body) = request.into_parts();
    let bytes =
        match crate::http::read_body(&parts.headers, body, app.config.max_request_bytes).await {
            Ok(bytes) => bytes,
            Err(response) => return finish((response, 0), role),
        };
    let (method, uri, headers) = (
        parts.method.clone(),
        parts.uri.clone(),
        parts.headers.clone(),
    );
    let forwardable = app.config.primary_url.is_some() && !headers.contains_key(FORWARDED);
    // Running a write here only to learn the commit is refused would validate it twice.
    if forwardable && is_resource_write(&app, &method, uri.path()) {
        return forward(&app, method, uri, headers, bytes).await;
    }

    if let Some(min) = min_ts {
        let reached = Timestamp::from_u64(min)
            .map(|min| app.db.latest_ts() >= min)
            .unwrap_or(true);
        if !reached {
            let db = app.db.clone();
            let wait = app.config.min_ts_wait;
            let caught_up = tokio::task::spawn_blocking(move || {
                Timestamp::from_u64(min)
                    .map(|min| db.wait_for_ts(min, wait))
                    .unwrap_or(true)
            })
            .await
            .unwrap_or(false);
            if !caught_up && forwardable {
                tracing::debug!(min_ts = min, "replica behind, forwarding to the primary");
                return forward(&app, method, uri, headers, bytes).await;
            }
            if !caught_up {
                // Nowhere to send it, and an older answer is exactly what the caller asked not
                // to get: say so, and let it retry.
                return not_caught_up_response(min);
            }
        }
    }

    let local = Request::from_parts(parts, Body::from(bytes.clone()));
    let response = finish(
        REPORTED_TS
            .scope(Cell::new(0), run_reporting(local, next))
            .await,
        role,
    );
    if response.headers().contains_key(READ_ONLY) && forwardable {
        return forward(&app, method, uri, headers, bytes).await;
    }
    response
}

/// A request that can only write a FHIR resource: PUT, PATCH or DELETE of `/{Type}` or
/// `/{Type}/{id}`, or POST of `/{Type}` (a create). Searches by POST, operations, batches and
/// the auth endpoints are not, and a replica may answer those itself.
fn is_resource_write(app: &AppState, method: &Method, path: &str) -> bool {
    let parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
    let shape = match *method {
        Method::PUT | Method::PATCH | Method::DELETE => matches!(parts.len(), 1 | 2),
        Method::POST => parts.len() == 1,
        _ => false,
    };
    shape
        && app
            .catalog
            .read()
            .is_ok_and(|catalog| catalog.get(parts[0]).is_ok())
}

/// Runs the inner service and attaches the timestamp it reported, if any.
async fn run_reporting(request: Request<Body>, next: Next) -> (Response, u64) {
    let response = next.run(request).await;
    let reported = REPORTED_TS.try_with(|cell| cell.get()).unwrap_or(0);
    (response, reported)
}

fn finish((mut response, reported): (Response, u64), role: &'static str) -> Response {
    response
        .headers_mut()
        .insert(header_name(ROLE), HeaderValue::from_static(role));
    if reported > 0 && !response.headers().contains_key(COMMIT_TS) {
        if let Ok(value) = HeaderValue::from_str(&reported.to_string()) {
            response.headers_mut().insert(header_name(COMMIT_TS), value);
        }
    }
    response
}

fn is_hop_by_hop(name: &str) -> bool {
    matches!(
        name,
        "host"
            | "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
            | "content-length"
    )
}

fn forward_agent() -> &'static ureq::Agent {
    static AGENT: std::sync::OnceLock<ureq::Agent> = std::sync::OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::AgentBuilder::new()
            // A redirect is the primary's answer, not something to chase for the client.
            .redirects(0)
            .timeout(Duration::from_secs(120))
            .build()
    })
}

/// The `If-None-Match` to send to the primary, if every condition the request puts on its write can
/// be sent there. [`forward`] leaves out a header that is not ASCII, and of one sent twice only the
/// last goes on. A condition lost that way would let the primary make the write unchecked, so the
/// request is refused here instead. A read has no write to protect, and goes on without its tags.
fn conditions(
    method: &Method,
    headers: &HeaderMap,
) -> Result<Option<String>, refhir_fhir::RunError> {
    crate::http::assumptions_are_ascii(headers)?;
    if matches!(*method, Method::GET | Method::HEAD) {
        return Ok(crate::http::none_match(headers).unwrap_or(None));
    }
    crate::http::if_match(headers)?;
    if *method == Method::POST {
        crate::http::if_none_exist(headers)?;
    }
    crate::http::none_match(headers)
}

/// Replays a request on the primary and returns what it says.
pub(crate) async fn forward(
    app: &AppState,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(base) = app.config.primary_url.clone() else {
        return read_only_response(READ_ONLY_MESSAGE);
    };
    let none_match = match conditions(&method, &headers) {
        Ok(tags) => tags,
        Err(err) => return crate::http::error_response(err),
    };
    let target = format!(
        "{}{}",
        base.trim_end_matches('/'),
        uri.path_and_query()
            .map(|value| value.as_str())
            .unwrap_or("/")
    );
    // The primary records the request under the id this process gave it, so that the two
    // processes' logs for one request can be put together.
    let scope = crate::governance::current();
    let request_id = scope.as_ref().map(|scope| scope.request_id.clone());
    let tenant = app.config.tenant.clone();
    let gateway_tokens = app.config.gateway_tokens.clone();
    let outcome = tokio::task::spawn_blocking(move || {
        let mut request = forward_agent().request(method.as_str(), &target);
        for (name, value) in &headers {
            let name = name.as_str();
            if is_hop_by_hop(name)
                || name == MIN_TS
                || name == FORWARDED
                || name == TENANT
                || name == header::IF_NONE_MATCH
            {
                continue;
            }
            if let Ok(value) = value.to_str() {
                request = request.set(name, value);
            }
        }
        request = request.set(FORWARDED, "1");
        if let Some(tags) = &none_match {
            request = request.set(header::IF_NONE_MATCH.as_str(), tags);
        }
        if let Some(tenant) = &tenant {
            request = request.set(TENANT, tenant);
        }
        // The caller's own was taken off when it was checked.
        if let Some(tokens) = &gateway_tokens {
            request = request.set(crate::GATEWAY_HEADER, tokens.own_text());
        }
        if let Some(id) = &request_id {
            request = request.set("x-request-id", id);
        }
        let result = if body.is_empty() && matches!(method, Method::GET | Method::HEAD) {
            request.call()
        } else {
            request.send_bytes(&body)
        };
        // A 4xx or 5xx from the primary is still its answer.
        let response = match result {
            Ok(response) | Err(ureq::Error::Status(_, response)) => response,
            Err(err) => return Err(err.to_string()),
        };
        let status = response.status();
        let mut headers = HeaderMap::new();
        for name in response.headers_names() {
            if is_hop_by_hop(&name.to_ascii_lowercase()) {
                continue;
            }
            let Ok(header) = HeaderName::from_bytes(name.as_bytes()) else {
                continue;
            };
            for value in response.all(&name) {
                if let Ok(value) = HeaderValue::from_str(value) {
                    headers.append(header.clone(), value);
                }
            }
        }
        let (first, rest) = read_head(response.into_reader())
            .map_err(|err| format!("reading the primary's response: {err}"))?;
        Ok((status, headers, first, rest))
    })
    .await;
    let (status, headers, first, rest) = match outcome {
        Ok(Ok(answer)) => answer,
        Ok(Err(message)) => return bad_gateway(&message),
        Err(_) => return bad_gateway("forwarding task stopped"),
    };
    // The primary has it now, and counts and audits what it does.
    if let Some(scope) = &scope {
        scope.mark_forwarded();
    }
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
    let body = match rest {
        None => Body::from(first),
        // A large answer, such as an export file, is sent on as it is read.
        Some(rest) => Body::from_stream(
            futures_util::stream::once(std::future::ready(Ok(Bytes::from(first))))
                .chain(crate::jobs::read_stream(rest)),
        ),
    };
    let mut out = Response::new(body);
    *out.status_mut() = status;
    *out.headers_mut() = headers;
    out
}

/// The most of a forwarded answer read before it is sent on.
const FORWARD_HEAD: usize = 256 * 1024;

type Reader = Box<dyn std::io::Read + Send>;

/// Up to [`FORWARD_HEAD`] bytes of `reader`, and the reader when there is more.
fn read_head(reader: Reader) -> std::io::Result<(Vec<u8>, Option<Reader>)> {
    use std::io::Read as _;
    let mut head = Vec::new();
    let mut limited = reader.take(FORWARD_HEAD as u64);
    limited.read_to_end(&mut head)?;
    let mut reader = limited.into_inner();
    if head.len() < FORWARD_HEAD {
        return Ok((head, None));
    }
    let mut probe = [0_u8; 1];
    loop {
        match reader.read(&mut probe) {
            Ok(0) => return Ok((head, None)),
            Ok(_) => {
                head.push(probe[0]);
                return Ok((head, Some(reader)));
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
}

/// `http://host:port` becomes `ws://host:port/sync`.
pub(crate) fn sync_url(base: &str) -> String {
    let base = base.trim_end_matches('/');
    let socket = if let Some(rest) = base.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = base.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        base.to_string()
    };
    format!("{socket}/sync")
}

fn bad_gateway(message: &str) -> Response {
    tracing::warn!("could not reach the primary: {message}");
    (
        StatusCode::BAD_GATEWAY,
        [(header::CONTENT_TYPE, "application/fhir+json")],
        json!({
            "resourceType": "OperationOutcome",
            "issue": [{
                "severity": "error",
                "code": "transient",
                "diagnostics": format!("could not reach the primary: {message}")
            }]
        })
        .to_string(),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_forwarded_answer_is_read_whole_only_when_it_is_short() {
        let short = vec![7_u8; 1000];
        let (head, rest) = read_head(Box::new(std::io::Cursor::new(short.clone()))).unwrap();
        assert_eq!(head, short);
        assert!(rest.is_none());

        let exact = vec![1_u8; FORWARD_HEAD];
        let (head, rest) = read_head(Box::new(std::io::Cursor::new(exact.clone()))).unwrap();
        assert_eq!(head, exact);
        assert!(rest.is_none());

        let long: Vec<u8> = (0..FORWARD_HEAD * 3).map(|index| index as u8).collect();
        let (mut head, rest) = read_head(Box::new(std::io::Cursor::new(long.clone()))).unwrap();
        assert!(head.len() <= FORWARD_HEAD + 1);
        let mut rest = rest.expect("the rest is streamed");
        std::io::Read::read_to_end(&mut rest, &mut head).unwrap();
        assert_eq!(head, long);
    }
}
