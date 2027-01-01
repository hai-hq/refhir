//! Live document counts of each tablet, kept in memory.
//!
//! The first count of a tablet is read from storage at a snapshot. From then on, each published
//! commit adds what it created and takes away what it deleted. A count at any snapshot since the
//! first count is the first count plus the changes up to that snapshot.

use std::collections::{BTreeMap, HashMap};
use std::ops::Bound;
use std::sync::Mutex;

use refhir_types::{TabletId, Timestamp};

/// The most changes each tablet keeps apart from its base. Older ones fold into the base.
const KEPT_CHANGES: usize = 4096;

#[derive(Default)]
struct Tablet {
    /// The count at a snapshot.
    base: Option<(Timestamp, i64)>,
    /// The change each commit after the base made.
    changes: BTreeMap<Timestamp, i64>,
    /// The newest change dropped while there was no base. A base older than it would miss it.
    dropped_through: Timestamp,
}

#[derive(Default)]
pub(crate) struct TableCounts {
    tablets: Mutex<HashMap<TabletId, Tablet>>,
}

impl TableCounts {
    /// Records the changes of the commit at `ts`. Commits come in timestamp order.
    pub(crate) fn publish(&self, ts: Timestamp, changes: &[(TabletId, i64)]) {
        if changes.is_empty() {
            return;
        }
        let mut tablets = self.tablets.lock().expect("table counts");
        for (tablet, change) in changes {
            if *change == 0 {
                continue;
            }
            let entry = tablets.entry(tablet.clone()).or_default();
            *entry.changes.entry(ts).or_default() += change;
            while entry.changes.len() > KEPT_CHANGES {
                let (old, change) = entry.changes.pop_first().expect("one");
                match &mut entry.base {
                    Some((base_ts, count)) => {
                        *base_ts = old;
                        *count += change;
                    }
                    None => entry.dropped_through = old,
                }
            }
        }
    }

    /// The count at `ts`, if the counts reach back to it.
    pub(crate) fn at(&self, tablet: &TabletId, ts: Timestamp) -> Option<usize> {
        let tablets = self.tablets.lock().expect("table counts");
        let entry = tablets.get(tablet)?;
        let (base_ts, count) = entry.base?;
        if ts < base_ts {
            return None;
        }
        let changed: i64 = entry
            .changes
            .range((Bound::Excluded(base_ts), Bound::Included(ts)))
            .map(|(_, change)| *change)
            .sum();
        usize::try_from(count + changed).ok()
    }

    /// Sets the count at `ts`, read from storage, unless one is set or the changes since `ts` are
    /// no longer all kept.
    pub(crate) fn set_base(&self, tablet: &TabletId, ts: Timestamp, count: usize) {
        let mut tablets = self.tablets.lock().expect("table counts");
        let entry = tablets.entry(tablet.clone()).or_default();
        if entry.base.is_some() || ts < entry.dropped_through {
            return;
        }
        let after = ts.succ().unwrap_or(ts);
        entry.changes = entry.changes.split_off(&after);
        entry.base = Some((ts, count as i64));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(n: u64) -> Timestamp {
        Timestamp::from_u64(n).unwrap()
    }

    #[test]
    fn a_count_is_the_base_plus_the_changes_up_to_the_snapshot() {
        let counts = TableCounts::default();
        let t = TabletId::new("Patient");
        counts.publish(ts(1), &[(t.clone(), 1)]);
        assert_eq!(counts.at(&t, ts(1)), None, "no base yet");
        counts.set_base(&t, ts(1), 10);
        counts.publish(ts(2), &[(t.clone(), 2)]);
        counts.publish(ts(3), &[(t.clone(), -1)]);
        assert_eq!(counts.at(&t, ts(1)), Some(10));
        assert_eq!(counts.at(&t, ts(2)), Some(12));
        assert_eq!(counts.at(&t, ts(5)), Some(11));
        assert_eq!(counts.at(&t, ts(0)), None, "before the base");
    }

    #[test]
    fn old_changes_fold_into_the_base() {
        let counts = TableCounts::default();
        let t = TabletId::new("Patient");
        counts.set_base(&t, ts(0), 0);
        for n in 1..=(KEPT_CHANGES as u64 + 10) {
            counts.publish(ts(n), &[(t.clone(), 1)]);
        }
        let last = ts(KEPT_CHANGES as u64 + 10);
        assert_eq!(counts.at(&t, last), Some(KEPT_CHANGES + 10));
        assert_eq!(counts.at(&t, ts(1)), None, "folded away");
    }

    #[test]
    fn a_base_from_before_a_dropped_change_is_refused() {
        let counts = TableCounts::default();
        let t = TabletId::new("Patient");
        for n in 1..=(KEPT_CHANGES as u64 + 1) {
            counts.publish(ts(n), &[(t.clone(), 1)]);
        }
        counts.set_base(&t, ts(0), 0);
        assert_eq!(counts.at(&t, ts(5)), None);
        counts.set_base(&t, ts(KEPT_CHANGES as u64 + 1), 7);
        assert_eq!(counts.at(&t, ts(KEPT_CHANGES as u64 + 1)), Some(7));
    }
}
