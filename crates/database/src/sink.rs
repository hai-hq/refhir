//! Followers of the change feed, and the driver that gives each one the commits after its
//! checkpoint.
//!
//! A sink keeps its checkpoint in `feed_checkpoints`, under its name, unless it can store it with
//! its own data. A sink may also keep rows under `<name>/`, for state it needs to resume (R4
//! Subscription delivery keeps one for each Subscription that has notifications still to send).
//! The driver runs only in the process that holds the writer lease, and a fenced write refuses a
//! process that lost it, so a new primary resumes from what the old one stored.

use std::collections::BTreeMap;

use refhir_persistence::PersistError;
use refhir_types::Timestamp;

use crate::feed::{self, Batch, ReadLimits};
use crate::Database;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SinkError(pub String);

impl std::fmt::Display for SinkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SinkError {}

impl From<PersistError> for SinkError {
    fn from(error: PersistError) -> Self {
        SinkError(error.to_string())
    }
}

/// Something that follows the commits: a search index, an event stream, R4 Subscription delivery.
pub trait ChangeSink: Send + Sync {
    fn name(&self) -> &str;
    /// The last commit the sink holds. `None` starts it at the published watermark.
    fn checkpoint(&self) -> Result<Option<Timestamp>, SinkError>;
    /// Applies the commits of `batch` in order, and returns the new checkpoint, at most
    /// `batch.through`. It must be idempotent: the same commit can come again after a restart.
    fn apply(&self, batch: &Batch) -> Result<Timestamp, SinkError>;
}

/// What one step of the driver did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Step {
    pub from: Timestamp,
    pub checkpoint: Timestamp,
    pub watermark: Timestamp,
    pub changes: usize,
}

impl Step {
    pub fn caught_up(&self) -> bool {
        self.checkpoint >= self.watermark
    }
}

/// Reads the commits after the sink's checkpoint, up to the published watermark, and applies them.
/// On an error the checkpoint stays, and the next step reads the same commits again.
pub fn step(db: &Database, sink: &dyn ChangeSink, limits: ReadLimits) -> Result<Step, SinkError> {
    let from = match sink.checkpoint()? {
        Some(from) => from,
        None => db.latest_ts(),
    };
    let batch = feed::read(db, from, limits)?;
    let changes = batch.changes.len();
    let watermark = batch.watermark;
    let checkpoint = if batch.through > from {
        sink.apply(&batch)?.min(batch.through)
    } else {
        from
    };
    Ok(Step {
        from,
        checkpoint,
        watermark,
        changes,
    })
}

/// A sink's rows in `feed_checkpoints`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Stored {
    /// The row under the sink's name.
    pub checkpoint: Option<Timestamp>,
    /// The rows under `<name>/`, by what follows the slash.
    pub parts: BTreeMap<String, Timestamp>,
}

impl Stored {
    pub fn load(db: &Database, sink: &str) -> Result<Stored, PersistError> {
        let mut stored = Stored::default();
        let prefix = format!("{sink}/");
        for (name, ts) in db.persistence.load_feed_checkpoints(sink)? {
            if name == sink {
                stored.checkpoint = Some(ts);
            } else if let Some(part) = name.strip_prefix(&prefix) {
                stored.parts.insert(part.to_string(), ts);
            }
        }
        Ok(stored)
    }

    /// Writes `self` in place of `before`, in one transaction, and only what differs. Refused on a
    /// replica, and on a process that lost the writer lease.
    pub fn save(&self, db: &Database, sink: &str, before: &Stored) -> Result<(), PersistError> {
        if db.is_read_only() {
            return Err(PersistError::Definite(
                "a replica does not write feed checkpoints".into(),
            ));
        }
        let mut set = Vec::new();
        if let Some(ts) = self.checkpoint.filter(|ts| before.checkpoint != Some(*ts)) {
            set.push((sink.to_string(), ts));
        }
        for (part, ts) in &self.parts {
            if before.parts.get(part) != Some(ts) {
                set.push((format!("{sink}/{part}"), *ts));
            }
        }
        let mut remove: Vec<String> = before
            .parts
            .keys()
            .filter(|part| !self.parts.contains_key(*part))
            .map(|part| format!("{sink}/{part}"))
            .collect();
        if self.checkpoint.is_none() && before.checkpoint.is_some() {
            remove.push(sink.to_string());
        }
        db.persistence.write_feed_checkpoints(&set, &remove)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use refhir_sqlite::SqlitePersistence;
    use refhir_types::{exact_key, IndexId, TabletId};
    use serde_json::json;

    use super::*;
    use crate::Put;

    fn put(db: &Database, id: &str) -> Timestamp {
        let mut tx = db.begin();
        tx.stage_put(Put {
            tablet: TabletId::new("Patient"),
            id: id.into(),
            json: json!({"resourceType": "Patient", "id": id}),
            new_keys: vec![(IndexId::new("Patient/by_id"), exact_key(id))],
            old_keys: vec![],
            prev_ts: None,
        })
        .unwrap();
        db.commit(tx).unwrap()
    }

    /// Keeps its checkpoint in `feed_checkpoints`, as a sink with no store of its own does.
    struct Recorder {
        db: Arc<Database>,
        seen: Mutex<Vec<Timestamp>>,
        fail: Mutex<bool>,
    }

    impl ChangeSink for Recorder {
        fn name(&self) -> &str {
            "recorder"
        }

        fn checkpoint(&self) -> Result<Option<Timestamp>, SinkError> {
            Ok(Stored::load(&self.db, "recorder")?.checkpoint)
        }

        fn apply(&self, batch: &Batch) -> Result<Timestamp, SinkError> {
            if *self.fail.lock().unwrap() {
                return Err(SinkError("down".into()));
            }
            self.seen
                .lock()
                .unwrap()
                .extend(batch.changes.iter().map(|change| change.ts));
            let before = Stored::load(&self.db, "recorder")?;
            let after = Stored {
                checkpoint: Some(batch.through),
                ..before.clone()
            };
            after.save(&self.db, "recorder", &before)?;
            Ok(batch.through)
        }
    }

    #[test]
    fn a_sink_resumes_from_its_stored_checkpoint_and_retries_a_failed_batch() {
        let persistence = Arc::new(SqlitePersistence::open_in_memory().unwrap());
        let db = Arc::new(Database::open(persistence).unwrap());
        let sink = Recorder {
            db: db.clone(),
            seen: Mutex::default(),
            fail: Mutex::new(false),
        };
        let start = Stored {
            checkpoint: Some(db.latest_ts()),
            parts: BTreeMap::new(),
        };
        start.save(&db, "recorder", &Stored::default()).unwrap();
        let one = put(&db, "a");
        let two = put(&db, "b");
        *sink.fail.lock().unwrap() = true;
        assert!(step(&db, &sink, ReadLimits::default()).is_err());
        *sink.fail.lock().unwrap() = false;
        let done = step(&db, &sink, ReadLimits::default()).unwrap();
        assert!(done.caught_up());
        assert_eq!(*sink.seen.lock().unwrap(), [one, two]);
        let three = put(&db, "c");
        step(&db, &sink, ReadLimits::default()).unwrap();
        assert_eq!(*sink.seen.lock().unwrap(), [one, two, three]);
        assert_eq!(
            Stored::load(&db, "recorder").unwrap().checkpoint,
            Some(three)
        );
    }

    #[test]
    fn parts_are_written_and_removed_with_the_checkpoint() {
        let persistence = Arc::new(SqlitePersistence::open_in_memory().unwrap());
        let db = Database::open(persistence).unwrap();
        let ts = |n| Timestamp::from_u64(n).unwrap();
        let first = Stored {
            checkpoint: Some(ts(9)),
            parts: [("x".to_string(), ts(3)), ("y".to_string(), ts(4))].into(),
        };
        first.save(&db, "subs", &Stored::default()).unwrap();
        // Another sink whose name starts the same is not this one's.
        let other = Stored {
            checkpoint: Some(ts(1)),
            parts: BTreeMap::new(),
        };
        other.save(&db, "subscriber", &Stored::default()).unwrap();
        assert_eq!(Stored::load(&db, "subs").unwrap(), first);
        let second = Stored {
            checkpoint: Some(ts(12)),
            parts: [("y".to_string(), ts(10))].into(),
        };
        second.save(&db, "subs", &first).unwrap();
        assert_eq!(Stored::load(&db, "subs").unwrap(), second);
        assert_eq!(Stored::load(&db, "subscriber").unwrap(), other);
    }
}
