//! Work counters for the request on this thread.
//!
//! A write runs on one thread from `begin` to publish, so a thread-local count is the count of
//! that request. Each counter is a plain integer: no lock, no allocation. Take a `snapshot`
//! before and after, and subtract.

use std::cell::Cell;
use std::ops::Sub;

/// What a request asked of storage and of the committer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Work {
    /// Calls to storage. One call may run several SQL statements.
    pub calls: u64,
    /// Documents read by id.
    pub documents_read: u64,
    /// Index rows read by range scans.
    pub index_rows_read: u64,
    /// Index rows counted to size a range.
    pub index_rows_counted: u64,
    /// Document rows written.
    pub documents_written: u64,
    /// Index rows written.
    pub index_rows_written: u64,
    /// Read-set intervals the commit checked.
    pub read_intervals: u64,
    /// Write-log entries the commit check visited: indexes and written keys.
    pub keys_checked: u64,
    /// Nanoseconds the commit waited for the committer lock.
    pub enter_wait_ns: u64,
    /// Nanoseconds of the conflict check under the committer lock.
    pub check_ns: u64,
    /// Nanoseconds of the conflict check before the committer lock.
    pub precheck_ns: u64,
    /// Nanoseconds of the persistence write.
    pub persist_ns: u64,
    /// Nanoseconds the commit waited for earlier commits to publish.
    pub publish_wait_ns: u64,
    /// Database pages the backend read from disk or the OS cache (SQLite cache misses).
    pub pages_read: u64,
    /// Database pages the backend wrote (SQLite pages written to the WAL).
    pub pages_written: u64,
}

impl Sub for Work {
    type Output = Work;

    fn sub(self, before: Work) -> Work {
        Work {
            calls: self.calls - before.calls,
            documents_read: self.documents_read - before.documents_read,
            index_rows_read: self.index_rows_read - before.index_rows_read,
            index_rows_counted: self.index_rows_counted - before.index_rows_counted,
            documents_written: self.documents_written - before.documents_written,
            index_rows_written: self.index_rows_written - before.index_rows_written,
            read_intervals: self.read_intervals - before.read_intervals,
            keys_checked: self.keys_checked - before.keys_checked,
            enter_wait_ns: self.enter_wait_ns - before.enter_wait_ns,
            check_ns: self.check_ns - before.check_ns,
            precheck_ns: self.precheck_ns - before.precheck_ns,
            persist_ns: self.persist_ns - before.persist_ns,
            publish_wait_ns: self.publish_wait_ns - before.publish_wait_ns,
            pages_read: self.pages_read - before.pages_read,
            pages_written: self.pages_written - before.pages_written,
        }
    }
}

thread_local! {
    static WORK: Cell<Work> = const {
        Cell::new(Work {
            calls: 0,
            documents_read: 0,
            index_rows_read: 0,
            index_rows_counted: 0,
            documents_written: 0,
            index_rows_written: 0,
            read_intervals: 0,
            keys_checked: 0,
            enter_wait_ns: 0,
            check_ns: 0,
            precheck_ns: 0,
            persist_ns: 0,
            publish_wait_ns: 0,
            pages_read: 0,
            pages_written: 0,
        })
    };
}

/// The counts of this thread so far.
pub fn snapshot() -> Work {
    WORK.get()
}

/// Adds to this thread's counts.
#[inline]
pub fn add(count: impl FnOnce(&mut Work)) {
    WORK.with(|cell| {
        let mut work = cell.get();
        count(&mut work);
        cell.set(work);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_count_is_the_difference_of_two_snapshots() {
        let before = snapshot();
        add(|work| {
            work.calls += 2;
            work.index_rows_read += 5;
        });
        let done = snapshot() - before;
        assert_eq!(done.calls, 2);
        assert_eq!(done.index_rows_read, 5);
        assert_eq!(done.documents_read, 0);
    }

    #[test]
    fn each_thread_counts_its_own() {
        add(|work| work.calls += 1);
        let other = std::thread::spawn(snapshot).join().unwrap();
        assert_eq!(other, Work::default());
    }
}
