//! Read set.
//!
//! Each read records index intervals. A later write conflicts when one of its
//! index keys falls inside an interval. A read adds its interval to a buffer.
//! The buffer is sorted and merged into the intervals of its index in batches,
//! and before a commit checks it, so a key is checked with one search.

use std::borrow::Cow;
use std::collections::BTreeMap;

use refhir_types::{IndexId, Interval};

/// Start and exclusive end. `None` is no end.
type Range = (Vec<u8>, Option<Vec<u8>>);

/// The fewest buffered intervals that start a merge.
const SETTLE_AT_LEAST: usize = 64;

/// Intervals on one index.
#[derive(Clone, Debug, Default)]
pub struct IntervalSet {
    /// Sorted by start and disjoint. No two touch.
    ranges: Vec<Range>,
    /// Recorded since the last `settle`, in read order.
    fresh: Vec<Range>,
}

impl IntervalSet {
    pub fn insert(&mut self, interval: Interval) {
        let Interval { start, end } = interval;
        if end.as_deref().is_some_and(|end| end <= start.as_slice()) {
            return;
        }
        let at = self
            .ranges
            .partition_point(|(from, _)| from.as_slice() <= start.as_slice());
        if let Some((_, to)) = at.checked_sub(1).map(|at| &self.ranges[at]) {
            let covered = match (to, &end) {
                (None, _) => true,
                (Some(to), Some(end)) => end <= to,
                (Some(_), None) => false,
            };
            if covered {
                return;
            }
        }
        self.fresh.push((start, end));
        // The buffer grows with the set, so each interval is merged O(log n) times.
        if self.fresh.len() >= SETTLE_AT_LEAST.max(self.ranges.len()) {
            self.settle();
        }
    }

    /// Merges the buffered intervals into the sorted ones.
    pub fn settle(&mut self) {
        if self.fresh.is_empty() {
            return;
        }
        let mut fresh = std::mem::take(&mut self.fresh);
        fresh.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        let settled = std::mem::take(&mut self.ranges);
        let mut merged: Vec<Range> = Vec::with_capacity(settled.len() + fresh.len());
        let mut settled = settled.into_iter().peekable();
        let mut added = fresh.drain(..).peekable();
        loop {
            let next = match (settled.peek(), added.peek()) {
                (Some(old), Some(new)) if old.0 <= new.0 => settled.next(),
                (_, Some(_)) => added.next(),
                (Some(_), None) => settled.next(),
                (None, None) => break,
            };
            let (start, end) = next.expect("peeked");
            match merged.last_mut() {
                Some(last) if last.1.as_deref().is_none_or(|e| e >= start.as_slice()) => {
                    last.1 = max_end(last.1.take(), end);
                }
                _ => merged.push((start, end)),
            }
        }
        drop(added);
        self.fresh = fresh;
        self.ranges = merged;
    }

    pub fn contains(&self, key: &[u8]) -> bool {
        let at = self
            .ranges
            .partition_point(|(start, _)| start.as_slice() <= key);
        let settled = at > 0 && within(key, &self.ranges[at - 1]);
        settled || self.fresh.iter().any(|range| within(key, range))
    }

    /// Whether `[start, end)` meets an interval.
    pub fn overlaps_range(&self, start: &[u8], end: Option<&[u8]>) -> bool {
        let before_end = |from: &[u8]| end.is_none_or(|end| from < end);
        let at = self
            .ranges
            .partition_point(|(from, _)| from.as_slice() <= start);
        let settled = (at > 0 && within(start, &self.ranges[at - 1]))
            || self
                .ranges
                .get(at)
                .is_some_and(|(from, _)| before_end(from));
        settled
            || self
                .fresh
                .iter()
                .any(|(from, to)| before_end(from) && to.as_deref().is_none_or(|to| start < to))
    }

    /// The merged count once settled. Before that, an upper bound.
    pub fn len(&self) -> usize {
        self.ranges.len() + self.fresh.len()
    }

    /// Sorted and disjoint once settled.
    pub fn iter(&self) -> impl Iterator<Item = (&[u8], Option<&[u8]>)> {
        self.ranges
            .iter()
            .chain(&self.fresh)
            .map(|(start, end)| (start.as_slice(), end.as_deref()))
    }

    fn settled(&self) -> Cow<'_, [Range]> {
        if self.fresh.is_empty() {
            return Cow::Borrowed(&self.ranges);
        }
        let mut copy = self.clone();
        copy.settle();
        Cow::Owned(copy.ranges)
    }
}

impl PartialEq for IntervalSet {
    fn eq(&self, other: &Self) -> bool {
        self.settled() == other.settled()
    }
}

impl Eq for IntervalSet {}

fn within(key: &[u8], (start, end): &Range) -> bool {
    start.as_slice() <= key && end.as_deref().is_none_or(|end| key < end)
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

    /// Sorts and merges what each index buffered. Call it before many checks.
    pub fn settle(&mut self) {
        self.indexed.values_mut().for_each(IntervalSet::settle);
    }

    /// Merged intervals over all indexes once settled. Before that, an upper bound.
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
            for (start, end) in intervals.ranges.into_iter().chain(intervals.fresh) {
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
        set.settle();
        assert_eq!(set.len(), 3);
        set.insert(range(b"b", Some(b"c")));
        set.settle();
        assert_eq!(set.len(), 2);
        set.insert(range(b"d", Some(b"g")));
        set.settle();
        assert_eq!(set.len(), 1);
        assert!(set.contains(b"a") && set.contains(b"gz"));
        assert!(!set.contains(b"h"));
        set.insert(range(b"x", None));
        set.insert(range(b"z", Some(b"zz")));
        set.settle();
        assert_eq!(set.len(), 2);
        assert!(set.contains(&[255, 255]));
    }

    #[test]
    fn a_covered_interval_leaves_the_set_as_it_was() {
        let mut set = IntervalSet::default();
        set.insert(range(b"b", Some(b"f")));
        set.insert(range(b"x", None));
        set.settle();
        let before = set.clone();
        set.insert(range(b"c", Some(b"d")));
        set.insert(range(b"b", Some(b"f")));
        set.insert(range(b"y", Some(b"z")));
        set.insert(range(b"y", None));
        assert_eq!(set.len(), 2, "a covered interval is not buffered");
        assert_eq!(set, before);
        set.insert(range(b"e", Some(b"g")));
        set.settle();
        assert_eq!(set.iter().next(), Some((&b"b"[..], Some(&b"g"[..]))));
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
        for round in 0..200 {
            let mut set = IntervalSet::default();
            let mut list = Vec::new();
            let count = if round % 4 == 0 { 100 } else { 12 };
            for _ in 0..count {
                let (a, b) = (next(), next());
                let interval = if b == 39 {
                    range(&[a], None)
                } else {
                    range(&[a], Some(&[b]))
                };
                list.push(interval.clone());
                set.insert(interval);
            }
            let probe = |set: &IntervalSet| {
                for key in 0..41u8 {
                    let expected = list.iter().any(|interval| interval.contains(&[key]));
                    assert_eq!(set.contains(&[key]), expected, "{key} in {list:?}");
                    let (from, to) = ([key], [key.saturating_add(3)]);
                    let expected = list.iter().any(|interval| {
                        let end = interval.end.as_deref();
                        end.is_none_or(|end| interval.start.as_slice() < end)
                            && interval.start.as_slice() < &to[..]
                            && interval.end.as_deref().is_none_or(|end| &from[..] < end)
                    });
                    assert_eq!(
                        set.overlaps_range(&from, Some(&to)),
                        expected,
                        "{key} in {list:?}"
                    );
                }
            };
            probe(&set);
            set.settle();
            probe(&set);
            let ranges: Vec<_> = set.iter().collect();
            for pair in ranges.windows(2) {
                let end = pair[0].1.expect("only the last range is open");
                assert!(end < pair[1].0, "{ranges:?}");
            }
        }
    }
}
