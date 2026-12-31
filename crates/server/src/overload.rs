//! The limit on requests in flight, and the end of work whose client went away.
//!
//! Above the limit a request is answered `503` at once, with `Retry-After`, before it reads its
//! body or waits for a database connection. A request that waits holds its memory, so without
//! the limit a server past its throughput queues requests until it runs out of memory.

use std::cell::RefCell;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use axum::body::Body;
use axum::extract::State;
use axum::http::Request;
use axum::middleware::Next;
use axum::response::Response;
use refhir_persistence::cancel::Cancel;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// What a request above the limit is told.
pub(crate) const OVERLOADED: &str =
    "The server has too many requests in flight. Retry the request.";

/// How many requests the server answers at once. Clones share one limit, so a process that
/// serves many tenants gives each tenant's server the same one.
#[derive(Clone)]
pub struct RequestLimit(Arc<Inner>);

struct Inner {
    permits: Arc<Semaphore>,
    max: usize,
    refused: AtomicU64,
}

impl std::fmt::Debug for RequestLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "RequestLimit({})", self.0.max)
    }
}

impl RequestLimit {
    /// At most `max` requests at once, and at least one.
    pub fn new(max: usize) -> Self {
        let max = max.clamp(1, Semaphore::MAX_PERMITS);
        Self(Arc::new(Inner {
            permits: Arc::new(Semaphore::new(max)),
            max,
            refused: AtomicU64::new(0),
        }))
    }

    pub fn max(&self) -> usize {
        self.0.max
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
    static PLACE: RefCell<Option<OwnedSemaphorePermit>>;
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
    let Ok(place) = limit.0.permits.clone().try_acquire_owned() else {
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
