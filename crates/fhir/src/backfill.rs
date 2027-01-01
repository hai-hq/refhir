//! The indexing that follows a change to the search parameters of a database that holds resources:
//! a package installed later, a parameter that changed, or an upgrade whose migration changes the
//! keys of an index. Each change queues a job (`index_backfills`) for each package and resource
//! type it touches, and [`run_backfills`] runs them.
//!
//! A type is read once, whatever number of jobs wait for it: the keys of every pending parameter
//! come from the same document. What is held in memory does not grow with the type either. The ids
//! are read in pages ([`DocumentIds`]) and the keys that are stored already in windows
//! ([`StoredKeys`]). The build of text rows (`text.rs`) reads a type with the same two.

use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::sync::{Arc, RwLock};

use refhir_database::{CommitError, Database, IndexPut};
use refhir_persistence::{
    ConformanceStore, IndexScanEntry, NewSearchParameter, ParamStatus, PersistError,
    PersistenceReader, StoredBackfill, StoredSearchParameter,
};
use refhir_types::{IndexId, Interval, Order, TabletId, Timestamp};

use crate::catalog::{pending_index_keys, Catalog};
use crate::error::FhirError;
use crate::extract;
use crate::package::{parameter_kinds, publish_parameters};
use crate::run::MAX_OCC_FAILURES;

/// How much a backfill holds in memory at once. The server runs with the default; the tests set
/// limits that a few resources reach.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Documents read, indexed and committed together.
    pub batch: usize,
    /// Ids, or index rows, read from storage in one request.
    pub page: usize,
    /// Bytes of the keys that are stored already. A type whose keys take more has its pending
    /// indexes read again for each window of its documents, so this trades memory for time.
    pub key_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            batch: 16,
            page: 4096,
            key_bytes: 64 * 1024 * 1024,
        }
    }
}

/// Documents of a batch while nothing is served. A small batch is for the writers it runs beside,
/// whose commits it can conflict with; alone, it only makes more commits. This is what the build of
/// text rows holds at the same start.
const ALONE_BATCH: usize = 64;

/// Runs every unfinished backfill, and publishes the parameters that became ready.
pub fn run_backfills(
    store: &dyn ConformanceStore,
    db: &Database,
    catalog: &RwLock<Catalog>,
) -> Result<(), FhirError> {
    let mut limits = Limits::default();
    if catalog.read().expect("catalog").rebuild_in_place() {
        limits.batch = ALONE_BATCH;
    }
    run_backfills_within(store, db, catalog, limits)
}

/// [`run_backfills`] within the given limits.
pub fn run_backfills_within(
    store: &dyn ConformanceStore,
    db: &Database,
    catalog: &RwLock<Catalog>,
    limits: Limits,
) -> Result<(), FhirError> {
    let mut parameters = store.load_search_parameters()?;
    complete_parameters(store, db, catalog, &mut parameters)?;
    let mut jobs = store.load_backfills()?;
    if requeue_stranded_backfills(store, db, &jobs, &parameters)? {
        jobs = store.load_backfills()?;
    }
    // Publishing below loads them again: the two are not held at once.
    drop(parameters);
    let mut types: BTreeMap<String, Vec<StoredBackfill>> = BTreeMap::new();
    for job in jobs.into_iter().filter(|job| !job.done) {
        types.entry(job.tablet.clone()).or_default().push(job);
    }
    let mut refreshed = false;
    // A resource type with no document has nothing to index, and installing a package into a
    // database that holds no resources yet leaves a job for every type it adds parameters to.
    // Those are finished together. The documents that exist now are all the ones the backfill
    // is for: one written after the job was queued is indexed by the writer, which already
    // knows the parameter. A job that has begun is not looked at this way: its cursor says where
    // it stands.
    let mut empty = Vec::new();
    for (type_name, jobs) in &mut types {
        if jobs.iter().any(|job| job.cursor_id.is_none()) && !holds_documents(db, type_name)? {
            empty.extend(jobs.extract_if(.., |job| job.cursor_id.is_none()));
        }
    }
    if !empty.is_empty() {
        store.complete_empty_backfills(&empty)?;
        refreshed = true;
    }
    for (type_name, jobs) in types {
        refreshed |= backfill_type(store, db, catalog, &type_name, jobs, limits)?;
    }
    if refreshed {
        publish_parameters(store, catalog)?;
    }
    Ok(())
}

/// Runs the jobs of one resource type in one pass over its documents, and says whether there was
/// one to run.
///
/// The pass starts after the earliest cursor and writes what each document lacks for every pending
/// parameter, so where it goes over documents that a job has behind it already it finds nothing to
/// write. Each job's cursor follows the pass from where that cursor stands, and each job makes ready
/// the parameters on its own list alone.
fn backfill_type(
    store: &dyn ConformanceStore,
    db: &Database,
    catalog: &RwLock<Catalog>,
    type_name: &str,
    jobs: Vec<StoredBackfill>,
    limits: Limits,
) -> Result<bool, FhirError> {
    // This writer owns the jobs from here, and all of them before it writes a row. If an earlier
    // writer died with one half done, the claim moves to this one and the cursor tells where to
    // resume; if a newer writer has already claimed one, this process is the stale one and is
    // refused.
    let mut claimed = Vec::with_capacity(jobs.len());
    for job in jobs {
        if store.claim_backfill(job.id)? {
            claimed.push(job);
        }
    }
    let mut jobs = claimed;
    let Some(after) = jobs.iter().map(|job| job.cursor_id.clone()).min() else {
        return Ok(false);
    };
    // A document newer than a job was indexed by its writer, which knew that job's parameters. It
    // may not have known those of a job queued later, so the newest job decides.
    let mut watermark = Timestamp::ZERO;
    for job in &jobs {
        let queued = Timestamp::from_i64(job.watermark_ts)
            .map_err(|_| FhirError::Storage("bad backfill watermark".into()))?;
        watermark = watermark.max(queued);
    }
    let (indexes, alone) = {
        let guard = catalog.read().expect("catalog");
        (pending_indexes(&guard, type_name), guard.rebuild_in_place())
    };
    let mut ids = DocumentIds::after(db, type_name, after.as_deref(), limits.page)?;
    while let Some(from) = ids.peek()? {
        let stored = StoredKeys::load(db, &indexes, from, limits)?;
        loop {
            let mut batch = Vec::with_capacity(limits.batch);
            while batch.len() < limits.batch {
                match ids.next_if(|id| stored.covers(id))? {
                    Some(id) => batch.push(id),
                    None => break,
                }
            }
            let Some(last) = batch.last() else {
                break;
            };
            index_documents(db, catalog, type_name, &batch, watermark, &stored)?;
            if alone {
                // Nothing else runs yet, so no transaction is open that would be checked against
                // these commits, and the write log need not keep every key they wrote.
                db.forget_writes_through(db.latest_ts());
            }
            for job in &mut jobs {
                if job.cursor_id.as_ref() < Some(last) {
                    store.update_backfill(job.id, Some(last), false)?;
                    job.cursor_id = Some(last.clone());
                }
            }
        }
    }
    for job in &jobs {
        store.complete_backfill(job.id, job.package_id, type_name)?;
        store.update_backfill(job.id, job.cursor_id.as_deref(), true)?;
    }
    Ok(true)
}

/// Complete the search parameters of the packages with what is installed now, queue a backfill for
/// what that adds, and change the statuses in `parameters` to match.
///
/// A package is read alone, so that every tenant that shares it stores the same rows. It cannot say
/// then what depends on another package, which may come before it or after it:
///
/// - A composite whose components are parameters of another package is stored as unsupported. It
///   waits for its index once the server can compile it, as does a parameter that an older release
///   could not compile.
/// - `Resource` and `DomainResource` as a base stand for resource types that the package does not
///   have. The parameter is given a row for each type that is installed. A type that has a
///   parameter by that code keeps the one it has.
fn complete_parameters(
    store: &dyn ConformanceStore,
    db: &Database,
    catalog: &RwLock<Catalog>,
    parameters: &mut [StoredSearchParameter],
) -> Result<(), FhirError> {
    let incomplete = |parameter: &StoredSearchParameter| {
        parameter.status == ParamStatus::Unsupported
            || matches!(parameter.base.as_str(), "Resource" | "DomainResource")
    };
    if !parameters.iter().any(incomplete) {
        return Ok(());
    }
    let kinds = parameter_kinds(parameters);
    let types = catalog.read().expect("catalog").resource_types();
    let mut held: HashSet<(String, String)> = parameters
        .iter()
        .map(|parameter| (parameter.base.clone(), parameter.code.clone()))
        .collect();
    let mut added: BTreeMap<i64, BTreeSet<String>> = BTreeMap::new();
    for parameter in parameters
        .iter_mut()
        .filter(|parameter| incomplete(parameter))
    {
        let Ok(json) = serde_json::from_str(&parameter.json) else {
            continue;
        };
        if extract::compile_parameter(&json, &kinds).is_none() {
            continue;
        }
        let waits = added.entry(parameter.package_id).or_default();
        if parameter.status == ParamStatus::Unsupported {
            store.set_search_parameter_status(
                parameter.package_id,
                &parameter.url,
                &parameter.base,
                ParamStatus::Pending,
            )?;
            parameter.status = ParamStatus::Pending;
            waits.insert(parameter.base.clone());
        }
        for base in &types {
            if !refhir_fhirpath::is_kind_of(base, &parameter.base)
                || !held.insert((base.clone(), parameter.code.clone()))
            {
                continue;
            }
            let row = NewSearchParameter {
                url: parameter.url.clone(),
                base: base.clone(),
                code: parameter.code.clone(),
                param_type: parameter.param_type.clone(),
                expression: parameter.expression.clone(),
                status: ParamStatus::Pending,
                json: parameter.json.clone(),
            };
            store.upsert_search_parameter(parameter.package_id, &row)?;
            waits.insert(base.clone());
        }
    }
    added.retain(|_, bases| !bases.is_empty());
    if added.is_empty() {
        return Ok(());
    }
    // Writers index the parameters from here on, so the watermark is read after it.
    publish_parameters(store, catalog)?;
    let watermark = watermark(db)?;
    for (package_id, bases) in added {
        let bases: Vec<String> = bases.into_iter().collect();
        tracing::info!(
            target: "refhir_engine",
            "what is installed now makes more search parameters of package {package_id} work, on \
             {} resource type(s); building their indexes",
            bases.len()
        );
        store.insert_backfills(package_id, watermark, &bases)?;
    }
    Ok(())
}

/// What a job queued now records: a document written after it is indexed by its writer.
fn watermark(db: &Database) -> Result<i64, FhirError> {
    db.latest_ts()
        .to_i64()
        .map_err(|_| FhirError::Storage("watermark timestamp does not fit".into()))
}

/// Queue a backfill for each search parameter that is pending and has no unfinished job, and say
/// whether any was queued. An install stores a package before it queues the jobs (they follow the
/// publish), so one that stopped in between, killed while the catalog was rebuilt, leaves its
/// parameters pending for good: the package is there, so installing it again does nothing. Where
/// the old parameter was replaced by a new one, as when an expression changed, the parameter would
/// not be searchable at all.
fn requeue_stranded_backfills(
    store: &dyn ConformanceStore,
    db: &Database,
    jobs: &[StoredBackfill],
    parameters: &[StoredSearchParameter],
) -> Result<bool, FhirError> {
    let mut stranded: BTreeMap<i64, BTreeSet<String>> = BTreeMap::new();
    for parameter in parameters {
        if parameter.status != ParamStatus::Pending {
            continue;
        }
        let covered = jobs.iter().any(|job| {
            !job.done && job.package_id == parameter.package_id && job.tablet == parameter.base
        });
        if !covered {
            stranded
                .entry(parameter.package_id)
                .or_default()
                .insert(parameter.base.clone());
        }
    }
    if stranded.is_empty() {
        return Ok(false);
    }
    let watermark = watermark(db)?;
    for (package_id, bases) in stranded {
        let bases: Vec<String> = bases.into_iter().collect();
        tracing::warn!(
            target: "refhir_engine",
            "search parameters of package {package_id} on {} were waiting for an index with no job to build it; queueing one",
            bases.join(", ")
        );
        store.insert_backfills(package_id, watermark, &bases)?;
    }
    Ok(true)
}

/// Whether any document of `type_name` is live: the first row of its id index, read without the
/// documents.
fn holds_documents(db: &Database, type_name: &str) -> Result<bool, FhirError> {
    let first = db.reader().index_scan_ids(
        &by_id(type_name),
        db.latest_ts(),
        &Interval::all(),
        Order::Asc,
        Some(1),
    )?;
    Ok(!first.is_empty())
}

fn by_id(type_name: &str) -> IndexId {
    IndexId::new(format!("{type_name}/by_id"))
}

/// The indexes that hold the keys of the pending parameters of `type_name`, each once.
fn pending_indexes(catalog: &Catalog, type_name: &str) -> Vec<IndexId> {
    let Ok(model) = catalog.get(type_name) else {
        return Vec::new();
    };
    let mut indexes = BTreeSet::new();
    for param in model.pending_params() {
        indexes.insert(model.search_index(&param.name));
        if catalog.text_rows().on {
            indexes.extend(crate::text::text_index(model, param));
        }
    }
    indexes.into_iter().collect()
}

/// The ids of the live documents of one type, in the order of their text, which is the order a
/// job's cursor is a place in. They are read a page at a time.
///
/// The id index does not have that order: its keys begin with the length of the id. So the ids of
/// each length are read as a list of their own, and the lists are merged.
pub(crate) struct DocumentIds {
    reader: Arc<dyn PersistenceReader>,
    index: IndexId,
    at: Timestamp,
    page: usize,
    lengths: Vec<IdsOfLength>,
}

struct IdsOfLength {
    /// What of the index is still to be read, or `None` when all of it was.
    unread: Option<Interval>,
    read: VecDeque<String>,
}

impl DocumentIds {
    /// The ids after `after`, or all of them.
    pub(crate) fn after(
        db: &Database,
        type_name: &str,
        after: Option<&str>,
        page: usize,
    ) -> Result<Self, FhirError> {
        let mut ids = Self {
            reader: db.reader(),
            index: by_id(type_name),
            at: db.latest_ts(),
            page,
            lengths: Vec::new(),
        };
        let mut rest = Some(Interval::all());
        while let Some(interval) = rest {
            let first = ids.scan(&interval, 1)?;
            let Some(length) = first.first().and_then(|row| row.key.first_chunk::<4>()) else {
                break;
            };
            let mut unread = Interval::prefix(length.to_vec());
            rest = unread
                .end
                .clone()
                .map(|start| Interval { start, end: None });
            if let Some(after) = after {
                unread.start.extend_from_slice(after.as_bytes());
                unread.start = key_after(&unread.start);
            }
            ids.lengths.push(IdsOfLength {
                unread: Some(unread),
                read: VecDeque::new(),
            });
        }
        Ok(ids)
    }

    fn scan(&self, interval: &Interval, limit: usize) -> Result<Vec<IndexScanEntry>, PersistError> {
        self.reader
            .index_scan_ids(&self.index, self.at, interval, Order::Asc, Some(limit))
    }

    /// The list that holds the next id.
    fn next_list(&mut self) -> Result<Option<usize>, FhirError> {
        for place in 0..self.lengths.len() {
            while self.lengths[place].read.is_empty() {
                let Some(mut unread) = self.lengths[place].unread.take() else {
                    break;
                };
                let rows = self.scan(&unread, self.page)?;
                let length = &mut self.lengths[place];
                if let Some(last) = rows.last().filter(|_| rows.len() >= self.page) {
                    unread.start = key_after(&last.key);
                    length.unread = Some(unread);
                }
                length.read.extend(
                    rows.iter()
                        .filter_map(|row| row.id.id_str().map(str::to_string)),
                );
            }
        }
        Ok((0..self.lengths.len())
            .filter(|place| !self.lengths[*place].read.is_empty())
            .min_by_key(|place| self.lengths[*place].read.front()))
    }

    fn peek(&mut self) -> Result<Option<&str>, FhirError> {
        let list = self.next_list()?;
        Ok(list.and_then(|list| self.lengths[list].read.front().map(String::as_str)))
    }

    /// Takes the next id if `wanted` says so.
    pub(crate) fn next_if(
        &mut self,
        wanted: impl Fn(&str) -> bool,
    ) -> Result<Option<String>, FhirError> {
        let Some(list) = self.next_list()? else {
            return Ok(None);
        };
        let read = &mut self.lengths[list].read;
        if read.front().is_some_and(|id| wanted(id)) {
            return Ok(read.pop_front());
        }
        Ok(None)
    }
}

/// The least key greater than `key`.
fn key_after(key: &[u8]) -> Vec<u8> {
    let mut next = Vec::with_capacity(key.len() + 1);
    next.extend_from_slice(key);
    next.push(0);
    next
}

/// The keys that some documents have in some indexes now, read without the documents: those of the
/// documents from one id on, as many as [`Limits::key_bytes`] allows.
///
/// The index rows come in the order of their keys, and nothing finds the rows of one document but
/// reading them all. So each window reads the indexes from end to end and keeps the first documents
/// it has room for. A type is one window until its keys outgrow it: at the default limit,
/// that is tens of thousands of resources.
pub(crate) struct StoredKeys {
    indexes: Vec<IndexId>,
    /// The keys of each document, packed by [`StoredKeys::add`].
    documents: BTreeMap<String, Vec<u8>>,
    /// The documents before this one are here with every key they have. `None`: so are all.
    pub(crate) before: Option<String>,
    bytes: usize,
}

/// About what a document takes in `StoredKeys` besides its id and its keys.
const DOCUMENT_BYTES: usize = 96;

/// Marks a packed key that ends in the id of its document, which is then left out of it.
const ENDS_IN_ID: u32 = 1 << 31;

impl StoredKeys {
    pub(crate) fn load(
        db: &Database,
        indexes: &[IndexId],
        from: &str,
        limits: Limits,
    ) -> Result<Self, FhirError> {
        let mut stored = Self {
            indexes: indexes.to_vec(),
            documents: BTreeMap::new(),
            before: None,
            bytes: 0,
        };
        let reader = db.reader();
        let at = db.latest_ts();
        for (index, index_id) in indexes.iter().enumerate() {
            let mut unread = Interval::all();
            loop {
                let rows =
                    reader.index_scan_ids(index_id, at, &unread, Order::Asc, Some(limits.page))?;
                for row in &rows {
                    let Some(id) = row.id.id_str().filter(|id| *id >= from) else {
                        continue;
                    };
                    stored.add(id, index, &row.key, limits.key_bytes);
                }
                match rows.last() {
                    Some(last) if rows.len() >= limits.page => unread.start = key_after(&last.key),
                    _ => break,
                }
            }
        }
        Ok(stored)
    }

    /// Whether every key of document `id` that is stored is here.
    pub(crate) fn covers(&self, id: &str) -> bool {
        self.before.as_deref().is_none_or(|before| id < before)
    }

    fn add(&mut self, id: &str, index: usize, key: &[u8], limit: usize) {
        if !self.covers(id) {
            return;
        }
        let (key, mark) = match key.strip_suffix(id.as_bytes()) {
            Some(key) => (key, ENDS_IN_ID),
            None => (key, 0),
        };
        if !self.documents.contains_key(id) {
            self.documents.insert(id.to_string(), Vec::new());
            self.bytes += id.len() + DOCUMENT_BYTES;
        }
        let packed = self.documents.get_mut(id).expect("inserted above");
        // What is allocated counts, which is more than what is used while it grows.
        let before = packed.capacity();
        packed.extend_from_slice(&(index as u32).to_le_bytes());
        packed.extend_from_slice(&(key.len() as u32 | mark).to_le_bytes());
        packed.extend_from_slice(key);
        self.bytes += packed.capacity() - before;
        // The last documents go first, so that what stays is every key of the documents before them.
        while self.bytes > limit && self.documents.len() > 1 {
            let (id, packed) = self.documents.pop_last().expect("more than one");
            self.bytes -= id.len() + DOCUMENT_BYTES + packed.capacity();
            self.before = Some(id);
        }
    }

    /// The documents that have a key here, in the order of their ids.
    pub(crate) fn ids(&self) -> impl Iterator<Item = &String> {
        self.documents.keys()
    }

    pub(crate) fn of(&self, id: &str) -> BTreeSet<(IndexId, Vec<u8>)> {
        let mut keys = BTreeSet::new();
        let mut packed = self.documents.get(id).map_or(&[][..], Vec::as_slice);
        while let Some((index, rest)) = packed.split_first_chunk::<4>() {
            let (head, rest) = rest.split_first_chunk::<4>().expect("a packed length");
            let head = u32::from_le_bytes(*head);
            let (key, rest) = rest.split_at((head & !ENDS_IN_ID) as usize);
            let mut key = key.to_vec();
            if head & ENDS_IN_ID != 0 {
                key.extend_from_slice(id.as_bytes());
            }
            let index = u32::from_le_bytes(*index) as usize;
            keys.insert((self.indexes[index].clone(), key));
            packed = rest;
        }
        keys
    }
}

/// Writes what the documents `ids` lack in the pending indexes and removes what they should not
/// have, in one commit. When another writer changed one of them meanwhile, each half is tried by
/// itself, down to the document that changed.
fn index_documents(
    db: &Database,
    catalog: &RwLock<Catalog>,
    type_name: &str,
    ids: &[String],
    watermark: Timestamp,
    stored: &StoredKeys,
) -> Result<(), FhirError> {
    let mut attempt = 0;
    loop {
        match try_index_documents(db, catalog, type_name, ids, watermark, stored) {
            Ok(()) => return Ok(()),
            Err(CommitError::Occ(_)) if ids.len() > 1 => {
                let (first, second) = ids.split_at(ids.len() / 2);
                index_documents(db, catalog, type_name, first, watermark, stored)?;
                return index_documents(db, catalog, type_name, second, watermark, stored);
            }
            Err(CommitError::Occ(_)) if attempt < MAX_OCC_FAILURES => attempt += 1,
            Err(CommitError::Occ(err)) => return Err(FhirError::Conflict(format!("{err:?}"))),
            Err(err) => return Err(FhirError::Storage(err.to_string())),
        }
    }
}

fn try_index_documents(
    db: &Database,
    catalog: &RwLock<Catalog>,
    type_name: &str,
    ids: &[String],
    watermark: Timestamp,
    stored: &StoredKeys,
) -> Result<(), CommitError> {
    let invalid = |err: &dyn std::fmt::Display| CommitError::Invalid(err.to_string());
    let mut tx = db.begin();
    tx.skip_cache();
    let guard = catalog.read().expect("catalog");
    let model = guard.get(type_name).map_err(|err| invalid(&err))?;
    let tablet = model.tablet();
    let wanted: Vec<(TabletId, String)> =
        ids.iter().map(|id| (tablet.clone(), id.clone())).collect();
    tx.prefetch(&wanted).map_err(|err| invalid(&err))?;
    for id in ids {
        let Some(document) = tx
            .get(&tablet, id, &model.by_id())
            .map_err(|err| invalid(&err))?
        else {
            continue;
        };
        let Some(ts) = document.ts else {
            continue;
        };
        let old_keys = stored.of(id);
        if ts > watermark && old_keys.is_empty() {
            continue;
        }
        let keys: BTreeSet<(IndexId, Vec<u8>)> = {
            let host = crate::resolve::TxHost::new(&mut tx, &guard);
            let mut keys = pending_index_keys(guard.path_model(), model, &document.json, &host)
                .unwrap_or_default();
            if guard.text_rows().on {
                keys.extend(crate::text::text_keys(
                    model,
                    model.pending_params(),
                    &document.json,
                    id,
                    guard.path_model(),
                    &host,
                ));
            }
            keys.into_iter().collect()
        };
        let added: Vec<_> = keys.difference(&old_keys).cloned().collect();
        let removed: Vec<_> = old_keys.difference(&keys).cloned().collect();
        if added.is_empty() && removed.is_empty() {
            continue;
        }
        // A key the resource keeps keeps its row. Written again, it would be a second row.
        tx.stage_index(IndexPut {
            tablet: tablet.clone(),
            id: id.clone(),
            keys: added,
            old_keys: removed,
        })
        .map_err(|err| invalid(&err))?;
    }
    drop(guard);
    if tx.has_writes() {
        db.commit(tx)?;
    }
    Ok(())
}
