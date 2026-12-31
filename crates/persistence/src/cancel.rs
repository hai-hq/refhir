//! Whether the client of the work on this thread went away.
//!
//! A request's database work runs on a blocking thread, which nothing stops when the client
//! disconnects. The server runs that work [`Cancel::within`] a flag that it sets when the request
//! is dropped. A wait for a pool connection, and a write's OCC retries, stop once it is set.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// What a cancelled wait or retry fails with.
pub const CANCELLED: &str = "the client closed the connection before the request ran";

/// A flag that one request's work shares with the task that waits for it.
#[derive(Clone, Debug, Default)]
pub struct Cancel(Arc<AtomicBool>);

thread_local! {
    static CURRENT: RefCell<Option<Cancel>> = const { RefCell::new(None) };
}

impl Cancel {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }

    /// Runs `body` on this thread with this flag as [`cancelled`] reads it.
    pub fn within<R>(&self, body: impl FnOnce() -> R) -> R {
        struct Restore(Option<Cancel>);
        impl Drop for Restore {
            fn drop(&mut self) {
                let previous = self.0.take();
                CURRENT.with(|current| *current.borrow_mut() = previous);
            }
        }
        let previous = CURRENT.with(|current| current.borrow_mut().replace(self.clone()));
        let _restore = Restore(previous);
        body()
    }

    /// A guard that sets the flag when it is dropped.
    pub fn on_drop(&self) -> CancelOnDrop {
        CancelOnDrop(self.clone())
    }
}

/// Sets its [`Cancel`] on drop: held by the future that a dropped request stops polling.
pub struct CancelOnDrop(Cancel);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// Whether the work on this thread runs under a flag at all.
pub fn watched() -> bool {
    CURRENT.with(|current| current.borrow().is_some())
}

/// Whether the client of the work on this thread went away.
pub fn cancelled() -> bool {
    CURRENT.with(|current| current.borrow().as_ref().is_some_and(Cancel::is_cancelled))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_flag_holds_only_within() {
        let cancel = Cancel::new();
        cancel.cancel();
        assert!(!cancelled());
        assert!(cancel.within(cancelled));
        assert!(!cancelled());
        assert!(!watched());
    }

    #[test]
    fn dropping_the_guard_cancels() {
        let cancel = Cancel::new();
        let guard = cancel.on_drop();
        assert!(!cancel.within(cancelled));
        drop(guard);
        assert!(cancel.within(cancelled));
    }
}
