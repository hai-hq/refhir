//! Subscriptions woken when a published write overlaps their read set.
//!
//! The sync worker reruns the FHIR operation after an `Invalidation`.

use std::collections::{BTreeMap, BTreeSet, HashMap};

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
    /// The subscriptions that read each index, so a commit checks only those.
    by_index: HashMap<IndexId, BTreeSet<u64>>,
}

struct Subscription {
    query_id: u64,
    reads: ReadSet,
    /// Snapshot the read set was taken at. Refresh replaces it after a rerun.
    #[allow(dead_code)]
    ts: Timestamp,
    tx: UnboundedSender<Invalidation>,
}

impl SubscriptionManager {
    pub fn new() -> Self {
        Self {
            next_id: 1,
            subs: BTreeMap::new(),
            by_index: HashMap::new(),
        }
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

    pub fn invalidate(&mut self, keys: &[(IndexId, Vec<u8>)], write_ts: Timestamp) {
        if self.subs.is_empty() {
            return;
        }
        let mut candidates = BTreeSet::new();
        let mut last: Option<&IndexId> = None;
        for (index, _) in keys {
            if last == Some(index) {
                continue;
            }
            last = Some(index);
            if let Some(ids) = self.by_index.get(index) {
                candidates.extend(ids.iter().copied());
            }
        }
        let mut dead = Vec::new();
        let mut notified = Vec::new();
        for id in candidates {
            let Some(sub) = self.subs.get(&id) else {
                continue;
            };
            if sub.reads.first_overlap(keys).is_none() {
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

fn index(by_index: &mut HashMap<IndexId, BTreeSet<u64>>, id: u64, reads: &ReadSet) {
    for index in reads.indexes() {
        by_index.entry(index.clone()).or_default().insert(id);
    }
}

fn unindex(by_index: &mut HashMap<IndexId, BTreeSet<u64>>, id: u64, reads: &ReadSet) {
    for index in reads.indexes() {
        if let Some(ids) = by_index.get_mut(index) {
            ids.remove(&id);
            if ids.is_empty() {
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
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let a = subs.insert(1, reads("a", b"k"), ts, tx.clone());
        subs.insert(2, reads("b", b"k"), ts, tx.clone());
        subs.invalidate(&[(IndexId::new("a"), b"k".to_vec())], ts);
        assert_eq!(rx.try_recv().unwrap().query_id, 1);
        assert!(rx.try_recv().is_err());

        assert!(subs.refresh(a, reads("c", b"k"), ts));
        subs.invalidate(&[(IndexId::new("a"), b"k".to_vec())], ts);
        assert!(rx.try_recv().is_err());
        subs.invalidate(&[(IndexId::new("c"), b"k".to_vec())], ts);
        assert_eq!(rx.try_recv().unwrap().query_id, 1);

        subs.remove(a);
        assert!(!subs.by_index.contains_key(&IndexId::new("c")));
        drop(rx);
        subs.invalidate(&[(IndexId::new("b"), b"k".to_vec())], ts);
        assert!(subs.subs.is_empty() && subs.by_index.is_empty());
    }
}
