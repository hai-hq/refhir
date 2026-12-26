//! Read set.
//!
//! Each read records index intervals. A later write conflicts when one of its
//! index keys falls inside an interval.

use std::collections::BTreeMap;

use refhir_types::{IndexId, Interval};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReadSet {
    indexed: BTreeMap<IndexId, Vec<Interval>>,
}

impl ReadSet {
    pub fn record(&mut self, index: IndexId, interval: Interval) {
        self.indexed.entry(index).or_default().push(interval);
    }

    pub fn is_empty(&self) -> bool {
        self.indexed.is_empty()
    }

    pub fn overlaps(&self, index: &IndexId, key: &[u8]) -> bool {
        match self.indexed.get(index) {
            Some(intervals) => intervals.iter().any(|interval| interval.contains(key)),
            None => false,
        }
    }

    /// First write key that lands in this read set.
    pub fn first_overlap(&self, writes: &[(IndexId, Vec<u8>)]) -> Option<(IndexId, Vec<u8>)> {
        for (index, key) in writes {
            if self.overlaps(index, key) {
                return Some((index.clone(), key.clone()));
            }
        }
        None
    }

    pub fn interval_count(&self) -> usize {
        self.indexed.values().map(Vec::len).sum()
    }

    /// The indexes it reads.
    pub fn indexes(&self) -> impl Iterator<Item = &IndexId> {
        self.indexed.keys()
    }

    /// Adds what `other` reads.
    pub fn extend(&mut self, other: ReadSet) {
        for (index, intervals) in other.indexed {
            self.indexed.entry(index).or_default().extend(intervals);
        }
    }

    /// Short summary for reactive-engine tracing.
    pub fn summary(&self) -> String {
        let indexes = self.indexed.len();
        let intervals = self.interval_count();
        format!("{indexes} index(es), {intervals} interval(s)")
    }
}
