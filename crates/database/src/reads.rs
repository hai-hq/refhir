//! Read set.
//!
//! Each read records index intervals. A later write conflicts when one of its
//! index keys falls inside an interval. The intervals of each index are kept
//! sorted and merged, so a key is checked with one search.

use std::collections::BTreeMap;
use std::ops::Bound;

use refhir_types::{IndexId, Interval};

/// Disjoint intervals keyed by start. No two touch: `insert` merges them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IntervalSet {
    /// Start to exclusive end. `None` is no end.
    ranges: BTreeMap<Vec<u8>, Option<Vec<u8>>>,
}

impl IntervalSet {
    pub fn insert(&mut self, interval: Interval) {
        let Interval { mut start, mut end } = interval;
        if end.as_ref().is_some_and(|end| *end <= start) {
            return;
        }
        // The interval before `start` merges when it reaches `start`.
        if let Some((before, before_end)) = self.ranges.range(..=start.clone()).next_back() {
            if before_end.as_ref().is_none_or(|e| *e >= start) {
                start = before.clone();
                end = max_end(end, before_end.clone());
            }
        }
        // Every interval that starts in `[start, end]` merges.
        let upper = match &end {
            Some(end) => Bound::Included(end.clone()),
            None => Bound::Unbounded,
        };
        let merged: Vec<Vec<u8>> = self
            .ranges
            .range((Bound::Included(start.clone()), upper))
            .map(|(key, _)| key.clone())
            .collect();
        for key in merged {
            let other = self.ranges.remove(&key).expect("present");
            end = max_end(end, other);
        }
        self.ranges.insert(start, end);
    }

    pub fn contains(&self, key: &[u8]) -> bool {
        match self
            .ranges
            .range::<[u8], _>((Bound::Unbounded, Bound::Included(key)))
            .next_back()
        {
            Some((_, end)) => end.as_deref().is_none_or(|end| key < end),
            None => false,
        }
    }

    /// Whether `[start, end)` meets an interval.
    pub fn overlaps_range(&self, start: &[u8], end: Option<&[u8]>) -> bool {
        if self.contains(start) {
            return true;
        }
        let after = (Bound::Excluded(start), Bound::Unbounded);
        match self.ranges.range::<[u8], _>(after).next() {
            Some((next, _)) => end.is_none_or(|end| next.as_slice() < end),
            None => false,
        }
    }

    pub fn len(&self) -> usize {
        self.ranges.len()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&[u8], Option<&[u8]>)> {
        self.ranges
            .iter()
            .map(|(start, end)| (start.as_slice(), end.as_deref()))
    }
}

fn max_end(a: Option<Vec<u8>>, b: Option<Vec<u8>>) -> Option<Vec<u8>> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.max(b)),
        _ => None,
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReadSet {
    indexed: BTreeMap<IndexId, IntervalSet>,
}

impl ReadSet {
    pub fn record(&mut self, index: IndexId, interval: Interval) {
        self.indexed.entry(index).or_default().insert(interval);
    }

    pub fn is_empty(&self) -> bool {
        self.indexed.is_empty()
    }

    pub fn overlaps(&self, index: &IndexId, key: &[u8]) -> bool {
        self.indexed
            .get(index)
            .is_some_and(|intervals| intervals.contains(key))
    }

    /// The intervals read on `index`.
    pub fn intervals(&self, index: &IndexId) -> Option<&IntervalSet> {
        self.indexed.get(index)
    }

    /// First write key that lands in this read set.
    pub fn first_overlap(&self, writes: &[(IndexId, Vec<u8>)]) -> Option<(IndexId, Vec<u8>)> {
        writes
            .iter()
            .find(|(index, key)| self.overlaps(index, key))
            .cloned()
    }

    /// Merged intervals over all indexes.
    pub fn interval_count(&self) -> usize {
        self.indexed.values().map(IntervalSet::len).sum()
    }

    /// The indexes it reads.
    pub fn indexes(&self) -> impl Iterator<Item = &IndexId> {
        self.indexed.keys()
    }

    /// Each index and the intervals read on it.
    pub fn iter(&self) -> impl Iterator<Item = (&IndexId, &IntervalSet)> {
        self.indexed.iter()
    }

    /// Adds what `other` reads.
    pub fn extend(&mut self, other: ReadSet) {
        for (index, intervals) in other.indexed {
            let mine = self.indexed.entry(index).or_default();
            for (start, end) in intervals.ranges {
                mine.insert(Interval { start, end });
            }
        }
    }

    /// Short summary for reactive-engine tracing.
    pub fn summary(&self) -> String {
        let indexes = self.indexed.len();
        let intervals = self.interval_count();
        format!("{indexes} index(es), {intervals} interval(s)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn range(start: &[u8], end: Option<&[u8]>) -> Interval {
        Interval {
            start: start.to_vec(),
            end: end.map(<[u8]>::to_vec),
        }
    }

    #[test]
    fn touching_and_overlapping_intervals_merge() {
        let mut set = IntervalSet::default();
        set.insert(range(b"c", Some(b"e")));
        set.insert(range(b"a", Some(b"b")));
        set.insert(range(b"g", Some(b"h")));
        assert_eq!(set.len(), 3);
        set.insert(range(b"b", Some(b"c")));
        assert_eq!(set.len(), 2);
        set.insert(range(b"d", Some(b"g")));
        assert_eq!(set.len(), 1);
        assert!(set.contains(b"a") && set.contains(b"gz"));
        assert!(!set.contains(b"h"));
        set.insert(range(b"x", None));
        set.insert(range(b"z", Some(b"zz")));
        assert_eq!(set.len(), 2);
        assert!(set.contains(&[255, 255]));
    }

    #[test]
    fn an_empty_interval_holds_nothing() {
        let mut set = IntervalSet::default();
        set.insert(range(b"b", Some(b"b")));
        assert_eq!(set.len(), 0);
        assert!(!set.contains(b"b"));
    }

    #[test]
    fn range_overlap_is_found_on_either_side() {
        let mut set = IntervalSet::default();
        set.insert(range(b"c", Some(b"e")));
        assert!(set.overlaps_range(b"a", Some(b"d")));
        assert!(set.overlaps_range(b"d", None));
        assert!(!set.overlaps_range(b"a", Some(b"c")));
        assert!(!set.overlaps_range(b"e", None));
    }

    /// The set answers as a plain list of the same intervals does.
    #[test]
    fn the_set_agrees_with_a_list() {
        let mut seed = 7u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % 40) as u8
        };
        for _ in 0..200 {
            let mut set = IntervalSet::default();
            let mut list = Vec::new();
            for _ in 0..12 {
                let (a, b) = (next(), next());
                let interval = if b == 39 {
                    range(&[a], None)
                } else {
                    range(&[a], Some(&[b]))
                };
                list.push(interval.clone());
                set.insert(interval);
            }
            for key in 0..41u8 {
                let expected = list.iter().any(|interval| interval.contains(&[key]));
                assert_eq!(set.contains(&[key]), expected, "{key} in {list:?}");
            }
        }
    }
}
