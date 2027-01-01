//! Documents and index ranges kept in memory across transactions.
//!
//! An entry is filled only from a read at the newest published snapshot, and each published commit
//! removes what it wrote. So an entry is always the newest state. A document answers a read at any
//! snapshot at or after its revision. A range answers a read at any snapshot at or after the one it
//! was read at. Conformance resources and small types are read often and written rarely, so their
//! entries stay.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use refhir_persistence::{DocumentLogEntry, IndexScanRow};
use refhir_types::{DocumentId, IndexId, Interval, Timestamp};

/// The most bytes of document JSON the document cache holds.
pub(crate) const DOCUMENT_CACHE_BYTES: usize = 64 << 20;
/// The most bytes of document JSON the index cache holds.
pub(crate) const INDEX_CACHE_BYTES: usize = 32 << 20;
/// The most rows of one cached index range. A larger range is not kept.
pub(crate) const MAX_CACHED_RANGE_ROWS: usize = 128;
/// The most cached ranges of one index.
const MAX_RANGES_PER_INDEX: usize = 256;

#[derive(Default)]
struct Documents {
    entries: HashMap<DocumentId, DocumentLogEntry>,
    /// Filled order, oldest first. An id may be here after its entry left.
    order: VecDeque<DocumentId>,
    bytes: usize,
}

struct Range {
    interval: Interval,
    rows: Vec<IndexScanRow>,
    /// The snapshot it was read at. A later commit to the range removes it, so it answers any
    /// snapshot from this one on. An earlier one may differ by a write between the two.
    filled_at: Timestamp,
    bytes: usize,
}

#[derive(Default)]
struct Ranges {
    by_index: HashMap<IndexId, Vec<Range>>,
    /// Filled order, oldest first.
    order: VecDeque<(IndexId, Interval)>,
    bytes: usize,
}

#[derive(Default)]
struct State {
    /// The newest published snapshot. Only a read at it fills the cache.
    latest: Timestamp,
    documents: Documents,
    ranges: Ranges,
}

#[derive(Default)]
pub(crate) struct Cache {
    state: Mutex<State>,
    pub(crate) hits: AtomicU64,
    pub(crate) misses: AtomicU64,
}

fn entry_bytes(entry: &DocumentLogEntry) -> usize {
    entry.value.as_ref().map_or(0, String::len) + entry.id.id.len() + 64
}

fn rows_bytes(rows: &[IndexScanRow]) -> usize {
    rows.iter()
        .map(|row| row.document.value.len() + row.key.len() + 64)
        .sum()
}

impl Cache {
    pub(crate) fn new(latest: Timestamp) -> Self {
        let cache = Self::default();
        cache.state.lock().expect("cache").latest = latest;
        cache
    }

    /// The commit at `ts` wrote `documents` and `keys`: what they change leaves the cache.
    pub(crate) fn publish(
        &self,
        ts: Timestamp,
        documents: &[DocumentLogEntry],
        keys: &[(IndexId, Vec<u8>)],
    ) {
        let mut state = self.state.lock().expect("cache");
        state.latest = ts;
        let documents_cache = &mut state.documents;
        for document in documents {
            if let Some(old) = documents_cache.entries.remove(&document.id) {
                documents_cache.bytes -= entry_bytes(&old);
            }
        }
        let ranges = &mut state.ranges;
        for (index, key) in keys {
            let Some(list) = ranges.by_index.get_mut(index) else {
                continue;
            };
            list.retain(|range| {
                let keep = !range.interval.contains(key);
                if !keep {
                    ranges.bytes -= range.bytes;
                }
                keep
            });
            if list.is_empty() {
                ranges.by_index.remove(index);
            }
        }
    }

    /// The newest revision of `id` if it is kept and visible at `snapshot`. `None` is not known.
    pub(crate) fn document(
        &self,
        id: &DocumentId,
        snapshot: Timestamp,
    ) -> Option<DocumentLogEntry> {
        let state = self.state.lock().expect("cache");
        let found = state
            .documents
            .entries
            .get(id)
            .filter(|entry| entry.ts <= snapshot)
            .cloned();
        self.count(found.is_some());
        found
    }

    fn count(&self, hit: bool) {
        let counter = if hit { &self.hits } else { &self.misses };
        counter.fetch_add(1, Ordering::Relaxed);
    }

    /// Keeps `entry`, read at `snapshot`, if that is the newest snapshot.
    pub(crate) fn fill_document(&self, snapshot: Timestamp, entry: &DocumentLogEntry) {
        let mut state = self.state.lock().expect("cache");
        if snapshot != state.latest {
            return;
        }
        let documents = &mut state.documents;
        if documents.entries.contains_key(&entry.id) {
            return;
        }
        let bytes = entry_bytes(entry);
        if bytes > DOCUMENT_CACHE_BYTES / 16 {
            return;
        }
        documents.bytes += bytes;
        documents.entries.insert(entry.id.clone(), entry.clone());
        documents.order.push_back(entry.id.clone());
        while documents.bytes > DOCUMENT_CACHE_BYTES {
            let Some(oldest) = documents.order.pop_front() else {
                break;
            };
            if let Some(old) = documents.entries.remove(&oldest) {
                documents.bytes -= entry_bytes(&old);
            }
        }
        if documents.order.len() > documents.entries.len().saturating_mul(2) + 1024 {
            let entries = &documents.entries;
            documents.order.retain(|id| entries.contains_key(id));
        }
    }

    /// The rows of `interval` of `index`, in key order, if they are kept and visible at `snapshot`.
    pub(crate) fn range(
        &self,
        index: &IndexId,
        interval: &Interval,
        snapshot: Timestamp,
    ) -> Option<Vec<IndexScanRow>> {
        let state = self.state.lock().expect("cache");
        let found = state
            .ranges
            .by_index
            .get(index)
            .and_then(|list| list.iter().find(|range| range.interval == *interval))
            .filter(|range| range.filled_at <= snapshot)
            .map(|range| range.rows.clone());
        self.count(found.is_some());
        found
    }

    /// Keeps the rows of a range, read at `snapshot`, if that is the newest snapshot and the range
    /// is small.
    pub(crate) fn fill_range(
        &self,
        index: &IndexId,
        interval: &Interval,
        snapshot: Timestamp,
        rows: &[IndexScanRow],
    ) {
        if rows.len() > MAX_CACHED_RANGE_ROWS {
            return;
        }
        let mut state = self.state.lock().expect("cache");
        if snapshot != state.latest {
            return;
        }
        let ranges = &mut state.ranges;
        let list = ranges.by_index.entry(index.clone()).or_default();
        if list.len() >= MAX_RANGES_PER_INDEX || list.iter().any(|r| r.interval == *interval) {
            return;
        }
        let bytes = rows_bytes(rows);
        list.push(Range {
            interval: interval.clone(),
            rows: rows.to_vec(),
            filled_at: snapshot,
            bytes,
        });
        ranges.bytes += bytes;
        ranges.order.push_back((index.clone(), interval.clone()));
        while ranges.bytes > INDEX_CACHE_BYTES {
            let Some((index, interval)) = ranges.order.pop_front() else {
                break;
            };
            if let Some(list) = ranges.by_index.get_mut(&index) {
                if let Some(at) = list.iter().position(|range| range.interval == interval) {
                    ranges.bytes -= list.swap_remove(at).bytes;
                }
                if list.is_empty() {
                    ranges.by_index.remove(&index);
                }
            }
        }
    }
}
