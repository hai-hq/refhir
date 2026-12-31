//! Subscriptions woken when a published write overlaps their read set.
//!
//! The sync worker reruns the FHIR operation after an `Invalidation`. Each index keeps an
//! interval map of the subscriptions that read it, so a written key finds the subscriptions
//! whose intervals hold it with one search.

use std::collections::{BTreeMap, HashMap};

use refhir_types::{IndexId, Timestamp};
use tokio::sync::mpsc::UnboundedSender;

use crate::reads::ReadSet;

const ENGINE: &str = "refhir_engine";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SubToken(pub(crate) u64);

#[derive(Debug)]
pub struct Invalidation {
    pub query_id: u64,
    pub write_ts: Timestamp,
}

pub struct SubscriptionManager {
    next_id: u64,
    subs: BTreeMap<u64, Subscription>,
    by_index: HashMap<IndexId, IntervalMap>,
}

struct Subscription {
    query_id: u64,
    reads: ReadSet,
    /// Snapshot the read set was taken at. A commit at or before it does not wake it.
    ts: Timestamp,
    tx: UnboundedSender<Invalidation>,
}

/// Intervals of one index, each with its subscription, sorted by start. `reach[i]` is the
/// furthest end of entries `0..=i`, so a search walks back from the last start at or before
/// a key only while an earlier interval can still reach it.
#[derive(Default)]
struct IntervalMap {
    entries: Vec<(Vec<u8>, Option<Vec<u8>>, u64)>,
    reach: Vec<Option<Vec<u8>>>,
    sorted: bool,
}

impl IntervalMap {
    fn insert(&mut self, start: &[u8], end: Option<&[u8]>, id: u64) {
        self.entries
            .push((start.to_vec(), end.map(<[u8]>::to_vec), id));
        self.sorted = false;
    }

    fn remove(&mut self, id: u64) {
        self.entries.retain(|entry| entry.2 != id);
        self.sorted = false;
    }

    fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn prepare(&mut self) {
        if self.sorted {
            return;
        }
        self.entries.sort_unstable();
        self.reach.clear();
        let mut furthest: Option<Option<Vec<u8>>> = None;
        for (_, end, _) in &self.entries {
            furthest = Some(match furthest {
                None => end.clone(),
                Some(None) => None,
                Some(Some(far)) => end.as_ref().map(|end| end.clone().max(far)),
            });
            self.reach.push(furthest.clone().expect("set"));
        }
        self.sorted = true;
    }

    /// Adds to `out` every subscription with an interval that holds `key`.
    fn holding(&mut self, key: &[u8], out: &mut Vec<u64>) {
        self.prepare();
        let mut i = self
            .entries
            .partition_point(|entry| entry.0.as_slice() <= key);
        while i > 0 {
            i -= 1;
            if self.reach[i].as_deref().is_some_and(|reach| reach <= key) {
                break;
            }
            let (_, end, id) = &self.entries[i];
            if end.as_deref().is_none_or(|end| key < end) {
                out.push(*id);
            }
        }
    }
}

impl SubscriptionManager {
    pub fn new() -> Self {
        Self {
            next_id: 1,
            subs: BTreeMap::new(),
            by_index: HashMap::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.subs.len()
    }

    pub fn insert(
        &mut self,
        query_id: u64,
        mut reads: ReadSet,
        ts: Timestamp,
        tx: UnboundedSender<Invalidation>,
    ) -> SubToken {
        reads.settle();
        let id = self.next_id;
        self.next_id += 1;
        let reads_summary = reads.summary();
        index(&mut self.by_index, id, &reads);
        self.subs.insert(
            id,
            Subscription {
                query_id,
                reads,
                ts,
                tx,
            },
        );
        tracing::debug!(
            target: ENGINE,
            query_id,
            sub_token = id,
            snapshot_ts = ts.as_u64(),
            reads = reads_summary,
            live_subscriptions = self.subs.len(),
            "subscription registered"
        );
        SubToken(id)
    }

    pub fn contains(&self, token: SubToken) -> bool {
        self.subs.contains_key(&token.0)
    }

    pub fn remove(&mut self, token: SubToken) {
        if let Some(sub) = self.subs.remove(&token.0) {
            unindex(&mut self.by_index, token.0, &sub.reads);
            tracing::debug!(
                target: ENGINE,
                sub_token = token.0,
                live_subscriptions = self.subs.len(),
                "subscription removed"
            );
        }
    }

    pub fn refresh(&mut self, token: SubToken, mut reads: ReadSet, ts: Timestamp) -> bool {
        reads.settle();
        match self.subs.get_mut(&token.0) {
            Some(sub) => {
                let reads_summary = reads.summary();
                unindex(&mut self.by_index, token.0, &sub.reads);
                index(&mut self.by_index, token.0, &reads);
                sub.reads = reads;
                sub.ts = ts;
                tracing::debug!(
                    target: ENGINE,
                    sub_token = token.0,
                    query_id = sub.query_id,
                    snapshot_ts = ts.as_u64(),
                    reads = reads_summary,
                    "subscription read set refreshed"
                );
                true
            }
            None => false,
        }
    }

    /// Wakes, once, each subscription that read a key of the commit at `write_ts`.
    pub fn invalidate(&mut self, keys: &[(IndexId, Vec<u8>)], write_ts: Timestamp) {
        if self.subs.is_empty() {
            return;
        }
        let mut candidates = Vec::new();
        for (index, key) in keys {
            if let Some(map) = self.by_index.get_mut(index) {
                map.holding(key, &mut candidates);
            }
        }
        candidates.sort_unstable();
        candidates.dedup();
        let mut dead = Vec::new();
        let mut notified = Vec::new();
        for id in candidates {
            let Some(sub) = self.subs.get(&id) else {
                continue;
            };
            // Its read set already saw this commit.
            if sub.ts >= write_ts {
                continue;
            }
            if sub
                .tx
                .send(Invalidation {
                    query_id: sub.query_id,
                    write_ts,
                })
                .is_err()
            {
                dead.push(id);
            } else {
                notified.push(sub.query_id);
            }
        }
        if !notified.is_empty() {
            tracing::debug!(
                target: ENGINE,
                write_ts = write_ts.as_u64(),
                write_keys = keys.len(),
                query_ids = ?notified,
                "subscriptions invalidated, reruns scheduled"
            );
        }
        for id in dead {
            self.remove(SubToken(id));
        }
    }
}

fn index(by_index: &mut HashMap<IndexId, IntervalMap>, id: u64, reads: &ReadSet) {
    for (index, intervals) in reads.iter() {
        let map = by_index.entry(index.clone()).or_default();
        for (start, end) in intervals.iter() {
            map.insert(start, end, id);
        }
    }
}

fn unindex(by_index: &mut HashMap<IndexId, IntervalMap>, id: u64, reads: &ReadSet) {
    for index in reads.indexes() {
        if let Some(map) = by_index.get_mut(index) {
            map.remove(id);
            if map.is_empty() {
                by_index.remove(index);
            }
        }
    }
}

impl Default for SubscriptionManager {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use refhir_types::Interval;

    fn reads(index: &str, key: &[u8]) -> ReadSet {
        let mut reads = ReadSet::default();
        reads.record(IndexId::new(index), Interval::point(key.to_vec()));
        reads
    }

    #[test]
    fn a_commit_wakes_only_the_subscriptions_that_read_what_it_wrote() {
        let mut subs = SubscriptionManager::new();
        let ts = Timestamp::from_u64(1).unwrap();
        let write = Timestamp::from_u64(2).unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let a = subs.insert(1, reads("a", b"k"), ts, tx.clone());
        subs.insert(2, reads("b", b"k"), ts, tx.clone());
        subs.invalidate(&[(IndexId::new("a"), b"k".to_vec())], write);
        assert_eq!(rx.try_recv().unwrap().query_id, 1);
        assert!(rx.try_recv().is_err());

        assert!(subs.refresh(a, reads("c", b"k"), ts));
        subs.invalidate(&[(IndexId::new("a"), b"k".to_vec())], write);
        assert!(rx.try_recv().is_err());
        subs.invalidate(&[(IndexId::new("c"), b"k".to_vec())], write);
        assert_eq!(rx.try_recv().unwrap().query_id, 1);

        subs.remove(a);
        assert!(!subs.by_index.contains_key(&IndexId::new("c")));
        drop(rx);
        subs.invalidate(&[(IndexId::new("b"), b"k".to_vec())], write);
        assert!(subs.subs.is_empty() && subs.by_index.is_empty());
    }

    #[test]
    fn a_commit_the_read_set_already_saw_wakes_nothing() {
        let mut subs = SubscriptionManager::new();
        let ts = Timestamp::from_u64(5).unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        subs.insert(1, reads("a", b"k"), ts, tx);
        subs.invalidate(&[(IndexId::new("a"), b"k".to_vec())], ts);
        assert!(rx.try_recv().is_err());
    }

    /// The map answers as a check of every subscription's read set does.
    #[test]
    fn the_interval_map_agrees_with_each_read_set() {
        let mut seed = 11u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % 30) as u8
        };
        let index = IndexId::new("i");
        let ts = Timestamp::from_u64(1).unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut subs = SubscriptionManager::new();
        let mut all = Vec::new();
        for query in 0..40 {
            let mut set = ReadSet::default();
            for _ in 0..3 {
                let (a, b) = (next(), next());
                let end = (b != 29).then(|| vec![b]);
                set.record(
                    index.clone(),
                    Interval {
                        start: vec![a],
                        end,
                    },
                );
            }
            all.push((query, set.clone()));
            subs.insert(query, set, ts, tx.clone());
        }
        for key in 0..31u8 {
            let mut found = Vec::new();
            subs.by_index
                .get_mut(&index)
                .unwrap()
                .holding(&[key], &mut found);
            let mut found: Vec<u64> = found
                .into_iter()
                .map(|id| subs.subs[&id].query_id)
                .collect();
            found.sort_unstable();
            found.dedup();
            let expected: Vec<u64> = all
                .iter()
                .filter(|(_, set)| set.overlaps(&index, &[key]))
                .map(|(query, _)| *query)
                .collect();
            assert_eq!(found, expected, "key {key}");
        }
    }
}
