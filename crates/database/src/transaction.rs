//! In-memory transaction.
//!
//! A transaction has a `begin_ts`, a `ReadSet` and buffered writes. Reads see `begin_ts`
//! plus this transaction's own buffer.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use refhir_persistence::{
    work, DocumentLogEntry, LogFilter, PersistError, PersistenceIndexEntry, PersistenceReader,
    TimestampRange,
};
use refhir_types::{exact_key, DocumentId, IndexId, Interval, Order, TabletId, Timestamp};
use serde_json::Value;

use crate::reads::ReadSet;

#[derive(Clone, Debug)]
pub struct Stored {
    /// `None` when this transaction staged the document and it has no commit ts yet.
    pub ts: Option<Timestamp>,
    pub prev_ts: Option<Timestamp>,
    pub json: Value,
}

#[derive(Clone, Debug)]
pub struct Scanned {
    pub key: Vec<u8>,
    pub ts: Option<Timestamp>,
    pub id: DocumentId,
    pub json: Value,
}

/// A row of an index range whose document has not been decoded yet. `P` is what the row carries
/// instead: the document's JSON text or staged value (`ScannedText`), or, for a range read without
/// the documents, `Some` value for a document this transaction staged itself and `None` for one
/// that is still in storage (`ScannedEntry`, whose `ts` is `None`: `entries_json` returns the
/// revision's own).
#[derive(Clone, Debug)]
pub struct ScannedRow<P> {
    pub key: Vec<u8>,
    pub ts: Option<Timestamp>,
    pub id: DocumentId,
    payload: P,
}

pub type ScannedText = ScannedRow<Body>;
pub type ScannedEntry = ScannedRow<Option<Value>>;

/// A document of a range read: the text storage returned, or what this transaction staged.
#[derive(Clone, Debug)]
pub enum Body {
    Text(String),
    Staged(Value),
}

impl ScannedRow<Body> {
    /// Decodes the document.
    pub fn json(&self) -> Result<Value, PersistError> {
        match &self.payload {
            Body::Text(text) => parse_json(text),
            Body::Staged(value) => Ok(value.clone()),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Revision {
    pub ts: Timestamp,
    pub prev_ts: Option<Timestamp>,
    pub deleted: bool,
    pub json: Option<Value>,
}

pub struct Put {
    pub tablet: TabletId,
    pub id: String,
    pub json: Value,
    pub new_keys: Vec<(IndexId, Vec<u8>)>,
    pub old_keys: Vec<(IndexId, Vec<u8>)>,
    pub prev_ts: Option<Timestamp>,
}

pub struct Delete {
    pub tablet: TabletId,
    pub id: String,
    pub old_keys: Vec<(IndexId, Vec<u8>)>,
    pub prev_ts: Timestamp,
}

/// Index rows for an existing document. No document revision is written.
/// `old_keys` are tombstoned when they are absent from `keys`.
pub struct IndexPut {
    pub tablet: TabletId,
    pub id: String,
    pub keys: Vec<(IndexId, Vec<u8>)>,
    pub old_keys: Vec<(IndexId, Vec<u8>)>,
}

/// A document create, update, or delete staged in this transaction.
#[derive(Clone, Debug)]
pub struct DocumentWrite {
    pub tablet: String,
    pub id: String,
    pub json: Option<String>,
}

#[derive(Clone, Debug)]
pub(crate) struct BufferedWrite {
    pub tablet: TabletId,
    pub id: String,
    /// Serialized once, at commit, after the stamp.
    pub new_json: Option<Value>,
    pub prev_ts: Option<Timestamp>,
    pub new_keys: Vec<(IndexId, Vec<u8>)>,
    pub old_keys: Vec<(IndexId, Vec<u8>)>,
    /// `new_json: None` is a delete. This flag writes index rows and leaves the document alone.
    pub index_only: bool,
    /// Whether `new_keys` are worked out (see [`Transaction::stage_unindexed`]).
    pub indexed: bool,
}

/// The most one API transaction may read and write. `refhir import` sets none.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TransactionLimits {
    /// Index rows and documents read from storage.
    pub max_rows_read: usize,
    /// Bytes of document JSON read from storage.
    pub max_bytes_read: usize,
    /// Merged index ranges in the read set.
    pub max_read_ranges: usize,
    /// Documents created, updated, or deleted, and index-only writes.
    pub max_writes: usize,
}

impl Default for TransactionLimits {
    fn default() -> Self {
        Self {
            max_rows_read: 100_000,
            max_bytes_read: 64 << 20,
            max_read_ranges: 16_384,
            max_writes: 10_000,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct Spent {
    rows: usize,
    bytes: usize,
}

pub struct Transaction {
    begin_ts: Timestamp,
    reads: ReadSet,
    writes: BTreeMap<(TabletId, String), BufferedWrite>,
    /// The documents this transaction has read by id from storage, at `begin_ts`, and `None` for
    /// an id that was not there. A snapshot does not change, so neither does what it answered: a
    /// second read of the same id (an update that turns into a create, many entries that refer to
    /// one resource) is answered from here, and `prefetch` fills it for many ids at once.
    known: HashMap<(TabletId, String), Option<DocumentLogEntry>>,
    reader: Arc<dyn PersistenceReader>,
    limits: Option<TransactionLimits>,
    spent: Cell<Spent>,
    /// The first limit this transaction went over.
    breach: RefCell<Option<String>>,
    /// The live document count of each tablet, from the database.
    pub(crate) counts: Option<Arc<crate::table_counts::TableCounts>>,
    /// Documents and small index ranges kept across transactions, from the database.
    pub(crate) cache: Option<Arc<crate::cache::Cache>>,
}

impl Transaction {
    pub(crate) fn new(begin_ts: Timestamp, reader: Arc<dyn PersistenceReader>) -> Self {
        Self {
            begin_ts,
            reads: ReadSet::default(),
            writes: BTreeMap::new(),
            known: HashMap::new(),
            reader,
            limits: None,
            spent: Cell::new(Spent::default()),
            breach: RefCell::new(None),
            counts: None,
            cache: None,
        }
    }

    /// How many live documents `tablet` holds at this snapshot, from the counts kept in memory.
    /// Records a read of all of `by_id`. `None` when this transaction wrote to `tablet`, or when
    /// the database keeps no counts.
    pub fn table_count(
        &mut self,
        tablet: &TabletId,
        by_id: &IndexId,
    ) -> Result<Option<usize>, PersistError> {
        let Some(counts) = self.counts.clone() else {
            return Ok(None);
        };
        if self.writes.keys().any(|(written, _)| written == tablet) {
            return Ok(None);
        }
        self.record_read(by_id.clone(), Interval::all());
        if let Some(count) = counts.at(tablet, self.begin_ts) {
            return Ok(Some(count));
        }
        if self.breach.borrow().is_some() {
            return Err(self.breached(String::new()));
        }
        let all = Interval::all();
        let count = match self
            .reader
            .index_scan_ids_counted(by_id, self.begin_ts, &all, 1)?
        {
            Some((_, count)) => count,
            None => self
                .reader
                .index_scan_ids(by_id, self.begin_ts, &all, Order::Asc, None)?
                .len(),
        };
        // Not charged to the limits: it runs once for each tablet, and later counts come from memory.
        count_rows(count);
        counts.set_base(tablet, self.begin_ts, count);
        Ok(Some(count))
    }

    /// The count of `table_count` if it is in memory already. Records no read and reads nothing.
    pub fn known_table_count(&self, tablet: &TabletId) -> Option<usize> {
        if self.writes.keys().any(|(written, _)| written == tablet) {
            return None;
        }
        self.counts.as_ref()?.at(tablet, self.begin_ts)
    }

    /// What the writes add to and take from the live count of each tablet.
    pub(crate) fn count_changes(&self) -> Vec<(TabletId, i64)> {
        let mut changes: BTreeMap<&TabletId, i64> = BTreeMap::new();
        for write in self.writes.values().filter(|write| !write.index_only) {
            // A create has no earlier revision. An update or a delete names the one it replaces.
            let was = i64::from(write.prev_ts.is_some());
            let is = i64::from(write.new_json.is_some());
            if is != was {
                *changes.entry(&write.tablet).or_default() += is - was;
            }
        }
        changes
            .into_iter()
            .map(|(tablet, change)| (tablet.clone(), change))
            .collect()
    }

    /// Holds this transaction to `limits`. Past one, every read and write fails.
    pub fn set_limits(&mut self, limits: TransactionLimits) {
        self.limits = Some(limits);
    }

    /// What the first limit this transaction went over says, if it went over one.
    /// Reads go to storage and fill no cache: for a bulk scan that reads each document once.
    pub fn skip_cache(&mut self) {
        self.cache = None;
    }

    pub fn limit_breach(&self) -> Option<String> {
        self.breach.borrow().clone()
    }

    fn breached(&self, message: String) -> PersistError {
        let mut breach = self.breach.borrow_mut();
        let message = breach.get_or_insert(message).clone();
        PersistError::Definite(message)
    }

    /// Past the read-range limit, merges the read set, so the limit counts merged ranges.
    fn record_read(&mut self, index: IndexId, interval: Interval) {
        self.reads.record(index, interval);
        if let Some(limits) = self.limits {
            if self.reads.interval_count() > limits.max_read_ranges {
                self.reads.settle();
            }
        }
    }

    /// Counts a read from storage against the limits.
    fn charge(&self, rows: usize, bytes: usize) -> Result<(), PersistError> {
        let Some(limits) = self.limits else {
            return Ok(());
        };
        if self.breach.borrow().is_some() {
            return Err(self.breached(String::new()));
        }
        let mut spent = self.spent.get();
        spent.rows = spent.rows.saturating_add(rows);
        spent.bytes = spent.bytes.saturating_add(bytes);
        self.spent.set(spent);
        if spent.rows > limits.max_rows_read {
            return Err(self.breached(format!(
                "The request read more than {} rows, the limit for one transaction.",
                limits.max_rows_read
            )));
        }
        if spent.bytes > limits.max_bytes_read {
            return Err(self.breached(format!(
                "The request read more than {} bytes, the limit for one transaction.",
                limits.max_bytes_read
            )));
        }
        if self.reads.interval_count() > limits.max_read_ranges {
            return Err(self.breached(format!(
                "The request read more than {} index ranges, the limit for one transaction.",
                limits.max_read_ranges
            )));
        }
        Ok(())
    }

    /// Refuses a new write past the limit.
    fn charge_write(&self, key: &(TabletId, String)) -> Result<(), PersistError> {
        let Some(limits) = self.limits else {
            return Ok(());
        };
        if self.writes.contains_key(key) || self.writes.len() < limits.max_writes {
            return Ok(());
        }
        Err(self.breached(format!(
            "The request writes more than {} resources, the limit for one transaction.",
            limits.max_writes
        )))
    }

    fn read_rows(&self, rows: usize, bytes: usize) -> Result<(), PersistError> {
        count_rows(rows);
        self.charge(rows, bytes)
    }

    fn read_documents(&self, documents: usize, bytes: usize) -> Result<(), PersistError> {
        count_documents(documents);
        self.charge(documents, bytes)
    }

    pub fn begin_timestamp(&self) -> Timestamp {
        self.begin_ts
    }

    /// Reads at the earlier snapshot `ts` from now on. Only a transaction that has read and written
    /// nothing can move, so that it never mixes two snapshots. Returns whether it moved.
    pub fn rewind(&mut self, ts: Timestamp) -> bool {
        if ts >= self.begin_ts
            || !self.writes.is_empty()
            || !self.known.is_empty()
            || !self.reads.is_empty()
        {
            return false;
        }
        self.begin_ts = ts;
        true
    }

    pub fn read_set(&self) -> &ReadSet {
        &self.reads
    }

    /// Sorts and merges the read set before a commit checks it.
    pub(crate) fn settle_reads(&mut self) {
        self.reads.settle();
    }

    pub fn has_writes(&self) -> bool {
        !self.writes.is_empty()
    }

    /// How many documents the transaction creates, updates, or deletes.
    pub fn document_write_count(&self) -> usize {
        self.writes
            .values()
            .filter(|write| !write.index_only)
            .count()
    }

    /// Live keys in `index` at this transaction's snapshot. One entry per key.
    pub fn live_index_keys(
        &mut self,
        index: &IndexId,
    ) -> Result<Vec<(String, Vec<u8>)>, PersistError> {
        self.record_read(index.clone(), Interval::all());
        let rows = self
            .reader
            .index_scan(index, self.begin_ts, &Interval::all(), Order::Asc)?;
        self.read_rows(rows.len(), scan_bytes(&rows))?;
        let mut keys = Vec::new();
        for row in rows {
            let Some(id) = row.document.id.id_str() else {
                continue;
            };
            keys.push((id.to_string(), row.key));
        }
        Ok(keys)
    }

    pub fn written_ids(&self) -> Vec<WrittenId> {
        self.writes
            .values()
            .filter(|write| write.new_json.is_some())
            .map(|write| WrittenId {
                tablet: write.tablet.as_str().to_string(),
                id: write.id.clone(),
            })
            .collect()
    }

    /// Point read on `by_id`. The indexed key is [`exact_key`] of the FHIR id.
    pub fn get(
        &mut self,
        tablet: &TabletId,
        id: &str,
        by_id: &IndexId,
    ) -> Result<Option<Stored>, PersistError> {
        self.record_read(by_id.clone(), Interval::point(exact_key(id)));
        let map_key = (tablet.clone(), id.to_string());
        let index_only = self
            .writes
            .get(&map_key)
            .map(|write| write.index_only)
            .unwrap_or(false);
        if let Some(write) = self.writes.get(&map_key) {
            if !index_only {
                return match &write.new_json {
                    Some(json) => Ok(Some(Stored {
                        ts: None,
                        prev_ts: write.prev_ts,
                        json: json.clone(),
                    })),
                    None => Ok(None),
                };
            }
        }
        if !self.known.contains_key(&map_key) {
            let document = DocumentId::new(tablet.clone(), id.as_bytes());
            let cached = self
                .cache
                .as_ref()
                .and_then(|cache| cache.document(&document, self.begin_ts));
            let entry = match cached {
                Some(entry) => Some(entry),
                None => {
                    let entry = self.reader.latest_document(&document, self.begin_ts)?;
                    self.read_documents(usize::from(entry.is_some()), entry_bytes(entry.as_ref()))?;
                    if let (Some(cache), Some(entry)) = (&self.cache, &entry) {
                        cache.fill_document(self.begin_ts, entry);
                    }
                    entry
                }
            };
            self.known.insert(map_key.clone(), entry);
        }
        let Some(Some(entry)) = self.known.get(&map_key) else {
            return Ok(None);
        };
        let Some(text) = &entry.value else {
            return Ok(None);
        };
        Ok(Some(Stored {
            ts: Some(entry.ts),
            prev_ts: entry.prev_ts,
            json: parse_json(text)?,
        }))
    }

    /// Reads the documents of `ids` at this transaction's snapshot in one request to storage, so
    /// that the `get`s that follow are answered without one each. What a bundle of a thousand
    /// entries reads by id is then one round trip, not a thousand or two.
    ///
    /// It records no read: a `get` records its own, so the read set is still what the transaction
    /// went on to read, and a concurrent write of an id it read still fails it. Ids it has read or
    /// staged already are skipped.
    pub fn prefetch(&mut self, ids: &[(TabletId, String)]) -> Result<(), PersistError> {
        let mut wanted: Vec<(TabletId, String)> = Vec::new();
        let mut asked = BTreeSet::new();
        for key in ids {
            if self.known.contains_key(key) || self.writes.contains_key(key) {
                continue;
            }
            if asked.insert(key) {
                wanted.push(key.clone());
            }
        }
        if wanted.is_empty() {
            return Ok(());
        }
        let documents: Vec<DocumentId> = wanted
            .iter()
            .map(|(tablet, id)| DocumentId::new(tablet.clone(), id.as_bytes()))
            .collect();
        let found = self.latest_documents(&documents)?;
        self.known.extend(wanted.into_iter().zip(found));
        Ok(())
    }

    pub fn index_range(
        &mut self,
        index: &IndexId,
        interval: Interval,
    ) -> Result<Vec<Scanned>, PersistError> {
        self.index_range_text(index, interval)?
            .into_iter()
            .map(|row| {
                Ok(Scanned {
                    json: row.json()?,
                    key: row.key,
                    ts: row.ts,
                    id: row.id,
                })
            })
            .collect()
    }

    /// The rows of `index_range` with each document left as the JSON text the scan returned, so a
    /// caller that rejects or never uses most of them does not pay to decode them.
    pub fn index_range_text(
        &mut self,
        index: &IndexId,
        interval: Interval,
    ) -> Result<Vec<ScannedText>, PersistError> {
        self.require_indexed()?;
        self.record_read(index.clone(), interval.clone());
        let cached = self
            .cache
            .as_ref()
            .and_then(|cache| cache.range(index, &interval, self.begin_ts));
        let scanned = match cached {
            Some(rows) => rows,
            None => {
                let scanned =
                    self.reader
                        .index_scan(index, self.begin_ts, &interval, Order::Asc)?;
                self.read_rows(scanned.len(), scan_bytes(&scanned))?;
                if let Some(cache) = &self.cache {
                    cache.fill_range(index, &interval, self.begin_ts, &scanned);
                }
                scanned
            }
        };
        let persisted = scanned
            .into_iter()
            .map(|row| {
                (
                    row.key,
                    Some(row.document.ts),
                    row.document.id,
                    Body::Text(row.document.value),
                )
            })
            .collect();
        Ok(self.merge_scanned(index, &interval, persisted, |json| {
            Body::Staged(json.clone())
        }))
    }

    /// How many intervals the backend reads in one statement (`index_ranges_text` splits a longer
    /// list), so a caller can bound what a list costs in statements.
    pub fn ranges_per_statement(&self) -> usize {
        self.reader.ranges_per_statement()
    }

    /// How many index rows each of `ranges` holds in storage at this transaction's snapshot, counted
    /// no further than `limit` (see `PersistenceReader::index_sizes`).
    ///
    /// It records no read, and leaves out what this transaction has staged, so what a caller returns
    /// must not depend on it. It may only decide which of several reads that give the same result is
    /// the cheapest: the read that is then made records itself.
    pub fn index_sizes(
        &self,
        ranges: &[(IndexId, Interval)],
        limit: usize,
    ) -> Result<Vec<usize>, PersistError> {
        let sizes = self.reader.index_sizes(self.begin_ts, ranges, limit)?;
        work::add(|work| {
            work.calls += 1;
            work.index_rows_counted += sizes.iter().sum::<usize>() as u64;
        });
        if sizes.len() != ranges.len() {
            return Err(PersistError::Definite(format!(
                "a measure of {} index ranges came back with {} sizes",
                ranges.len(),
                sizes.len()
            )));
        }
        Ok(sizes)
    }

    /// `index_range_text` for each of `intervals`: the rows of each, in a list of its own, and every
    /// interval recorded as read. Storage is asked for all of them at once where it can be, which
    /// is what a search narrowed to dozens of ranges needs.
    pub fn index_ranges_text(
        &mut self,
        index: &IndexId,
        intervals: &[Interval],
    ) -> Result<Vec<Vec<ScannedText>>, PersistError> {
        self.require_indexed()?;
        for interval in intervals {
            self.record_read(index.clone(), interval.clone());
        }
        let scanned = self
            .reader
            .index_scan_ranges(index, self.begin_ts, intervals)?;
        self.read_rows(
            scanned.iter().map(Vec::len).sum(),
            scanned.iter().map(|rows| scan_bytes(rows)).sum(),
        )?;
        // A list too few would drop the last intervals' rows without a sign.
        if scanned.len() != intervals.len() {
            return Err(PersistError::Definite(format!(
                "a read of {} index ranges came back with {} lists",
                intervals.len(),
                scanned.len()
            )));
        }
        Ok(scanned
            .into_iter()
            .zip(intervals)
            .map(|(rows, interval)| {
                let persisted = rows
                    .into_iter()
                    .map(|row| {
                        (
                            row.key,
                            Some(row.document.ts),
                            row.document.id,
                            Body::Text(row.document.value),
                        )
                    })
                    .collect();
                self.merge_scanned(index, interval, persisted, |json| {
                    Body::Staged(json.clone())
                })
            })
            .collect())
    }

    /// A part of `index_range_text`: the first `limit` rows of `interval` from key `from`, in key
    /// order. To read a large range one part at a time, call it again from the key after the last
    /// row, until a part holds fewer than `limit` rows.
    ///
    /// The first part (`from` is the start of `interval`) records all of `interval` as read. `None`
    /// when storage cannot read a part, or when this transaction has writes to merge, which needs
    /// the whole range: read it with `index_ranges_text` then.
    pub fn index_range_text_page(
        &mut self,
        index: &IndexId,
        interval: &Interval,
        from: &[u8],
        limit: usize,
    ) -> Result<Option<Vec<ScannedText>>, PersistError> {
        if self.has_writes() {
            return Ok(None);
        }
        let part = Interval {
            start: from.to_vec(),
            end: interval.end.clone(),
        };
        let Some(scanned) = self
            .reader
            .index_scan_page(index, self.begin_ts, &part, limit)?
        else {
            return Ok(None);
        };
        if from == interval.start.as_slice() {
            self.reads.record(index.clone(), interval.clone());
        }
        count_rows(scanned.len());
        Ok(Some(
            scanned
                .into_iter()
                .map(|row| ScannedRow {
                    key: row.key,
                    ts: Some(row.document.ts),
                    id: row.document.id,
                    payload: Body::Text(row.document.value),
                })
                .collect(),
        ))
    }

    /// The same rows, in the same order and recording the same read, without reading any document
    /// from storage. `entries_json` reads the ones a caller turns out to need.
    pub fn index_range_entries(
        &mut self,
        index: &IndexId,
        interval: Interval,
    ) -> Result<Vec<ScannedEntry>, PersistError> {
        self.require_indexed()?;
        self.record_read(index.clone(), interval.clone());
        let scanned =
            self.reader
                .index_scan_ids(index, self.begin_ts, &interval, Order::Asc, None)?;
        self.read_rows(scanned.len(), 0)?;
        let persisted = scanned
            .into_iter()
            .map(|row| (row.key, None, row.id, None))
            .collect();
        Ok(self.merge_scanned(index, &interval, persisted, |json| Some(json.clone())))
    }

    /// The first `wanted` rows of `index_range_entries` and whether the range holds more, reading
    /// no further than that from storage. The read recorded is still the whole range: the result
    /// depends on the rows read, but a change anywhere in the range may change which come first.
    ///
    /// A transaction that has written already merges what it staged with what it reads, which
    /// needs the whole range, so it reads all of it.
    pub fn index_range_first(
        &mut self,
        index: &IndexId,
        interval: Interval,
        wanted: usize,
    ) -> Result<(Vec<ScannedEntry>, bool), PersistError> {
        if self.has_writes() {
            let mut rows = self.index_range_entries(index, interval)?;
            let more = rows.len() > wanted;
            rows.truncate(wanted);
            return Ok((rows, more));
        }
        self.record_read(index.clone(), interval.clone());
        // One more than wanted shows whether there is more. A document with several keys in the
        // range is several entries but one row, so if the entries run out before the rows do, ask
        // for twice as many.
        let mut limit = wanted.saturating_add(1);
        loop {
            let entries = self.reader.index_scan_ids(
                index,
                self.begin_ts,
                &interval,
                Order::Asc,
                Some(limit),
            )?;
            self.read_rows(entries.len(), 0)?;
            let exhausted = entries.len() < limit;
            let persisted = entries
                .into_iter()
                .map(|row| (row.key, None, row.id, None))
                .collect();
            let mut rows =
                self.merge_scanned(index, &interval, persisted, |json| Some(json.clone()));
            if rows.len() > wanted || exhausted {
                let more = rows.len() > wanted;
                rows.truncate(wanted);
                return Ok((rows, more));
            }
            limit = limit.saturating_mul(2);
        }
    }

    /// `index_range_first`, and how many rows `index_range_entries` lists, counted in storage in
    /// the same request. `None` when the transaction has staged writes, which a count in storage
    /// leaves out, or when the backend cannot count.
    pub fn index_range_first_counted(
        &mut self,
        index: &IndexId,
        interval: Interval,
        wanted: usize,
    ) -> Result<Option<(Vec<ScannedEntry>, bool, usize)>, PersistError> {
        if self.has_writes() {
            return Ok(None);
        }
        let limit = wanted.saturating_add(1);
        let Some((entries, total)) =
            self.reader
                .index_scan_ids_counted(index, self.begin_ts, &interval, limit)?
        else {
            return Ok(None);
        };
        let exhausted = entries.len() < limit;
        let persisted = entries
            .into_iter()
            .map(|row| (row.key, None, row.id, None))
            .collect();
        let mut rows = self.merge_scanned(index, &interval, persisted, |json| Some(json.clone()));
        if rows.len() > wanted || exhausted {
            self.record_read(index.clone(), interval);
            let more = rows.len() > wanted;
            rows.truncate(wanted);
            return Ok(Some((rows, more, total)));
        }
        // Documents with several keys in the range filled the rows read: read on, without the count.
        let (rows, more) = self.index_range_first(index, interval, wanted)?;
        Ok(Some((rows, more, total)))
    }

    /// The document of each of `rows`, which `index_range_entries` or `index_range_first` gave, in
    /// the same order, and the timestamp of the revision read (`None` for one this transaction
    /// staged). A staged document is its staged JSON; the others are read from the snapshot, all in
    /// one request to storage. This records no read of its own: the range the rows came from is
    /// already in the read set. A row whose document cannot be read is an error.
    pub fn entries_json(
        &self,
        rows: &[ScannedEntry],
    ) -> Result<Vec<(Value, Option<Timestamp>)>, PersistError> {
        let wanted: Vec<DocumentId> = rows
            .iter()
            .filter(|row| row.payload.is_none())
            .map(|row| row.id.clone())
            .collect();
        let mut found = if wanted.is_empty() {
            Vec::new()
        } else {
            self.latest_documents(&wanted)?
        }
        .into_iter();
        rows.iter()
            .map(|row| match &row.payload {
                Some(json) => Ok((json.clone(), None)),
                None => stored_json(row, found.next().flatten()),
            })
            .collect()
    }

    /// The document of each of `ids` at this transaction's snapshot, in one request to storage. A
    /// list too short would leave ids looking absent that are not, so it is refused.
    fn latest_documents(
        &self,
        ids: &[DocumentId],
    ) -> Result<Vec<Option<DocumentLogEntry>>, PersistError> {
        let mut answers: Vec<Option<Option<DocumentLogEntry>>> = match &self.cache {
            Some(cache) => ids
                .iter()
                .map(|id| cache.document(id, self.begin_ts).map(Some))
                .collect(),
            None => vec![None; ids.len()],
        };
        let missing: Vec<DocumentId> = ids
            .iter()
            .zip(&answers)
            .filter(|(_, answer)| answer.is_none())
            .map(|(id, _)| id.clone())
            .collect();
        let read = if missing.is_empty() {
            Vec::new()
        } else {
            self.reader.latest_documents(&missing, self.begin_ts)?
        };
        self.read_documents(
            read.iter().flatten().count(),
            read.iter().map(|entry| entry_bytes(entry.as_ref())).sum(),
        )?;
        if read.len() != missing.len() {
            return Err(PersistError::Definite(format!(
                "a read of {} documents came back with {} answers",
                missing.len(),
                read.len()
            )));
        }
        if let Some(cache) = &self.cache {
            for entry in read.iter().flatten() {
                cache.fill_document(self.begin_ts, entry);
            }
        }
        let mut read = read.into_iter();
        for answer in answers.iter_mut().filter(|answer| answer.is_none()) {
            *answer = read.next();
        }
        let found: Vec<Option<DocumentLogEntry>> =
            answers.into_iter().map(Option::flatten).collect();
        if found.len() != ids.len() {
            return Err(PersistError::Definite(format!(
                "a read of {} documents came back with {} answers",
                ids.len(),
                found.len()
            )));
        }
        Ok(found)
    }

    /// Rows of `index` inside `interval`: those from storage (minus the documents this
    /// transaction has overwritten or deleted) and those it staged itself, in key order, one row
    /// per document (the first, by key).
    fn merge_scanned<P>(
        &self,
        index: &IndexId,
        interval: &Interval,
        persisted: Vec<(Vec<u8>, Option<Timestamp>, DocumentId, P)>,
        staged: impl Fn(&Value) -> P,
    ) -> Vec<ScannedRow<P>> {
        let mut rows = Vec::new();
        for (key, ts, id, payload) in persisted {
            // Looked up in the buffer itself: a set of what it holds, built for each range read,
            // made a bundle of conditional entries cost its square.
            let doc_id = id.id_str().unwrap_or_default().to_string();
            let overwritten = self
                .writes
                .get(&(id.tablet.clone(), doc_id))
                .is_some_and(|write| !write.index_only);
            if overwritten {
                continue;
            }
            rows.push(ScannedRow {
                key,
                ts,
                id,
                payload,
            });
        }
        for ((tablet, id), write) in &self.writes {
            let Some(json) = &write.new_json else {
                continue;
            };
            for (key_index, key) in &write.new_keys {
                if key_index == index && interval.contains(key) {
                    rows.push(ScannedRow {
                        key: key.clone(),
                        ts: None,
                        id: DocumentId::new(tablet.clone(), id.as_bytes()),
                        payload: staged(json),
                    });
                    break;
                }
            }
        }
        rows.sort_by(|left, right| left.key.cmp(&right.key));
        let mut seen = BTreeSet::new();
        rows.retain(|row| seen.insert((row.id.tablet.as_str().to_string(), row.id.id.clone())));
        rows
    }

    /// Records a `by_id` read so a later revision invalidates history subscribers.
    pub fn history(
        &mut self,
        tablet: &TabletId,
        id: &str,
        by_id: &IndexId,
    ) -> Result<Vec<Revision>, PersistError> {
        self.record_read(by_id.clone(), Interval::point(exact_key(id)));
        let entries = self.reader.document_history(
            &DocumentId::new(tablet.clone(), id.as_bytes()),
            self.begin_ts,
        )?;
        self.read_documents(
            entries.len(),
            entries.iter().map(|entry| entry_bytes(Some(entry))).sum(),
        )?;
        entries.into_iter().map(revision_from_entry).collect()
    }

    /// A page of `history`: `limit` revisions after the first `offset`, newest first.
    pub fn history_page(
        &mut self,
        tablet: &TabletId,
        id: &str,
        by_id: &IndexId,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<Revision>, PersistError> {
        self.record_read(by_id.clone(), Interval::point(exact_key(id)));
        let entries = self.reader.document_history_page(
            &DocumentId::new(tablet.clone(), id.as_bytes()),
            self.begin_ts,
            offset,
            limit,
        )?;
        self.read_documents(
            entries.len(),
            entries.iter().map(|entry| entry_bytes(Some(entry))).sum(),
        )?;
        entries.into_iter().map(revision_from_entry).collect()
    }

    /// A page of the document log visible at this snapshot from `start` (inclusive), newest first:
    /// the rows `filter` keeps, `limit` of them after the first `offset`. Callers record the read
    /// set that should wake subscribers.
    pub fn log_page(
        &self,
        start: Timestamp,
        filter: LogFilter<'_>,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<DocumentLogEntry>, PersistError> {
        let end = self.begin_ts.succ().unwrap_or(Timestamp::MAX_PERSISTED);
        let entries = self.reader.load_documents_page(
            TimestampRange {
                start_inclusive: start,
                end_exclusive: end,
            },
            filter,
            offset,
            limit,
        )?;
        self.read_documents(
            entries.len(),
            entries.iter().map(|entry| entry_bytes(Some(entry))).sum(),
        )?;
        Ok(entries)
    }

    /// Document log rows visible at this snapshot, newest first.
    /// `start` is inclusive. Callers record the read set that should wake subscribers.
    pub fn log_since(&self, start: Timestamp) -> Result<Vec<DocumentLogEntry>, PersistError> {
        let end = self.begin_ts.succ().unwrap_or(Timestamp::MAX_PERSISTED);
        let entries = self.reader.load_documents(
            TimestampRange {
                start_inclusive: start,
                end_exclusive: end,
            },
            Order::Desc,
        )?;
        self.read_documents(
            entries.len(),
            entries.iter().map(|entry| entry_bytes(Some(entry))).sum(),
        )?;
        Ok(entries)
    }

    pub fn record_span(&mut self, index: IndexId, interval: Interval) {
        self.record_read(index, interval);
    }

    /// A historical row does not change, so this does not record a read.
    pub fn exact_revision(
        &self,
        tablet: &TabletId,
        id: &str,
        ts: Timestamp,
    ) -> Result<Option<Revision>, PersistError> {
        if ts > self.begin_ts {
            return Ok(None);
        }
        let found = self
            .reader
            .exact_revision(&DocumentId::new(tablet.clone(), id.as_bytes()), ts)?;
        self.read_documents(usize::from(found.is_some()), entry_bytes(found.as_ref()))?;
        let Some(entry) = found else {
            return Ok(None);
        };
        revision_from_entry(entry).map(Some)
    }

    pub fn stage_put(&mut self, put: Put) -> Result<(), PersistError> {
        self.stage(put, true)
    }

    /// Stages `put` before its search keys are worked out, for a document that is to be staged
    /// again: `new_keys` is empty. Until [`Transaction::stage_put`] stages it with them, reading an
    /// index is an error, as the document would be missing from it, and so is the commit.
    pub fn stage_unindexed(&mut self, put: Put) -> Result<(), PersistError> {
        self.stage(put, false)
    }

    /// The JSON of each document that waits for its search keys.
    pub fn unindexed(&self) -> Vec<Value> {
        self.writes
            .values()
            .filter(|write| !write.indexed)
            .filter_map(|write| write.new_json.clone())
            .collect()
    }

    /// Refuses to go on while a document waits for its search keys.
    pub(crate) fn require_indexed(&self) -> Result<(), PersistError> {
        match self.writes.values().find(|write| !write.indexed) {
            None => Ok(()),
            Some(write) => Err(PersistError::Definite(format!(
                "the search keys of {}/{} are not worked out yet",
                write.tablet.as_str(),
                write.id
            ))),
        }
    }

    fn stage(&mut self, put: Put, indexed: bool) -> Result<(), PersistError> {
        self.record_keys(&put.new_keys);
        self.record_keys(&put.old_keys);
        let json = put.json;
        let map_key = (put.tablet.clone(), put.id.clone());
        self.charge_write(&map_key)?;
        if let Some(existing) = self.writes.get_mut(&map_key) {
            existing.index_only = false;
            existing.new_json = Some(json);
            existing.new_keys = put.new_keys;
            existing.indexed = indexed;
            return Ok(());
        }
        self.writes.insert(
            map_key,
            BufferedWrite {
                tablet: put.tablet,
                id: put.id,
                new_json: Some(json),
                prev_ts: put.prev_ts,
                new_keys: put.new_keys,
                old_keys: put.old_keys,
                index_only: false,
                indexed,
            },
        );
        Ok(())
    }

    pub fn stage_delete(&mut self, delete: Delete) -> Result<(), PersistError> {
        self.record_keys(&delete.old_keys);
        let map_key = (delete.tablet.clone(), delete.id.clone());
        self.charge_write(&map_key)?;
        if let Some(existing) = self.writes.get_mut(&map_key) {
            if existing.prev_ts.is_none() && existing.old_keys.is_empty() {
                self.writes.remove(&map_key);
                return Ok(());
            }
            existing.index_only = false;
            existing.new_json = None;
            existing.new_keys.clear();
            existing.indexed = true;
            return Ok(());
        }
        self.writes.insert(
            map_key,
            BufferedWrite {
                tablet: delete.tablet,
                id: delete.id,
                new_json: None,
                prev_ts: Some(delete.prev_ts),
                new_keys: Vec::new(),
                old_keys: delete.old_keys,
                index_only: false,
                indexed: true,
            },
        );
        Ok(())
    }

    pub fn stage_index(&mut self, put: IndexPut) -> Result<(), PersistError> {
        self.record_keys(&put.keys);
        self.record_keys(&put.old_keys);
        let map_key = (put.tablet.clone(), put.id.clone());
        self.charge_write(&map_key)?;
        if let Some(existing) = self.writes.get_mut(&map_key) {
            if existing.index_only {
                existing.new_keys.extend(put.keys);
                existing.old_keys.extend(put.old_keys);
            }
            return Ok(());
        }
        self.writes.insert(
            map_key,
            BufferedWrite {
                tablet: put.tablet,
                id: put.id,
                new_json: None,
                prev_ts: None,
                new_keys: put.keys,
                old_keys: put.old_keys,
                index_only: true,
                indexed: true,
            },
        );
        Ok(())
    }

    /// The JSON of each document this transaction writes in `tablet`, to change before it
    /// commits. Index rows are not changed.
    pub fn documents_mut<'a>(&'a mut self, tablet: &'a str) -> impl Iterator<Item = &'a mut Value> {
        self.writes
            .values_mut()
            .filter(move |write| !write.index_only && write.tablet.as_str() == tablet)
            .filter_map(|write| write.new_json.as_mut())
    }

    pub(crate) fn stamp_new_json(
        &mut self,
        ts: Timestamp,
        stamp: &mut dyn FnMut(&mut Value, Timestamp),
    ) {
        for write in self.writes.values_mut() {
            if let Some(json) = write.new_json.as_mut() {
                stamp(json, ts);
            }
        }
    }

    pub(crate) fn written_documents(&self) -> Vec<crate::change_log::Written> {
        self.writes
            .values()
            .map(|write| crate::change_log::Written {
                tablet: write.tablet.clone(),
                id: write.id.clone(),
                index_only: write.index_only,
            })
            .collect()
    }

    /// The index rows the writes add and remove, worked out once for the commit: their keys are
    /// what it checks for conflicts, and the rows are what `log_entries` writes.
    pub(crate) fn index_drafts(&self) -> Vec<IndexDraft> {
        self.writes.values().flat_map(diff_keys).collect()
    }

    pub(crate) fn log_entries(
        self,
        ts: Timestamp,
        drafts: Vec<IndexDraft>,
    ) -> (Vec<DocumentLogEntry>, Vec<PersistenceIndexEntry>) {
        let documents = self
            .writes
            .into_values()
            .filter(|write| !write.index_only)
            .map(|write| DocumentLogEntry {
                ts,
                id: DocumentId {
                    tablet: write.tablet,
                    id: write.id.into_bytes(),
                },
                value: write.new_json.map(|json| json.to_string()),
                prev_ts: write.prev_ts,
            })
            .collect();
        let mut indexes: Vec<PersistenceIndexEntry> = drafts
            .into_iter()
            .map(|draft| PersistenceIndexEntry {
                ts,
                index_id: draft.index_id,
                key: draft.key,
                value: draft.value,
            })
            .collect();
        // In primary-key order, so the inserts walk each B-tree once instead of jumping between
        // its pages. Documents are in that order already: `writes` is keyed by (tablet, id).
        indexes.sort_unstable_by(|left, right| {
            (&left.index_id, &left.key).cmp(&(&right.index_id, &right.key))
        });
        (documents, indexes)
    }

    fn record_keys(&mut self, keys: &[(IndexId, Vec<u8>)]) {
        for (index, key) in keys {
            self.record_read(index.clone(), Interval::point(key.clone()));
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WrittenId {
    pub tablet: String,
    pub id: String,
}

pub(crate) struct IndexDraft {
    pub(crate) index_id: IndexId,
    pub(crate) key: Vec<u8>,
    value: Option<DocumentId>,
}

fn diff_keys(write: &BufferedWrite) -> Vec<IndexDraft> {
    let new_set: BTreeSet<_> = write.new_keys.iter().collect();
    let old_set: BTreeSet<_> = write.old_keys.iter().collect();
    let mut drafts = Vec::new();
    for (index_id, key) in old_set.difference(&new_set) {
        drafts.push(IndexDraft {
            index_id: index_id.clone(),
            key: key.clone(),
            value: None,
        });
    }
    if write.index_only || write.new_json.is_some() {
        let doc_id = DocumentId::new(write.tablet.clone(), write.id.as_bytes());
        for (index_id, key) in new_set {
            drafts.push(IndexDraft {
                index_id: index_id.clone(),
                key: key.clone(),
                value: Some(doc_id.clone()),
            });
        }
    }
    drafts
}

fn entry_bytes(entry: Option<&DocumentLogEntry>) -> usize {
    entry
        .and_then(|entry| entry.value.as_ref())
        .map_or(0, String::len)
}

fn scan_bytes(rows: &[refhir_persistence::IndexScanRow]) -> usize {
    rows.iter().map(|row| row.document.value.len()).sum()
}

/// One call to storage that read `rows` index rows.
fn count_rows(rows: usize) {
    work::add(|work| {
        work.calls += 1;
        work.index_rows_read += rows as u64;
    });
}

/// One call to storage that read `documents` documents.
fn count_documents(documents: usize) {
    work::add(|work| {
        work.calls += 1;
        work.documents_read += documents as u64;
    });
}

fn parse_json(text: &str) -> Result<Value, PersistError> {
    serde_json::from_str(text).map_err(|err| PersistError::Definite(format!("json: {err}")))
}

/// The document `found` for a row of an index range, and the timestamp of its revision. The range
/// says that it is there, so one that is not is an error, not a row to leave out.
fn stored_json(
    row: &ScannedEntry,
    found: Option<DocumentLogEntry>,
) -> Result<(Value, Option<Timestamp>), PersistError> {
    let (ts, text) = found
        .and_then(|entry| entry.value.map(|text| (entry.ts, text)))
        .ok_or_else(|| {
            PersistError::Definite(format!(
                "document {} is in an index range but cannot be read at its snapshot",
                row.id.id_str().unwrap_or("?")
            ))
        })?;
    Ok((parse_json(&text)?, Some(ts)))
}

fn revision_from_entry(entry: DocumentLogEntry) -> Result<Revision, PersistError> {
    let json = match entry.value {
        Some(text) => Some(parse_json(&text)?),
        None => None,
    };
    Ok(Revision {
        ts: entry.ts,
        prev_ts: entry.prev_ts,
        deleted: json.is_none(),
        json,
    })
}
