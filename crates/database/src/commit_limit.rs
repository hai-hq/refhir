//! The limit on commits in progress.
//!
//! A commit takes a place before it waits for anything. Above the limit it fails at once with
//! `CommitError::Unavailable`, which the server answers with `503` and `Retry-After`. Without the
//! limit, commits that wait for the committer queue up and hold their memory.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

/// What a commit above the limit is told.
pub const COMMITS_FULL: &str = "The server has too many writes in progress. Retry the request.";

/// How many commits may be in progress at once. Databases that share one `Arc` share the limit.
#[derive(Debug)]
pub struct CommitLimit {
    max: usize,
    in_progress: AtomicUsize,
    refused: AtomicU64,
}

impl CommitLimit {
    /// At most `max` commits at once, and at least one.
    pub fn new(max: usize) -> Self {
        Self {
            max: max.max(1),
            in_progress: AtomicUsize::new(0),
            refused: AtomicU64::new(0),
        }
    }

    pub fn max(&self) -> usize {
        self.max
    }

    pub fn in_progress(&self) -> usize {
        self.in_progress.load(Ordering::Relaxed)
    }

    /// Commits refused since the process started.
    pub fn refused(&self) -> u64 {
        self.refused.load(Ordering::Relaxed)
    }

    /// A place, or `None` when every place is taken.
    pub fn enter(&self) -> Option<CommitPlace<'_>> {
        let taken = self.in_progress.fetch_add(1, Ordering::AcqRel);
        if taken >= self.max {
            self.in_progress.fetch_sub(1, Ordering::AcqRel);
            let refused = self.refused.fetch_add(1, Ordering::Relaxed) + 1;
            if refused % 1000 == 1 {
                tracing::warn!(
                    max = self.max,
                    refused,
                    "a commit was refused: too many commits in progress"
                );
            }
            return None;
        }
        Some(CommitPlace(self))
    }
}

/// A place held until the commit ends.
pub struct CommitPlace<'a>(&'a CommitLimit);

impl Drop for CommitPlace<'_> {
    fn drop(&mut self) {
        self.0.in_progress.fetch_sub(1, Ordering::AcqRel);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_limit_refuses_until_a_place_is_given_back() {
        let limit = CommitLimit::new(2);
        let first = limit.enter().unwrap();
        let _second = limit.enter().unwrap();
        assert!(limit.enter().is_none());
        assert_eq!(limit.refused(), 1);
        assert_eq!(limit.in_progress(), 2);
        drop(first);
        assert!(limit.enter().is_some());
        assert_eq!(limit.in_progress(), 1);
    }
}
