//! Write log and pending writes.
//!
//! `WriteLog::is_stale` checks published commits in `(from, to]`.
//! `PendingWrites::is_stale` checks commits validated but not yet published.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, VecDeque};
use std::ops::Bound;
use std::time::{Duration, Instant};

use refhir_persistence::work;
use refhir_types::{IndexId, Timestamp};

use crate::reads::ReadSet;
use crate::OccConflict;

/// The most keys the log keeps over all commits. Past this the oldest commits are forgotten once
/// they are older than `KEPT_FOR`, and past `HELD_AT_MOST` whatever their age.
const KEPT: usize = 1 << 18;
const HELD_AT_MOST: usize = 1 << 21;
const KEPT_FOR: Duration = Duration::from_secs(60);

/// The index keys each published commit wrote, for the commits after `horizon`. A transaction that
/// began at or after the horizon is checked against them; one that began before it cannot be, and
/// conflicts, so that it runs again from a newer snapshot.
#[derive(Clone, Debug)]
pub struct WriteLog {
    by_index: BTreeMap<IndexId, BTreeMap<Timestamp, Vec<Vec<u8>>>>,
    /// Each commit kept, oldest first: when it was appended, the indexes it wrote, and how many keys.
    commits: VecDeque<(Timestamp, Instant, Vec<IndexId>, usize)>,
    held: usize,
    horizon: Timestamp,
    max_ts: Timestamp,
}

impl Default for WriteLog {
    fn default() -> Self {
        Self::new(Timestamp::ZERO)
    }
}

impl WriteLog {
    pub fn new(initial: Timestamp) -> Self {
        Self {
            by_index: BTreeMap::new(),
            commits: VecDeque::new(),
            held: 0,
            horizon: Timestamp::ZERO,
            max_ts: initial,
        }
    }

    pub fn append(&mut self, ts: Timestamp, writes: &[(IndexId, Vec<u8>)]) {
        let mut indexes: Vec<IndexId> = Vec::new();
        for (index, key) in writes {
            if indexes.last() != Some(index) && !indexes.contains(index) {
                indexes.push(index.clone());
            }
            self.by_index
                .entry(index.clone())
                .or_default()
                .entry(ts)
                .or_default()
                .push(key.clone());
        }
        if ts > self.max_ts {
            self.max_ts = ts;
        }
        self.held += writes.len();
        self.commits
            .push_back((ts, Instant::now(), indexes, writes.len()));
        self.prune(Instant::now());
    }

    fn prune(&mut self, now: Instant) {
        while self.held > KEPT {
            let Some((_, at, _, _)) = self.commits.front() else {
                break;
            };
            if self.held <= HELD_AT_MOST && now.saturating_duration_since(*at) < KEPT_FOR {
                break;
            }
            let (ts, _, indexes, keys) = self.commits.pop_front().expect("front");
            for index in indexes {
                if let Some(by_ts) = self.by_index.get_mut(&index) {
                    by_ts.remove(&ts);
                    if by_ts.is_empty() {
                        self.by_index.remove(&index);
                    }
                }
            }
            self.held -= keys;
            self.horizon = self.horizon.max(ts);
        }
    }

    /// The newest commit appended, or the timestamp the log began at.
    pub fn max_ts(&self) -> Timestamp {
        self.max_ts
    }

    /// Drops every commit at or before `ts`.
    pub fn forget_through(&mut self, ts: Timestamp) {
        self.horizon = self.horizon.max(ts);
        let Ok(next) = ts.succ() else {
            self.by_index.clear();
            self.commits.clear();
            self.held = 0;
            return;
        };
        self.by_index.retain(|_, by_ts| {
            *by_ts = by_ts.split_off(&next);
            !by_ts.is_empty()
        });
        while self.commits.front().is_some_and(|commit| commit.0 <= ts) {
            let (_, _, _, keys) = self.commits.pop_front().expect("front");
            self.held -= keys;
        }
    }

    /// Keys the log holds, over all commits.
    #[cfg(test)]
    pub fn held(&self) -> usize {
        self.held
    }

    pub fn is_stale(&self, reads: &ReadSet, from: Timestamp, to: Timestamp) -> Option<OccConflict> {
        if from < self.horizon {
            return Some(OccConflict {
                index_id: IndexId::new("write-log-horizon"),
                key: Vec::new(),
                write_ts: self.horizon,
            });
        }
        let mut visited = 0u64;
        let found = self.first_stale(reads, from, to, &mut visited);
        work::add(|work| work.keys_checked += visited);
        found
    }

    fn first_stale(
        &self,
        reads: &ReadSet,
        from: Timestamp,
        to: Timestamp,
        visited: &mut u64,
    ) -> Option<OccConflict> {
        for index in reads.indexes() {
            *visited += 1;
            let Some(by_ts) = self.by_index.get(index) else {
                continue;
            };
            for (ts, keys) in by_ts.range((Bound::Excluded(from), Bound::Included(to))) {
                for key in keys {
                    *visited += 1;
                    if reads.overlaps(index, key) {
                        return Some(OccConflict {
                            index_id: index.clone(),
                            key: key.clone(),
                            write_ts: *ts,
                        });
                    }
                }
            }
        }
        None
    }
}

/// Commits validated but not yet published, by timestamp.
#[derive(Clone, Debug, Default)]
pub struct PendingWrites {
    by_ts: BTreeMap<Timestamp, Pending>,
}

/// Keys this small are always scanned.
const SCAN_AT_MOST: usize = 64;
/// Checks a larger commit's keys are scanned for before they are sorted once and searched.
const SCANS_BEFORE_SORT: u32 = 1;

/// The keys of one pending commit. A commit with no other commit in flight is never checked, so
/// it costs no work past the push. One that is checked often has its keys sorted once.
#[derive(Clone, Debug, Default)]
struct Pending {
    keys: RefCell<Vec<(IndexId, Vec<u8>)>>,
    sorted: Cell<bool>,
    checks: Cell<u32>,
}

impl Pending {
    fn first_overlap(&self, reads: &ReadSet, visited: &mut u64) -> Option<(IndexId, Vec<u8>)> {
        let small = self.keys.borrow().len() <= SCAN_AT_MOST;
        if !self.sorted.get() && (small || self.checks.get() < SCANS_BEFORE_SORT) {
            self.checks.set(self.checks.get() + 1);
            let keys = self.keys.borrow();
            *visited += keys.len() as u64;
            return keys
                .iter()
                .find(|(index, key)| reads.overlaps(index, key))
                .cloned();
        }
        if !self.sorted.get() {
            self.keys.borrow_mut().sort_unstable();
            self.sorted.set(true);
        }
        let keys = self.keys.borrow();
        // For each index both sides touch, walks whichever side is smaller.
        for (index, intervals) in reads.iter() {
            let low = keys.partition_point(|(written, _)| written < index);
            let len = keys[low..].partition_point(|(written, _)| written == index);
            let written = &keys[low..low + len];
            if written.is_empty() {
                continue;
            }
            if written.len() <= intervals.len() {
                for (_, key) in written {
                    *visited += 1;
                    if intervals.contains(key) {
                        return Some((index.clone(), key.clone()));
                    }
                }
            } else {
                for (start, end) in intervals.iter() {
                    *visited += 1;
                    let at = written.partition_point(|(_, key)| key.as_slice() < start);
                    if let Some((_, key)) = written.get(at) {
                        if end.is_none_or(|end| key.as_slice() < end) {
                            return Some((index.clone(), key.clone()));
                        }
                    }
                }
            }
        }
        None
    }
}

impl PendingWrites {
    pub fn push(&mut self, ts: Timestamp, keys: Vec<(IndexId, Vec<u8>)>) {
        self.by_ts.insert(
            ts,
            Pending {
                keys: RefCell::new(keys),
                ..Pending::default()
            },
        );
    }

    pub fn front_ts(&self) -> Option<Timestamp> {
        self.by_ts.keys().next().copied()
    }

    pub fn pop_front(&mut self) {
        self.by_ts.pop_first();
    }

    pub fn remove(&mut self, ts: Timestamp) {
        self.by_ts.remove(&ts);
    }

    pub fn max_ts(&self) -> Option<Timestamp> {
        self.by_ts.keys().next_back().copied()
    }

    /// The first pending commit, oldest first, that writes a key `reads` covers.
    pub fn is_stale(&self, reads: &ReadSet) -> Option<OccConflict> {
        let mut visited = 0u64;
        let found = self.by_ts.iter().find_map(|(ts, pending)| {
            pending
                .first_overlap(reads, &mut visited)
                .map(|(index_id, key)| OccConflict {
                    index_id,
                    key,
                    write_ts: *ts,
                })
        });
        work::add(|work| work.keys_checked += visited);
        found
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use refhir_types::Interval;

    fn ts(value: u64) -> Timestamp {
        Timestamp::from_u64(value).unwrap()
    }

    fn reading(index: &IndexId) -> ReadSet {
        let mut reads = ReadSet::default();
        reads.record(index.clone(), Interval::all());
        reads
    }

    #[test]
    fn the_log_lets_old_commits_go_and_a_transaction_from_before_them_conflicts() {
        let index = IndexId::new("t/by_id");
        let other = IndexId::new("t/other");
        let mut log = WriteLog::new(ts(0));
        let keys: Vec<(IndexId, Vec<u8>)> = (0..64u32)
            .map(|n| (index.clone(), n.to_be_bytes().to_vec()))
            .collect();
        let commits = (HELD_AT_MOST / keys.len()) as u64 + 8;
        for at in 1..=commits {
            log.append(ts(at), &keys);
        }
        assert!(log.held() <= HELD_AT_MOST, "{}", log.held());
        assert!(log.horizon > ts(0));
        // From before the horizon: a conflict, even for an index no commit wrote.
        let stale = log.is_stale(&reading(&other), ts(1), ts(commits));
        assert_eq!(stale.map(|conflict| conflict.write_ts), Some(log.horizon));
        // From the newest commit on: nothing written since.
        assert!(log
            .is_stale(&reading(&index), ts(commits), ts(commits))
            .is_none());
        assert!(log
            .is_stale(&reading(&index), ts(commits - 1), ts(commits))
            .is_some());
        assert!(log
            .is_stale(&reading(&other), ts(commits - 1), ts(commits))
            .is_none());
    }

    #[test]
    fn a_young_log_keeps_its_commits_up_to_the_hard_limit() {
        let index = IndexId::new("t/by_id");
        let mut log = WriteLog::new(ts(0));
        let keys: Vec<(IndexId, Vec<u8>)> = (0..64u32)
            .map(|n| (index.clone(), n.to_be_bytes().to_vec()))
            .collect();
        let commits = (KEPT / keys.len()) as u64 * 2;
        for at in 1..=commits {
            log.append(ts(at), &keys);
        }
        assert_eq!(log.held(), commits as usize * keys.len());
        assert!(log.is_stale(&reading(&index), ts(1), ts(2)).is_some());
        assert_eq!(log.horizon, ts(0));
        // Once they are old enough, the oldest go down to `KEPT`.
        log.prune(Instant::now() + KEPT_FOR);
        assert!(log.held() <= KEPT);
        assert!(log.horizon > ts(0));
    }

    #[test]
    fn pending_writes_find_a_conflict_from_either_side() {
        let index = IndexId::new("t/by_id");
        let mut pending = PendingWrites::default();
        pending.push(ts(1), vec![(index.clone(), b"m".to_vec())]);
        pending.push(ts(2), vec![(index.clone(), b"q".to_vec())]);
        let mut few = ReadSet::default();
        few.record(index.clone(), Interval::point(b"q".to_vec()));
        assert_eq!(pending.is_stale(&few).unwrap().write_ts, ts(2));
        let mut many = ReadSet::default();
        for key in [b"a", b"c", b"e", b"n"] {
            many.record(index.clone(), Interval::point(key.to_vec()));
        }
        assert!(pending.is_stale(&many).is_none());
        many.record(index.clone(), Interval::prefix(b"m".to_vec()));
        assert_eq!(pending.is_stale(&many).unwrap().key, b"m".to_vec());
        pending.remove(ts(1));
        assert!(pending.is_stale(&many).is_none());
        pending.pop_front();
        assert!(pending.is_stale(&few).is_none());
        assert!(pending.by_ts.is_empty());
    }

    #[test]
    fn a_large_pending_commit_is_found_after_its_keys_are_sorted() {
        let a = IndexId::new("t/a");
        let b = IndexId::new("t/b");
        let mut keys = Vec::new();
        for n in (0..200u32).rev() {
            keys.push((b.clone(), format!("k{n:04}").into_bytes()));
            keys.push((a.clone(), format!("k{n:04}").into_bytes()));
        }
        let mut pending = PendingWrites::default();
        pending.push(ts(3), keys);
        let mut point = ReadSet::default();
        point.record(b.clone(), Interval::point(b"k0150".to_vec()));
        let mut wide = ReadSet::default();
        for n in 0..300u32 {
            wide.record(a.clone(), Interval::point(format!("j{n:04}").into_bytes()));
        }
        let mut missed = ReadSet::default();
        missed.record(a.clone(), Interval::prefix(b"x".to_vec()));
        missed.record(IndexId::new("t/c"), Interval::all());
        for _ in 0..3 {
            let found = pending.is_stale(&point).expect("conflict");
            assert_eq!(
                (found.index_id.clone(), found.key),
                (b.clone(), b"k0150".to_vec())
            );
            assert_eq!(found.write_ts, ts(3));
            assert!(pending.is_stale(&wide).is_none());
            assert!(pending.is_stale(&missed).is_none());
        }
        wide.record(a.clone(), Interval::prefix(b"k01".to_vec()));
        assert_eq!(pending.is_stale(&wide).unwrap().key, b"k0100".to_vec());
    }

    #[test]
    fn forgetting_moves_the_horizon() {
        let index = IndexId::new("t/by_id");
        let mut log = WriteLog::new(ts(0));
        log.append(ts(1), &[(index.clone(), b"a".to_vec())]);
        log.append(ts(2), &[(index.clone(), b"b".to_vec())]);
        log.forget_through(ts(1));
        assert_eq!(log.held(), 1);
        assert!(log.is_stale(&reading(&index), ts(0), ts(2)).is_some());
        let conflict = log.is_stale(&reading(&index), ts(1), ts(2)).unwrap();
        assert_eq!(conflict.key, b"b".to_vec());
    }
}
