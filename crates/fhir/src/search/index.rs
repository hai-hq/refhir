//! A search index outside the database, and how a search picks between it and the database path.
//!
//! The index answers a [`SearchPlan`]: the clauses that the database's own index rows decide
//! exactly, as key ranges, with the caller's compartments and the page that is wanted. It returns
//! the ids of the page at its watermark. The search then reads those documents from the database
//! at that watermark and checks each of them again with the code the database path uses. A
//! failed check, an index that is behind or down, or a plan the index cannot answer sends the
//! search to the database path.
//!
//! Only a search that the server routes here can use the index (see [`with_route`]). Live queries
//! and searches inside a write never are: they need the `ReadSet` that only the database path
//! records.

use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use refhir_database::Database;
use refhir_types::{valid_id, DocumentId};

use super::*;

/// The first byte of a term that is not an index key. Index names start with a letter.
const SORT_TERM: u8 = 1;
const COMPARTMENT_TERM: u8 = 2;
const ID_TERM: u8 = 3;

/// Consecutive index failures that open the circuit breaker.
const BREAKER_FAILURES: u32 = 5;

/// How long the breaker stays open.
const BREAKER_OPEN: Duration = Duration::from_secs(30);

/// The ranges of one database index that a clause matches: a document matches when it has a key
/// in any of them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyRanges {
    pub index: IndexId,
    pub intervals: Vec<Interval>,
}

/// The kinds of search that an operator can route to the index (`[search] route`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RouteKind {
    Token,
    String,
    Reference,
    Uri,
    Date,
    Number,
    Quantity,
    Sort,
    Total,
}

impl RouteKind {
    pub const ALL: [RouteKind; 9] = [
        RouteKind::Token,
        RouteKind::String,
        RouteKind::Reference,
        RouteKind::Uri,
        RouteKind::Date,
        RouteKind::Number,
        RouteKind::Quantity,
        RouteKind::Sort,
        RouteKind::Total,
    ];

    pub fn name(self) -> &'static str {
        match self {
            RouteKind::Token => "token",
            RouteKind::String => "string",
            RouteKind::Reference => "reference",
            RouteKind::Uri => "uri",
            RouteKind::Date => "date",
            RouteKind::Number => "number",
            RouteKind::Quantity => "quantity",
            RouteKind::Sort => "sort",
            RouteKind::Total => "total",
        }
    }

    pub fn parse(name: &str) -> Option<RouteKind> {
        RouteKind::ALL.into_iter().find(|kind| kind.name() == name)
    }

    fn of(kind: SearchKind) -> Option<RouteKind> {
        Some(match kind {
            SearchKind::Token => RouteKind::Token,
            SearchKind::String => RouteKind::String,
            SearchKind::Reference => RouteKind::Reference,
            SearchKind::Uri => RouteKind::Uri,
            SearchKind::Date => RouteKind::Date,
            SearchKind::Number => RouteKind::Number,
            SearchKind::Quantity => RouteKind::Quantity,
            SearchKind::Composite | SearchKind::Special => return None,
        })
    }
}

/// Filters that come from the caller and the server, never from the query text.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AccessFilter {
    /// Every match is in each of these compartments, as `Type/id`: the caller's `_compartment`
    /// and the patient compartment of a patient-scoped token.
    pub compartments: Vec<String>,
}

/// A search that ReFHIR has authorized, parsed, and planned, in the terms of the database index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchPlan {
    pub type_name: String,
    /// Every one must hold. Each decides its clause exactly.
    pub clauses: Vec<KeyRanges>,
    /// The order of the matches when there is no `_sort`: by the first key each match has in these
    /// ranges, as the database path returns them.
    pub order: KeyRanges,
    /// `_sort`: parameter names, and whether each is descending. The id breaks a tie.
    pub sort: Vec<(String, bool)>,
    pub offset: usize,
    pub count: Option<usize>,
    pub access: AccessFilter,
    /// What the plan uses, for `[search] route`.
    pub kinds: BTreeSet<RouteKind>,
    /// The catalog the plan was made with ([`Catalog::search_id`]).
    pub catalog: usize,
}

/// The ids of one page, the version that the index matched, and the snapshot it matched them at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IdPage {
    pub ids: Vec<(DocumentId, Timestamp)>,
    pub total: usize,
    pub at: Timestamp,
}

#[derive(Debug)]
pub struct SearchIndexError(pub String);

impl std::fmt::Display for SearchIndexError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SearchIndexError {}

pub trait SearchIndex: Send + Sync {
    /// The last commit that the index holds and makes visible to searches.
    fn watermark(&self) -> Option<Timestamp>;
    /// How far behind a database snapshot the index may be: zero when its watermark has reached
    /// it, else the time since the index last caught up. `None` when it has never caught up.
    fn lag(&self, snapshot: Timestamp) -> Option<Duration>;
    /// Waits until the watermark reaches `ts`. False if `timeout` passes first.
    fn wait_for(&self, ts: Timestamp, timeout: Duration) -> bool;
    /// Whether this index can answer every clause and control of the plan.
    fn can_answer(&self, plan: &SearchPlan) -> bool;
    fn search(&self, plan: &SearchPlan) -> Result<IdPage, SearchIndexError>;
    /// How long the index took from its start to first catch up. `None` until it has.
    fn built_in(&self) -> Option<Duration>;
}

/// Which path answered a search.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchPath {
    Database,
    /// The index, with the snapshot the page is from.
    Index(Timestamp),
}

impl SearchPath {
    pub fn name(self) -> &'static str {
        match self {
            SearchPath::Database => "database",
            SearchPath::Index(_) => "index",
        }
    }
}

/// How searches use the index: `[search]` in the configuration, and the circuit breaker.
pub struct RoutePolicy {
    pub max_lag: Duration,
    /// How long a request with `X-Refhir-Min-Ts` waits for the index before it uses the database.
    pub min_ts_wait: Duration,
    pub kinds: BTreeSet<RouteKind>,
    failures: AtomicU32,
    open_until: Mutex<Option<Instant>>,
    counters: RouteCounters,
}

/// What the router did, since the process started.
#[derive(Default)]
pub struct RouteCounters {
    pub index: AtomicU64,
    pub unsupported: AtomicU64,
    pub behind: AtomicU64,
    pub failed: AtomicU64,
    pub check_failed: AtomicU64,
}

impl RoutePolicy {
    pub fn new(max_lag: Duration, min_ts_wait: Duration, kinds: BTreeSet<RouteKind>) -> Self {
        Self {
            max_lag,
            min_ts_wait,
            kinds,
            failures: AtomicU32::new(0),
            open_until: Mutex::new(None),
            counters: RouteCounters::default(),
        }
    }

    pub fn counters(&self) -> &RouteCounters {
        &self.counters
    }

    fn routes(&self, kinds: &BTreeSet<RouteKind>) -> bool {
        kinds.is_subset(&self.kinds)
    }

    /// Whether the breaker lets a search ask the index.
    pub fn closed(&self) -> bool {
        let mut open = self.open_until.lock().expect("breaker");
        match *open {
            Some(until) if Instant::now() < until => false,
            Some(_) => {
                *open = None;
                self.failures.store(0, Ordering::Relaxed);
                true
            }
            None => true,
        }
    }

    fn failed(&self) {
        if self.failures.fetch_add(1, Ordering::Relaxed) + 1 >= BREAKER_FAILURES {
            *self.open_until.lock().expect("breaker") = Some(Instant::now() + BREAKER_OPEN);
            tracing::warn!("search index failed {BREAKER_FAILURES} times; using the database");
        }
    }

    fn succeeded(&self) {
        self.failures.store(0, Ordering::Relaxed);
    }
}

/// What the server lends one search: the index, the database to read the page from, and the
/// policy.
#[derive(Clone)]
pub struct Route {
    pub index: Arc<dyn SearchIndex>,
    pub db: Arc<Database>,
    pub policy: Arc<RoutePolicy>,
    /// `X-Refhir-Min-Ts`: the page must be at least this new.
    pub min_ts: Option<Timestamp>,
}

thread_local! {
    static ROUTE: RefCell<Option<Route>> = const { RefCell::new(None) };
    static ANSWERED: Cell<Option<SearchPath>> = const { Cell::new(None) };
}

/// Runs `f` with `route` lent to the first search it makes, and says which path answered it.
/// Searches that `f` makes after the first, such as `_include`, use the database path.
pub fn with_route<T>(route: Route, f: impl FnOnce() -> T) -> (T, Option<SearchPath>) {
    struct Clear;
    impl Drop for Clear {
        fn drop(&mut self) {
            ROUTE.with(|cell| cell.borrow_mut().take());
        }
    }
    ROUTE.with(|cell| *cell.borrow_mut() = Some(route));
    ANSWERED.with(|cell| cell.set(None));
    let clear = Clear;
    let value = f();
    drop(clear);
    (value, ANSWERED.with(Cell::take))
}

pub(super) fn take_route() -> Option<Route> {
    ROUTE.with(|cell| cell.borrow_mut().take())
}

fn answered(path: SearchPath) {
    ANSWERED.with(|cell| cell.set(Some(path)));
}

/// The bytes of an index key as a term of the search index.
pub fn key_term(index: &IndexId, key: &[u8]) -> Vec<u8> {
    let mut term = Vec::with_capacity(index.as_bytes().len() + 1 + key.len());
    term.extend_from_slice(index.as_bytes());
    term.push(0);
    term.extend_from_slice(key);
    term
}

/// The terms a range of an index key covers: inclusive start, exclusive end.
pub fn key_term_range(index: &IndexId, interval: &Interval) -> (Vec<u8>, Vec<u8>) {
    let start = key_term(index, &interval.start);
    let end = match &interval.end {
        Some(end) => key_term(index, end),
        None => {
            let mut end = index.as_bytes().to_vec();
            end.push(1);
            end
        }
    };
    (start, end)
}

/// The first bytes of the sort terms of a parameter, which hold one term for each document.
pub fn sort_term_prefix(name: &str) -> Vec<u8> {
    let mut term = vec![SORT_TERM];
    term.extend_from_slice(name.as_bytes());
    term.push(0);
    term
}

pub fn compartment_term(compartment: &str) -> Vec<u8> {
    let mut term = vec![COMPARTMENT_TERM];
    term.extend_from_slice(compartment.as_bytes());
    term
}

/// The term that breaks a tie of the sort terms: the id, as the database path compares it.
pub fn id_term_prefix() -> Vec<u8> {
    vec![ID_TERM]
}

/// Whether a term is a database index key, which the log adds and removes. The other terms are
/// worked out from the document.
pub fn is_key_term(term: &[u8]) -> bool {
    term.first().is_some_and(|byte| *byte > ID_TERM)
}

/// A parameter whose sort term the index holds.
fn sorts_in_index(param: &crate::catalog::SearchParam) -> bool {
    param.status == refhir_persistence::ParamStatus::Ready
        && param.extractor.sorting() == Sorting::Text
        && !param.extractor.reads_world()
}

/// Whether the index holds the compartment terms of `type_name` for compartment `code`.
fn compartment_in_index(catalog: &Catalog, model: &ResourceModel, code: &str) -> bool {
    if model.name == code {
        return true;
    }
    let Some(compartment) = catalog.compartment(code) else {
        return true;
    };
    let params: Vec<_> = compartment
        .params_for(&model.name)
        .unwrap_or_default()
        .iter()
        .filter_map(|name| model.ready_param(name))
        .collect();
    let plain: Vec<_> = params
        .iter()
        .filter(|param| !param.extractor.reads_world())
        .collect();
    // A parameter that reads a referenced resource adds no member when a plain one of the same
    // compartment reads all its references.
    params.iter().all(|param| {
        !param.extractor.reads_world()
            || plain.iter().any(|other| {
                param
                    .extractor
                    .reads_subset_of(&model.name, &other.extractor)
            })
    })
}

/// The terms of a document that come from the document itself and not from the index log: a sort
/// term for each parameter it can sort by, its compartments, and its id.
pub fn derived_terms(
    catalog: &Catalog,
    type_name: &str,
    id: &str,
    resource: &Value,
) -> Vec<Vec<u8>> {
    let Ok(model) = catalog.get(type_name) else {
        return Vec::new();
    };
    let mut terms = Vec::new();
    let mut id_term = id_term_prefix();
    id_term.extend_from_slice(id.as_bytes());
    terms.push(id_term);
    let mut by_id = sort_term_prefix("_id");
    by_id.extend_from_slice(id.to_lowercase().as_bytes());
    terms.push(by_id);
    for param in model.params.iter().filter(|param| sorts_in_index(param)) {
        let mut term = sort_term_prefix(&param.name);
        term.extend_from_slice(sort_key(catalog, model, resource, &param.name, None).as_bytes());
        terms.push(term);
    }
    for code in catalog.compartment_codes() {
        if model.name == code {
            terms.push(compartment_term(&format!("{code}/{id}")));
            continue;
        }
        let Some(params) = catalog
            .compartment(code)
            .and_then(|compartment| compartment.params_for(&model.name))
        else {
            continue;
        };
        let mut owners = BTreeSet::new();
        for param in params.iter().filter_map(|name| model.ready_param(name)) {
            if param.extractor.reads_world() {
                continue;
            }
            for reference in param
                .extractor
                .indexed(resource, catalog.path_model(), &SortHost)
            {
                // `in_compartment` matches `Type/id` and any reference that ends with `/Type/id`.
                let mut segments = reference.rsplit('/');
                if let (Some(owner), Some(kind)) = (segments.next(), segments.next()) {
                    if kind == code && valid_id(owner) {
                        owners.insert(owner.to_string());
                    }
                }
            }
        }
        for owner in owners {
            terms.push(compartment_term(&format!("{code}/{owner}")));
        }
    }
    terms
}

/// The index terms of one clause, if the database index decides it exactly.
fn exact_ranges(model: &ResourceModel, clause: &Clause) -> Option<(KeyRanges, RouteKind)> {
    match clause {
        Clause::Id(ids) => Some((
            KeyRanges {
                index: model.by_id(),
                intervals: ids
                    .iter()
                    .map(|id| Interval::point(exact_key(id)))
                    .collect(),
            },
            RouteKind::Token,
        )),
        Clause::Param {
            name,
            modifier: None,
            values,
        } => {
            let param = model.ready_param(name)?;
            let kind = RouteKind::of(param.extractor.kind())?;
            let mut intervals = Vec::new();
            for value in values {
                // The range holds only matches, and every match.
                if !param.extractor.index_proves(value)
                    || !param.extractor.index_is_complete(&model.name, value)
                {
                    return None;
                }
                intervals.extend(probe_ranges(param.extractor.probe(value))?.1);
            }
            Some((
                KeyRanges {
                    index: model.search_index(name),
                    intervals,
                },
                kind,
            ))
        }
        _ => None,
    }
}

/// The plan for a search, or `None` when the index cannot answer some part of it exactly.
pub(super) fn plan(
    catalog: &Catalog,
    model: &ResourceModel,
    clauses: &[Clause],
    controls: &Controls,
) -> Option<SearchPlan> {
    if controls.near.is_some() {
        return None;
    }
    let mut kinds = BTreeSet::new();
    let mut ranges = Vec::with_capacity(clauses.len());
    for clause in clauses {
        let (found, kind) = exact_ranges(model, clause)?;
        kinds.insert(kind);
        ranges.push(found);
    }
    for (name, _) in &controls.sort {
        if name != "_id" && !model.ready_param(name).is_some_and(sorts_in_index) {
            return None;
        }
    }
    if !controls.sort.is_empty() {
        kinds.insert(RouteKind::Sort);
    }
    if controls.needs_total() {
        kinds.insert(RouteKind::Total);
    }
    let mut compartments = Vec::new();
    for within in &controls.compartments {
        if !valid_id(&within.id) || !compartment_in_index(catalog, model, &within.type_name) {
            return None;
        }
        compartments.push(format!("{}/{}", within.type_name, within.id));
    }
    Some(SearchPlan {
        type_name: model.name.clone(),
        order: order_of(model, clauses),
        clauses: ranges,
        sort: controls.sort.clone(),
        offset: controls.offset,
        count: controls.count,
        access: AccessFilter { compartments },
        kinds,
        catalog: catalog.search_id(),
    })
}

/// The ranges whose keys give the order of the matches with no `_sort`: what `choose_index` reads
/// when the parameters alone decide.
fn order_of(model: &ResourceModel, clauses: &[Clause]) -> KeyRanges {
    for clause in clauses {
        if let Clause::Id(ids) = clause {
            return KeyRanges {
                index: model.by_id(),
                intervals: ids
                    .iter()
                    .map(|id| Interval::point(exact_key(id)))
                    .collect(),
            };
        }
    }
    let mut found = candidates(model, clauses);
    match first_choice(&found) {
        Some(first) => {
            let first = found.swap_remove(first);
            KeyRanges {
                index: model.search_index(&first.name),
                intervals: first.intervals,
            }
        }
        None => KeyRanges {
            index: model.by_id(),
            intervals: vec![Interval::all()],
        },
    }
}

/// Why a search did not use the index.
enum Fallback {
    Unsupported,
    Behind,
    Failed,
    CheckFailed,
}

/// Answers a search from the index, or `None` for the database path.
#[allow(clippy::too_many_arguments)]
pub(super) fn answer(
    route: &Route,
    tx: &Transaction,
    catalog: &Catalog,
    model: &ResourceModel,
    params: &BTreeMap<String, String>,
    clauses: &[Clause],
    controls: &Controls,
    warnings: &[Value],
) -> Option<(Value, Work)> {
    match try_answer(
        route, tx, catalog, model, params, clauses, controls, warnings,
    ) {
        Ok(found) => {
            route.policy.counters.index.fetch_add(1, Ordering::Relaxed);
            Some(found)
        }
        Err(reason) => {
            let counters = &route.policy.counters;
            let counter = match reason {
                Fallback::Unsupported => &counters.unsupported,
                Fallback::Behind => &counters.behind,
                Fallback::Failed => &counters.failed,
                Fallback::CheckFailed => &counters.check_failed,
            };
            counter.fetch_add(1, Ordering::Relaxed);
            answered(SearchPath::Database);
            None
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn try_answer(
    route: &Route,
    tx: &Transaction,
    catalog: &Catalog,
    model: &ResourceModel,
    params: &BTreeMap<String, String>,
    clauses: &[Clause],
    controls: &Controls,
    warnings: &[Value],
) -> Result<(Value, Work), Fallback> {
    let policy = &route.policy;
    // A `_cursor` reads the snapshot of its first page, and the index holds only its watermark.
    if controls.at.is_some() {
        return Err(Fallback::Unsupported);
    }
    let plan = plan(catalog, model, clauses, controls).ok_or(Fallback::Unsupported)?;
    if !policy.routes(&plan.kinds) || !route.index.can_answer(&plan) {
        return Err(Fallback::Unsupported);
    }
    if !policy.closed() {
        return Err(Fallback::Failed);
    }
    match route.index.lag(tx.begin_timestamp()) {
        Some(lag) if lag <= policy.max_lag => {}
        _ => return Err(Fallback::Behind),
    }
    if let Some(min) = route.min_ts {
        if !route.index.wait_for(min, policy.min_ts_wait) {
            return Err(Fallback::Behind);
        }
    }
    let page = route.index.search(&plan).map_err(|err| {
        tracing::warn!("search index failed: {err}");
        policy.failed();
        Fallback::Failed
    })?;
    // The index follows this database, so it has its watermark unless the database is a replica
    // that another process is ahead of.
    if !route.db.wait_for_ts(page.at, policy.min_ts_wait) {
        return Err(Fallback::Behind);
    }
    let mut at = route.db.begin_at(page.at);
    let ids: Vec<DocumentId> = page.ids.iter().map(|(id, _)| id.clone()).collect();
    let documents = if controls.needs_documents() {
        route
            .db
            .reader()
            .latest_documents(&ids, page.at)
            .map_err(|_| Fallback::Failed)?
            .into_iter()
            .map(Some)
            .collect()
    } else {
        vec![None; ids.len()]
    };
    let mut work = Work {
        rows: page.total,
        fetched: ids.len(),
        ..Work::default()
    };
    let mut found = Vec::with_capacity(ids.len());
    {
        let host = TxHost::new(&mut at, catalog);
        let checks = Checks {
            clauses,
            proven: None,
            chain_ids: &[],
            has_ids: &[],
            without_has: false,
            settled: false,
        };
        for ((id, matched), document) in page.ids.iter().zip(documents) {
            let id = id.id_str().unwrap_or("").to_string();
            let Some(document) = document else {
                found.push((id, Value::Null));
                continue;
            };
            let json = match document {
                Some(entry) if entry.ts == *matched => entry
                    .value
                    .as_deref()
                    .and_then(|text| serde_json::from_str::<Value>(text).ok()),
                _ => None,
            };
            work.decoded += 1;
            work.checked += 1;
            let Some(json) =
                json.filter(|json| row_matches(catalog, model, json, &checks, controls, &host))
            else {
                tracing::warn!(
                    resource = %format!("{}/{id}", model.name),
                    at = page.at.as_u64(),
                    "search index returned a resource that does not match; using the database"
                );
                policy.failed();
                return Err(Fallback::CheckFailed);
            };
            found.push((id.clone(), decorate(json, &id, Some(*matched))));
        }
    }
    policy.succeeded();
    let mut bundle = assemble(&mut at, catalog, model, params, controls, found, page.total)
        .map_err(|_| Fallback::Failed)?;
    if controls.summary.as_deref() != Some("count") {
        report(&mut bundle, warnings);
    }
    answered(SearchPath::Index(page.at));
    Ok((bundle, work))
}
