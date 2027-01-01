//! The limit on requests in flight, and the end of work whose client went away.
//!
//! Above the limit a request is answered `503` at once, with `Retry-After`, before it reads its
//! body or waits for a database connection. A request that waits holds its memory, so without
//! the limit a server past its throughput queues requests until it runs out of memory.
//!
//! Reads may not take the last quarter of the places. Slow searches can then fill every place
//! that reads may take, and a write still finds one.

use std::cell::RefCell;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use axum::body::Body;
use axum::extract::State;
use axum::http::{Method, Request};
use axum::middleware::Next;
use axum::response::Response;
use refhir_persistence::cancel::Cancel;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// What a request above the limit is told.
pub(crate) const OVERLOADED: &str =
    "The server has too many requests in flight. Retry the request.";

/// One place in this many is kept for writes.
const WRITE_SHARE: usize = 4;

/// How many requests the server answers at once. Clones share one limit, so a process that
/// serves many tenants gives each tenant's server the same one.
#[derive(Clone)]
pub struct RequestLimit(Arc<Inner>);

struct Inner {
    /// Every place.
    permits: Arc<Semaphore>,
    /// The places a read may take. A read holds one of these and one of `permits`.
    reads: Arc<Semaphore>,
    max: usize,
    refused: AtomicU64,
}

/// The place a request holds, and the read place if it is a read.
struct Place {
    _any: OwnedSemaphorePermit,
    _read: Option<OwnedSemaphorePermit>,
}

impl std::fmt::Debug for RequestLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "RequestLimit({})", self.0.max)
    }
}

impl RequestLimit {
    /// At most `max` requests at once, and at least one. Reads may take all but a quarter of them.
    pub fn new(max: usize) -> Self {
        let max = max.clamp(1, Semaphore::MAX_PERMITS);
        Self(Arc::new(Inner {
            permits: Arc::new(Semaphore::new(max)),
            reads: Arc::new(Semaphore::new(max - max / WRITE_SHARE)),
            max,
            refused: AtomicU64::new(0),
        }))
    }

    pub fn max(&self) -> usize {
        self.0.max
    }

    /// The places only a write may take.
    pub fn reserved_for_writes(&self) -> usize {
        self.0.max / WRITE_SHARE
    }

    /// A place for a request, or `None` when none is free to it.
    fn admit(&self, read: bool) -> Option<Place> {
        let read = match read {
            true => Some(self.0.reads.clone().try_acquire_owned().ok()?),
            false => None,
        };
        Some(Place {
            _any: self.0.permits.clone().try_acquire_owned().ok()?,
            _read: read,
        })
    }

    /// Requests being answered now.
    pub fn in_flight(&self) -> usize {
        self.0.max - self.0.permits.available_permits()
    }

    /// Requests refused with `503` since the process started.
    pub fn refused(&self) -> u64 {
        self.0.refused.load(Ordering::Relaxed)
    }

    /// Takes every place, for a test that needs the server full.
    #[cfg(test)]
    pub(crate) fn occupy(&self) -> OwnedSemaphorePermit {
        self.0
            .permits
            .clone()
            .try_acquire_many_owned(self.0.max as u32)
            .expect("no request in flight")
    }
}

tokio::task_local! {
    /// The place the request on this task holds, until it ends or [`release`] gives it back.
    static PLACE: RefCell<Option<Place>>;
}

/// Whether `request` only reads. A `POST` to `_search` is a search.
fn only_reads(request: &Request<Body>) -> bool {
    match *request.method() {
        Method::GET | Method::HEAD | Method::OPTIONS => true,
        Method::POST => request.uri().path().ends_with("/_search"),
        _ => false,
    }
}

/// The middleware: a place for each request, or `503`. The probes need none.
pub(crate) async fn limit(
    State(limit): State<RequestLimit>,
    request: Request<Body>,
    next: Next,
) -> Response {
    if crate::gateway::is_probe(request.uri().path()) {
        return next.run(request).await;
    }
    let Some(place) = limit.admit(only_reads(&request)) else {
        let refused = limit.0.refused.fetch_add(1, Ordering::Relaxed) + 1;
        // Once for the first refusal and then for every thousandth, so the log stays readable.
        if refused % 1000 == 1 {
            tracing::warn!(
                max = limit.0.max,
                refused,
                "a request was refused: the server has too many requests in flight"
            );
        }
        return crate::http::overloaded_response(OVERLOADED);
    };
    PLACE
        .scope(RefCell::new(Some(place)), next.run(request))
        .await
}

/// Gives back the place of the request on this task, before it waits for something other than
/// the server, such as a long poll. A socket gives its place back when the upgrade is answered.
pub(crate) fn release() {
    let _ = PLACE.try_with(|place| place.borrow_mut().take());
}

/// `tokio::task::spawn_blocking`, with the work stopped at its next wait for a connection or OCC
/// retry when the future is dropped: a request whose client disconnected.
pub(crate) async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, tokio::task::JoinError> {
    let cancel = Cancel::new();
    let _cancel_on_drop = cancel.on_drop();
    tokio::task::spawn_blocking(move || cancel.within(work)).await
}
