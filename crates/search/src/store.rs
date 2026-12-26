//! One copy of a tenant's index in a directory: a Tantivy document for each live resource.
//!
//! A document holds every index key the database holds for the resource, read from the index log,
//! so a key range of the database index is a term range here. It also holds terms worked out from
//! the resource: one sort term for each parameter it can sort by, its compartments, and its id.

use std::cmp::Ordering;
use std::collections::{BTreeSet, HashMap};
use std::io;
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, RwLock};

use refhir_fhir::search_index::{
    compartment_term, derived_terms, id_term_prefix, is_key_term, key_term, key_term_range,
    sort_term_prefix, IdPage, SearchPlan,
};
use refhir_fhir::Catalog;
use refhir_persistence::DocumentLogEntry;
use refhir_types::{DocumentId, IndexId, Interval, TabletId, Timestamp};
use tantivy::collector::{Collector, DocSetCollector, SegmentCollector};
use tantivy::query::{BooleanQuery, InvertedIndexRangeQuery, Occur, Query, TermQuery};
use tantivy::schema::{
    BytesOptions, Field, IndexRecordOption, Schema, Value, FAST, STORED, STRING,
};
use tantivy::{
    DocId, Index, IndexReader, IndexWriter, ReloadPolicy, Score, Searcher, SegmentReader,
    TantivyDocument, Term,
};

/// Memory the writer may buffer before it writes a segment.
const WRITER_MEMORY: usize = 64 * 1024 * 1024;

/// Hits a segment holds while it ranks, as a multiple of the page: past it, it keeps the page.
const TRIM_FACTOR: usize = 2;

pub type StoreError = tantivy::TantivyError;

/// One commit of the log, with the target of each index row (`None` for a tombstone).
pub struct Commit {
    pub ts: Timestamp,
    pub documents: Vec<DocumentLogEntry>,
    pub index_writes: Vec<(IndexId, Vec<u8>, Option<DocumentId>)>,
}

#[derive(Clone, Copy)]
struct Fields {
    doc: Field,
    ts: Field,
    terms: Field,
}

const TERMS: &str = "t";

fn schema() -> (Schema, Fields) {
    let mut builder = Schema::builder();
    let doc = builder.add_text_field("doc", STRING | STORED);
    let ts = builder.add_u64_field("ts", FAST | STORED);
    let terms = builder.add_bytes_field(
        TERMS,
        BytesOptions::default()
            .set_indexed()
            .set_fast()
            .set_stored(),
    );
    (builder.build(), Fields { doc, ts, terms })
}

/// What each Tantivy commit stores with it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Meta {
    pub watermark: Timestamp,
    pub fingerprint: u64,
}

impl Meta {
    fn encode(self) -> String {
        format!("{} {}", self.watermark.as_u64(), self.fingerprint)
    }

    fn decode(text: &str) -> Option<Meta> {
        let (watermark, fingerprint) = text.split_once(' ')?;
        Some(Meta {
            watermark: Timestamp::from_u64(watermark.parse().ok()?).ok()?,
            fingerprint: fingerprint.parse().ok()?,
        })
    }
}

/// A searcher and the watermark it holds, taken together.
#[derive(Clone)]
struct View {
    searcher: Searcher,
    at: Timestamp,
}

pub struct Generation {
    pub dir: PathBuf,
    pub fingerprint: u64,
    reader: IndexReader,
    writer: Mutex<IndexWriter>,
    fields: Fields,
    view: RwLock<View>,
}

/// A resource while a batch changes it.
#[derive(Default)]
struct Pending {
    keys: BTreeSet<Vec<u8>>,
    derived: Vec<Vec<u8>>,
    ts: u64,
    live: bool,
    dirty: bool,
}

impl Generation {
    /// Opens the copy in `dir`, or `None` when it is missing or was built for other definitions.
    pub fn open(dir: &Path, fingerprint: u64) -> Result<Option<Generation>, StoreError> {
        if !dir.join("meta.json").exists() {
            return Ok(None);
        }
        let index = Index::open_in_dir(dir)?;
        let meta = index
            .load_metas()?
            .payload
            .as_deref()
            .and_then(Meta::decode);
        match meta {
            Some(meta) if meta.fingerprint == fingerprint => {
                Self::from_index(dir, index, fingerprint, meta.watermark).map(Some)
            }
            _ => Ok(None),
        }
    }

    pub fn create(dir: &Path, fingerprint: u64) -> Result<Generation, StoreError> {
        std::fs::create_dir_all(dir)?;
        let index = Index::create_in_dir(dir, schema().0)?;
        Self::from_index(dir, index, fingerprint, Timestamp::ZERO)
    }

    fn from_index(
        dir: &Path,
        index: Index,
        fingerprint: u64,
        watermark: Timestamp,
    ) -> Result<Generation, StoreError> {
        let (expected, fields) = schema();
        if index.schema() != expected {
            return Err(StoreError::SchemaError(
                "the index has another schema".into(),
            ));
        }
        let reader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::Manual)
            .try_into()?;
        let writer = index.writer_with_num_threads(1, WRITER_MEMORY)?;
        let view = View {
            searcher: reader.searcher(),
            at: watermark,
        };
        Ok(Generation {
            dir: dir.to_path_buf(),
            fingerprint,
            reader,
            writer: Mutex::new(writer),
            fields,
            view: RwLock::new(view),
        })
    }

    /// The last commit the searches see.
    pub fn watermark(&self) -> Timestamp {
        self.view.read().expect("view").at
    }

    /// Applies `commits` in order, up to and including `through`, and makes them visible. A commit
    /// at or below the watermark was applied before and is skipped.
    pub fn apply(
        &self,
        catalog: &Catalog,
        commits: &[Commit],
        through: Timestamp,
    ) -> Result<(), StoreError> {
        let view = self.view.read().expect("view").clone();
        if through <= view.at {
            return Ok(());
        }
        let mut pending: HashMap<String, Pending> = HashMap::new();
        // The resource each key that this batch added belongs to.
        let mut owners: HashMap<Vec<u8>, String> = HashMap::new();
        for commit in commits.iter().filter(|commit| commit.ts > view.at) {
            for document in &commit.documents {
                let name = doc_name(&document.id);
                let item = self.load(&mut pending, &view.searcher, &name)?;
                if document.ts.as_u64() <= item.ts {
                    continue;
                }
                item.ts = document.ts.as_u64();
                item.dirty = true;
                let json = document
                    .value
                    .as_deref()
                    .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok());
                match json {
                    Some(json) => {
                        item.live = true;
                        let id = document.id.id_str().unwrap_or("");
                        item.derived =
                            derived_terms(catalog, document.id.tablet.as_str(), id, &json);
                    }
                    None => {
                        item.live = false;
                        item.derived.clear();
                        for key in std::mem::take(&mut item.keys) {
                            owners.remove(&key);
                        }
                    }
                }
            }
            for (index, key, target) in &commit.index_writes {
                let term = key_term(index, key);
                match target {
                    Some(id) => {
                        let name = doc_name(id);
                        let item = self.load(&mut pending, &view.searcher, &name)?;
                        item.keys.insert(term.clone());
                        item.dirty = true;
                        owners.insert(term, name);
                    }
                    None => {
                        let owner = match owners.remove(&term) {
                            Some(owner) => Some(owner),
                            None => self.owner_of(&view.searcher, &term)?,
                        };
                        if let Some(owner) = owner {
                            let item = self.load(&mut pending, &view.searcher, &owner)?;
                            item.dirty |= item.keys.remove(&term);
                        }
                    }
                }
            }
        }
        let dirty = pending.values().any(|item| item.dirty);
        if dirty {
            let mut writer = self.writer.lock().expect("writer");
            for (name, item) in pending.into_iter().filter(|(_, item)| item.dirty) {
                writer.delete_term(Term::from_field_text(self.fields.doc, &name));
                if !item.live {
                    continue;
                }
                let mut document = TantivyDocument::default();
                document.add_text(self.fields.doc, &name);
                document.add_u64(self.fields.ts, item.ts);
                for term in item.keys.iter().chain(&item.derived) {
                    document.add_bytes(self.fields.terms, term);
                }
                writer.add_document(document)?;
            }
            let mut prepared = writer.prepare_commit()?;
            prepared.set_payload(
                &Meta {
                    watermark: through,
                    fingerprint: self.fingerprint,
                }
                .encode(),
            );
            prepared.commit()?;
            self.reader.reload()?;
        }
        // With nothing to write, the stored watermark stays behind. A restart reads those commits
        // again and finds nothing to change.
        *self.view.write().expect("view") = View {
            searcher: self.reader.searcher(),
            at: through,
        };
        Ok(())
    }

    fn load<'a>(
        &self,
        pending: &'a mut HashMap<String, Pending>,
        searcher: &Searcher,
        name: &str,
    ) -> Result<&'a mut Pending, StoreError> {
        if !pending.contains_key(name) {
            let found = self.stored(searcher, name)?;
            pending.insert(name.to_string(), found);
        }
        Ok(pending.get_mut(name).expect("inserted"))
    }

    /// The resource as the last commit stored it.
    fn stored(&self, searcher: &Searcher, name: &str) -> Result<Pending, StoreError> {
        let query = TermQuery::new(
            Term::from_field_text(self.fields.doc, name),
            IndexRecordOption::Basic,
        );
        let Some(address) = searcher
            .search(&query, &DocSetCollector)?
            .into_iter()
            .next()
        else {
            return Ok(Pending::default());
        };
        let document: TantivyDocument = searcher.doc(address)?;
        let mut found = Pending {
            ts: document
                .get_first(self.fields.ts)
                .and_then(|value| value.as_u64())
                .unwrap_or(0),
            live: true,
            ..Pending::default()
        };
        for value in document.get_all(self.fields.terms) {
            let Some(term) = value.as_bytes() else {
                continue;
            };
            if is_key_term(term) {
                found.keys.insert(term.to_vec());
            } else {
                found.derived.push(term.to_vec());
            }
        }
        Ok(found)
    }

    /// The resource that holds an index key, by its document name.
    fn owner_of(&self, searcher: &Searcher, term: &[u8]) -> Result<Option<String>, StoreError> {
        let query = TermQuery::new(
            Term::from_field_bytes(self.fields.terms, term),
            IndexRecordOption::Basic,
        );
        let Some(address) = searcher
            .search(&query, &DocSetCollector)?
            .into_iter()
            .next()
        else {
            return Ok(None);
        };
        let document: TantivyDocument = searcher.doc(address)?;
        Ok(document
            .get_first(self.fields.doc)
            .and_then(|value| value.as_str())
            .map(str::to_string))
    }

    /// The page of ids a plan asks for, at the watermark.
    pub fn search(&self, plan: &SearchPlan) -> Result<IdPage, StoreError> {
        let view = self.view.read().expect("view").clone();
        let terms = self.fields.terms;
        let range = |start: Vec<u8>, end: Vec<u8>| -> Box<dyn Query> {
            Box::new(InvertedIndexRangeQuery::new(
                Bound::Included(Term::from_field_bytes(terms, &start)),
                Bound::Excluded(Term::from_field_bytes(terms, &end)),
            ))
        };
        let ranges = |index: &IndexId, intervals: &[Interval]| -> Box<dyn Query> {
            let mut alternatives: Vec<(Occur, Box<dyn Query>)> = intervals
                .iter()
                .map(|interval| {
                    let (start, end) = key_term_range(index, interval);
                    (Occur::Should, range(start, end))
                })
                .collect();
            if alternatives.len() == 1 {
                return alternatives.pop().expect("one").1;
            }
            Box::new(BooleanQuery::new(alternatives))
        };
        let by_id = IndexId::new(format!("{}/by_id", plan.type_name));
        let mut must: Vec<(Occur, Box<dyn Query>)> =
            vec![(Occur::Must, ranges(&by_id, &[Interval::all()]))];
        for clause in &plan.clauses {
            must.push((Occur::Must, ranges(&clause.index, &clause.intervals)));
        }
        for compartment in &plan.access.compartments {
            must.push((
                Occur::Must,
                Box::new(TermQuery::new(
                    Term::from_field_bytes(terms, &compartment_term(compartment)),
                    IndexRecordOption::Basic,
                )),
            ));
        }
        let query = BooleanQuery::new(must);
        let mut specs = Vec::new();
        if plan.sort.is_empty() {
            specs.push(Spec {
                ranges: plan
                    .order
                    .intervals
                    .iter()
                    .map(|interval| key_term_range(&plan.order.index, interval))
                    .collect(),
                descending: false,
            });
        } else {
            for (name, descending) in &plan.sort {
                specs.push(Spec::prefix(sort_term_prefix(name), *descending));
            }
        }
        // The last one names the resource and breaks a tie, as the database path does.
        specs.push(Spec::prefix(id_term_prefix(), false));
        let wanted = plan
            .count
            .map_or(usize::MAX, |count| plan.offset.saturating_add(count));
        let collector = PageCollector { specs, wanted };
        let (hits, total) = view.searcher.search(&query, &collector)?;
        let ids = hits
            .into_iter()
            .skip(plan.offset)
            .take(plan.count.unwrap_or(usize::MAX))
            .filter_map(|hit| {
                let id = hit.keys.last()?.get(1..)?.to_vec();
                Some((
                    DocumentId::new(TabletId::new(plan.type_name.clone()), id),
                    Timestamp::from_u64(hit.ts).ok()?,
                ))
            })
            .collect();
        Ok(IdPage {
            ids,
            total,
            at: view.at,
        })
    }
}

fn doc_name(id: &DocumentId) -> String {
    format!("{}/{}", id.tablet.as_str(), String::from_utf8_lossy(&id.id))
}

/// One key a match is ranked by: the first term it has in these ranges.
#[derive(Clone)]
struct Spec {
    ranges: Vec<(Vec<u8>, Vec<u8>)>,
    descending: bool,
}

impl Spec {
    fn prefix(prefix: Vec<u8>, descending: bool) -> Spec {
        let end = Interval::prefix(prefix.clone())
            .end
            .unwrap_or_else(|| vec![u8::MAX; prefix.len() + 1]);
        Spec {
            ranges: vec![(prefix, end)],
            descending,
        }
    }
}

fn compare<T: Ord>(left: &[T], right: &[T], specs: &[Spec]) -> Ordering {
    for (spec, (left, right)) in specs.iter().zip(left.iter().zip(right)) {
        let ordering = left.cmp(right);
        let ordering = if spec.descending {
            ordering.reverse()
        } else {
            ordering
        };
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
    Ordering::Equal
}

/// A match with the terms it is ranked by, and the version it was matched at.
struct Hit {
    keys: Vec<Vec<u8>>,
    ts: u64,
}

/// Counts the matches and keeps the first `wanted` of them in order.
struct PageCollector {
    specs: Vec<Spec>,
    wanted: usize,
}

struct SegmentPage {
    specs: Vec<Spec>,
    /// For each spec, its ranges as term ordinals of this segment: inclusive start, exclusive end.
    ords: Vec<Vec<(u64, u64)>>,
    column: Option<tantivy::columnar::BytesColumn>,
    ts: tantivy::columnar::Column<u64>,
    wanted: usize,
    hits: Vec<(Vec<Option<u64>>, DocId)>,
    count: usize,
}

fn ord_range(
    column: &tantivy::columnar::BytesColumn,
    start: &[u8],
    end: &[u8],
) -> io::Result<(u64, u64)> {
    let (low, high) = column
        .dictionary()
        .term_bounds_to_ord(Bound::Included(start), Bound::Excluded(end))?;
    let low = match low {
        Bound::Included(ord) => ord,
        Bound::Excluded(ord) => ord + 1,
        Bound::Unbounded => 0,
    };
    let high = match high {
        Bound::Included(ord) => ord + 1,
        Bound::Excluded(ord) => ord,
        Bound::Unbounded => u64::MAX,
    };
    Ok((low, high))
}

impl Collector for PageCollector {
    type Fruit = (Vec<Hit>, usize);
    type Child = SegmentPage;

    fn for_segment(&self, _segment: u32, reader: &SegmentReader) -> tantivy::Result<SegmentPage> {
        let column = reader.fast_fields().bytes(TERMS)?;
        let ts = reader.fast_fields().u64("ts")?;
        let mut ords = Vec::with_capacity(self.specs.len());
        for spec in &self.specs {
            let mut found = Vec::new();
            if let Some(column) = &column {
                for (start, end) in &spec.ranges {
                    found.push(ord_range(column, start, end)?);
                }
            }
            ords.push(found);
        }
        Ok(SegmentPage {
            specs: self.specs.clone(),
            ords,
            column,
            ts,
            wanted: self.wanted,
            hits: Vec::new(),
            count: 0,
        })
    }

    fn requires_scoring(&self) -> bool {
        false
    }

    fn merge_fruits(&self, fruits: Vec<(Vec<Hit>, usize)>) -> tantivy::Result<(Vec<Hit>, usize)> {
        let total = fruits.iter().map(|(_, count)| count).sum();
        let mut hits: Vec<Hit> = fruits.into_iter().flat_map(|(hits, _)| hits).collect();
        hits.sort_by(|left, right| compare(&left.keys, &right.keys, &self.specs));
        hits.truncate(self.wanted);
        Ok((hits, total))
    }
}

impl SegmentPage {
    fn trim(&mut self, keep: usize) {
        let specs = &self.specs;
        if keep < self.hits.len() {
            self.hits
                .select_nth_unstable_by(keep, |left, right| compare(&left.0, &right.0, specs));
            self.hits.truncate(keep);
        }
    }
}

impl SegmentCollector for SegmentPage {
    type Fruit = (Vec<Hit>, usize);

    fn collect(&mut self, doc: DocId, _score: Score) {
        self.count += 1;
        if self.wanted == 0 {
            return;
        }
        let Some(column) = &self.column else {
            return;
        };
        let mut keys = vec![None; self.specs.len()];
        for ord in column.term_ords(doc) {
            for (at, ranges) in self.ords.iter().enumerate() {
                if ranges
                    .iter()
                    .any(|(low, high)| (*low..*high).contains(&ord))
                    && keys[at].is_none_or(|kept| ord < kept)
                {
                    keys[at] = Some(ord);
                }
            }
        }
        self.hits.push((keys, doc));
        let limit = self.wanted.saturating_mul(TRIM_FACTOR).max(1024);
        if self.hits.len() >= limit {
            let wanted = self.wanted;
            self.trim(wanted);
        }
    }

    fn harvest(mut self) -> (Vec<Hit>, usize) {
        let wanted = self.wanted;
        self.trim(wanted);
        let specs = &self.specs;
        self.hits
            .sort_by(|left, right| compare(&left.0, &right.0, specs));
        let Some(column) = &self.column else {
            return (Vec::new(), self.count);
        };
        let hits = self
            .hits
            .iter()
            .map(|(ords, doc)| {
                let keys = ords
                    .iter()
                    .map(|ord| {
                        let mut bytes = Vec::new();
                        if let Some(ord) = ord {
                            let _ = column.ord_to_bytes(*ord, &mut bytes);
                        }
                        bytes
                    })
                    .collect();
                Hit {
                    keys,
                    ts: self.ts.first(*doc).unwrap_or(0),
                }
            })
            .collect();
        (hits, self.count)
    }
}
