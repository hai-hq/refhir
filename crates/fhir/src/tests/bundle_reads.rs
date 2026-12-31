//! What a transaction bundle asks of storage does not grow with its entries.
//!
//! Each call to the store is a round trip on Postgres. A bundle of a thousand PUTs used to read
//! each id once or twice and each reference again, one call at a time; now what the entries name
//! by id is read in one call before they are applied, and the commit is one write.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use refhir_database::Database;
use refhir_persistence::{
    ConflictStrategy, DocumentLogEntry, IndexScanEntry, IndexScanRow, PersistError, Persistence,
    PersistenceGlobalKey, PersistenceIndexEntry, PersistenceReader, TimestampRange,
};
use refhir_sqlite::SqlitePersistence;
use refhir_types::{DocumentId, IndexId, Interval, Order, Timestamp};
use serde_json::{json, Value};

use crate::catalog::Catalog;
use crate::package::{install_package_dir, minir4_dir};
use crate::run::run;

/// SQLite, counting the calls made to it.
#[derive(Clone)]
pub(super) struct Counting {
    pub(super) store: SqlitePersistence,
    pub(super) reads: Arc<AtomicUsize>,
    pub(super) writes: Arc<AtomicUsize>,
}

impl Counting {
    fn read(&self) {
        self.reads.fetch_add(1, Ordering::SeqCst);
    }
}

impl PersistenceReader for Counting {
    fn load_documents(
        &self,
        range: TimestampRange,
        order: Order,
    ) -> Result<Vec<DocumentLogEntry>, PersistError> {
        self.read();
        self.store.load_documents(range, order)
    }
    fn latest_document(
        &self,
        id: &DocumentId,
        snapshot: Timestamp,
    ) -> Result<Option<DocumentLogEntry>, PersistError> {
        self.read();
        self.store.latest_document(id, snapshot)
    }
    fn latest_documents(
        &self,
        ids: &[DocumentId],
        snapshot: Timestamp,
    ) -> Result<Vec<Option<DocumentLogEntry>>, PersistError> {
        self.read();
        self.store.latest_documents(ids, snapshot)
    }
    fn previous_revision(
        &self,
        id: &DocumentId,
        at: Timestamp,
    ) -> Result<Option<DocumentLogEntry>, PersistError> {
        self.read();
        self.store.previous_revision(id, at)
    }
    fn exact_revision(
        &self,
        id: &DocumentId,
        ts: Timestamp,
    ) -> Result<Option<DocumentLogEntry>, PersistError> {
        self.read();
        self.store.exact_revision(id, ts)
    }
    fn document_history(
        &self,
        id: &DocumentId,
        snapshot: Timestamp,
    ) -> Result<Vec<DocumentLogEntry>, PersistError> {
        self.read();
        self.store.document_history(id, snapshot)
    }
    fn index_scan(
        &self,
        index_id: &IndexId,
        read_timestamp: Timestamp,
        interval: &Interval,
        order: Order,
    ) -> Result<Vec<IndexScanRow>, PersistError> {
        self.read();
        self.store
            .index_scan(index_id, read_timestamp, interval, order)
    }
    fn index_scan_ranges(
        &self,
        index_id: &IndexId,
        read_timestamp: Timestamp,
        intervals: &[Interval],
    ) -> Result<Vec<Vec<IndexScanRow>>, PersistError> {
        self.read();
        self.store
            .index_scan_ranges(index_id, read_timestamp, intervals)
    }
    fn index_scan_ids(
        &self,
        index_id: &IndexId,
        read_timestamp: Timestamp,
        interval: &Interval,
        order: Order,
        limit: Option<usize>,
    ) -> Result<Vec<IndexScanEntry>, PersistError> {
        self.read();
        self.store
            .index_scan_ids(index_id, read_timestamp, interval, order, limit)
    }
    fn index_scan_ids_counted(
        &self,
        index_id: &IndexId,
        read_timestamp: Timestamp,
        interval: &Interval,
        limit: usize,
    ) -> Result<Option<(Vec<IndexScanEntry>, usize)>, PersistError> {
        self.read();
        self.store
            .index_scan_ids_counted(index_id, read_timestamp, interval, limit)
    }
    fn get_persistence_global(
        &self,
        key: PersistenceGlobalKey,
    ) -> Result<Option<Value>, PersistError> {
        self.read();
        self.store.get_persistence_global(key)
    }
    fn max_ts(&self) -> Result<Option<Timestamp>, PersistError> {
        self.read();
        self.store.max_ts()
    }
    fn load_index_writes(
        &self,
        range: TimestampRange,
    ) -> Result<Vec<PersistenceIndexEntry>, PersistError> {
        self.read();
        self.store.load_index_writes(range)
    }
}

impl Persistence for Counting {
    fn caches_reads(&self) -> bool {
        false
    }
    fn is_fresh(&self) -> bool {
        self.store.is_fresh()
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
        self.writes.fetch_add(1, Ordering::SeqCst);
        self.store.write(documents, indexes, conflict_strategy)
    }
    fn write_persistence_global(
        &self,
        key: PersistenceGlobalKey,
        value: &Value,
    ) -> Result<(), PersistError> {
        self.store.write_persistence_global(key, value)
    }
}

/// A Patient, and `n` Observations of it, all by PUT under ids that are not in use.
pub(super) fn bundle(tag: &str, n: usize) -> Value {
    let patient = format!("{tag}-patient");
    let mut entries = vec![json!({
        "request": {"method": "PUT", "url": format!("Patient/{patient}")},
        "resource": {"resourceType": "Patient", "id": patient, "active": true}
    })];
    for at in 0..n {
        let id = format!("{tag}-obs-{at}");
        entries.push(json!({
            "request": {"method": "PUT", "url": format!("Observation/{id}")},
            "resource": {
                "resourceType": "Observation", "id": id, "status": "final",
                "code": {"text": "pulse"}, "subject": {"reference": format!("Patient/{patient}")},
                "effectiveDateTime": "2026-12-08"
            }
        }));
    }
    json!({"resourceType": "Bundle", "type": "transaction", "entry": entries})
}

#[test]
fn a_transaction_bundle_reads_storage_the_same_number_of_times_whatever_its_size() {
    let store = SqlitePersistence::open_in_memory().unwrap();
    let counting = Counting {
        store: store.clone(),
        reads: Arc::default(),
        writes: Arc::default(),
    };
    let db = Database::open(Arc::new(counting.clone())).unwrap();
    let catalog = std::sync::RwLock::new(Catalog::empty());
    install_package_dir(&store, &db, &catalog, minir4_dir()).unwrap();
    catalog.write().unwrap().set_update_create(true);
    let catalog = catalog.read().unwrap();

    let mut calls = Vec::new();
    for (tag, n) in [("small", 5), ("large", 200)] {
        let reads = counting.reads.load(Ordering::SeqCst);
        let writes = counting.writes.load(Ordering::SeqCst);
        let response = run(
            &db,
            &catalog,
            "Bundle/transaction",
            &json!({"resource": bundle(tag, n)}),
        )
        .expect(tag)
        .value;
        let entries = response["entry"].as_array().unwrap();
        assert_eq!(entries.len(), n + 1);
        assert!(entries
            .iter()
            .all(|entry| entry["response"]["status"] == "201 Created"));
        calls.push((
            counting.reads.load(Ordering::SeqCst) - reads,
            counting.writes.load(Ordering::SeqCst) - writes,
        ));
    }
    assert_eq!(
        calls[0], calls[1],
        "(reads, writes) for 6 and for 201 entries"
    );
    assert_eq!(calls[0].1, 1, "one commit, one write");
}
