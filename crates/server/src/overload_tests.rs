use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use axum::routing::{get, post};
use axum::Router;
use http_body_util::BodyExt;
use refhir_database::Database;
use refhir_fhir::Catalog;
use refhir_sqlite::SqlitePersistence;
use serde_json::Value;
use tokio::sync::{oneshot, Semaphore};
use tower::ServiceExt;

use crate::{app_with, RequestLimit, ServerConfig};

/// How long a test waits for a state it expects before it fails.
const PATIENCE: Duration = Duration::from_secs(10);

struct Reply {
    status: StatusCode,
    retry_after: Option<String>,
    body: Value,
}

async fn send(app: &Router, uri: &str) -> Reply {
    send_as(app, Method::GET, uri).await
}

async fn send_as(app: &Router, method: Method, uri: &str) -> Reply {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let retry_after = response
        .headers()
        .get(header::RETRY_AFTER)
        .map(|value| value.to_str().unwrap().to_string());
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    Reply {
        status,
        retry_after,
        body: serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    }
}

async fn until(what: &str, mut done: impl FnMut() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(started.elapsed() < PATIENCE, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn assert_shed(reply: &Reply) {
    assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(reply.retry_after.as_deref(), Some("1"));
    assert_eq!(reply.body["resourceType"], "OperationOutcome");
    assert_eq!(reply.body["issue"][0]["code"], "transient");
    assert_eq!(
        reply.body["issue"][0]["diagnostics"],
        crate::overload::OVERLOADED
    );
}

/// Handlers held at `gate` until the test opens it, which count how many run at once.
struct Gated {
    router: Router,
    gate: Arc<Semaphore>,
    running: Arc<AtomicUsize>,
    peak: Arc<AtomicUsize>,
}

fn gated(limit: &RequestLimit) -> Gated {
    let gate = Arc::new(Semaphore::new(0));
    let running = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let slow = {
        let (gate, running, peak) = (gate.clone(), running.clone(), peak.clone());
        move || {
            let (gate, running, peak) = (gate.clone(), running.clone(), peak.clone());
            async move {
                let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now, Ordering::SeqCst);
                let _ = gate.acquire().await.unwrap();
                running.fetch_sub(1, Ordering::SeqCst);
                "done"
            }
        }
    };
    let fast = || async { "done" };
    let router = Router::new()
        .route("/slow", get(slow.clone()).post(slow))
        .route("/fast", get(fast).post(fast))
        .route("/Patient/_search", post(fast))
        .route("/healthz", get(|| async { "ok" }))
        .layer(axum::middleware::from_fn_with_state(
            limit.clone(),
            crate::overload::limit,
        ));
    Gated {
        router,
        gate,
        running,
        peak,
    }
}

#[tokio::test]
async fn requests_above_the_limit_get_503_with_retry_after() {
    let limit = RequestLimit::new(4);
    let app = gated(&limit);
    let held: Vec<_> = (0..4)
        .map(|_| {
            let router = app.router.clone();
            tokio::spawn(async move { send_as(&router, Method::POST, "/slow").await.status })
        })
        .collect();
    until("four requests in flight", || limit.in_flight() == 4).await;

    for _ in 0..3 {
        assert_shed(&send(&app.router, "/fast").await);
    }
    assert_eq!(limit.refused(), 3);
    let probe = send(&app.router, "/healthz").await;
    assert_eq!(
        probe.status,
        StatusCode::OK,
        "the probes are outside the limit"
    );

    app.gate.add_permits(4);
    for request in held {
        assert_eq!(request.await.unwrap(), StatusCode::OK);
    }
    assert_eq!(limit.in_flight(), 0);
    assert_eq!(send(&app.router, "/fast").await.status, StatusCode::OK);
}

#[tokio::test]
async fn a_burst_runs_no_more_handlers_than_the_limit() {
    const LIMIT: usize = 8;
    const BURST: usize = 200;
    let limit = RequestLimit::new(LIMIT);
    let app = gated(&limit);
    let requests: Vec<_> = (0..BURST)
        .map(|_| {
            let router = app.router.clone();
            tokio::spawn(async move { send_as(&router, Method::POST, "/slow").await })
        })
        .collect();
    until("every request above the limit to be refused", || {
        limit.refused() == (BURST - LIMIT) as u64
    })
    .await;
    until("the admitted requests to run", || {
        app.running.load(Ordering::SeqCst) == LIMIT
    })
    .await;
    assert_eq!(limit.in_flight(), LIMIT);

    app.gate.add_permits(BURST);
    let mut answered = 0;
    let mut shed = 0;
    for request in requests {
        let reply = request.await.unwrap();
        match reply.status {
            StatusCode::OK => answered += 1,
            _ => {
                assert_shed(&reply);
                shed += 1;
            }
        }
    }
    assert_eq!((answered, shed), (LIMIT, BURST - LIMIT));
    assert_eq!(app.peak.load(Ordering::SeqCst), LIMIT);
    assert_eq!(limit.in_flight(), 0);
}

#[tokio::test]
async fn reads_leave_a_quarter_of_the_places_to_writes() {
    let limit = RequestLimit::new(8);
    assert_eq!(limit.reserved_for_writes(), 2);
    let app = gated(&limit);
    let hold = |method: Method| {
        let router = app.router.clone();
        tokio::spawn(async move { send_as(&router, method, "/slow").await.status })
    };
    let mut held: Vec<_> = (0..6).map(|_| hold(Method::GET)).collect();
    until("six reads in flight", || limit.in_flight() == 6).await;
    assert_shed(&send(&app.router, "/fast").await);
    assert_shed(&send_as(&app.router, Method::POST, "/Patient/_search").await);

    held.extend((0..2).map(|_| hold(Method::POST)));
    until("two writes in flight as well", || limit.in_flight() == 8).await;
    assert_shed(&send_as(&app.router, Method::POST, "/fast").await);
    assert_eq!(limit.refused(), 3);

    app.gate.add_permits(8);
    for request in held {
        assert_eq!(request.await.unwrap(), StatusCode::OK);
    }
    assert_eq!(limit.in_flight(), 0);
    assert_eq!(send(&app.router, "/fast").await.status, StatusCode::OK);
}

#[tokio::test]
async fn a_small_limit_keeps_no_place_for_writes() {
    for max in 1..4 {
        assert_eq!(RequestLimit::new(max).reserved_for_writes(), 0);
    }
    assert_eq!(RequestLimit::new(64).reserved_for_writes(), 16);
}

#[tokio::test]
async fn a_dropped_request_gives_back_its_place() {
    let limit = RequestLimit::new(1);
    let app = gated(&limit);
    let request = {
        let router = app.router.clone();
        tokio::spawn(async move { send(&router, "/slow").await })
    };
    until("the request to be in flight", || {
        app.running.load(Ordering::SeqCst) == 1
    })
    .await;
    assert_shed(&send(&app.router, "/fast").await);

    // What hyper does to the request of a connection that the client closed.
    request.abort();
    until("the place to be given back", || limit.in_flight() == 0).await;
    assert_eq!(send(&app.router, "/fast").await.status, StatusCode::OK);
}

#[tokio::test]
async fn a_request_that_releases_its_place_does_not_count() {
    let limit = RequestLimit::new(1);
    let (released_tx, released_rx) = oneshot::channel();
    let released_tx = Arc::new(std::sync::Mutex::new(Some(released_tx)));
    let gate = Arc::new(Semaphore::new(0));
    let waiting = {
        let gate = gate.clone();
        move || {
            let (gate, released_tx) = (gate.clone(), released_tx.clone());
            async move {
                crate::overload::release();
                if let Some(tx) = released_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                let _ = gate.acquire().await.unwrap();
                "done"
            }
        }
    };
    let router = Router::new()
        .route("/wait", get(waiting))
        .route("/fast", get(|| async { "done" }))
        .layer(axum::middleware::from_fn_with_state(
            limit.clone(),
            crate::overload::limit,
        ));
    let long_poll = {
        let router = router.clone();
        tokio::spawn(async move { send(&router, "/wait").await.status })
    };
    tokio::time::timeout(PATIENCE, released_rx)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(limit.in_flight(), 0);
    assert_eq!(send(&router, "/fast").await.status, StatusCode::OK);
    gate.add_permits(1);
    assert_eq!(long_poll.await.unwrap(), StatusCode::OK);
}

#[tokio::test]
async fn blocking_work_stops_when_its_request_is_dropped() {
    let (started_tx, started_rx) = oneshot::channel();
    let (ended_tx, ended_rx) = oneshot::channel();
    let work = tokio::spawn(crate::overload::blocking(move || {
        let _ = started_tx.send(());
        let begun = Instant::now();
        while !refhir_persistence::cancel::cancelled() {
            if begun.elapsed() > PATIENCE {
                let _ = ended_tx.send(false);
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let _ = ended_tx.send(true);
    }));
    tokio::time::timeout(PATIENCE, started_rx)
        .await
        .unwrap()
        .unwrap();
    work.abort();
    let cancelled = tokio::time::timeout(PATIENCE * 2, ended_rx)
        .await
        .unwrap()
        .unwrap();
    assert!(cancelled, "the blocking work did not see the request end");
}

fn served(limit: &RequestLimit) -> Router {
    let persistence = Arc::new(SqlitePersistence::open_in_memory().unwrap());
    let db = Arc::new(Database::open(persistence.clone()).unwrap());
    let catalog = Arc::new(RwLock::new(Catalog::empty()));
    app_with(
        db,
        catalog,
        persistence,
        ServerConfig {
            request_limit: Some(limit.clone()),
            ..ServerConfig::default()
        },
    )
}

#[tokio::test]
async fn the_server_sheds_above_its_limit_and_keeps_its_probes() {
    let limit = RequestLimit::new(1);
    let app = served(&limit);
    assert_eq!(send(&app, "/metadata").await.status, StatusCode::OK);

    let occupied = limit.occupy();
    assert_shed(&send(&app, "/metadata").await);
    assert_shed(&send(&app, "/Patient").await);
    for probe in ["/livez", "/readyz", "/healthz"] {
        let reply = send(&app, probe).await;
        assert_ne!(
            reply.status,
            StatusCode::SERVICE_UNAVAILABLE,
            "{probe} is outside the limit"
        );
    }

    drop(occupied);
    assert_eq!(send(&app, "/metadata").await.status, StatusCode::OK);
}
