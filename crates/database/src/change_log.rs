//! Which documents each published commit changed, for a live query that applies changes to the
//! result it has instead of running again.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;

use refhir_types::{TabletId, Timestamp};

/// The most documents kept, over all commits. The oldest commits are forgotten first, and a range
/// that reaches back past them is unknown.
const KEPT: usize = 1 << 18;

/// The documents of one commit, or nothing when the commit came from another process.
#[derive(Clone, Debug)]
enum Commit {
    Known(Vec<Written>),
    Unknown,
}

impl Commit {
    fn size(&self) -> usize {
        match self {
            Self::Known(written) => written.len().max(1),
            Self::Unknown => 1,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Written {
    pub tablet: TabletId,
    pub id: String,
    /// Index rows only: the document is as it was, but what a search finds may not be.
    pub index_only: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct ChangeLog {
    commits: BTreeMap<Timestamp, Commit>,
    /// Everything after this is in `commits`.
    horizon: Timestamp,
    /// The documents `commits` holds, with each commit counted as one at least.
    held: usize,
}

impl ChangeLog {
    pub fn new(latest: Timestamp) -> Self {
        Self {
            commits: BTreeMap::new(),
            horizon: latest,
            held: 0,
        }
    }

    pub fn known(&mut self, ts: Timestamp, written: Vec<Written>) {
        self.push(ts, Commit::Known(written));
    }

    pub fn unknown(&mut self, ts: Timestamp) {
        self.push(ts, Commit::Unknown);
    }

    fn push(&mut self, ts: Timestamp, commit: Commit) {
        self.held += commit.size();
        self.commits.insert(ts, commit);
        while self.held > KEPT {
            let Some((oldest, commit)) = self.commits.pop_first() else {
                break;
            };
            self.held -= commit.size();
            self.horizon = oldest;
        }
    }

    /// The ids of `tablet` whose documents commits in `(from, to]` created, updated, or deleted.
    /// `None` when that cannot be told: the range starts before the horizon, a commit in it came
    /// from another process, or one wrote index rows of `tablet` alone.
    pub fn changed(
        &self,
        tablet: &TabletId,
        from: Timestamp,
        to: Timestamp,
    ) -> Option<BTreeSet<String>> {
        if from < self.horizon {
            return None;
        }
        let mut ids = BTreeSet::new();
        for (_, commit) in self
            .commits
            .range((Bound::Excluded(from), Bound::Included(to)))
        {
            let Commit::Known(written) = commit else {
                return None;
            };
            for write in written.iter().filter(|write| &write.tablet == tablet) {
                if write.index_only {
                    return None;
                }
                ids.insert(write.id.clone());
            }
        }
        Some(ids)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(value: u64) -> Timestamp {
        Timestamp::from_u64(value).unwrap()
    }

    fn write(tablet: &str, id: &str, index_only: bool) -> Written {
        Written {
            tablet: TabletId::new(tablet),
            id: id.into(),
            index_only,
        }
    }

    #[test]
    fn a_range_lists_the_ids_of_one_tablet() {
        let mut log = ChangeLog::new(ts(10));
        log.known(
            ts(11),
            vec![write("Patient", "a", false), write("Group", "g", false)],
        );
        log.known(ts(12), vec![write("Patient", "b", false)]);
        log.known(ts(13), vec![write("Patient", "c", false)]);
        let patient = TabletId::new("Patient");
        let ids = log.changed(&patient, ts(10), ts(12)).unwrap();
        assert_eq!(ids.into_iter().collect::<Vec<_>>(), ["a", "b"]);
        assert!(log.changed(&patient, ts(13), ts(13)).unwrap().is_empty());
    }

    #[test]
    fn a_range_is_unknown_past_the_horizon_or_with_a_commit_it_cannot_list() {
        let mut log = ChangeLog::new(ts(10));
        let patient = TabletId::new("Patient");
        assert!(log.changed(&patient, ts(9), ts(10)).is_none());
        log.unknown(ts(11));
        assert!(log.changed(&patient, ts(10), ts(11)).is_none());
        assert!(log.changed(&patient, ts(11), ts(11)).is_some());
        log.known(ts(12), vec![write("Patient", "a", true)]);
        assert!(log.changed(&patient, ts(11), ts(12)).is_none());
        // Index rows of another tablet do not matter.
        assert!(log
            .changed(&TabletId::new("Group"), ts(11), ts(12))
            .is_some());
    }

    #[test]
    fn the_oldest_commits_are_let_go() {
        let mut log = ChangeLog::new(ts(1));
        let patient = TabletId::new("Patient");
        for at in 2..(KEPT as u64 + 4) {
            log.known(ts(at), vec![write("Patient", "a", false)]);
        }
        assert!(log.changed(&patient, ts(1), ts(5)).is_none());
        assert!(log.changed(&patient, ts(4), ts(5)).is_some());
    }
}
