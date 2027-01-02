//! Read set.
//!
//! Each read records index intervals. A later write conflicts when one of its
//! index keys falls inside an interval. A read adds its interval to a small buffer.
//! The buffer is sorted and merged into a B-tree of the intervals of its index in
//! batches, and before a commit checks it. A merge costs O(log n) for each buffered
//! interval, whatever the size of the set, and a key is checked with one search.

use std::collections::BTreeMap;
use std::ops::Bound::{Excluded, Included, Unbounded};

use refhir_types::{IndexId, Interval};

/// Start and exclusive end. `None` is no end.
type Range = (Vec<u8>, Option<Vec<u8>>);

/// Buffered intervals that start a merge. Lookups scan the buffer.
const SETTLE_AT: usize = 64;

#[cfg(test)]
thread_local! {
    static VISITS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Counts ranges that a merge or a lookup touches, for tests.
#[inline]
fn visit(_ranges: usize) {
    #[cfg(test)]
    VISITS.with(|visits| visits.set(visits.get() + _ranges as u64));
}

/// Intervals on one index.
#[derive(Clone, Debug, Default)]
pub struct IntervalSet {
    /// Start to exclusive end. Disjoint, and no two touch.
    ranges: BTreeMap<Vec<u8>, Option<Vec<u8>>>,
    /// Recorded since the last `settle`, in read order. Fewer than `SETTLE_AT`.
    fresh: Vec<Range>,
}

impl IntervalSet {
    pub fn insert(&mut self, interval: Interval) {
        let Interval { start, end } = interval;
        if end.as_deref().is_some_and(|end| end <= start.as_slice()) {
            return;
        }
        if let Some((_, to)) = self.last_from(&start) {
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
        if self.fresh.len() >= SETTLE_AT {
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
        for (start, end) in fresh.drain(..) {
            self.merge(start, end);
        }
        self.fresh = fresh;
    }

    fn merge(&mut self, start: Vec<u8>, mut end: Option<Vec<u8>>) {
        visit(1);
        let grows = self
            .last_from(&start)
            .is_some_and(|(_, to)| to.as_deref().is_none_or(|to| to >= start.as_slice()));
        // Later ranges that the interval meets or touches join it.
        while let Some(from) = self
            .ranges
            .range::<[u8], _>((Excluded(start.as_slice()), Unbounded))
            .next()
            .filter(|(from, _)| end.as_deref().is_none_or(|end| from.as_slice() <= end))
            .map(|(from, _)| from.clone())
        {
            visit(1);
            let to = self.ranges.remove(&from).expect("a range found above");
            end = max_end(end, to);
        }
        if grows {
            let (_, to) = self
                .ranges
                .range_mut::<[u8], _>((Unbounded, Included(start.as_slice())))
                .next_back()
                .expect("the range before");
            *to = max_end(to.take(), end);
        } else {
            self.ranges.insert(start, end);
        }
    }

    /// The range that starts last at or before `key`.
    fn last_from(&self, key: &[u8]) -> Option<(&Vec<u8>, &Option<Vec<u8>>)> {
        self.ranges
            .range::<[u8], _>((Unbounded, Included(key)))
            .next_back()
    }

    pub fn contains(&self, key: &[u8]) -> bool {
        visit(1 + self.fresh.len());
        let settled = self
            .last_from(key)
            .is_some_and(|(from, to)| within(key, from, to.as_deref()));
        settled
            || self
                .fresh
                .iter()
                .any(|(from, to)| within(key, from, to.as_deref()))
    }

    /// Whether `[start, end)` meets an interval.
    pub fn overlaps_range(&self, start: &[u8], end: Option<&[u8]>) -> bool {
        visit(1 + self.fresh.len());
        let before_end = |from: &[u8]| end.is_none_or(|end| from < end);
        let settled = self
            .last_from(start)
            .is_some_and(|(from, to)| within(start, from, to.as_deref()))
            || self
                .ranges
                .range::<[u8], _>((Excluded(start), Unbounded))
                .next()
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
        let settled = self.ranges.iter();
        let fresh = self.fresh.iter().map(|(start, end)| (start, end));
        settled
            .chain(fresh)
            .map(|(start, end)| (start.as_slice(), end.as_deref()))
    }
}

impl PartialEq for IntervalSet {
    fn eq(&self, other: &Self) -> bool {
        if self.fresh.is_empty() && other.fresh.is_empty() {
            return self.ranges == other.ranges;
        }
        let settled = |set: &Self| {
            let mut set = set.clone();
            set.settle();
            set.ranges
        };
        settled(self) == settled(other)
    }
}

impl Eq for IntervalSet {}

fn within(key: &[u8], start: &[u8], end: Option<&[u8]>) -> bool {
    start <= key && end.is_none_or(|end| key < end)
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

    /// Near the range limit a transaction merges its read set after most reads, as
    /// `Transaction::record_read` does. A lookup scans at most the buffer, and a merge touches a
    /// few ranges for each interval, whatever the size of the set.
    #[test]
    fn work_near_the_range_limit_grows_with_the_reads() {
        const LIMIT: usize = 4_096;
        let key = |n: usize| (2 * n as u32).to_be_bytes().to_vec();
        let mut set = IntervalSet::default();
        let record = |set: &mut IntervalSet, interval: Interval| {
            let probe = interval.start.clone();
            set.insert(interval);
            if set.len() > LIMIT {
                set.settle();
                assert!(set.len() <= LIMIT, "the reads stay under the limit");
            }
            assert!(set.contains(&probe));
        };
        VISITS.with(|visits| visits.set(0));
        for n in 0..LIMIT - 1 {
            record(&mut set, Interval::point(key(n)));
        }
        // Each read extends a range it touches, so the merged count stays one under the limit.
        for n in 0..LIMIT - 1 {
            let mut start = key(n);
            start.push(0);
            let mut end = start.clone();
            end.push(0);
            record(&mut set, range(&start, Some(&end)));
        }
        set.settle();
        assert_eq!(set.len(), LIMIT - 1);
        let reads = 2 * (LIMIT - 1) as u64;
        let visits = VISITS.with(std::cell::Cell::get);
        let bound = (SETTLE_AT as u64 + 4) * reads;
        assert!(visits <= bound, "{visits} visits for {reads} reads");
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
