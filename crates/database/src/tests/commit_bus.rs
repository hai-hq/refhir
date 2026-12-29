//! The four rules a reader keeps when it follows notes: a note is a hint, notes apply only in
//! order, the timer still reads, and the watermark is never passed.

use super::*;

/// A SQLite store that counts the reader's `load_index_writes` calls.
#[derive(Clone)]
struct Counting {
    inner: Arc<SqlitePersistence>,
    loads: Arc<AtomicUsize>,
}

impl Counting {
    fn open(path: &std::path::Path) -> Self {
        Self {
            inner: Arc::new(SqlitePersistence::open(path).unwrap()),
            loads: Arc::default(),
        }
    }

    fn loads(&self) -> usize {
        self.loads.load(Ordering::SeqCst)
    }
}

impl PersistenceReader for Counting {
    fn load_documents(
        &self,
        range: TimestampRange,
        order: Order,
    ) -> Result<Vec<DocumentLogEntry>, PersistError> {
        self.inner.load_documents(range, order)
    }
    fn latest_document(
        &self,
        id: &DocumentId,
        snapshot: Timestamp,
    ) -> Result<Option<DocumentLogEntry>, PersistError> {
        self.inner.latest_document(id, snapshot)
    }
    fn previous_revision(
        &self,
        id: &DocumentId,
        at: Timestamp,
    ) -> Result<Option<DocumentLogEntry>, PersistError> {
        self.inner.previous_revision(id, at)
    }
    fn exact_revision(
        &self,
        id: &DocumentId,
        ts: Timestamp,
    ) -> Result<Option<DocumentLogEntry>, PersistError> {
        self.inner.exact_revision(id, ts)
    }
    fn document_history(
        &self,
        id: &DocumentId,
        snapshot: Timestamp,
    ) -> Result<Vec<DocumentLogEntry>, PersistError> {
        self.inner.document_history(id, snapshot)
    }
    fn index_scan(
        &self,
        index_id: &IndexId,
        read_timestamp: Timestamp,
        interval: &Interval,
        order: Order,
    ) -> Result<Vec<IndexScanRow>, PersistError> {
        self.inner
            .index_scan(index_id, read_timestamp, interval, order)
    }
    fn get_persistence_global(
        &self,
        key: PersistenceGlobalKey,
    ) -> Result<Option<serde_json::Value>, PersistError> {
        self.inner.get_persistence_global(key)
    }
    fn max_ts(&self) -> Result<Option<Timestamp>, PersistError> {
        self.inner.max_ts()
    }
    fn load_index_writes(
        &self,
        range: TimestampRange,
    ) -> Result<Vec<PersistenceIndexEntry>, PersistError> {
        self.loads.fetch_add(1, Ordering::SeqCst);
        self.inner.load_index_writes(range)
    }
}

impl Persistence for Counting {
    fn is_fresh(&self) -> bool {
        self.inner.is_fresh()
    }
    fn reader(&self) -> Arc<dyn PersistenceReader> {
        Arc::new(self.clone())
    }
    fn write(
        &self,
        documents: &[DocumentLogEntry],
        indexes: &[PersistenceIndexEntry],
        conflict_strategy: ConflictStrategy,
    ) -> Result<(), PersistError> {
        self.inner.write(documents, indexes, conflict_strategy)
    }
    fn write_persistence_global(
        &self,
        key: PersistenceGlobalKey,
        value: &serde_json::Value,
    ) -> Result<(), PersistError> {
        self.inner.write_persistence_global(key, value)
    }
}

struct Pair {
    path: std::path::PathBuf,
    writer: Database,
    reader: Arc<Database>,
    store: Counting,
}

impl Pair {
    fn open(tag: &str) -> Self {
        let path = temp_path(tag);
        let writer = Database::open(Arc::new(SqlitePersistence::open(&path).unwrap())).unwrap();
        let store = Counting::open(&path);
        let reader = Arc::new(Database::open_read_only(Arc::new(store.clone())).unwrap());
        Self {
            path,
            writer,
            reader,
            store,
        }
    }

    fn put(&self, id: &str, body: &str) -> Timestamp {
        let mut tx = self.writer.begin();
        let prev = tx
            .get(&tablet(), id, &by_id())
            .unwrap()
            .and_then(|doc| doc.ts);
        put_doc(&mut tx, id, body, prev);
        self.writer.commit(tx).unwrap()
    }

    /// A live query on the reader that read document `id`.
    fn watch(&self, id: &str, query: u64) -> tokio::sync::mpsc::UnboundedReceiver<Invalidation> {
        let mut tx = self.reader.begin();
        tx.get(&tablet(), id, &by_id()).unwrap();
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        self.reader
            .subscribe(tx.read_set().clone(), tx.begin_timestamp(), query, sender)
            .unwrap();
        receiver
    }
}

impl Drop for Pair {
    fn drop(&mut self) {
        remove_db(&self.path);
    }
}

fn note(ts: Timestamp, prev_ts: Timestamp, id: &str) -> CommitNote {
    CommitNote {
        ts,
        prev_ts,
        keys: vec![(by_id(), exact_key(id))],
    }
}

/// What a live query was told, up to the commit at `last`. A reader tells its live queries of a
/// commit just after the commit becomes visible, so `wait_for_ts` can return first.
fn told_up_to(
    receiver: &mut tokio::sync::mpsc::UnboundedReceiver<Invalidation>,
    last: Timestamp,
) -> Vec<Timestamp> {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut seen = Vec::new();
    loop {
        while let Ok(event) = receiver.try_recv() {
            seen.push(event.write_ts);
        }
        if seen.last() >= Some(&last) || Instant::now() >= deadline {
            return seen;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn notes_in_commit_order_move_a_reader_without_log_reads() {
    let pair = Pair::open("notes-in-order");
    let bus = InProcessBus::new();
    assert!(pair.writer.set_commit_bus(bus.clone()));
    let mut watched = pair.watch("a", 1);
    pair.reader.start_follower(bus, Duration::from_secs(30));

    let first = pair.put("a", "one");
    let other = pair.put("b", "other");
    let last = pair.put("a", "two");
    assert!(pair.reader.wait_for_ts(last, Duration::from_secs(5)));
    assert_eq!(pair.reader.latest_ts(), last);
    assert_eq!(told_up_to(&mut watched, last), vec![first, last]);
    assert!(other > first);
    assert_eq!(pair.store.loads(), 0, "notes cover every commit");
    // The reader counts a note just after the commit it brings becomes visible.
    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        let status = pair.reader.commit_stream_status().unwrap();
        if status["notes_applied"].as_u64() >= Some(3) || Instant::now() >= deadline {
            break status;
        }
        std::thread::sleep(Duration::from_millis(1));
    };
    assert_eq!(status["notes_applied"], 3, "{status}");
    assert_eq!(status["notes_refused"], 0, "{status}");
}

#[test]
fn the_writer_notes_each_commit_after_the_one_before() {
    let pair = Pair::open("note-chain");
    let bus = InProcessBus::new();
    pair.writer.set_commit_bus(bus.clone());
    let start = pair.writer.latest_ts();
    let first = pair.put("a", "one");
    let second = pair.put("a", "two");
    let Some(Heard::Note(one)) = bus.next(Duration::ZERO) else {
        panic!("a note for the first commit");
    };
    let Some(Heard::Note(two)) = bus.next(Duration::ZERO) else {
        panic!("a note for the second commit");
    };
    assert_eq!((one.ts, one.prev_ts), (first, start));
    assert_eq!((two.ts, two.prev_ts), (second, first));
    assert_eq!(two.keys, vec![(by_id(), exact_key("a"))]);
    assert_eq!(pair.writer.recorded_published(), second);
}

#[test]
fn a_gap_makes_the_reader_read_the_log() {
    let pair = Pair::open("note-gap");
    let mut watched = pair.watch("b", 2);
    let first = pair.put("a", "one");
    let second = pair.put("b", "two");
    let third = pair.put("a", "three");
    let bus = InProcessBus::new();
    pair.reader
        .start_follower(bus.clone(), Duration::from_secs(30));

    bus.publish(note(first, Timestamp::ZERO, "a"));
    // The note for the second commit is lost.
    bus.publish(note(third, second, "a"));
    assert!(pair.reader.wait_for_ts(third, Duration::from_secs(5)));
    assert_eq!(
        told_up_to(&mut watched, second),
        vec![second],
        "the lost commit came from the log"
    );
    assert_eq!(pair.store.loads(), 1);
    let status = pair.reader.commit_stream_status().unwrap();
    assert_eq!(
        (
            status["notes_applied"].as_u64(),
            status["notes_refused"].as_u64()
        ),
        (Some(1), Some(1))
    );
}

#[test]
fn a_repeated_or_reordered_note_changes_nothing() {
    let pair = Pair::open("note-order");
    let mut watched = pair.watch("a", 3);
    let first = pair.put("a", "one");
    let second = pair.put("a", "two");
    let third = pair.put("a", "three");

    assert!(pair.reader.apply_note(note(first, Timestamp::ZERO, "a")));
    assert!(
        !pair.reader.apply_note(note(first, Timestamp::ZERO, "a")),
        "a repeat"
    );
    assert!(
        !pair.reader.apply_note(note(third, second, "a")),
        "out of order"
    );
    assert!(
        !pair.reader.apply_note(note(first, first, "a")),
        "not after its predecessor"
    );
    assert_eq!(pair.reader.latest_ts(), first);
    assert_eq!(told_up_to(&mut watched, first), vec![first]);

    // The follower reads the log for each refused note, and so reaches the newest commit.
    let bus = InProcessBus::new();
    pair.reader
        .start_follower(bus.clone(), Duration::from_secs(30));
    bus.publish(note(third, second, "a"));
    bus.publish(note(second, first, "a"));
    assert!(pair.reader.wait_for_ts(third, Duration::from_secs(5)));
    assert_eq!(told_up_to(&mut watched, third), vec![second, third]);
}

#[test]
fn the_timer_finds_a_commit_whose_note_was_lost() {
    let pair = Pair::open("note-lost");
    let mut watched = pair.watch("a", 4);
    let bus = InProcessBus::new();
    pair.reader.start_follower(bus, Duration::from_millis(50));
    // No bus on the writer: no note comes.
    let ts = pair.put("a", "one");
    assert!(pair.reader.wait_for_ts(ts, Duration::from_secs(5)));
    assert_eq!(told_up_to(&mut watched, ts), vec![ts]);
    assert!(pair.reader.commit_stream_status().unwrap()["timer_refreshes"].as_u64() >= Some(1));
}

#[test]
fn a_writer_takes_no_notes_and_a_reader_sends_none() {
    let pair = Pair::open("note-roles");
    let ts = pair.put("a", "one");
    assert!(!pair.writer.apply_note(note(ts.succ().unwrap(), ts, "a")));
    assert!(!pair.reader.set_commit_bus(InProcessBus::new()));
}
