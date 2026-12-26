//! The change feed: the commits after a checkpoint, in commit order, read from the log.
//!
//! The document log and the index log commit in the same SQL transaction as the data, and each row
//! carries its commit timestamp. One writer for each database and the published snapshot make the
//! log gap-free below that snapshot, so a reader that stops there never misses a commit and never
//! sees one twice when it resumes from the checkpoint it was given. The log is the outbox.
//!
//! The bound is the snapshot of the [`Database`] the reader is given: on the writer, the commits
//! that are durable and published in order; on a replica, what its last refresh applied. Reading
//! takes no lock that a commit waits for.

use std::collections::BTreeMap;

use refhir_persistence::{DocumentLogEntry, PersistError, TimestampRange};
use refhir_types::{DocumentId, IndexId, Order, Timestamp};

use crate::Database;

/// The most log reads one call makes. A stretch of the log with no documents (index backfills) is
/// read a window at a time, so this bounds what one call costs there.
const MAX_WINDOWS: usize = 16;

/// One commit, as the log holds it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Change {
    pub ts: Timestamp,
    /// The commit before this one in the batch, or the checkpoint the read started after, so
    /// that a sink can check for a gap.
    pub prev_ts: Timestamp,
    /// In the order the log holds them: by resource type, then id.
    pub documents: Vec<DocumentLogEntry>,
    /// Each index row the commit wrote: the index, the key, and the document the key now points
    /// to, or `None` where the key stopped applying. Empty unless [`ReadLimits::index_writes`]
    /// asked for them.
    pub index_writes: Vec<(IndexId, Vec<u8>, Option<DocumentId>)>,
}

/// What one read returned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Batch {
    pub changes: Vec<Change>,
    /// The next checkpoint. Every commit at or below it and after the checkpoint read from is in
    /// `changes`, or wrote no document (and no index row, where those were asked for).
    pub through: Timestamp,
    /// The snapshot the read stopped at. `through == watermark` means the reader is caught up.
    pub watermark: Timestamp,
}

impl Batch {
    pub fn caught_up(&self) -> bool {
        self.through >= self.watermark
    }
}

#[derive(Clone, Copy, Debug)]
pub struct ReadLimits {
    /// The most documents one read returns. A commit is never split: one larger than this is
    /// returned whole, alone.
    pub max_documents: usize,
    /// Also load the index rows each commit wrote, and return the commits that wrote only those.
    pub index_writes: bool,
}

impl Default for ReadLimits {
    fn default() -> Self {
        Self {
            max_documents: 1000,
            index_writes: false,
        }
    }
}

/// The commits after `after`, up to the snapshot of `db`, in commit order.
pub fn read(db: &Database, after: Timestamp, limits: ReadLimits) -> Result<Batch, PersistError> {
    let watermark = db.latest_ts();
    let reader = db.reader();
    let max = limits.max_documents.max(1);
    let mut through = after;
    let mut changes: Vec<Change> = Vec::new();
    let mut documents = 0usize;
    let mut windows = 0;
    while through < watermark && documents < max && windows < MAX_WINDOWS {
        windows += 1;
        let start = succ(through)?;
        let span = (max - documents) as u64;
        let end = Timestamp::from_u64(start.as_u64().saturating_add(span))
            .unwrap_or(Timestamp::MAX_PERSISTED)
            .min(succ(watermark)?);
        let rows = reader.load_documents(
            TimestampRange {
                start_inclusive: start,
                end_exclusive: end,
            },
            Order::Asc,
        )?;
        let mut cut = None;
        for (ts, commit) in group_by_ts(rows) {
            if documents > 0 && documents + commit.len() > max {
                cut = Some(ts);
                break;
            }
            documents += commit.len();
            changes.push(Change {
                ts,
                prev_ts: Timestamp::ZERO,
                documents: commit,
                index_writes: Vec::new(),
            });
        }
        match cut {
            Some(ts) => {
                through = pred(ts);
                break;
            }
            None => through = pred(end),
        }
    }
    if limits.index_writes && through > after {
        changes = with_index_writes(db, after, through, changes)?;
    }
    let mut prev = after;
    for change in &mut changes {
        change.prev_ts = prev;
        prev = change.ts;
    }
    Ok(Batch {
        changes,
        through,
        watermark,
    })
}

/// `changes` with the index rows of each commit in `(after, through]`, and a change for each
/// commit that wrote only index rows.
fn with_index_writes(
    db: &Database,
    after: Timestamp,
    through: Timestamp,
    changes: Vec<Change>,
) -> Result<Vec<Change>, PersistError> {
    let rows = db.reader().load_index_writes(TimestampRange {
        start_inclusive: succ(after)?,
        end_exclusive: succ(through)?,
    })?;
    let mut by_ts: BTreeMap<Timestamp, Change> = changes
        .into_iter()
        .map(|change| (change.ts, change))
        .collect();
    for row in rows {
        by_ts
            .entry(row.ts)
            .or_insert_with(|| Change {
                ts: row.ts,
                prev_ts: Timestamp::ZERO,
                documents: Vec::new(),
                index_writes: Vec::new(),
            })
            .index_writes
            .push((row.index_id, row.key, row.value));
    }
    Ok(by_ts.into_values().collect())
}

fn group_by_ts(rows: Vec<DocumentLogEntry>) -> Vec<(Timestamp, Vec<DocumentLogEntry>)> {
    let mut groups: Vec<(Timestamp, Vec<DocumentLogEntry>)> = Vec::new();
    for row in rows {
        match groups.last_mut() {
            Some((ts, commit)) if *ts == row.ts => commit.push(row),
            _ => groups.push((row.ts, vec![row])),
        }
    }
    groups
}

fn succ(ts: Timestamp) -> Result<Timestamp, PersistError> {
    ts.succ()
        .map_err(|_| PersistError::Definite("timestamp overflow".into()))
}

/// `ts - 1`. Never called with zero: a commit timestamp or a window end is at least 1.
fn pred(ts: Timestamp) -> Timestamp {
    Timestamp::from_u64(ts.as_u64().saturating_sub(1)).unwrap_or(Timestamp::ZERO)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use refhir_sqlite::SqlitePersistence;
    use refhir_types::{exact_key, TabletId};
    use serde_json::json;

    use super::*;
    use crate::{Delete, Put};

    fn put(db: &Database, tablet: &str, ids: &[&str]) -> Timestamp {
        let mut tx = db.begin();
        for id in ids {
            let key = (IndexId::new(format!("{tablet}/by_id")), exact_key(id));
            let prev = tx
                .get(&TabletId::new(tablet), id, &key.0)
                .unwrap()
                .and_then(|stored| stored.ts);
            tx.stage_put(Put {
                tablet: TabletId::new(tablet),
                id: (*id).into(),
                json: json!({"resourceType": tablet, "id": id}),
                new_keys: vec![key.clone()],
                old_keys: if prev.is_some() { vec![key] } else { vec![] },
                prev_ts: prev,
            })
            .unwrap();
        }
        db.commit(tx).unwrap()
    }

    fn memory() -> Database {
        Database::open(Arc::new(SqlitePersistence::open_in_memory().unwrap())).unwrap()
    }

    #[test]
    fn a_batch_never_splits_a_commit_and_resumes_where_it_stopped() {
        let db = memory();
        let one = put(&db, "Patient", &["a"]);
        let three = put(&db, "Patient", &["b", "c", "d"]);
        let last = put(&db, "Patient", &["e"]);
        let limits = ReadLimits {
            max_documents: 2,
            index_writes: false,
        };
        let first = read(&db, Timestamp::ZERO, limits).unwrap();
        assert_eq!(
            first.changes.iter().map(|c| c.ts).collect::<Vec<_>>(),
            [one]
        );
        assert_eq!(first.through, pred(three));
        let second = read(&db, first.through, limits).unwrap();
        assert_eq!(
            second.changes.len(),
            1,
            "a commit larger than the limit is whole"
        );
        assert_eq!(second.changes[0].documents.len(), 3);
        assert_eq!(second.changes[0].prev_ts, first.through);
        let third = read(&db, second.through, limits).unwrap();
        assert_eq!(third.changes[0].ts, last);
        assert!(third.caught_up());
        assert!(read(&db, third.through, limits).unwrap().changes.is_empty());
    }

    #[test]
    fn index_rows_come_with_their_commit_when_asked_for() {
        let db = memory();
        let ts = put(&db, "Patient", &["a"]);
        let mut tx = db.begin();
        tx.stage_delete(Delete {
            tablet: TabletId::new("Patient"),
            id: "a".into(),
            old_keys: vec![(IndexId::new("Patient/by_id"), exact_key("a"))],
            prev_ts: ts,
        })
        .unwrap();
        let deleted = db.commit(tx).unwrap();
        let batch = read(
            &db,
            Timestamp::ZERO,
            ReadLimits {
                max_documents: 10,
                index_writes: true,
            },
        )
        .unwrap();
        assert_eq!(batch.changes.len(), 2);
        assert_eq!(
            batch.changes[0].index_writes,
            [(
                IndexId::new("Patient/by_id"),
                exact_key("a"),
                Some(DocumentId::new(TabletId::new("Patient"), "a"))
            )]
        );
        assert_eq!(batch.changes[1].ts, deleted);
        assert!(batch.changes[1].documents[0].deleted());
        assert_eq!(
            batch.changes[1].index_writes,
            [(IndexId::new("Patient/by_id"), exact_key("a"), None)]
        );
    }
}
