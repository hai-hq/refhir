use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashSet};

use refhir_database::{ScannedEntry, ScannedRow, ScannedText, Transaction};
use refhir_types::{
    exact_key, sortable_f64, string_interval, token_interval, DocumentId, IndexId, Interval,
    TabletId, Timestamp,
};
use refhir_validate::{TermAnswer, Terminology};
use serde_json::{json, Value};

use crate::catalog::{Catalog, ReferencePolicy, ResourceModel, SearchParam};
use crate::error::FhirError;
use crate::extract::{
    date_sort_key, names_a_system, present_operand, Bound, ElementCode, Probe, ReferenceId,
    SearchKind, Sorting,
};
use crate::ops::decorate;
use crate::resolve::TxHost;
use crate::spatial::Near;

#[cfg(test)]
mod audit_tests;
mod criteria;
mod index;
mod text_scan;
pub use criteria::{read_criteria, Criteria};
pub use index::{
    compartment_term, derived_terms, id_term_prefix, is_key_term, key_term, key_term_range,
    sort_term_prefix, with_route, AccessFilter, IdPage, KeyRanges, Route, RouteCounters, RouteKind,
    RoutePolicy, SearchIndex, SearchIndexError, SearchPath, SearchPlan,
};

/// The extension FHIR defines for the distance between a place found by `near` and the point
/// searched from. It goes on the entry's `search`.
const LOCATION_DISTANCE: &str = "http://hl7.org/fhir/StructureDefinition/location-distance";

const MODIFIERS: &[&str] = &[
    "exact",
    "contains",
    "missing",
    "text",
    "not",
    "above",
    "below",
    "in",
    "not-in",
    "of-type",
    "identifier",
];

const WIDE: &[&str] = &[
    "contains", "missing", "not", "text", "above", "below", "in", "not-in", "of-type",
];

/// A search is limited to this compartment (`Patient/p1`), whatever else the caller asks for. Only
/// the server sets it, to keep a patient-scoped token to its own patient: `_compartment` is the
/// caller's to choose, so a limit carried there could be replaced by the caller. The two are
/// combined, so this can only narrow what a search returns.
pub const PATIENT_COMPARTMENT: &str = "_patientCompartment";

/// The argument the server sets on a search to say it is lenient (`"lenient"`), from the `Prefer:
/// handling=lenient` header. It is not a search parameter, and not the client's to set: see
/// `CONTROL_ARGS`.
pub const HANDLING: &str = "_handling";

/// The argument the server sets on a search `GET` to say how many matches a page has when the
/// request names no `_count`. It is not a search parameter, and not the client's to set: see
/// `CONTROL_ARGS`. The search then runs as if the request had said `_count`, so the Bundle's links
/// show the page that applied, and nothing else sees a `_count` the client did not send.
pub const DEFAULT_COUNT: &str = "_defaultCount";

/// The compartment parameters are not part of a search's identity: a paging link or a cursor does
/// not carry them, because each request gets its limit from the server again.
fn is_compartment_param(key: &str) -> bool {
    key == "_compartment" || key == PATIENT_COMPARTMENT
}

/// Joins two occurrences of a search parameter into one value, for the places that gather a query
/// into a map with a single value per name.
///
/// FHIR reads a repeated parameter as AND (`date=ge2020&date=lt2021`), and a comma inside one value
/// as OR, so a comma cannot join the occurrences. They are joined with `AND`, which `clauses_from`
/// splits again into one clause each. The parameters that take a list rather than a condition
/// (`_include`, `_revinclude` and their `:iterate` forms, `_sort`, `_elements`) are still joined
/// with a comma, which is how they are written.
pub fn join_repeated(name: &str, existing: &str, value: &str) -> String {
    let separator = if is_list_control(name) { ',' } else { AND };
    format!("{existing}{separator}{value}")
}

/// Puts `value` into `params` under `name`; a second occurrence of `name` is joined to the first
/// as `join_repeated` says. Everything that gathers a search query into a map goes through this, so
/// a repeated parameter means the same wherever the query came from.
pub fn add_param(params: &mut BTreeMap<String, String>, name: String, value: String) {
    let value = match params.get(&name) {
        Some(existing) => join_repeated(&name, existing, &value),
        None => value,
    };
    params.insert(name, value);
}

/// Between the occurrences of a repeated search parameter in a value built by `join_repeated`.
/// Control characters do not appear in a search value, so no value is cut in two by it.
pub const AND: char = '\u{1f}';

/// Whether `name` is a control that takes one value (`_count`, `_summary`, `_total`, ...), so it
/// cannot be given more than once: two values are not an AND of anything, only two answers.
pub(crate) fn is_single_valued_control(name: &str) -> bool {
    is_control(name) && !is_list_control(name)
}

fn is_list_control(name: &str) -> bool {
    matches!(
        name,
        "_include"
            | "_include:iterate"
            | "_revinclude"
            | "_revinclude:iterate"
            | "_sort"
            | "_elements"
    )
}

/// Most alternatives one search value may list. Each is an index range to read, and every row
/// found is checked against all of them, so a list as long as a query string allows is refused.
const MAX_ALTERNATIVES: usize = 1000;

/// The alternatives of one search value: a comma between values of the same parameter is OR.
///
/// `\,` is a literal comma. A backslash pair is kept as written, but never hides the comma after
/// it, and every other escape (`\$`, `\|`) is left for the code that splits on that character.
/// Empty alternatives (a doubled or trailing comma) and repeats are dropped, and more than
/// `MAX_ALTERNATIVES` is an error. A value with no comma is its own only alternative, empty or not.
fn or_values(text: &str) -> Result<Vec<String>, FhirError> {
    if !text.contains(',') {
        return Ok(vec![text.to_string()]);
    }
    fn keep(
        values: &mut Vec<String>,
        seen: &mut BTreeSet<String>,
        value: String,
    ) -> Result<(), FhirError> {
        if value.is_empty() || !seen.insert(value.clone()) {
            return Ok(());
        }
        if values.len() == MAX_ALTERNATIVES {
            return Err(FhirError::Invalid(format!(
                "a search value lists more than {MAX_ALTERNATIVES} alternatives"
            )));
        }
        values.push(value);
        Ok(())
    }
    let mut values = Vec::new();
    let mut seen = BTreeSet::new();
    let mut current = String::new();
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => match chars.next() {
                Some(',') => current.push(','),
                Some(next) => {
                    current.push('\\');
                    current.push(next);
                }
                None => current.push('\\'),
            },
            ',' => keep(&mut values, &mut seen, std::mem::take(&mut current))?,
            _ => current.push(ch),
        }
    }
    keep(&mut values, &mut seen, current)?;
    if values.is_empty() {
        values.push(String::new());
    }
    Ok(values)
}

struct Controls {
    count: Option<usize>,
    offset: usize,
    /// The snapshot a `_cursor` reads, so that every page of a search reads the same one.
    at: Option<Timestamp>,
    sort: Vec<(String, bool)>,
    summary: Option<String>,
    elements: Vec<String>,
    total: String,
    include: Vec<IncludeSpec>,
    revinclude: Vec<IncludeSpec>,
    /// Every one of these must contain a match: the caller's own `_compartment`, and the limit the
    /// server set on the caller (`_patientCompartment`).
    compartments: Vec<Within>,
    /// The compartment the server limited the caller to (`_patientCompartment`). What the search
    /// links to or includes has to respect it as well as a match.
    limit: Option<Within>,
    /// Where the search's one `near` is, which each entry's distance and `_sort=near` are measured
    /// from. Not set by `controls_from`: it comes from the clauses.
    near: Option<Near>,
    /// The page needs the ids of the matches, not their documents: the search behind a chain.
    ids_only: bool,
}

/// A compartment a search is limited to.
#[derive(Clone)]
struct Within {
    type_name: String,
    id: String,
}

/// Most documents a page may have for the index-only path to read them by id.
const MAX_POINT_READS: usize = 100;

impl Controls {
    /// Whether the response states how many resources match.
    fn needs_total(&self) -> bool {
        self.total != "none" || self.summary.as_deref() == Some("count")
    }

    /// Whether the page is small enough to fetch its documents by id. The index-only path lists
    /// the range and then looks each document of the page up, which beats decoding a whole range
    /// when the page is a few rows of it, and loses to one joined scan when the page is most of the
    /// range (a request with no `_count` pages every match). A page with no documents is free.
    fn page_is_cheap_to_fetch(&self) -> bool {
        !self.needs_documents() || self.count.is_some_and(|count| count <= MAX_POINT_READS)
    }

    /// Whether the resources of the page are used at all: `_summary=count` shows none, and
    /// follows no `_include` or `_revinclude` out of them.
    fn needs_documents(&self) -> bool {
        self.summary.as_deref() != Some("count") && !self.ids_only
    }

    /// Hold a search of `model` to the compartment the server limited its caller to. A type that
    /// belongs to no such compartment (an Organization) is searched in full, and the limit is kept
    /// for what the search links to and includes, however many links away.
    fn hold_to(&mut self, catalog: &Catalog, model: &ResourceModel, limit: &Within) {
        if belongs_to(catalog, model, &limit.type_name) {
            self.compartments.push(limit.clone());
        }
        self.limit = Some(limit.clone());
    }
}

struct IncludeSpec {
    /// Resource type named before the parameter, when the token has one.
    source: Option<String>,
    param: String,
    target: Option<String>,
    /// `:iterate`: the rule also applies to the resources the rules have added, over and over until
    /// it adds none. A plain rule applies to the matches only.
    iterate: bool,
}

enum Clause {
    /// The ids a resource may have: a comma between them is OR.
    Id(Vec<String>),
    Filter(Filter),
    Param {
        name: String,
        modifier: Option<String>,
        /// The alternatives of the value: a resource matches when any of them does (when none of
        /// them does, for the `:not` and `:not-in` modifiers).
        values: Vec<String>,
    },
    Chain {
        param: String,
        /// The types `target_param` is searched on: the one the chain names, or what
        /// [`chained_types`] finds.
        types: Vec<String>,
        target_param: String,
        modifier: Option<String>,
        value: String,
    },
    Has {
        type_name: String,
        ref_param: String,
        search_param: String,
        modifier: Option<String>,
        value: String,
    },
}

/// A page of matches (each with its id), how many matches there are, and the work it took.
type Page = (Vec<(String, Value)>, usize, Work);

/// What a row must satisfy to be a match: the clauses, which of them the index range it was found
/// through has already settled, and the ids that the chain and `_has` clauses resolved to.
struct Checks<'a> {
    clauses: &'a [Clause],
    proven: Option<usize>,
    chain_ids: &'a [BTreeSet<String>],
    has_ids: &'a [BTreeSet<String>],
    /// Leave the `_has` clauses out of the check, which then says whether a resource satisfies the
    /// rest: how the places `_has` is asked about are found.
    without_has: bool,
    /// Every row read matches: each clause is a `_has` whose ids the rows were read by.
    settled: bool,
}

/// What a search did, so a test can see that the work follows the page, not the matches.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Work {
    /// Searches run, nested ones (a chain, a `_has`) included.
    pub searches: usize,
    /// Index ranges read for the matches.
    pub ranges: usize,
    /// Index rows counted to choose the range to read.
    pub sized: usize,
    /// Rows the index range returned.
    pub rows: usize,
    /// Most rows of the index range held at once, each with its document text.
    pub held: usize,
    /// Matches counted in storage for `total`, without listing them.
    pub counted: usize,
    /// Documents decoded from JSON text.
    pub decoded: usize,
    /// Documents read by id, for the page. They are read together, in one request to storage.
    pub fetched: usize,
    /// Rows the search parameters were evaluated against.
    pub checked: usize,
    /// Checked rows that did not match.
    pub dropped: usize,
    /// Sort keys worked out: one for each match and sort term, however the matches compare.
    pub keyed: usize,
    /// Most matches held at once while the page was picked out of them.
    pub retained: usize,
    /// Resources read through a reference index to answer `_has` for the places a search left,
    /// each place asked of the index and not of a search of the whole type.
    pub probed: usize,
    /// `_has` clauses answered by running their search over the whole type.
    pub searched: usize,
    /// Pages served from index rows alone (`page_from_index`).
    pub index_pages: usize,
    /// Pages served by decoding and checking rows (`page_by_checking`).
    pub checked_pages: usize,
}

impl Work {
    const NONE: Work = Work {
        searches: 0,
        ranges: 0,
        sized: 0,
        rows: 0,
        held: 0,
        counted: 0,
        decoded: 0,
        fetched: 0,
        checked: 0,
        dropped: 0,
        keyed: 0,
        retained: 0,
        probed: 0,
        searched: 0,
        index_pages: 0,
        checked_pages: 0,
    };

    fn plus(self, other: &Work) -> Work {
        Work {
            searches: self.searches + other.searches,
            ranges: self.ranges + other.ranges,
            sized: self.sized + other.sized,
            rows: self.rows + other.rows,
            held: self.held.max(other.held),
            counted: self.counted + other.counted,
            decoded: self.decoded + other.decoded,
            fetched: self.fetched + other.fetched,
            checked: self.checked + other.checked,
            dropped: self.dropped + other.dropped,
            keyed: self.keyed + other.keyed,
            retained: self.retained.max(other.retained),
            probed: self.probed + other.probed,
            searched: self.searched + other.searched,
            index_pages: self.index_pages + other.index_pages,
            checked_pages: self.checked_pages + other.checked_pages,
        }
    }
}

impl std::fmt::Display for Work {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "searches={} ranges={} sized={} rows={} held={} counted={} decoded={} fetched={} checked={} \
             dropped={} keyed={} retained={} probed={} searched={} index_pages={} checked_pages={}",
            self.searches,
            self.ranges,
            self.sized,
            self.rows,
            self.held,
            self.counted,
            self.decoded,
            self.fetched,
            self.checked,
            self.dropped,
            self.keyed,
            self.retained,
            self.probed,
            self.searched,
            self.index_pages,
            self.checked_pages
        )
    }
}

thread_local! {
    /// The work of the searches this thread ran since `take_search_work` last emptied it.
    static SPENT: std::cell::Cell<Work> = const { std::cell::Cell::new(Work::NONE) };
}

/// The work of the searches this thread ran since the last call, and start again from none.
pub fn take_search_work() -> Work {
    SPENT.replace(Work::NONE)
}

/// What a search does with a parameter whose value it cannot read (a date that is not one, a
/// number that is not a number). FHIR lets a server refuse such a search or ignore the parameter,
/// and lets the client say which with `Prefer: handling=strict | lenient`.
///
/// Every search is strict unless the one that serves a client's `GET` asks otherwise, so a chain,
/// a conditional update or delete, a transaction entry and a live query are never lenient: setting
/// a parameter aside widens a result, and a conditional delete must not widen into a different
/// resource than the one the client described.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Handling {
    /// The search fails with `400`, naming the parameter and what was wrong with its value.
    Strict,
    /// The parameter is left out of the search, which runs on the rest. The bundle says so.
    Lenient,
}

/// A parameter a lenient search set aside, and why.
struct Ignored {
    /// The name as the client wrote it, modifier and chain included.
    key: String,
    /// The occurrence that was set aside: a parameter given more than once is a clause each, and
    /// only the one that cannot be read goes.
    occurrence: String,
    message: String,
}

impl Ignored {
    fn warning(&self) -> Value {
        warning(
            &self.key,
            &format!(
                "{}. The parameter was ignored because the request asked for handling=lenient",
                self.message
            ),
        )
    }
}

pub fn search(
    tx: &mut Transaction,
    catalog: &Catalog,
    model: &ResourceModel,
    params: &BTreeMap<String, String>,
) -> Result<Value, FhirError> {
    search_handling(tx, catalog, model, params, Handling::Strict)
}

/// `search`, for the request a client made, with the handling it asked for.
pub(crate) fn search_handling(
    tx: &mut Transaction,
    catalog: &Catalog,
    model: &ResourceModel,
    params: &BTreeMap<String, String>,
    handling: Handling,
) -> Result<Value, FhirError> {
    search_counted(tx, catalog, model, params, handling).map(|(bundle, _)| bundle)
}

/// `search`, for a query the server runs for a caller limited to `patient`, where a type that is
/// in no patient's compartment may be searched too (a form's Questionnaire, a ValueSet).
pub(crate) fn search_for_patient(
    tx: &mut Transaction,
    catalog: &Catalog,
    model: &ResourceModel,
    params: &BTreeMap<String, String>,
    patient: &str,
) -> Result<Value, FhirError> {
    let limit = Within {
        type_name: "Patient".into(),
        id: patient.into(),
    };
    search_held(tx, catalog, model, params, Handling::Strict, Some(&limit))
        .map(|(bundle, _)| bundle)
}

pub(crate) fn search_counted(
    tx: &mut Transaction,
    catalog: &Catalog,
    model: &ResourceModel,
    params: &BTreeMap<String, String>,
    handling: Handling,
) -> Result<(Value, Work), FhirError> {
    search_held(tx, catalog, model, params, handling, None)
}

fn search_held(
    tx: &mut Transaction,
    catalog: &Catalog,
    model: &ResourceModel,
    params: &BTreeMap<String, String>,
    handling: Handling,
    limit: Option<&Within>,
) -> Result<(Value, Work), FhirError> {
    catalog.deny_response_read(&model.name)?;
    crate::ops::index_waiting(tx, catalog)?;
    if let Some(query) = params.get("_query") {
        return Err(FhirError::Invalid(format!("unknown query {query}")));
    }
    let (clauses, mut ignored) = clauses_from(catalog, model, params, handling)?;
    let near = near_of(model, &clauses);
    ignored.extend(control_issues(
        catalog,
        model,
        params,
        near.is_some(),
        handling,
    )?);
    // The links, and the cursor in them, describe the search that ran, so a parameter that was set
    // aside is in neither, and a `_cursor` is checked against the same parameters it was made from.
    let ran = without_ignored(params, &ignored);
    let mut warnings: Vec<Value> = ignored.iter().map(Ignored::warning).collect();
    warnings.extend(partial_value_sets(catalog, &ran));
    let mut controls = controls_from(&ran)?;
    if let Some(limit) = limit {
        controls.hold_to(catalog, model, limit);
    }
    controls.near = near;
    if let Some(route) = index::take_route() {
        if let Some((bundle, work)) = index::answer(
            &route, tx, catalog, model, &ran, &clauses, &controls, &warnings,
        ) {
            let work = Work {
                searches: 1,
                ..work
            };
            SPENT.set(SPENT.get().plus(&work));
            return Ok((bundle, work));
        }
    }
    if let Some(at) = controls.at {
        tx.rewind(at);
    }
    let (page, total, work) = find_page(tx, catalog, model, &clauses, &controls)?;
    let mut bundle = assemble(tx, catalog, model, &ran, &controls, page, total)?;
    // `_summary=count` has no entries to put the outcome in; its `self` link shows what ran.
    if controls.summary.as_deref() != Some("count") {
        report(&mut bundle, &warnings);
    }
    Ok((bundle, work))
}

/// The page of matches of `clauses`, how many there are, and the work it took.
fn find_page(
    tx: &mut Transaction,
    catalog: &Catalog,
    model: &ResourceModel,
    clauses: &[Clause],
    controls: &Controls,
) -> Result<Page, FhirError> {
    let chain_ids = chain_sets(tx, catalog, clauses, controls.limit.as_ref())?;
    let scan = if catalog.text_rows().ready {
        text_scan::choose_with_text(tx, model, clauses)?
    } else {
        choose_index(tx, model, clauses, true)?
    };
    let sized = scan.sized;
    let (mut scan, has_first) =
        narrow_by_reference(tx, catalog, model, clauses, controls, &chain_ids, scan)?;
    scan.sized = sized;
    // Three costs used to grow with the number of matches, whatever `_count` asked for: reading and
    // decoding every document in the index range, checking the parameter against each one again,
    // and building and sorting the whole result before cutting it to the page. When the range
    // already decides every clause, only the ids are read and only the page's documents are
    // fetched; otherwise rows are decoded and checked one at a time (the clause the range decided
    // is not checked again), only the page is kept, and the scan stops once nothing more is needed.
    let (page, total, work) = if scan.decides_all(clauses)
        && controls.compartments.is_empty()
        && controls.sort.is_empty()
        && controls.page_is_cheap_to_fetch()
    {
        // A `_has` is never decided by a range, so there is none here.
        let whole_type = scan.reads_whole_type(model).then(|| model.tablet());
        let (page, total, mut work) = page_from_index(tx, &scan, whole_type, controls)?;
        work.index_pages = 1;
        (page, total, work)
    } else {
        // The rows are read before `_has` is worked out, so that it is asked of the places that
        // are left, not of every resource that could match it. That needs every row at once.
        let has = clauses
            .iter()
            .any(|clause| matches!(clause, Clause::Has { .. }));
        let (whole, rows) = if has {
            (scan.text(tx)?, None)
        } else {
            (Vec::new(), Some(scan.text_rows(tx)?))
        };
        let mut checks = Checks {
            clauses,
            proven: scan.proven,
            chain_ids: &chain_ids,
            has_ids: &[],
            without_has: true,
            settled: false,
        };
        let (has_ids, has_work, decoded) = has_sets(
            tx,
            catalog,
            model,
            &checks,
            controls,
            (&whole, &has_first),
            true,
        )?;
        checks.has_ids = &has_ids;
        checks.without_has = false;
        checks.settled = controls.compartments.is_empty()
            && !clauses.is_empty()
            && clauses
                .iter()
                .zip(&has_first)
                .all(|(clause, ids)| matches!(clause, Clause::Has { .. }) && ids.is_some());
        let rows = rows.unwrap_or_else(|| TextRows::whole(whole));
        let (page, total, mut work) = page_by_checking(
            tx,
            catalog,
            model,
            rows,
            decoded,
            &checks,
            controls,
            &scan.order,
        )?;
        work.probed = has_work.probed;
        work.searched = has_work.searched;
        work.decoded += has_work.decoded;
        work.checked += has_work.checked;
        work.checked_pages = 1;
        (page, total, work)
    };
    let work = Work {
        searches: 1,
        ranges: scan.intervals.len(),
        sized: scan.sized,
        ..work
    };
    SPENT.set(SPENT.get().plus(&work));
    Ok((page, total, work))
}

fn without_ignored<'a>(
    params: &'a BTreeMap<String, String>,
    ignored: &[Ignored],
) -> Cow<'a, BTreeMap<String, String>> {
    if ignored.is_empty() {
        return Cow::Borrowed(params);
    }
    let mut ran = params.clone();
    for item in ignored {
        let Some(value) = ran.get(&item.key) else {
            continue;
        };
        // Only that occurrence goes: the others of the same parameter are clauses that were read,
        // or the other terms of a list (`_sort=name,-bogus`).
        let separator = if is_list_control(&item.key) { ',' } else { AND };
        let mut kept: Vec<&str> = value.split(separator).collect();
        if let Some(at) = kept.iter().position(|text| *text == item.occurrence) {
            kept.remove(at);
        }
        if kept.is_empty() {
            ran.remove(&item.key);
        } else {
            let joined = kept.join(&separator.to_string());
            ran.insert(item.key.clone(), joined);
        }
    }
    Cow::Owned(ran)
}

/// A warning for each value set that `:in` or `:not-in` names and that lists only some of the codes
/// of a system. One that is not among them may be in it or not, so neither search finds a resource
/// by it. It is said whatever is stored, as a value that cannot be read is refused whatever is.
fn partial_value_sets(catalog: &Catalog, params: &BTreeMap<String, String>) -> Vec<Value> {
    let mut warnings = Vec::new();
    for (key, value) in params {
        if !matches!(key.rsplit_once(':'), Some((_, "in" | "not-in"))) {
            continue;
        }
        for value_set in value.split(AND).flat_map(or_values).flatten() {
            if let Some(reason) = catalog.terms().expansion_problem(&value_set) {
                let left_out = "The search leaves out a resource when such a code decides it";
                warnings.push(warning(
                    key,
                    &format!("value set {value_set}: {reason}. {left_out}"),
                ));
            }
        }
    }
    warnings
}

/// An issue of the `OperationOutcome` in a search bundle, on the parameter `key`.
fn warning(key: &str, diagnostics: &str) -> Value {
    json!({
        "severity": "warning",
        "code": "processing",
        "diagnostics": diagnostics,
        "expression": [key]
    })
}

/// Add to a search bundle the `OperationOutcome` that holds what the server has to say of the
/// search. FHIR gives an entry with mode `outcome` for this, and it is not a match, so it is never
/// counted.
fn report(bundle: &mut Value, warnings: &[Value]) {
    if warnings.is_empty() {
        return;
    }
    if let Some(entries) = bundle.get_mut("entry").and_then(Value::as_array_mut) {
        entries.push(json!({
            "resource": {"resourceType": "OperationOutcome", "issue": warnings},
            "search": {"mode": "outcome"}
        }));
    }
}

/// The page of matches and how many there are, when the index range already decides every clause:
/// the range lists exactly the matching documents, in the order they are returned.
fn page_from_index(
    tx: &mut Transaction,
    scan: &Scan,
    whole_type: Option<TabletId>,
    controls: &Controls,
) -> Result<Page, FhirError> {
    let offset = controls.offset;
    // The total of a whole type is the count kept in memory: no row is counted in storage.
    let counted = match (&whole_type, controls.needs_total()) {
        (Some(tablet), true) if controls.count.is_some() || !controls.needs_documents() => {
            tx.table_count(tablet, &scan.index)?
        }
        _ => None,
    };
    // An exact total needs every row of the range counted. Without one, and with a page size, the
    // first rows past the page are enough (one more shows there is a next page), so the read stops
    // there instead of listing the whole range.
    let mut work = Work::default();
    let (rows, total) = match controls.count {
        _ if counted.is_some() => {
            let wanted = offset.saturating_add(controls.count.unwrap_or(0));
            let (rows, _) = scan.first(tx, wanted)?;
            work.rows = rows.len();
            (rows, counted.unwrap_or(0))
        }
        Some(count) if !controls.needs_total() => {
            let (rows, more) = scan.first(tx, offset.saturating_add(count))?;
            let total = rows.len() + usize::from(more);
            work.rows = total;
            (rows, total)
        }
        // An exact total of one range is counted in storage, with the first rows of the page.
        Some(count) if scan.intervals.len() == 1 => {
            match scan.first_counted(tx, offset.saturating_add(count))? {
                Some((rows, more, total)) => {
                    work.rows = rows.len() + usize::from(more);
                    work.counted = total;
                    (rows, total)
                }
                None => {
                    let rows = scan.entries(tx)?;
                    work.rows = rows.len();
                    let total = rows.len();
                    (rows, total)
                }
            }
        }
        _ => {
            let rows = scan.entries(tx)?;
            let total = rows.len();
            work.rows = total;
            (rows, total)
        }
    };
    let start = offset.min(rows.len());
    let end = offset
        .saturating_add(controls.count.unwrap_or(usize::MAX))
        .min(rows.len());
    let rows = &rows[start..end];
    // `_summary=count` shows no resource, so there is nothing to fetch and each is null.
    let mut documents = if controls.needs_documents() {
        work.fetched = rows.len();
        work.decoded = rows.len();
        tx.entries_json(rows)?
    } else {
        Vec::new()
    }
    .into_iter();
    let page = rows
        .iter()
        .map(|row| {
            let id = row.id.id_str().unwrap_or("").to_string();
            let (json, ts) = documents.next().unwrap_or((Value::Null, None));
            let resource = decorate(json, &id, ts);
            (id, resource)
        })
        .collect();
    Ok((page, total, work))
}

/// The page of matches and how many there are, checking the rows of the index range one by one.
///
/// Without `_sort` only the page is kept. Without a wanted total the scan ends one match after the
/// page, which is all `links` needs to know whether there is a next page.
///
/// With `_sort` every match has to be seen, since any of them may sort first, but not kept: a
/// match is given its sort key once, and only the `offset + count` that sort first are held (see
/// `Ranked`), so a small page costs the same memory and sorting work however many resources match.
/// The rows come one part of the range at a time where they can (see `TextRows`), so the documents
/// of the whole range are not held at once either.
/// Rows whose `order` is `ByKey` are not in the order of the matches either, and are ranked too.
#[allow(clippy::too_many_arguments)]
fn page_by_checking(
    tx: &mut Transaction,
    catalog: &Catalog,
    model: &ResourceModel,
    mut rows: TextRows,
    mut decoded: Option<Vec<Option<Value>>>,
    checks: &Checks<'_>,
    controls: &Controls,
    order: &RowOrder,
) -> Result<Page, FhirError> {
    let mut work = Work::default();
    let host = TxHost::new(tx, catalog);
    // Whether each key sorts descending: one for each `_sort` term, or the one for the place a match
    // has in the index that gives the order.
    let descending: Vec<bool> = match order {
        RowOrder::ByKey { .. } if controls.sort.is_empty() => vec![false],
        _ => controls.sort.iter().map(|(_, desc)| *desc).collect(),
    };
    let sorted = !descending.is_empty();
    let limit = controls.count.unwrap_or(usize::MAX);
    let stop_at = if sorted || controls.needs_total() {
        usize::MAX
    } else {
        controls.offset.saturating_add(limit).saturating_add(1)
    };
    // The matches that sort before the page, the page, and nothing after it.
    let wanted = controls.offset.saturating_add(limit);
    // A deep page that ranks many matches keeps only their keys, and reads its documents by id.
    let mut keep_documents = true;
    let mut kept = Vec::new();
    let mut ranked = Vec::new();
    let mut total = 0usize;
    let mut at = 0usize;
    let settled = checks.settled && !sorted && decoded.is_none();
    while let Some(row) = rows.next(&host)? {
        at += 1;
        if settled {
            if total >= controls.offset && kept.len() < limit {
                let id = row.id.id_str().unwrap_or("").to_string();
                let resource = if controls.ids_only {
                    Value::Null
                } else {
                    work.decoded += 1;
                    decorate(row.json()?, &id, row.ts)
                };
                kept.push((id, resource));
            }
            total += 1;
            if total >= stop_at {
                break;
            }
            continue;
        }
        let json = match decoded.as_mut() {
            // Read and checked against every clause but `_has` already: a row that failed is not
            // looked at again, and one that passed is not decoded again.
            Some(values) => match values[at - 1].take() {
                Some(json) => json,
                None => continue,
            },
            None => {
                work.decoded += 1;
                row.json()?
            }
        };
        work.checked += 1;
        if !row_matches(catalog, model, &json, checks, controls, &host) {
            work.dropped += 1;
            continue;
        }
        if sorted {
            if wanted > 0 {
                work.keyed += descending.len();
                let id = row.id.id_str().unwrap_or("").to_string();
                let keys = match order {
                    RowOrder::ByKey { param, intervals } if controls.sort.is_empty() => {
                        vec![RowOrder::key_of(
                            param, intervals, catalog, model, &json, &id, &host,
                        )]
                    }
                    _ => sort_keys(
                        catalog,
                        model,
                        &json,
                        &controls.sort,
                        controls.near.as_ref(),
                    ),
                };
                ranked.push(Ranked {
                    keys,
                    id,
                    json: keep_documents.then_some(json),
                    ts: row.ts,
                });
                work.retained = work.retained.max(ranked.len());
                trim_ranked(&mut ranked, wanted, &descending);
                if keep_documents
                    && wanted > MAX_RANKED_DOCUMENTS
                    && ranked.len() > MAX_RANKED_DOCUMENTS
                {
                    keep_documents = false;
                    ranked.iter_mut().for_each(|item| item.json = None);
                }
            }
        } else if total >= controls.offset && kept.len() < limit {
            let id = row.id.id_str().unwrap_or("").to_string();
            let resource = if controls.ids_only {
                Value::Null
            } else {
                decorate(json, &id, row.ts)
            };
            kept.push((id, resource));
        }
        total += 1;
        if total >= stop_at {
            break;
        }
    }
    (work.rows, work.held) = (rows.read, rows.held);
    if sorted {
        ranked.sort_by(|left, right| left.compare(right, &descending));
        let chosen: Vec<Ranked> = ranked
            .into_iter()
            .skip(controls.offset)
            .take(limit)
            .collect();
        if keep_documents {
            let page = chosen
                .into_iter()
                .map(|item| {
                    let json = item.json.unwrap_or(Value::Null);
                    (item.id.clone(), decorate(json, &item.id, item.ts))
                })
                .collect();
            return Ok((page, total, work));
        }
        let intervals: Vec<Interval> = chosen
            .iter()
            .map(|item| Interval::point(exact_key(&item.id)))
            .collect();
        let lists = tx.index_ranges_text(&model.by_id(), &intervals)?;
        work.fetched += chosen.len();
        let mut page = Vec::with_capacity(chosen.len());
        for (item, rows) in chosen.into_iter().zip(lists) {
            let (json, ts) = match rows.into_iter().next() {
                Some(row) => (row.json()?, row.ts),
                None => (Value::Null, item.ts),
            };
            work.decoded += 1;
            page.push((item.id.clone(), decorate(json, &item.id, ts)));
        }
        return Ok((page, total, work));
    }
    Ok((kept, total, work))
}

/// The search bundle for a page of matches.
fn assemble(
    tx: &mut Transaction,
    catalog: &Catalog,
    model: &ResourceModel,
    params: &BTreeMap<String, String>,
    controls: &Controls,
    page: Vec<(String, Value)>,
    total: usize,
) -> Result<Value, FhirError> {
    let mut entries = Vec::new();
    for (_, resource) in &page {
        let mut search = json!({"mode": "match"});
        // How far each place is from the point searched from, in the units the search used.
        if let Some(near) = &controls.near {
            if let Some(distance) = near.distance_km(resource) {
                search["extension"] = json!([{
                    "url": LOCATION_DISTANCE,
                    "valueDistance": near.value_distance(distance)
                }]);
            }
        }
        entries.push(json!({
            "resource": project_resource(resource, controls),
            "search": search
        }));
    }
    // `_summary=count` shows no entry, so it follows no `_include` or `_revinclude` either.
    if controls.summary.as_deref() != Some("count") {
        entries.extend(include_entries(tx, catalog, model, &page, controls)?);
    }
    let mut bundle = json!({
        "resourceType": "Bundle",
        "type": "searchset",
        "entry": entries,
        "link": links(model, params, controls, page_len(&entries), total, tx.begin_timestamp())
    });
    if controls.summary.as_deref() != Some("count") && controls.total != "none" {
        bundle["total"] = json!(total);
    } else if controls.summary.as_deref() == Some("count") {
        bundle["total"] = json!(total);
        bundle["entry"] = json!([]);
    }
    if controls.total == "none" && controls.summary.as_deref() != Some("count") {
        bundle.as_object_mut().expect("object").remove("total");
    }
    Ok(bundle)
}

/// The search as it was before the page was built lazily and the index was chosen by what it holds:
/// every row decoded, every parameter checked, every match copied and sorted, then cut to the page.
/// Kept so tests can check that the current search returns the same bundle.
#[cfg(test)]
pub(crate) fn search_reference(
    tx: &mut Transaction,
    catalog: &Catalog,
    model: &ResourceModel,
    params: &BTreeMap<String, String>,
) -> Result<Value, FhirError> {
    search_reference_reading(tx, catalog, model, params, false)
}

/// `search_reference`, reading (with `measured`) the index the current search reads, so that a test
/// can check that both record the same reads.
#[cfg(test)]
pub(crate) fn search_reference_reading(
    tx: &mut Transaction,
    catalog: &Catalog,
    model: &ResourceModel,
    params: &BTreeMap<String, String>,
    measured: bool,
) -> Result<Value, FhirError> {
    catalog.deny_response_read(&model.name)?;
    if let Some(query) = params.get("_query") {
        return Err(FhirError::Invalid(format!("unknown query {query}")));
    }
    let (clauses, _) = clauses_from(catalog, model, params, Handling::Strict)?;
    let mut controls = controls_from(params)?;
    controls.near = near_of(model, &clauses);
    let chain_ids = chain_sets(tx, catalog, &clauses, controls.limit.as_ref())?;
    let scan = choose_index(tx, model, &clauses, measured)?;
    let (scan, has_first) = if measured {
        narrow_by_reference(tx, catalog, model, &clauses, &controls, &chain_ids, scan)?
    } else {
        (scan, Vec::new())
    };
    // Every clause the first way, the search for each type over all of it: what a search that asks
    // its own places is held to.
    let (has_ids, _, _) = has_sets(
        tx,
        catalog,
        model,
        &Checks {
            clauses: &clauses,
            proven: None,
            chain_ids: &chain_ids,
            has_ids: &[],
            without_has: true,
            settled: false,
        },
        &controls,
        (&[], &has_first),
        false,
    )?;
    let mut rows = Vec::new();
    for interval in &scan.intervals {
        rows.extend(tx.index_range(&scan.index, interval.clone())?);
    }
    if scan.intervals.len() > 1 {
        rows.sort_by(|left, right| left.key.cmp(&right.key));
        let mut seen = BTreeSet::new();
        rows.retain(|row| seen.insert(row.id.id_str().unwrap_or("").to_string()));
    }
    let host = TxHost::new(tx, catalog);
    let mut matched = Vec::new();
    for row in rows {
        let checks = Checks {
            clauses: &clauses,
            proven: None,
            chain_ids: &chain_ids,
            has_ids: &has_ids,
            without_has: false,
            settled: false,
        };
        if !row_matches(catalog, model, &row.json, &checks, &controls, &host) {
            continue;
        }
        let id = row.id.id_str().unwrap_or("").to_string();
        matched.push((
            id,
            decorate(row.json, row.id.id_str().unwrap_or(""), row.ts),
        ));
    }
    match &scan.order {
        RowOrder::AsRead => {}
        RowOrder::ById => matched.sort_by(|left, right| left.0.cmp(&right.0)),
        RowOrder::ByKey { param, intervals } => matched.sort_by_cached_key(|(id, resource)| {
            RowOrder::key_of(param, intervals, catalog, model, resource, id, &host)
        }),
    }
    sort_matches(
        catalog,
        model,
        &mut matched,
        &controls.sort,
        controls.near.as_ref(),
    );
    let total = matched.len();
    let page: Vec<_> = matched
        .into_iter()
        .skip(controls.offset)
        .take(controls.count.unwrap_or(usize::MAX))
        .collect();
    assemble(tx, catalog, model, params, &controls, page, total)
}

fn page_len(entries: &[Value]) -> usize {
    entries
        .iter()
        .filter(|entry| {
            entry
                .pointer("/search/mode")
                .and_then(|value| value.as_str())
                == Some("match")
        })
        .count()
}

fn controls_from(params: &BTreeMap<String, String>) -> Result<Controls, FhirError> {
    let count = params
        .get("_count")
        .map(|text| parse_usize(text, "_count"))
        .transpose()?;
    let (offset, at) = page_offset(params)?;
    let sort = params
        .get("_sort")
        .map(|text| {
            text.split(',')
                .filter(|part| !part.is_empty())
                .map(|part| {
                    if let Some(name) = part.strip_prefix('-') {
                        (name.to_string(), true)
                    } else {
                        (part.trim_start_matches('+').to_string(), false)
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    let elements = params
        .get("_elements")
        .map(|text| {
            text.split(',')
                .filter(|part| !part.is_empty())
                .map(|part| part.to_string())
                .collect()
        })
        .unwrap_or_default();
    let mut compartments = Vec::new();
    // `_compartment` is the caller's to choose. A value that is not `Type/id` names nothing.
    if let Some((type_name, id)) = params
        .get("_compartment")
        .and_then(|text| text.split_once('/'))
    {
        compartments.push(Within {
            type_name: type_name.to_string(),
            id: id.to_string(),
        });
    }
    // The server's limit has to hold or the search must not run: ignoring a malformed one would
    // search without it.
    let mut limit = None;
    if let Some(text) = params.get(PATIENT_COMPARTMENT) {
        let (type_name, id) = text
            .split_once('/')
            .ok_or_else(|| FhirError::Invalid(format!("{PATIENT_COMPARTMENT} must be Type/id")))?;
        let within = Within {
            type_name: type_name.to_string(),
            id: id.to_string(),
        };
        compartments.push(within.clone());
        limit = Some(within);
    }
    let summary = params.get("_summary").cloned();
    // `_summary=count` returns how many match, not the matches (R4): its page is empty, whatever
    // `_count` says, so it has no next page to link to.
    let count = if summary.as_deref() == Some("count") {
        Some(0)
    } else {
        count
    };
    Ok(Controls {
        count,
        offset,
        at,
        sort,
        summary,
        elements,
        total: params
            .get("_total")
            .cloned()
            .unwrap_or_else(|| "accurate".into()),
        include: include_specs(params, "_include")?,
        revinclude: include_specs(params, "_revinclude")?,
        compartments,
        limit,
        near: None,
        ids_only: false,
    })
}

fn parse_usize(text: &str, name: &str) -> Result<usize, FhirError> {
    text.parse()
        .map_err(|_| FhirError::Invalid(format!("{name} must be an integer")))
}

/// The rules of `_include` or `_revinclude` (`name`): those given under the plain name, and those
/// under `name:iterate`.
///
/// A reverse include cannot take `*`: finding what points at a resource through any parameter
/// means reading the index of every reference parameter of every resource type, for each match.
fn include_specs(
    params: &BTreeMap<String, String>,
    name: &str,
) -> Result<Vec<IncludeSpec>, FhirError> {
    let mut specs = Vec::new();
    for (key, iterate) in [(name.to_string(), false), (format!("{name}:iterate"), true)] {
        let Some(value) = params.get(&key) else {
            continue;
        };
        for part in value.split(',').filter(|part| !part.is_empty()) {
            let Some(spec) = parse_include(part, iterate) else {
                continue;
            };
            if name == "_revinclude" && spec.param == "*" {
                return Err(FhirError::Invalid(format!(
                    "{key}={part} is not supported: name the parameter that points at the match, \
                     for example Observation:subject"
                )));
            }
            specs.push(spec);
        }
    }
    Ok(specs)
}

fn parse_include(text: &str, iterate: bool) -> Option<IncludeSpec> {
    let text = text.trim();
    // A rule written `Type:param:iterate` has always been accepted, though it used to be treated
    // as a plain one. It means what the `:iterate` form of the parameter means.
    let (text, marked) = match text.strip_suffix(":iterate") {
        Some(rest) => (rest, true),
        None => (text, false),
    };
    let iterate = iterate || marked;
    if text == "*" {
        return Some(IncludeSpec {
            source: None,
            param: "*".into(),
            target: None,
            iterate,
        });
    }
    let mut parts = text.split(':');
    let first = parts.next()?.to_string();
    if first.is_empty() {
        return None;
    }
    let Some(param) = parts.next() else {
        return Some(IncludeSpec {
            source: None,
            param: first,
            target: None,
            iterate,
        });
    };
    if param.is_empty() {
        return None;
    }
    let target = parts
        .next()
        .filter(|item| !item.is_empty())
        .map(|item| item.to_string());
    Some(IncludeSpec {
        source: Some(first),
        param: param.to_string(),
        target,
        iterate,
    })
}

/// Most characters of a value an error message repeats.
const ECHO_LIMIT: usize = 64;

/// A value as an error message repeats it. A long one is not echoed whole: the message goes into
/// the response, a live query's error and the logs.
fn shown(value: &str) -> String {
    let mut shown: String = value.chars().take(ECHO_LIMIT).collect();
    if shown.len() < value.len() {
        shown.push('…');
    }
    shown
}

/// The clauses of a search, and the parameters a lenient search set aside.
///
/// A value is read here, before any row is, so whether it is well formed never depends on what
/// is stored: a search of an empty table, and a live query before anything is written, refuse a
/// value exactly as a full table does.
fn clauses_from(
    catalog: &Catalog,
    model: &ResourceModel,
    params: &BTreeMap<String, String>,
    handling: Handling,
) -> Result<(Vec<Clause>, Vec<Ignored>), FhirError> {
    let mut clauses = Vec::new();
    let mut ignored = Vec::new();
    // Whether the clause stays. A value that cannot be read ends a strict search; a lenient one
    // runs without the clause and says so.
    let mut keeps = |verdict: Result<(), (String, String)>, key: &str, occurrence: &str| {
        let Err((value, reason)) = verdict else {
            return Ok(true);
        };
        let shown = shown(&value);
        let message = format!(
            "invalid value {shown:?} for search parameter {key} on {}: {reason}",
            model.name
        );
        match handling {
            Handling::Strict => Err(FhirError::Invalid(message)),
            Handling::Lenient => {
                ignored.push(Ignored {
                    key: key.to_string(),
                    occurrence: occurrence.to_string(),
                    message,
                });
                Ok(false)
            }
        }
    };
    for (name, value) in params {
        if is_control(name) || name == "_query" {
            continue;
        }
        // A parameter given more than once is AND: each occurrence is a clause of its own.
        for occurrence in value.split(AND) {
            let clause = clause_from(catalog, model, name, occurrence)?;
            if keeps(check_clause(catalog, model, &clause), name, occurrence)? {
                clauses.push(clause);
            }
        }
    }
    Ok((clauses, ignored))
}

/// The first value of the clause that its parameter cannot read, and why. A comma between values
/// is OR, so each alternative is read on its own.
fn check_clause(
    catalog: &Catalog,
    model: &ResourceModel,
    clause: &Clause,
) -> Result<(), (String, String)> {
    match clause {
        Clause::Id(_) => Ok(()),
        // The syntax of a `_filter` was refused, and the parameters it names checked, with the clause.
        Clause::Filter(filter) => {
            let mut comparisons = Vec::new();
            filter_comparisons(filter, &mut comparisons);
            for (param, op, text) in comparisons {
                let Some(found) = model.ready_param(param) else {
                    continue;
                };
                let read = if op == "pr" {
                    present_operand(text).map(|_| ())
                } else {
                    found.extractor.check_value(None, text)
                };
                read.map_err(|reason| (text.to_string(), format!("in {param}: {reason}")))?;
            }
            Ok(())
        }
        Clause::Param {
            name,
            modifier,
            values,
        } => {
            let Some(param) = model.ready_param(name) else {
                return Ok(());
            };
            for value in values {
                param
                    .extractor
                    .check_value(modifier.as_deref(), value)
                    .and_then(|()| check_value_set(catalog, modifier.as_deref(), value))
                    .map_err(|reason| (value.clone(), reason))?;
            }
            Ok(())
        }
        Clause::Chain {
            types,
            target_param,
            modifier,
            value,
            ..
        } => reads_on(
            catalog,
            types.iter().map(String::as_str),
            target_param,
            modifier.as_deref(),
            value,
        ),
        Clause::Has {
            type_name,
            search_param,
            modifier,
            value,
            ..
        } => reads_on(
            catalog,
            [type_name.as_str()],
            search_param,
            modifier.as_deref(),
            value,
        ),
    }
}

/// `:in` and `:not-in` name a value set. One that cannot say of any code whether it is in it is
/// refused: it is not loaded, or not at the version named, or it cannot be expanded. R4 has a search
/// for an unknown code find nothing, but there the question is answered. Here it is not, and to
/// find nothing in the value set would have `:not-in` answer with every resource.
fn check_value_set(catalog: &Catalog, modifier: Option<&str>, value: &str) -> Result<(), String> {
    match modifier {
        Some("in" | "not-in") => catalog.terms().unanswerable(value).map_or(Ok(()), Err),
        _ => Ok(()),
    }
}

/// Whether the parameter `code` of every one of `types` can read each alternative of `value`. A
/// type with no such parameter says nothing: the search over it refuses the name, as it does for
/// any parameter.
fn reads_on<'a>(
    catalog: &Catalog,
    types: impl IntoIterator<Item = &'a str>,
    code: &str,
    modifier: Option<&str>,
    value: &str,
) -> Result<(), (String, String)> {
    // The search over the type splits the value the same way, and refuses a list that is too long.
    let alternatives = if modifier == Some("missing") {
        vec![value.to_string()]
    } else {
        or_values(value).unwrap_or_else(|_| vec![value.to_string()])
    };
    for type_name in types {
        let Some(param) = catalog
            .get(type_name)
            .ok()
            .and_then(|model| model.ready_param(code))
        else {
            continue;
        };
        for alternative in &alternatives {
            param
                .extractor
                .check_value(modifier, alternative)
                .and_then(|()| check_value_set(catalog, modifier, alternative))
                .map_err(|reason| (alternative.clone(), reason))?;
        }
    }
    Ok(())
}

/// The point of the one `near` a search has, which entries' distances and `_sort=near` are measured
/// from. Two `near` parameters (AND), or a comma's alternatives, leave no one point.
fn near_of(model: &ResourceModel, clauses: &[Clause]) -> Option<Near> {
    let mut found = None;
    for clause in clauses {
        let Clause::Param {
            name,
            modifier: None,
            values,
        } = clause
        else {
            continue;
        };
        if !model
            .ready_param(name)
            .is_some_and(|param| param.extractor.is_near())
        {
            continue;
        }
        if found.is_some() || values.len() != 1 {
            return None;
        }
        found = Near::parse(&values[0]);
    }
    found
}

/// The values of the result controls (`_sort`, `_summary`, `_total`, `_include`, `_revinclude`)
/// that the server cannot apply, and so leaves out if the search is lenient, and refuses if it is
/// strict. A search that ignored one would still show it in its `self` link, as if it had applied
/// it, and FHIR says that link holds what the server used.
fn control_issues(
    catalog: &Catalog,
    model: &ResourceModel,
    params: &BTreeMap<String, String>,
    has_near: bool,
    handling: Handling,
) -> Result<Vec<Ignored>, FhirError> {
    let mut issues = Vec::new();
    let mut note = |key: &str, occurrence: &str, reason: String| {
        let message = format!(
            "invalid value {:?} for {key} on {}: {reason}",
            shown(occurrence),
            model.name
        );
        match handling {
            Handling::Strict => Err(FhirError::Invalid(message)),
            Handling::Lenient => {
                issues.push(Ignored {
                    key: key.to_string(),
                    occurrence: occurrence.to_string(),
                    message,
                });
                Ok(())
            }
        }
    };
    if let Some(sort) = params.get("_sort") {
        for term in sort.split(',').filter(|term| !term.is_empty()) {
            let name = term
                .strip_prefix('-')
                .unwrap_or_else(|| term.trim_start_matches('+'));
            // The id is every resource's own, and a search by it needs no parameter either.
            if name == "_id" {
                continue;
            }
            let reason = match model.ready_param(name).map(|param| &param.extractor) {
                None => Some(format!("{} has no search parameter {name}", model.name)),
                Some(extractor) => match extractor.sorting() {
                    Sorting::Text => None,
                    Sorting::Distance if has_near => None,
                    Sorting::Distance => Some(format!(
                        "{name} sorts by distance, and the search has no single near=latitude|longitude to measure it from"
                    )),
                    Sorting::No => Some(format!(
                        "the server cannot sort by {name}: it is a {} parameter",
                        extractor.kind().fhir_type()
                    )),
                },
            };
            if let Some(reason) = reason {
                note("_sort", term, reason)?;
            }
        }
    }
    for (name, allowed) in [
        ("_summary", &["true", "text", "data", "count", "false"][..]),
        ("_total", &["none", "estimate", "accurate"][..]),
    ] {
        if let Some(value) = params
            .get(name)
            .filter(|value| !allowed.contains(&value.as_str()))
        {
            note(name, value, format!("it is one of {}", allowed.join(", ")))?;
        }
    }
    for name in [
        "_include",
        "_include:iterate",
        "_revinclude",
        "_revinclude:iterate",
    ] {
        let Some(rules) = params.get(name) else {
            continue;
        };
        for rule in rules.split(',').filter(|rule| !rule.is_empty()) {
            // A rule that cannot be read is skipped by the search, as it always was.
            let Some(spec) = parse_include(rule, name.ends_with(":iterate")) else {
                continue;
            };
            if let Some(reason) = include_problem(catalog, &spec) {
                note(name, rule, reason)?;
            }
        }
    }
    Ok(issues)
}

/// Why a rule of `_include` or `_revinclude` can never follow a reference, or `None` when it names
/// a reference parameter of a resource type the server has (or names none, which is a rule for
/// any type). A type that is not the one searched is fine: an `:iterate` rule follows the
/// resources others have added.
fn include_problem(catalog: &Catalog, spec: &IncludeSpec) -> Option<String> {
    let source = spec.source.as_deref().filter(|source| *source != "*")?;
    if spec.param == "*" {
        return None;
    }
    let Ok(model) = catalog.get(source) else {
        return Some(format!("this server has no {source} resource type"));
    };
    match model.ready_param(&spec.param) {
        None => Some(format!("{source} has no search parameter {}", spec.param)),
        Some(param) if param.kind != SearchKind::Reference => Some(format!(
            "{} of {source} is a {} parameter, and only a reference can be followed",
            spec.param,
            param.kind.fhir_type()
        )),
        Some(_) => None,
    }
}

fn clause_from(
    catalog: &Catalog,
    model: &ResourceModel,
    name: &str,
    value: &str,
) -> Result<Clause, FhirError> {
    if name == "_id" {
        return Ok(Clause::Id(or_values(value)?));
    }
    if name == "_filter" {
        let filter = parse_filter(value).map_err(FhirError::Invalid)?;
        let mut comparisons = Vec::new();
        filter_comparisons(&filter, &mut comparisons);
        // A comparison with a parameter that does not exist used to match nothing.
        for (param, _, _) in comparisons {
            if model.ready_param(param).is_none() {
                return Err(FhirError::Invalid(format!(
                    "unsupported search parameter {param} on {}",
                    model.name
                )));
            }
        }
        check_filter_ids(model, &filter)?;
        return Ok(Clause::Filter(filter));
    }
    let linked_control = |linked: &str| {
        let (base, _) = split_modifier(linked);
        (is_control(&base) || base == "_query").then(|| {
            FhirError::Invalid(format!(
                "search parameter {} cannot chain to {base}",
                shown(name)
            ))
        })
    };
    match step(name)? {
        Some(Step::Has {
            type_name,
            ref_param,
            rest,
        }) => {
            let (search_param, modifier) = split_modifier(rest);
            if let Some(error) = linked_control(&search_param) {
                return Err(error);
            }
            return Ok(Clause::Has {
                type_name: type_name.to_string(),
                ref_param: ref_param.to_string(),
                search_param,
                modifier,
                value: value.to_string(),
            });
        }
        Some(Step::Chain {
            param,
            target_type,
            rest,
        }) => {
            let Some(reference) = model.ready_param(param) else {
                return Err(FhirError::Invalid(format!(
                    "unsupported search parameter {param} on {}",
                    model.name
                )));
            };
            let (target_param, modifier) = split_modifier(rest);
            if let Some(error) = linked_control(&target_param) {
                return Err(error);
            }
            let types = match target_type {
                Some(type_name) => vec![type_name.to_string()],
                None => chained_types(catalog, model, reference, rest)?,
            };
            return Ok(Clause::Chain {
                param: param.to_string(),
                types,
                target_param,
                modifier,
                value: value.to_string(),
            });
        }
        None => {}
    }
    let (base, modifier) = split_modifier(name);
    let Some(param) = model.ready_param(&base) else {
        return Err(FhirError::Invalid(format!(
            "unsupported search parameter {name} on {}",
            model.name
        )));
    };
    // `:missing` takes `true` or `false`, which a comma cannot list.
    let values = if modifier.as_deref() == Some("missing") {
        vec![value.to_string()]
    } else {
        or_values(value)?
    };
    // Only a plain value or `:not` is an id to look for. A bare id is one range for each type it
    // can stand for, so the ranges a plain value reads are counted, not only its alternatives.
    if matches!(modifier.as_deref(), None | Some("not")) {
        let mut ranges = 0;
        for value in &values {
            match param.extractor.reference_id(value) {
                ReferenceId::Open(types) => return Err(open_reference(&base, value, types)),
                ReferenceId::Typed(tokens) => ranges += tokens.len(),
                ReferenceId::AsWritten => ranges += 1,
            }
        }
        if modifier.is_none() && ranges > MAX_ALTERNATIVES {
            return Err(FhirError::Invalid(format!(
                "reference parameter {base} would read {ranges} index ranges: an id counts once \
                 for every type the parameter can point at, and a search reads at most \
                 {MAX_ALTERNATIVES}"
            )));
        }
    }
    Ok(Clause::Param {
        name: base,
        modifier,
        values,
    })
}

/// Why a bare id cannot be searched for through a reference parameter, and what to send instead.
/// It is `Unsupported` (still a 400) so that a caller that runs searches on someone else's behalf,
/// as SDC population does, can tell it from a malformed query.
fn open_reference(name: &str, id: &str, types: usize) -> FhirError {
    let why = if types == 0 {
        "does not say which resource types it can point at".to_string()
    } else {
        format!("can point at any of {types} resource types")
    };
    FhirError::Unsupported(format!(
        "reference parameter {name} {why}, so the id {id} alone is not enough: use Type/{id}"
    ))
}

/// A `_filter` comparison reads an id as a plain parameter does, so it is refused the same way.
fn check_filter_ids(model: &ResourceModel, filter: &Filter) -> Result<(), FhirError> {
    match filter {
        Filter::Joined(first, rest) => {
            check_filter_ids(model, first)?;
            rest.iter()
                .try_for_each(|(_, part)| check_filter_ids(model, part))
        }
        Filter::Not(part) => check_filter_ids(model, part),
        Filter::Cmp { name, op, value } => {
            if let Some(param) = model
                .ready_param(name)
                .filter(|_| matches!(op.as_str(), "eq" | "ne"))
            {
                if let ReferenceId::Open(types) = param.extractor.reference_id(value) {
                    return Err(open_reference(name, value, types));
                }
            }
            Ok(())
        }
    }
}

fn is_control(name: &str) -> bool {
    matches!(
        name,
        "_format"
            | "_pretty"
            | "_count"
            | "_sort"
            | "_summary"
            | "_elements"
            | "_total"
            | "_offset"
            | "_cursor"
            | "_include"
            | "_include:iterate"
            | "_revinclude"
            | "_revinclude:iterate"
            | "_compartment"
            | PATIENT_COMPARTMENT
            // Asks for the de-identified view: kept on the page's links, so the next page is
            // asked for in the same view.
            | crate::deidentify::DEIDENTIFY
    )
}

/// The first link from a resource type to another in the name of a search parameter. `rest` is a
/// parameter of the type it leads to, with its modifier, and may be a link itself.
pub(crate) enum Step<'a> {
    /// `_has:Encounter:subject:status`: to what refers to the resource through `ref_param`.
    Has {
        type_name: &'a str,
        ref_param: &'a str,
        rest: &'a str,
    },
    /// `subject:Patient.name`: to what `param` of the resource refers to.
    Chain {
        param: &'a str,
        target_type: Option<&'a str>,
        rest: &'a str,
    },
}

/// The first link that `name` follows, or `None` when it is a parameter of the type itself. A name
/// of more than [`MAX_CHAIN_LINKS`] is refused.
///
/// Everything that follows a chain or a `_has` reads its name here: the search, a Subscription's
/// criteria, the scopes a caller needs, and what the de-identified view hides. One that read it in
/// its own way could miss a type that the search reads.
pub(crate) fn step(name: &str) -> Result<Option<Step<'_>>, FhirError> {
    let links = name.matches('.').count() + name.matches("_has:").count();
    if links > MAX_CHAIN_LINKS {
        return Err(FhirError::Invalid(format!(
            "search parameter {} has more than {MAX_CHAIN_LINKS} chain or _has links",
            shown(name)
        )));
    }
    if let Some(has) = name.strip_prefix("_has:") {
        let mut parts = has.splitn(3, ':');
        let mut part = || parts.next().filter(|part| !part.is_empty());
        let (Some(type_name), Some(ref_param), Some(rest)) = (part(), part(), part()) else {
            return Ok(None);
        };
        return Ok(Some(Step::Has {
            type_name,
            ref_param,
            rest,
        }));
    }
    let Some((head, rest)) = name.split_once('.') else {
        return Ok(None);
    };
    let (param, target_type) = match head.split_once(':') {
        Some((_, modifier)) if MODIFIERS.contains(&modifier) => return Ok(None),
        Some((param, type_name)) => (param, Some(type_name)),
        None => (head, None),
    };
    Ok(Some(Step::Chain {
        param,
        target_type,
        rest,
    }))
}

fn split_modifier(name: &str) -> (String, Option<String>) {
    if let Some((base, modifier)) = name.rsplit_once(':') {
        if MODIFIERS.contains(&modifier) {
            return (base.to_string(), Some(modifier.to_string()));
        }
    }
    (name.to_string(), None)
}

/// Where `search` reads, and what that read already settles.
struct Scan {
    index: IndexId,
    /// The ranges of `index` that hold every match: one for a single value, one per alternative
    /// when a comma lists several (they may overlap, and one document may be in several).
    intervals: Vec<Interval>,
    /// The clause whose match every row of `intervals` already proves, if there is one.
    proven: Option<usize>,
    /// The order the matches are returned in when the search names no `_sort`.
    order: RowOrder,
    /// The order of the matches when they are read by id in place of these ranges.
    by_id_order: RowOrder,
    /// The ranges are ids, each read in the order given, not in key order.
    listed: bool,
    /// Index rows counted to choose this read.
    sized: usize,
}

/// The order of the matches of a search with no `_sort`: the order of the index that `first_choice`
/// picks from the parameters alone. The index that is read may be another one, picked by how much
/// each holds, which changes as resources are written. If the order followed it, a page could
/// repeat or skip a match because a resource was written between two pages.
#[derive(Clone)]
enum RowOrder {
    /// The rows are read in that order.
    AsRead,
    /// Every match has the same value in that index, whose keys then go by the id.
    ById,
    /// By the first key each match has in those ranges of the index of this parameter.
    ByKey {
        param: String,
        intervals: Vec<Interval>,
    },
}

impl RowOrder {
    /// Where `resource` comes in a `ByKey` order.
    fn key_of(
        param: &str,
        intervals: &[Interval],
        catalog: &Catalog,
        model: &ResourceModel,
        resource: &Value,
        id: &str,
        host: &TxHost<'_>,
    ) -> Vec<u8> {
        model
            .ready_param(param)
            .into_iter()
            .flat_map(|item| {
                item.extractor.keys(
                    resource,
                    id,
                    &model.search_index(param),
                    catalog.path_model(),
                    host,
                )
            })
            .map(|(_, key)| key)
            .filter(|key| intervals.iter().any(|interval| interval.contains(key)))
            .min()
            .unwrap_or_default()
    }
}

impl Scan {
    /// Whether the ranges decide every clause, so no row needs checking.
    fn decides_all(&self, clauses: &[Clause]) -> bool {
        (0..clauses.len()).all(|position| self.proven == Some(position))
    }

    /// The rows of the ranges, without their documents, in key order and each document once.
    fn entries(&self, tx: &mut Transaction) -> Result<Vec<ScannedEntry>, FhirError> {
        let mut lists = Vec::with_capacity(self.intervals.len());
        for interval in &self.intervals {
            lists.push(tx.index_range_entries(&self.index, interval.clone())?);
        }
        Ok(in_key_order(lists))
    }

    /// The first `wanted` rows `entries` lists, and whether the ranges hold more. Each range is read
    /// no further than `wanted` rows, which is enough: a row among the first `wanted` of the merged
    /// list is among the first `wanted` of its own range, and one more row anywhere shows there is
    /// more.
    fn first(
        &self,
        tx: &mut Transaction,
        wanted: usize,
    ) -> Result<(Vec<ScannedEntry>, bool), FhirError> {
        let mut lists = Vec::with_capacity(self.intervals.len());
        let mut more = false;
        for interval in &self.intervals {
            let (rows, extra) = tx.index_range_first(&self.index, interval.clone(), wanted)?;
            more |= extra;
            lists.push(rows);
        }
        let mut rows = in_key_order(lists);
        more |= rows.len() > wanted;
        rows.truncate(wanted);
        Ok((rows, more))
    }

    /// `first`, and how many documents `entries` lists, counted in storage in the same request,
    /// for a scan of one range. `None` when storage cannot count it (see
    /// `Transaction::index_range_first_counted`).
    fn first_counted(
        &self,
        tx: &mut Transaction,
        wanted: usize,
    ) -> Result<Option<(Vec<ScannedEntry>, bool, usize)>, FhirError> {
        let [interval] = self.intervals.as_slice() else {
            return Ok(None);
        };
        Ok(tx.index_range_first_counted(&self.index, interval.clone(), wanted)?)
    }

    /// The rows of the ranges, each with its document as JSON text, each document once, in the order
    /// matches are returned in, except when that is `ByKey`: working out those keys needs the
    /// documents, so `page_by_checking` does it for the ones that match.
    fn text(&self, tx: &mut Transaction) -> Result<Vec<ScannedText>, FhirError> {
        let lists = tx.index_ranges_text(&self.index, &self.intervals)?;
        let mut rows = if self.listed {
            lists.into_iter().flatten().collect()
        } else {
            in_key_order(lists)
        };
        if matches!(self.order, RowOrder::ById) {
            rows.sort_by(|left, right| left.id.id.cmp(&right.id.id));
        }
        Ok(rows)
    }

    /// The rows `text` returns, read one part at a time when the scan is one range in key order.
    /// Several ranges are merged, and a `ById` order is sorted, so those are read whole.
    fn text_rows(&self, tx: &mut Transaction) -> Result<TextRows, FhirError> {
        let in_key_order = !self.listed && !matches!(self.order, RowOrder::ById);
        if let (true, [interval]) = (in_key_order, self.intervals.as_slice()) {
            let first =
                tx.index_range_text_page(&self.index, interval, &interval.start, TEXT_PART_ROWS)?;
            if let Some(first) = first {
                return Ok(TextRows::parts(self.index.clone(), interval.clone(), first));
            }
        }
        Ok(TextRows::whole(self.text(tx)?))
    }
}

/// How many rows of an index range a search reads at a time, with their documents.
pub(crate) const TEXT_PART_ROWS: usize = if cfg!(test) { 64 } else { 2048 };

/// The rows a search checks, in the order `Scan::text` gives them: all read at once, or one part of
/// the range at a time, so that a search holds one part of the documents and not all of them.
struct TextRows {
    rows: std::vec::IntoIter<ScannedText>,
    /// The range, and the key the next part starts at. `None` once the range is read.
    next: Option<(IndexId, Interval, Vec<u8>)>,
    /// The documents given out of the parts so far, `None` for rows read whole. A document with
    /// several keys in the range is given once, at its first key, as a read of the whole range
    /// gives it.
    seen: Option<HashSet<DocumentId>>,
    /// Rows read from storage.
    read: usize,
    /// Most rows held at once.
    held: usize,
}

impl TextRows {
    fn whole(rows: Vec<ScannedText>) -> Self {
        let len = rows.len();
        Self {
            rows: rows.into_iter(),
            next: None,
            seen: None,
            read: len,
            held: len,
        }
    }

    fn parts(index: IndexId, interval: Interval, first: Vec<ScannedText>) -> Self {
        let mut rows = Self {
            rows: Vec::new().into_iter(),
            next: Some((index, interval, Vec::new())),
            seen: Some(HashSet::new()),
            read: 0,
            held: 0,
        };
        rows.take_part(first);
        rows
    }

    /// Holds `part`, and moves the start of the range past its last key, or ends the range when the
    /// part is short.
    fn take_part(&mut self, part: Vec<ScannedText>) {
        self.read += part.len();
        self.held = self.held.max(part.len());
        match (part.last(), self.next.as_mut()) {
            (Some(last), Some((_, _, from))) if part.len() >= TEXT_PART_ROWS => {
                // The first key after `last`.
                *from = [last.key.as_slice(), &[0]].concat();
            }
            _ => self.next = None,
        }
        self.rows = part.into_iter();
    }

    fn next(&mut self, host: &TxHost<'_>) -> Result<Option<ScannedText>, FhirError> {
        loop {
            if let Some(row) = self.rows.next() {
                if let Some(seen) = self.seen.as_mut() {
                    if !seen.insert(row.id.clone()) {
                        continue;
                    }
                }
                return Ok(Some(row));
            }
            let Some((index, interval, from)) = &self.next else {
                return Ok(None);
            };
            let part = host
                .with_tx(|tx| tx.index_range_text_page(index, interval, from, TEXT_PART_ROWS))?
                .ok_or_else(|| {
                    FhirError::Storage("storage stopped reading an index range in parts".into())
                })?;
            self.take_part(part);
        }
    }
}

/// The rows of several ranges of one index as one list. Each range is in key order and holds a
/// document once, so one range is returned as it is; several are merged in key order, and a
/// document found by more than one value is kept where its first key puts it.
fn in_key_order<P>(mut lists: Vec<Vec<ScannedRow<P>>>) -> Vec<ScannedRow<P>> {
    if lists.len() == 1 {
        return lists.pop().expect("one list");
    }
    let mut rows: Vec<ScannedRow<P>> = lists.into_iter().flatten().collect();
    rows.sort_by(|left, right| left.key.cmp(&right.key));
    let mut seen = BTreeSet::new();
    rows.retain(|row| seen.insert(row.id.id_str().unwrap_or("").to_string()));
    rows
}

/// The index ranges a probe narrows to (one, except for a bare id, which is one for each type it
/// can stand for), and how wide they are likely to be (lower is narrower).
fn probe_ranges(probe: Probe<'_>) -> Option<(u8, Vec<Interval>)> {
    Some(match probe {
        // A small circle round a point holds a handful of places, fewer than any value of another
        // parameter is likely to: a status or a type that most places share is a whole table.
        Probe::Cells {
            ranges,
            narrow: true,
        } => (0, ranges),
        Probe::Token(text) => (TOKEN_RANK, vec![token_interval(text)]),
        Probe::Tokens(tokens) => (
            TOKEN_RANK,
            tokens.iter().map(|text| token_interval(text)).collect(),
        ),
        // A part of the range of one token.
        Probe::Pairs(intervals) => (TOKEN_RANK, intervals),
        Probe::Prefix(text) => (2, vec![string_interval(text)]),
        Probe::Dates(intervals) => (DATE_RANK, intervals),
        Probe::Range(interval) => (3, vec![interval]),
        Probe::Ranges(intervals) => (3, intervals),
        Probe::Cells {
            ranges,
            narrow: false,
        } => (3, ranges),
        Probe::Scan => return None,
    })
}

/// How narrow the range of a token is likely to be.
const TOKEN_RANK: u8 = 1;

/// How narrow the ranges of a date are likely to be.
const DATE_RANK: u8 = 3;

/// Parameters whose values few resources share, which rank as narrow as a small circle (and win
/// the tie, having fewer ranges to read).
const SELECTIVE_TOKENS: &[&str] = &["identifier"];

/// Index ranges that hold every match of a search, because one of its parameters needs them to.
struct Candidate {
    rank: u8,
    name: String,
    intervals: Vec<Interval>,
    position: usize,
    proven: bool,
    /// The parameter whose index may be read in these ranges in place of the first choice's, because
    /// it holds every match whenever that was stored (`Extractor::index_is_complete`). It is this
    /// one, or for one that asks about the resource it refers to (`patient`) one that reads the same
    /// element and does not (`subject`). `None` when there is neither: the index of the parameter is
    /// then read only when it is the first choice.
    complete: Option<String>,
    /// The parameter is a reference, which fewer resources tend to share than a status or a flag.
    reference: bool,
    /// The ranges are one token, so the keys in them differ in the id only.
    one_token: bool,
}

impl Candidate {
    /// Read as the first choice: its own index, whose order is the order of the matches.
    fn first(self, model: &ResourceModel) -> Scan {
        let by_id_order = self.order();
        Scan {
            index: model.search_index(&self.name),
            intervals: self.intervals,
            proven: self.proven.then_some(self.position),
            order: RowOrder::AsRead,
            by_id_order,
            listed: false,
            sized: 0,
        }
    }

    /// Read in place of the first choice, for a candidate that has a `complete` index.
    fn instead(self, model: &ResourceModel, order: RowOrder) -> Scan {
        let own = self.reads_itself();
        Scan {
            index: model.search_index(self.complete.as_ref().unwrap_or(&self.name)),
            intervals: self.intervals,
            proven: (self.proven && own).then_some(self.position),
            by_id_order: order.clone(),
            order,
            listed: false,
            sized: 0,
        }
    }

    /// Whether the index of the parameter itself holds every match.
    fn reads_itself(&self) -> bool {
        self.complete.as_ref() == Some(&self.name)
    }

    /// The order this index lists matches in, for a search that reads another.
    fn order(&self) -> RowOrder {
        if self.one_token {
            RowOrder::ById
        } else {
            RowOrder::ByKey {
                param: self.name.clone(),
                intervals: self.intervals.clone(),
            }
        }
    }

    /// Which to read of two that hold as much, lower first.
    fn preference(&self) -> (u8, bool, usize) {
        (self.rank, !self.reference, self.intervals.len())
    }
}

/// The candidates of the clauses, in the order of the clauses. The lower and upper bounds of one
/// date parameter are one candidate, the window between them (`date_windows`).
fn candidates(model: &ResourceModel, clauses: &[Clause]) -> Vec<Candidate> {
    let windows = date_windows(model, clauses);
    let mut found = Vec::new();
    for (position, clause) in clauses.iter().enumerate() {
        if let Some(window) = windows
            .iter()
            .find(|window| window.positions.contains(&position))
        {
            if window.positions[0] == position {
                found.push(Candidate {
                    rank: DATE_RANK,
                    name: window.name.clone(),
                    intervals: window.intervals.clone(),
                    position,
                    proven: false,
                    complete: None,
                    reference: false,
                    one_token: false,
                });
            }
            continue;
        }
        let Clause::Param {
            name,
            modifier,
            values,
        } = clause
        else {
            continue;
        };
        if modifier.as_deref() == Some("identifier") {
            found.extend(identifier_candidate(model, name, values, position));
            continue;
        }
        if modifier.as_deref().is_some_and(|item| WIDE.contains(&item)) {
            continue;
        }
        let Some(param) = model.ready_param(name) else {
            continue;
        };
        let probes: Vec<Probe<'_>> = values
            .iter()
            .map(|value| param.extractor.probe(value))
            .collect();
        // The keys of a pair range differ in the value too, not in the id only.
        let pairs = probes.iter().any(|probe| matches!(probe, Probe::Pairs(_)));
        // Every alternative needs a range, or the clause cannot narrow the read at all.
        let Some(ranges) = probes
            .into_iter()
            .map(probe_ranges)
            .collect::<Option<Vec<_>>>()
        else {
            continue;
        };
        let widest = ranges.iter().map(|(rank, _)| *rank).max().unwrap_or(0);
        // What identifies a resource is narrower than a circle round a point, and a token that most
        // resources share (a status, the system of an identifier) is not: the two are told apart by
        // the parameter, and by whether the value names more than a system.
        let rank = if modifier.is_none()
            && SELECTIVE_TOKENS.contains(&name.as_str())
            && !values.iter().any(|value| names_a_system(value))
        {
            0
        } else {
            widest
        };
        let intervals: Vec<Interval> = ranges
            .into_iter()
            .flat_map(|(_, intervals)| intervals)
            .collect();
        found.push(Candidate {
            rank,
            name: name.clone(),
            position,
            // A modifier changes what a match is, so only a plain parameter can be proven.
            proven: modifier.is_none()
                && values
                    .iter()
                    .all(|value| param.extractor.index_proves(value)),
            complete: complete_index(model, param, values),
            reference: param.extractor.kind() == SearchKind::Reference,
            one_token: widest == TOKEN_RANK && intervals.len() == 1 && !pairs,
            intervals,
        });
    }
    found
}

/// The index ranges of `owner:identifier=system|value`: the keys of the references by the identifier
/// they hold. `None` when no index holds every match, and the search reads as if the clause were not
/// there.
fn identifier_candidate(
    model: &ResourceModel,
    name: &str,
    values: &[String],
    position: usize,
) -> Option<Candidate> {
    let param = model.ready_param(name)?;
    let intervals: Vec<Interval> = values
        .iter()
        .map(|value| param.extractor.identifier_range(value))
        .collect::<Option<_>>()?;
    let source = complete_index(model, param, values)?;
    Some(Candidate {
        rank: TOKEN_RANK,
        position,
        proven: source == param.name
            && values
                .iter()
                .all(|value| param.extractor.index_proves(value)),
        complete: Some(source.clone()),
        name: source,
        reference: true,
        one_token: intervals.len() == 1,
        intervals,
    })
}

/// The clauses at `positions` bound one date parameter from below and above, and `intervals` hold
/// every resource that matches all of them.
struct DateWindow {
    name: String,
    positions: Vec<usize>,
    intervals: Vec<Interval>,
}

/// The windows of the date parameters that a search bounds at both ends, as
/// `date=ge2026-01-01&date=lt2026-02-01` does. Read alone, each bound is a range open at one end,
/// and the whole type on that side of it.
fn date_windows(model: &ResourceModel, clauses: &[Clause]) -> Vec<DateWindow> {
    let mut bounds: BTreeMap<&str, Vec<(usize, Bound, &str)>> = BTreeMap::new();
    for (position, clause) in clauses.iter().enumerate() {
        let Clause::Param {
            name,
            modifier: None,
            values,
        } = clause
        else {
            continue;
        };
        let [value] = values.as_slice() else {
            continue;
        };
        let Some(param) = model.ready_param(name) else {
            continue;
        };
        if let Some(bound) = param.extractor.date_bound(value) {
            bounds
                .entry(name.as_str())
                .or_default()
                .push((position, bound, value.as_str()));
        }
    }
    bounds
        .into_iter()
        .filter_map(|(name, found)| {
            let side = |wanted: Bound| -> Vec<&str> {
                found
                    .iter()
                    .filter(|(_, bound, _)| *bound == wanted)
                    .map(|(_, _, value)| *value)
                    .collect()
            };
            let intervals = model
                .ready_param(name)?
                .extractor
                .window(&side(Bound::Lower), &side(Bound::Upper))?;
            Some(DateWindow {
                name: name.to_string(),
                positions: found.iter().map(|(position, _, _)| *position).collect(),
                intervals,
            })
        })
        .collect()
}

/// The parameter whose index holds every match of `param` with any of `values` (`Candidate::complete`).
fn complete_index(
    model: &ResourceModel,
    param: &crate::catalog::SearchParam,
    values: &[String],
) -> Option<String> {
    let complete = |item: &crate::catalog::SearchParam| {
        values
            .iter()
            .all(|value| item.extractor.index_is_complete(&model.name, value))
    };
    if complete(param) {
        return Some(param.name.clone());
    }
    model
        .params
        .iter()
        .find(|item| {
            item.status == refhir_persistence::ParamStatus::Ready
                && item.extractor.reads_all_of(&param.extractor, &model.name)
                && complete(item)
        })
        .map(|item| item.name.clone())
}

/// The candidate that the parameters alone say is narrowest: the one of the lowest rank, then with
/// the fewest ranges, then the first. It gives the order of the matches (`RowOrder`), so it may not
/// depend on what is stored.
fn first_choice(candidates: &[Candidate]) -> Option<usize> {
    (0..candidates.len()).min_by_key(|at| (candidates[*at].rank, candidates[*at].intervals.len()))
}

/// How many index rows of each candidate are counted at first. Most searches have a parameter that
/// holds fewer, and then this is all the counting there is.
const SIZE_LIMIT: usize = 64;

/// How many times further each count goes when no candidate turned out to hold fewer.
const SIZE_GROWTH: usize = 8;

/// Most ranges a candidate may have to be compared, unless it is the first choice: counting each of
/// dozens of ranges (a wide circle) would cost more than it could save.
const MAX_RANGES_COMPARED: usize = 32;

/// The candidate that holds the fewest index rows.
///
/// A parameter says little about how many resources hold its value: most patients are `active`, and
/// a few have a given practitioner, though each is one token. Reading the wide one decodes every
/// row of it, and records it as read, so that a live query runs again for every write to any of
/// them. So the ranges are counted, a little further each time until one of them ends. That costs a
/// small multiple of the index rows of the narrowest, however many the others hold.
///
/// Only ranges that hold every match are compared, so any of them gives the same matches, and the
/// counts are not reads that a later write could make stale. A resource that joins or leaves the
/// result is written with the key that puts it in the range that was read, whichever that is.
fn narrowest(
    tx: &Transaction,
    model: &ResourceModel,
    candidates: &[Candidate],
    first: usize,
) -> Result<(usize, usize), FhirError> {
    // What names a resource, or a small circle, is as narrow as it gets. And a first choice whose
    // index can miss a match is read as it always was: another index would find that match.
    if candidates[first].rank == 0 || !candidates[first].reads_itself() {
        return Ok((first, 0));
    }
    let mut compared: Vec<usize> = (0..candidates.len())
        .filter(|at| {
            let candidate = &candidates[*at];
            *at == first
                || (candidate.complete.is_some()
                    && candidate.intervals.len() <= MAX_RANGES_COMPARED)
        })
        .collect();
    if compared.len() < 2 {
        return Ok((first, 0));
    }
    // A type with few documents has few rows in any range, so counting them costs more than
    // reading the first choice.
    if tx
        .known_table_count(&model.tablet())
        .is_some_and(|count| count <= SIZE_LIMIT)
    {
        return Ok((first, 0));
    }
    // `min_by_key` keeps the first of equals.
    compared.sort_by_key(|at| candidates[*at].preference());
    let ranges: Vec<(IndexId, Interval)> = compared
        .iter()
        .flat_map(|at| {
            let candidate = &candidates[*at];
            let name = match &candidate.complete {
                Some(name) if *at != first => name,
                _ => &candidate.name,
            };
            let index = model.search_index(name);
            candidate
                .intervals
                .iter()
                .map(move |interval| (index.clone(), interval.clone()))
        })
        .collect();
    let mut limit = SIZE_LIMIT;
    let mut sized = 0;
    loop {
        let sizes = tx.index_sizes(&ranges, limit)?;
        sized += sizes.iter().sum::<usize>();
        let mut sizes = sizes.as_slice();
        let ended = compared
            .iter()
            .filter_map(|at| {
                let (own, rest) = sizes.split_at(candidates[*at].intervals.len());
                sizes = rest;
                own.iter()
                    .all(|size| *size < limit)
                    .then(|| (own.iter().sum::<usize>(), *at))
            })
            .min_by_key(|(size, _)| *size);
        if let Some((_, at)) = ended {
            return Ok((at, sized));
        }
        limit = limit.saturating_mul(SIZE_GROWTH);
    }
}

/// Where a search reads: the ids it names, else the narrowest of the ranges its parameters give, else
/// the whole type. With `measured` off the parameters alone decide, as they once did for every
/// search; the reference search in the tests uses that.
fn choose_index(
    tx: &Transaction,
    model: &ResourceModel,
    clauses: &[Clause],
    measured: bool,
) -> Result<Scan, FhirError> {
    for clause in clauses {
        if let Clause::Id(ids) = clause {
            return Ok(Scan::by_id(model, ids.clone(), RowOrder::AsRead, false));
        }
    }
    let mut candidates = candidates(model, clauses);
    let Some(first) = first_choice(&candidates) else {
        return Ok(Scan {
            intervals: vec![Interval::all()],
            ..Scan::by_id(model, Vec::new(), RowOrder::AsRead, false)
        });
    };
    let (read, sized) = if measured {
        narrowest(tx, model, &candidates, first)?
    } else {
        (first, 0)
    };
    let mut scan = if read == first {
        candidates.swap_remove(first).first(model)
    } else {
        let order = candidates[first].order();
        candidates.swap_remove(read).instead(model, order)
    };
    scan.sized = sized;
    Ok(scan)
}

impl Scan {
    /// Reads `ids` of `model` by id. The matches come in `order`; `listed` keeps the order of
    /// `ids`, and otherwise they are read in key order.
    fn by_id(model: &ResourceModel, ids: Vec<String>, order: RowOrder, listed: bool) -> Scan {
        Scan {
            index: model.by_id(),
            intervals: ids
                .iter()
                .map(|id| Interval::point(exact_key(id)))
                .collect(),
            proven: None,
            by_id_order: order.clone(),
            order,
            listed,
            sized: 0,
        }
    }

    fn reads_whole_type(&self, model: &ResourceModel) -> bool {
        self.index == model.by_id() && self.intervals == [Interval::all()]
    }

    /// How many index rows the ranges hold, counted no further than `limit`.
    fn rows_up_to(&self, tx: &Transaction, limit: usize) -> Result<usize, FhirError> {
        let ranges: Vec<(IndexId, Interval)> = self
            .intervals
            .iter()
            .map(|interval| (self.index.clone(), interval.clone()))
            .collect();
        let sizes = tx.index_sizes(&ranges, limit)?;
        Ok(sizes.into_iter().sum::<usize>().min(limit))
    }
}

/// How many index entries are worth reading to save decoding one document.
const ENTRIES_PER_DOCUMENT: usize = 32;

/// What `narrow_by_reference` returns.
type NarrowedScan = (Scan, Vec<Option<BTreeSet<String>>>);

/// `scan`, narrowed to the resources that the references of a search name, and the ids that each
/// `_has` clause lets through when its other type was searched first (`None` for the others).
///
/// A compartment (`Patient/p1/Condition`), a chain, and a `_has` each name the resources a match
/// refers to or is referred to by. Without this the search reads the range of another parameter,
/// or the whole type, and checks each row. Here they are found first, by id: the rows of each
/// reference index that name the compartment or the chained resources, and the search of the
/// other type of a `_has` when it reads fewer rows than asking each place would. The search then
/// reads those ids, or the rows of `scan` that are among them when `scan` holds few enough. Each
/// row is still checked against every clause, so the ids only have to hold every match.
///
/// A reference stored as a URL is not in the index under `Type/id`, so the indexes are read only
/// on a server that stores none (`ReferencePolicy::Strict`). The search of a `_has` reads the
/// references of what it finds, and works on any server.
fn narrow_by_reference(
    tx: &mut Transaction,
    catalog: &Catalog,
    model: &ResourceModel,
    clauses: &[Clause],
    controls: &Controls,
    chain_ids: &[BTreeSet<String>],
    scan: Scan,
) -> Result<NarrowedScan, FhirError> {
    let mut has_first = vec![None; clauses.len()];
    let names_others = clauses
        .iter()
        .any(|clause| matches!(clause, Clause::Chain { .. } | Clause::Has { .. }));
    if controls.compartments.is_empty() && !names_others {
        return Ok((scan, has_first));
    }
    let whole = scan.reads_whole_type(model);
    // Ids, or a range already as narrow as the ids could be.
    if !whole && (scan.index == model.by_id() || scan.rows_up_to(tx, SIZE_LIMIT)? < SIZE_LIMIT) {
        return Ok((scan, has_first));
    }
    let mut known: Option<BTreeSet<String>> = None;
    if catalog.reference_policy() == ReferencePolicy::Strict {
        for within in &controls.compartments {
            if let Some(ids) = compartment_ids(tx, catalog, model, within)? {
                keep(ids, &mut known);
            }
        }
        for (clause, ids) in clauses.iter().zip(chain_ids) {
            if let Clause::Chain { param, .. } = clause {
                if let Some(ids) = referring_ids(tx, model, param, ids)? {
                    keep(ids, &mut known);
                }
            }
        }
    }
    let mut outer_rows = None;
    for (position, clause) in clauses.iter().enumerate() {
        let Clause::Has {
            type_name,
            ref_param,
            search_param,
            modifier,
            value,
        } = clause
        else {
            continue;
        };
        let Ok(other) = catalog.get(type_name) else {
            continue;
        };
        // What asking the places costs: each place, and what refers to each. Every reference to
        // the type is one when every resource of it is a place.
        let cost = match &known {
            Some(ids) => ids.len(),
            None => {
                let places = match outer_rows {
                    Some(rows) => rows,
                    None => *outer_rows.insert(scan.rows_up_to(tx, MAX_ROWS_NARROWED)?),
                };
                let references = match other.ready_param(ref_param) {
                    Some(refers) if whole => Scan {
                        index: other.search_index(&refers.name),
                        intervals: vec![Interval::all()],
                        ..Scan::by_id(other, Vec::new(), RowOrder::AsRead, false)
                    }
                    .rows_up_to(tx, MAX_ROWS_NARROWED)?,
                    _ => 0,
                };
                places + references
            }
        };
        if !holds_fewer(
            tx,
            catalog,
            other,
            search_param,
            modifier.as_deref(),
            value,
            cost,
        )? {
            continue;
        }
        let ids = has_set_by_search(
            tx,
            catalog,
            model,
            other,
            (ref_param, search_param, modifier.as_deref(), value),
            controls.limit.as_ref(),
        )?;
        has_first[position] = Some(ids.clone());
        keep(ids, &mut known);
    }
    let Some(ids) = known else {
        return Ok((scan, has_first));
    };
    if whole {
        return Ok((
            Scan::by_id(model, ids.into_iter().collect(), RowOrder::AsRead, false),
            has_first,
        ));
    }
    // The rows of `scan` that are among the ids, when reading them costs less than decoding the
    // documents that are not.
    let limit = ids
        .len()
        .saturating_mul(ENTRIES_PER_DOCUMENT)
        .max(SIZE_LIMIT);
    if scan.rows_up_to(tx, limit)? < limit {
        let kept: Vec<String> = scan
            .entries(tx)?
            .iter()
            .filter_map(|row| row.id.id_str())
            .filter(|id| ids.contains(*id))
            .map(str::to_string)
            .collect();
        let narrowed = Scan {
            proven: scan.proven,
            ..Scan::by_id(model, kept, scan.order, true)
        };
        return Ok((narrowed, has_first));
    }
    Ok((
        Scan::by_id(model, ids.into_iter().collect(), scan.by_id_order, false),
        has_first,
    ))
}

/// Keeps in `known` only what is also in `ids`.
fn keep(ids: BTreeSet<String>, known: &mut Option<BTreeSet<String>>) {
    *known = Some(match known.take() {
        Some(held) => held.intersection(&ids).cloned().collect(),
        None => ids,
    });
}

/// The ids of the resources of `model` in the compartment, read from the index of each parameter
/// that puts a resource in it. `None` when a parameter's index can miss one.
fn compartment_ids(
    tx: &mut Transaction,
    catalog: &Catalog,
    model: &ResourceModel,
    within: &Within,
) -> Result<Option<BTreeSet<String>>, FhirError> {
    if model.name == within.type_name {
        return Ok(Some(BTreeSet::from([within.id.clone()])));
    }
    let token = format!("{}/{}", within.type_name, within.id);
    let params = catalog
        .compartment(&within.type_name)
        .and_then(|compartment| compartment.params_for(&model.name))
        .unwrap_or_default();
    // Two parameters can share an index: `patient` is read through `subject`.
    let mut indexes = BTreeSet::new();
    for name in params {
        // `in_compartment` reads only the parameters that are ready.
        let Some(param) = model.ready_param(name) else {
            continue;
        };
        if param.kind != SearchKind::Reference {
            return Ok(None);
        }
        let Some(index) = complete_index(model, param, std::slice::from_ref(&token)) else {
            return Ok(None);
        };
        indexes.insert(index);
    }
    let mut ids = BTreeSet::new();
    for index in indexes {
        for row in tx.index_range_entries(&model.search_index(&index), token_interval(&token))? {
            ids.extend(row.id.id_str().map(str::to_string));
        }
    }
    Ok(Some(ids))
}

/// The ids of the resources of `model` whose `param` refers to one of `targets` (`Type/id`), read
/// from the index of `param`. `None` when its index can miss one, or there are too many to read.
fn referring_ids(
    tx: &mut Transaction,
    model: &ResourceModel,
    param: &str,
    targets: &BTreeSet<String>,
) -> Result<Option<BTreeSet<String>>, FhirError> {
    // The chain check finds nothing when the parameter is not ready.
    let Some(param) = model.ready_param(param) else {
        return Ok(Some(BTreeSet::new()));
    };
    if param.kind != SearchKind::Reference || targets.len() > 2 * tx.ranges_per_statement() {
        return Ok(None);
    }
    let targets: Vec<String> = targets.iter().cloned().collect();
    let Some(index) = complete_index(model, param, &targets) else {
        return Ok(None);
    };
    let index = model.search_index(&index);
    let ranges: Vec<(IndexId, Interval)> = targets
        .iter()
        .map(|target| (index.clone(), token_interval(target)))
        .collect();
    let rows: usize = tx
        .index_sizes(&ranges, MAX_ROWS_NARROWED)?
        .into_iter()
        .sum();
    if rows >= MAX_ROWS_NARROWED {
        return Ok(None);
    }
    let mut ids = BTreeSet::new();
    for (index, interval) in ranges {
        for row in tx.index_range_entries(&index, interval)? {
            ids.extend(row.id.id_str().map(str::to_string));
        }
    }
    Ok(Some(ids))
}

/// Whether the search of `other` for `search_param=value` reads fewer than `cost` index rows.
/// `false` for a search that cannot be read, which the search of the clause then refuses.
fn holds_fewer(
    tx: &Transaction,
    catalog: &Catalog,
    other: &ResourceModel,
    search_param: &str,
    modifier: Option<&str>,
    value: &str,
    cost: usize,
) -> Result<bool, FhirError> {
    let key = match modifier {
        Some(modifier) => format!("{search_param}:{modifier}"),
        None => search_param.to_string(),
    };
    let params = BTreeMap::from([(key, value.to_string())]);
    let Ok((clauses, _)) = clauses_from(catalog, other, &params, Handling::Strict) else {
        return Ok(false);
    };
    if clauses
        .iter()
        .any(|clause| matches!(clause, Clause::Chain { .. } | Clause::Has { .. }))
    {
        return Ok(false);
    }
    let scan = choose_index(tx, other, &clauses, true)?;
    Ok(scan.rows_up_to(tx, cost)? < cost)
}

/// The `Type/id` a reference ends with: all of a relative one, the end of an absolute one.
fn typed_tail(reference: &str) -> &str {
    match reference.rsplitn(3, '/').nth(2) {
        Some(base) => &reference[base.len() + 1..],
        None => reference,
    }
}

fn chain_sets(
    tx: &mut Transaction,
    catalog: &Catalog,
    clauses: &[Clause],
    limit: Option<&Within>,
) -> Result<Vec<BTreeSet<String>>, FhirError> {
    let mut sets = Vec::new();
    for clause in clauses {
        let Clause::Chain {
            types,
            target_param,
            modifier,
            value,
            ..
        } = clause
        else {
            sets.push(BTreeSet::new());
            continue;
        };
        let mut ids = BTreeSet::new();
        for type_name in types {
            let Ok(target) = catalog.get(type_name) else {
                continue;
            };
            let key = match modifier {
                Some(modifier) => format!("{target_param}:{modifier}"),
                None => target_param.clone(),
            };
            for (id, _) in linked_search(tx, catalog, target, (key, value), limit, false)? {
                ids.insert(format!("{type_name}/{id}"));
            }
        }
        sets.push(ids);
    }
    Ok(sets)
}

/// Most links a chained parameter name may have: each `.` and each `_has:` is one.
const MAX_CHAIN_LINKS: usize = 4;

/// Most matches the search behind one chain or `_has` may find.
const MAX_LINKED: usize = 10_000;

/// Whether resources of `model` belong to the compartment of `type_name`.
fn belongs_to(catalog: &Catalog, model: &ResourceModel, type_name: &str) -> bool {
    model.name == type_name
        || catalog
            .compartment(type_name)
            .is_some_and(|compartment| compartment.params_for(&model.name).is_some())
}

/// The matches of the search of `model` for `key=value` behind a chain or `_has`, held to the
/// compartment the caller is limited to, with their documents when `documents` is set. More than
/// `MAX_LINKED` is refused.
fn linked_search(
    tx: &mut Transaction,
    catalog: &Catalog,
    model: &ResourceModel,
    (key, value): (String, &str),
    limit: Option<&Within>,
    documents: bool,
) -> Result<Vec<(String, Value)>, FhirError> {
    catalog.deny_response_read(&model.name)?;
    let params = BTreeMap::from([
        (key, value.to_string()),
        ("_count".into(), (MAX_LINKED + 1).to_string()),
        ("_total".into(), "none".into()),
    ]);
    let (clauses, _) = clauses_from(catalog, model, &params, Handling::Strict)?;
    let mut controls = controls_from(&params)?;
    if let Some(limit) = limit {
        controls.hold_to(catalog, model, limit);
    }
    controls.near = near_of(model, &clauses);
    controls.ids_only = !documents;
    let (page, _, _) = find_page(tx, catalog, model, &clauses, &controls)?;
    if page.len() > MAX_LINKED {
        return Err(FhirError::Invalid(format!(
            "a chain or _has finds more than {MAX_LINKED} {} resources: narrow it",
            model.name
        )));
    }
    Ok(page)
}

/// What `has_sets` finds: for each clause the ids it lets through, the work it took, and the
/// documents of the rows that satisfy every clause but `_has` (by place in the rows), kept so
/// that the page does not decode them again.
type HasSets = (Vec<BTreeSet<String>>, Work, Option<Vec<Option<Value>>>);

/// The ids of the resources of `model` that each `_has` clause lets through, one set for each
/// clause (an empty one for a clause that is not `_has`), and what it took.
///
/// `_has:Type:ref:param=value` keeps the resources that a `Type` with `param=value` points at
/// through `ref`. The way to say that for any search is to run the search for the `Type`, over every
/// resource of it, and read the references of what it finds. That costs what the whole type costs,
/// which for a directory of tens of thousands of places is seconds, however few places the rest of
/// the search leaves. So when the other parameters have narrowed the search to a few places
/// (`near`, a status, a name), it is asked of those places instead: each is looked up in the index
/// of `ref`, and what refers to it is checked against `param=value`. A search that leaves many
/// places, or a clause that is not a plain parameter of the type, takes the first way, as it
/// always did.
fn has_sets(
    tx: &mut Transaction,
    catalog: &Catalog,
    model: &ResourceModel,
    checks: &Checks<'_>,
    controls: &Controls,
    (rows, found): (&[ScannedText], &[Option<BTreeSet<String>>]),
    probing: bool,
) -> Result<HasSets, FhirError> {
    let mut sets = Vec::new();
    let mut work = Work::default();
    // The places the rest of the search leaves, once they have been looked for: `None` is too many.
    let mut left: Option<Option<Narrowed>> = None;
    // A reference stored as a URL is found by the first way and not by looking one up, and only a
    // server that takes such references can have them.
    // A probe does not hold the caller's compartment limit, so a limited search takes the first way.
    let exact = probing
        && catalog.reference_policy() == ReferencePolicy::Strict
        && controls.limit.is_none();
    for (position, clause) in checks.clauses.iter().enumerate() {
        if let Some(Some(ids)) = found.get(position) {
            work.searched += 1;
            sets.push(ids.clone());
            continue;
        }
        let Clause::Has {
            type_name,
            ref_param,
            search_param,
            modifier,
            value,
        } = clause
        else {
            sets.push(BTreeSet::new());
            continue;
        };
        let Ok(other) = catalog.get(type_name) else {
            sets.push(BTreeSet::new());
            continue;
        };
        if exact {
            if let Some(probe) =
                HasProbe::new(other, ref_param, search_param, modifier.as_deref(), value)
            {
                let narrowed = match &left {
                    Some(known) => known,
                    None => left.insert(places_left(tx, catalog, model, checks, controls, rows)?),
                };
                if let Some(narrowed) = narrowed {
                    catalog.deny_response_read(&other.name)?;
                    sets.push(probe.run(tx, catalog, model, other, &narrowed.places, &mut work)?);
                    continue;
                }
            }
        }
        work.searched += 1;
        sets.push(has_set_by_search(
            tx,
            catalog,
            model,
            other,
            (ref_param, search_param, modifier.as_deref(), value),
            controls.limit.as_ref(),
        )?);
    }
    // What was decoded to find the places is handed on, so the page does not decode it again.
    let decoded = left.and_then(|narrowed| {
        narrowed.map(|narrowed| {
            work.decoded += narrowed.read;
            work.checked += narrowed.read;
            narrowed.kept
        })
    });
    Ok((sets, work, decoded))
}

/// The resources of `model` that a `_has` clause lets through, found by searching `other` for
/// `search_param=value` over every resource of it and reading the references of what it finds.
fn has_set_by_search(
    tx: &mut Transaction,
    catalog: &Catalog,
    model: &ResourceModel,
    other: &ResourceModel,
    (ref_param, search_param, modifier, value): (&str, &str, Option<&str>, &str),
    limit: Option<&Within>,
) -> Result<BTreeSet<String>, FhirError> {
    let key = match modifier {
        Some(modifier) => format!("{search_param}:{modifier}"),
        None => search_param.to_string(),
    };
    let found = linked_search(tx, catalog, other, (key, value), limit, true)?;
    let mut ids = BTreeSet::new();
    let Some(param) = other.ready_param(ref_param) else {
        return Ok(ids);
    };
    // Only the ids of stored resources of `model` can match, so a `resolve()` to it needs no read.
    let plain = param.extractor.without_resolve_to(&model.name);
    let extractor = plain.as_ref().unwrap_or(&param.extractor);
    let host = TxHost::new(tx, catalog);
    let suffix = format!("/{}", model.name);
    for (_, resource) in &found {
        for reference in extractor.indexed(resource, catalog.path_model(), &host) {
            let Some((type_name, id)) = reference.rsplit_once('/') else {
                continue;
            };
            if type_name == model.name || type_name.ends_with(&suffix) {
                ids.insert(id.to_string());
            }
        }
    }
    Ok(ids)
}

/// Most statements `_has` may spend asking about places one at a time, which is what its cost
/// follows (a statement holds as many places as the backend reads at once, and takes about as long
/// on a backend that plans it as on one that does not). Past it, one search of the type is cheaper
/// than looking up each place: 5,000 places on SQLite, 1,250 on Postgres.
const MAX_PROBE_STATEMENTS: usize = 25;

/// Most places `_has` is asked about one at a time on a backend that reads `ranges_per_statement`
/// intervals in a statement.
pub(crate) fn most_places_asked(ranges_per_statement: usize) -> usize {
    MAX_PROBE_STATEMENTS * ranges_per_statement
}

/// Most rows of the range that are read to find the places that are left. Past it the range is the
/// whole type or most of it, and the places are too many to ask about.
const MAX_ROWS_NARROWED: usize = 20_000;

/// The places in the rows that satisfy every clause but `_has`, and their documents, which have
/// been decoded to find them and need not be again. A row that does not satisfy them has no
/// document here (it is dropped as soon as it is checked, so what is held follows the places
/// found, not the rows read).
struct Narrowed {
    places: Vec<String>,
    /// For each row, in the order of the rows: its document, if it is one of the places.
    kept: Vec<Option<Value>>,
    /// How many rows were decoded and checked to find them.
    read: usize,
}

/// The places in `rows` that satisfy every clause but `_has`, or `None` when there are too many to
/// ask about one at a time.
fn places_left(
    tx: &mut Transaction,
    catalog: &Catalog,
    model: &ResourceModel,
    checks: &Checks<'_>,
    controls: &Controls,
    rows: &[ScannedText],
) -> Result<Option<Narrowed>, FhirError> {
    if rows.len() > MAX_ROWS_NARROWED {
        return Ok(None);
    }
    let most = most_places_asked(tx.ranges_per_statement());
    let host = TxHost::new(tx, catalog);
    let mut places = Vec::new();
    let mut kept = Vec::with_capacity(rows.len());
    for row in rows {
        let json = row.json()?;
        if row_matches(catalog, model, &json, checks, controls, &host) {
            places.push(row.id.id_str().unwrap_or("").to_string());
            if places.len() > most {
                return Ok(None);
            }
            kept.push(Some(json));
        } else {
            kept.push(None);
        }
    }
    Ok(Some(Narrowed {
        places,
        kept,
        read: rows.len(),
    }))
}

/// A `_has` clause that can be asked of one place at a time: what it refers through and what it
/// checks are plain parameters of the type, and its value can be read as the search for the type
/// would read it.
struct HasProbe<'a> {
    refers: &'a crate::catalog::SearchParam,
    param: &'a str,
    modifier: Option<&'a str>,
    values: Vec<String>,
}

impl<'a> HasProbe<'a> {
    /// `None` when the clause is something else, which the search for the type has to answer, and
    /// has to refuse when it is wrong: a parameter the type does not have, a chain, a modifier or a
    /// bare id that the search would turn away.
    fn new(
        other: &'a ResourceModel,
        ref_param: &str,
        search_param: &'a str,
        modifier: Option<&'a str>,
        value: &str,
    ) -> Option<Self> {
        let refers = other
            .ready_param(ref_param)
            .filter(|param| param.kind == SearchKind::Reference)?;
        let checks = other.ready_param(search_param)?;
        if search_param.contains('.') {
            return None;
        }
        if modifier.is_some_and(|modifier| !MODIFIERS.contains(&modifier)) {
            return None;
        }
        let values = if modifier == Some("missing") {
            vec![value.to_string()]
        } else {
            or_values(value).ok().filter(|values| values.len() <= 16)?
        };
        if matches!(modifier, None | Some("not"))
            && values
                .iter()
                .any(|value| matches!(checks.extractor.reference_id(value), ReferenceId::Open(_)))
        {
            return None;
        }
        Some(Self {
            refers,
            param: search_param,
            modifier,
            values,
        })
    }

    /// The places among `places` (ids of `model`) that something refers to through the parameter
    /// and that satisfies `param=value`.
    fn run(
        &self,
        tx: &mut Transaction,
        catalog: &Catalog,
        model: &ResourceModel,
        other: &ResourceModel,
        places: &[String],
        work: &mut Work,
    ) -> Result<BTreeSet<String>, FhirError> {
        let index = other.search_index(&self.refers.name);
        // Each place is stored, so a `resolve()` to its type needs no read.
        let plain = self.refers.extractor.without_resolve_to(&model.name);
        let (extractor, proves) = match &plain {
            Some(plain) => (plain, false),
            None => (&self.refers.extractor, true),
        };
        let mut matched = BTreeSet::new();
        // Two statements at a time, whatever the backend holds in one: every place's own range is
        // read in them.
        for chunk in places.chunks(2 * tx.ranges_per_statement()) {
            let tokens: Vec<String> = chunk
                .iter()
                .map(|id| format!("{}/{id}", model.name))
                .collect();
            let intervals: Vec<Interval> =
                tokens.iter().map(|token| token_interval(token)).collect();
            let lists = tx.index_ranges_text(&index, &intervals)?;
            let host = TxHost::new(tx, catalog);
            for ((id, token), referrers) in chunk.iter().zip(&tokens).zip(lists) {
                for row in referrers {
                    work.probed += 1;
                    let json = row.json()?;
                    // The reference as the type holds it names this place, as the index says, unless
                    // the value can differ from what was indexed (a `resolve()` in the expression).
                    let proven = proves && extractor.index_proves(token);
                    if !proven
                        && !extractor
                            .indexed(&json, catalog.path_model(), &host)
                            .contains(token)
                    {
                        continue;
                    }
                    if param_matches(
                        catalog,
                        other,
                        &json,
                        self.param,
                        self.modifier,
                        &self.values,
                        &host,
                    ) {
                        matched.insert(id.clone());
                        break;
                    }
                }
            }
        }
        Ok(matched)
    }
}

/// The types a search reads besides its own: the type of each `_has` and every type a chained
/// parameter leads to, at each link of a longer chain. A caller must be allowed to search each,
/// since which resources match says what those types hold. A chain the search refuses, for its
/// length or because it leads nowhere, is refused here.
pub(crate) fn reached_types(
    catalog: &Catalog,
    model: &ResourceModel,
    params: &BTreeMap<String, String>,
) -> Result<BTreeSet<String>, FhirError> {
    collect_types(catalog, model, params, false)
}

/// The types the search may ever read besides its own: as [`reached_types`], with every type a
/// chained parameter can refer to. A Subscription is asked long after it is written, and a package
/// installed in between can give a type the parameter that it lacks today.
pub(crate) fn reachable_types(
    catalog: &Catalog,
    model: &ResourceModel,
    params: &BTreeMap<String, String>,
) -> Result<BTreeSet<String>, FhirError> {
    collect_types(catalog, model, params, true)
}

fn collect_types(
    catalog: &Catalog,
    model: &ResourceModel,
    params: &BTreeMap<String, String>,
    ever: bool,
) -> Result<BTreeSet<String>, FhirError> {
    let mut types = BTreeSet::new();
    for name in params.keys() {
        let mut followed = BTreeSet::new();
        collect_reached(catalog, model, name, ever, &mut types, &mut followed)?;
    }
    Ok(types)
}

/// Adds what `name` reaches to `types`: with `ever`, every type a chain can refer to, and not only
/// those the search reads now.
///
/// `followed` holds the types already followed, each with the length of what was left of the name.
/// A link with no type can lead to every type, and so can the next, so the ways to the last type of
/// a chain are many more than the types.
fn collect_reached(
    catalog: &Catalog,
    model: &ResourceModel,
    name: &str,
    ever: bool,
    types: &mut BTreeSet<String>,
    followed: &mut BTreeSet<(String, usize)>,
) -> Result<(), FhirError> {
    let (targets, rest) = match step(name)? {
        Some(Step::Has {
            type_name, rest, ..
        }) => (vec![type_name.to_string()], rest),
        Some(Step::Chain {
            param,
            target_type,
            rest,
        }) => {
            let types = match (target_type, model.ready_param(param)) {
                (Some(type_name), _) => vec![type_name.to_string()],
                (None, Some(param)) if ever => owned(referred_types(catalog, model, param)),
                (None, Some(param)) => chained_types(catalog, model, param, rest)?,
                (None, None) if ever => owned(every_type(catalog)),
                // The search says that it has no such parameter, and reads nothing.
                (None, None) => Vec::new(),
            };
            (types, rest)
        }
        None => return Ok(()),
    };
    for type_name in targets {
        if !followed.insert((type_name.clone(), rest.len())) {
            continue;
        }
        if let Ok(target) = catalog.get(&type_name) {
            collect_reached(catalog, target, rest, ever, types, followed)?;
        }
        types.insert(type_name);
    }
    Ok(())
}

/// Refuse unless `scopes` allow search of all of each type that a search of `model` reads besides
/// its own. Whatever runs a caller's search asks this first. The search behind a chain or a `_has`
/// does not apply a scope's own search, so a scope that has one is not enough.
pub(crate) fn linked_within_scopes(
    catalog: &Catalog,
    model: &ResourceModel,
    params: &BTreeMap<String, String>,
    scopes: &[String],
) -> Result<(), FhirError> {
    for reached in reached_types(catalog, model, params)? {
        if crate::scopes::reach(scopes, &reached, "search")? != crate::scopes::Reach::All {
            return Err(FhirError::Forbidden(format!(
                "scope allows only some {reached} resources, so a chain or _has cannot search them"
            )));
        }
    }
    Ok(())
}

fn owned(types: BTreeSet<&str>) -> Vec<String> {
    types.into_iter().map(str::to_string).collect()
}

/// Most resource types one chained parameter may lead to, over all its steps, each counted once for
/// every way there. A step that names no type is followed to every type its parameter can refer to,
/// and `focus` of a Task can refer to any: `Task?focus.focus.focus.focus.status=` would search the
/// same types again for each of the types before them.
const MAX_CHAIN_TYPES: usize = 2_000;

/// The types a chain through `param` of `model` is searched on when it names none: each type that
/// `param` can refer to and that has `rest`, the parameter after the point.
///
/// Everything that asks what such a chain reads asks this: the search, a Subscription's criteria,
/// the scopes a caller needs, and what the de-identified view hides.
///
/// A type without the parameter has nothing that matches, so it is left out, and the search is
/// refused only when no type has it. A type whose parameter still waits for its index is not left
/// out: that would answer with a part of the matches, so the search over it refuses the name.
pub(crate) fn chained_types(
    catalog: &Catalog,
    model: &ResourceModel,
    param: &SearchParam,
    rest: &str,
) -> Result<Vec<String>, FhirError> {
    let (name, source, said) = (&param.name, &model.name, shown(rest));
    if param.kind != SearchKind::Reference {
        return Err(FhirError::Invalid(format!(
            "unsupported search parameter {name}.{said} on {source}: {name} is a {} parameter, and \
             only a reference can be followed",
            param.kind.fhir_type()
        )));
    }
    let mut followed = 0;
    let types = leads_to(catalog, model, param, rest, &mut followed)?;
    if followed > MAX_CHAIN_TYPES {
        return Err(FhirError::Invalid(format!(
            "search parameter {name}.{said} on {source} leads to too many resource types: name the \
             type of each step, as in subject:Patient.name"
        )));
    }
    if types.is_empty() {
        let referred: Vec<&str> = referred_types(catalog, model, param).into_iter().collect();
        let on = match referred.as_slice() {
            [only] => format!("{only}, which"),
            [first @ .., last] if first.len() < 10 => {
                format!("{} or {last}, which", first.join(", "))
            }
            many => format!("any of the {} resource types that", many.len()),
        };
        return Err(FhirError::Invalid(format!(
            "unsupported search parameter {said} on {on} {name} of {source} can refer to"
        )));
    }
    Ok(types.into_iter().map(str::to_string).collect())
}

/// The types that `param` can refer to and that have `rest`. `followed` counts the types looked at,
/// here and at every later step, and none is looked at past [`MAX_CHAIN_TYPES`].
fn leads_to<'a>(
    catalog: &'a Catalog,
    model: &'a ResourceModel,
    param: &'a SearchParam,
    rest: &str,
    followed: &mut usize,
) -> Result<Vec<&'a str>, FhirError> {
    let mut types = Vec::new();
    for type_name in referred_types(catalog, model, param) {
        if has_param(catalog, type_name, rest, followed)? {
            types.push(type_name);
        }
    }
    Ok(types)
}

/// Whether a search of `type_name` has the parameter `name`, which may be a chain or a `_has`.
fn has_param(
    catalog: &Catalog,
    type_name: &str,
    name: &str,
    followed: &mut usize,
) -> Result<bool, FhirError> {
    *followed += 1;
    if *followed > MAX_CHAIN_TYPES {
        return Ok(false);
    }
    let Ok(model) = catalog.get(type_name) else {
        return Ok(false);
    };
    // What a chain or `_has` names itself is followed only to be counted: the search of that type
    // refuses a parameter it does not have.
    match step(name)? {
        Some(Step::Has {
            type_name, rest, ..
        }) => {
            has_param(catalog, type_name, rest, followed)?;
            Ok(true)
        }
        Some(Step::Chain {
            param,
            target_type,
            rest,
        }) => {
            let Some(param) = model.params.iter().find(|item| item.name == param) else {
                return Ok(false);
            };
            if let Some(type_name) = target_type {
                has_param(catalog, type_name, rest, followed)?;
                return Ok(true);
            }
            Ok(!leads_to(catalog, model, param, rest, followed)?.is_empty())
        }
        None => {
            let (base, _) = split_modifier(name);
            // The names every search takes, which are no parameter of a type.
            Ok(matches!(base.as_str(), "_id" | "_filter" | "_query")
                || is_control(name)
                || model.params.iter().any(|item| item.name == base))
        }
    }
}

/// The resource types that the references `param` reads in a `model` can be to: the `target` of its
/// definition, which the catalog limits to what the elements it reads there can hold. A definition
/// may leave `target` out, and then they are what those elements can hold, or every type when that
/// cannot be told either. A parameter that is not a reference has none.
///
/// Its name does not say: `general-practitioner` reads `Patient.generalPractitioner`, and `subject`
/// reads `Task.for`.
fn referred_types<'a>(
    catalog: &'a Catalog,
    model: &'a ResourceModel,
    param: &'a SearchParam,
) -> BTreeSet<&'a str> {
    if param.kind != SearchKind::Reference {
        return BTreeSet::new();
    }
    let listed = param.extractor.targets();
    let mut types: BTreeSet<&str> = listed.iter().map(String::as_str).collect();
    if types.is_empty() {
        for (path, _) in param.extractor.read_paths(&model.name).unwrap_or_default() {
            // A Reference in a choice (`medication[x]`) is kept as `medicationReference`.
            let in_choice = format!("{path}Reference");
            let element = model
                .references
                .iter()
                .find(|element| element.path == path || element.path == in_choice);
            match element {
                Some(element) if !element.targets.is_empty() => {
                    types.extend(element.targets.iter().map(String::as_str));
                }
                _ => return every_type(catalog),
            }
        }
    }
    if types.is_empty() || types.contains("Resource") {
        return every_type(catalog);
    }
    types
}

fn every_type(catalog: &Catalog) -> BTreeSet<&str> {
    catalog
        .resource_models()
        .map(|model| model.name.as_str())
        .collect()
}

/// Whether `resource` satisfies every clause, except the one at `proven` (if any), which the index
/// range the resource was found through has already settled.
fn row_matches(
    catalog: &Catalog,
    model: &ResourceModel,
    resource: &Value,
    checks: &Checks<'_>,
    controls: &Controls,
    host: &TxHost<'_>,
) -> bool {
    let Checks {
        clauses,
        proven,
        chain_ids,
        has_ids,
        without_has,
        settled: _,
    } = *checks;
    for within in &controls.compartments {
        if !in_compartment(
            catalog,
            model,
            resource,
            &within.type_name,
            &within.id,
            host,
        ) {
            return false;
        }
    }
    clauses.iter().enumerate().all(|(index, clause)| {
        proven == Some(index)
            || match clause {
                Clause::Id(ids) => resource
                    .get("id")
                    .and_then(|item| item.as_str())
                    .is_some_and(|id| ids.iter().any(|wanted| wanted == id)),
                Clause::Filter(filter) => eval_filter_expr(filter, catalog, model, resource, host),
                Clause::Param {
                    name,
                    modifier,
                    values,
                } => param_matches(
                    catalog,
                    model,
                    resource,
                    name,
                    modifier.as_deref(),
                    values,
                    host,
                ),
                Clause::Chain { param, .. } => {
                    let Some(search) = model.ready_param(param) else {
                        return false;
                    };
                    let ids = &chain_ids[index];
                    search
                        .extractor
                        .indexed(resource, catalog.path_model(), host)
                        .iter()
                        .any(|reference| ids.contains(typed_tail(reference)))
                }
                Clause::Has { .. } => {
                    without_has
                        || resource
                            .get("id")
                            .and_then(|item| item.as_str())
                            .is_some_and(|id| has_ids[index].contains(id))
                }
            }
    })
}

/// Whether `resource` matches the parameter: any of the alternatives of `values` (a comma is OR)
/// has to match. With `:not` and `:not-in` it is the other way round, so a comma excludes every
/// value it lists: `gender:not=male,female` finds what is neither. The resource is read once, not
/// once per alternative.
fn param_matches(
    catalog: &Catalog,
    model: &ResourceModel,
    resource: &Value,
    name: &str,
    modifier: Option<&str>,
    values: &[String],
    host: &TxHost<'_>,
) -> bool {
    let Some(param) = model.ready_param(name) else {
        return false;
    };
    if catalog.text_rows().on {
        if let Some(matched) = text_matches(catalog, param, resource, modifier, values, host) {
            return matched;
        }
    }
    match modifier {
        None => param
            .extractor
            .matches_any(resource, values, catalog.path_model(), host),
        Some(modifier @ ("above" | "below" | "in" | "not-in")) => {
            let codes = param.extractor.codes(resource, catalog.path_model(), host);
            if modifier == "not-in" {
                values
                    .iter()
                    .all(|value| hierarchy_match(catalog, &codes, modifier, value))
            } else {
                values
                    .iter()
                    .any(|value| hierarchy_match(catalog, &codes, modifier, value))
            }
        }
        Some(modifier) => param.extractor.matches_modifier_any(
            resource,
            modifier,
            values,
            catalog.path_model(),
            host,
        ),
    }
}

/// `param_matches` with text rows on, for the clauses whose rows match folded text: `_text` and
/// `_content` (and their `:not`), and `:contains` on a string parameter. `None` for the others.
fn text_matches(
    catalog: &Catalog,
    param: &crate::catalog::SearchParam,
    resource: &Value,
    modifier: Option<&str>,
    values: &[String],
    host: &TxHost<'_>,
) -> Option<bool> {
    use crate::text::TextSource;
    let source = param.extractor.text_source()?;
    Some(match (source, modifier) {
        (TextSource::Narrative | TextSource::Content, None) => {
            crate::text::text_match(source, resource, values)
        }
        (TextSource::Narrative | TextSource::Content, Some("not")) => {
            !crate::text::text_match(source, resource, values)
        }
        (TextSource::Trigrams, Some("contains")) => crate::text::contains_match(
            &param.extractor,
            resource,
            values,
            catalog.path_model(),
            host,
        ),
        _ => return None,
    })
}

fn hierarchy_match(
    catalog: &Catalog,
    codes: &[ElementCode],
    modifier: &str,
    expected: &str,
) -> bool {
    let terms = catalog.terms();
    let in_set = |found: &ElementCode| {
        let (system, version) = (found.system.as_deref(), found.version.as_deref());
        terms.finds(expected, system, version, &found.code)
    };
    // The system a code is in, and the code the query asks about there.
    let (query_system, query_code) = token_parts(expected);
    let asked = |found: &ElementCode| {
        let system = found.system.as_deref().or(query_system)?.to_string();
        Some((system, query_code?))
    };
    match modifier {
        "in" => codes.iter().any(|found| in_set(found) == TermAnswer::Yes),
        // Only what is known to be outside the set: the search of a conditional delete, or of a
        // scope, has nowhere to say that it could not tell.
        "not-in" => codes.iter().all(|found| in_set(found) == TermAnswer::No),
        "above" => codes.iter().any(|found| {
            asked(found)
                .is_some_and(|(system, query)| terms.subsumes(&system, None, &found.code, query))
        }),
        "below" => codes.iter().any(|found| {
            asked(found)
                .is_some_and(|(system, query)| terms.subsumes(&system, None, query, &found.code))
        }),
        _ => false,
    }
}

fn token_parts(token: &str) -> (Option<&str>, Option<&str>) {
    if let Some((system, code)) = token.split_once('|') {
        (Some(system), Some(code))
    } else if token.is_empty() {
        (None, None)
    } else {
        (None, Some(token))
    }
}

pub fn resource_in_compartment(
    catalog: &Catalog,
    tx: &mut Transaction,
    resource: &Value,
    compartment_type: &str,
    compartment_id: &str,
) -> bool {
    let Some(type_name) = resource
        .get("resourceType")
        .and_then(|value| value.as_str())
    else {
        return false;
    };
    let Ok(model) = catalog.get(type_name) else {
        return false;
    };
    let host = TxHost::new(tx, catalog);
    in_compartment(
        catalog,
        model,
        resource,
        compartment_type,
        compartment_id,
        &host,
    )
}

fn in_compartment(
    catalog: &Catalog,
    model: &ResourceModel,
    resource: &Value,
    type_name: &str,
    id: &str,
    host: &TxHost<'_>,
) -> bool {
    if model.name == *type_name {
        return resource.get("id").and_then(|item| item.as_str()) == Some(id);
    }
    let Some(compartment) = catalog.compartment(type_name) else {
        return false;
    };
    let Some(params) = compartment.params_for(&model.name) else {
        return false;
    };
    let token = format!("{type_name}/{id}");
    params.iter().any(|name| {
        model.ready_param(name).is_some_and(|param| {
            param
                .extractor
                .indexed(resource, catalog.path_model(), host)
                .iter()
                .any(|reference| reference == &token)
        })
    })
}

/// Sorts matches by comparing sort keys worked out for every comparison, as a search once did. The
/// reference search keeps it, so a test can hold the current one to the same order.
#[cfg(test)]
fn sort_matches(
    catalog: &Catalog,
    model: &ResourceModel,
    rows: &mut [(String, Value)],
    sort: &[(String, bool)],
    near: Option<&Near>,
) {
    if sort.is_empty() {
        return;
    }
    rows.sort_by(|left, right| {
        for (name, desc) in sort {
            let ordering = sort_key(catalog, model, &left.1, name, near)
                .cmp(&sort_key(catalog, model, &right.1, name, near));
            let ordering = if *desc { ordering.reverse() } else { ordering };
            if ordering != std::cmp::Ordering::Equal {
                return ordering;
            }
        }
        left.0.cmp(&right.0)
    });
}

fn sort_key(
    catalog: &Catalog,
    model: &ResourceModel,
    resource: &Value,
    name: &str,
    near: Option<&Near>,
) -> String {
    if name == "_id" {
        return resource
            .get("id")
            .and_then(Value::as_str)
            .map(str::to_lowercase)
            .unwrap_or_default();
    }
    let Some(param) = model.ready_param(name) else {
        return String::new();
    };
    if param.extractor.is_near() {
        // The distance as text that sorts as the number does, so a key is one kind of thing
        // whatever the parameter. A place with no position (it could not have matched) sorts first.
        return near
            .and_then(|near| near.distance_km(resource))
            .map(|distance| {
                sortable_f64(distance)
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect()
            })
            .unwrap_or_default();
    }
    let host = SortHost;
    let first = param
        .extractor
        .indexed(resource, catalog.path_model(), &host)
        .into_iter()
        .next()
        .unwrap_or_default();
    // A date is ordered by the moment it names, not by its text, which is in the zone it was
    // written in.
    if param.extractor.kind() == SearchKind::Date {
        if let Some(key) = date_sort_key(&first) {
            return key;
        }
    }
    first.to_lowercase()
}

/// The sort keys of a resource, one for each `_sort` term.
fn sort_keys(
    catalog: &Catalog,
    model: &ResourceModel,
    resource: &Value,
    sort: &[(String, bool)],
    near: Option<&Near>,
) -> Vec<Vec<u8>> {
    // Text sorts as its bytes do.
    sort.iter()
        .map(|(name, _)| sort_key(catalog, model, resource, name, near).into_bytes())
        .collect()
}

/// A match held while a sorted page is picked out of the matches, with the keys it sorts by. The
/// keys are worked out once: evaluating the parameter's FHIRPath expression is the expensive part,
/// and a comparison sort that did it for every comparison did it about twenty times for each match.
struct Ranked {
    keys: Vec<Vec<u8>>,
    id: String,
    /// `None` on a deep page, which reads the documents of the page by id.
    json: Option<Value>,
    ts: Option<Timestamp>,
}

/// Most of `_offset + _count` for which a sorted search keeps the documents it ranks.
const MAX_RANKED_DOCUMENTS: usize = 1000;

/// Largest `_offset`, or offset in a `_cursor`.
const MAX_OFFSET: usize = 100_000;

impl Ranked {
    fn compare(&self, other: &Self, descending: &[bool]) -> std::cmp::Ordering {
        compare_ranked((&self.keys, &self.id), (&other.keys, &other.id), descending)
    }
}

/// The order the keys give, each ascending or descending, and the id for a tie.
fn compare_ranked(
    (left_keys, left_id): (&[Vec<u8>], &str),
    (right_keys, right_id): (&[Vec<u8>], &str),
    descending: &[bool],
) -> std::cmp::Ordering {
    for (desc, (left, right)) in descending.iter().zip(left_keys.iter().zip(right_keys)) {
        let ordering = left.cmp(right);
        let ordering = if *desc { ordering.reverse() } else { ordering };
        if ordering != std::cmp::Ordering::Equal {
            return ordering;
        }
    }
    left_id.cmp(right_id)
}

/// The order a search with `_sort` gives its matches, for a live query that keeps its result and
/// puts each resource a commit changed in its place.
pub struct SortOrder {
    terms: Vec<(String, bool)>,
    descending: Vec<bool>,
}

impl SortOrder {
    /// The order `_sort` asks for. `None` for an empty one, and for one that sorts by `near`, whose
    /// key is not the resource's alone.
    pub fn parse(catalog: &Catalog, type_name: &str, text: &str) -> Option<Self> {
        let terms = controls_from(&BTreeMap::from([("_sort".to_string(), text.to_string())]))
            .ok()?
            .sort;
        if terms.is_empty() {
            return None;
        }
        let model = catalog.get(type_name).ok()?;
        let near = terms.iter().any(|(name, _)| {
            model
                .ready_param(name)
                .is_some_and(|param| param.extractor.is_near())
        });
        if near {
            return None;
        }
        let descending = terms.iter().map(|(_, desc)| *desc).collect();
        Some(Self { terms, descending })
    }

    /// The keys `resource` sorts by, as the search works them out.
    pub fn keys(
        &self,
        catalog: &Catalog,
        type_name: &str,
        resource: &Value,
    ) -> Option<Vec<Vec<u8>>> {
        let model = catalog.get(type_name).ok()?;
        Some(sort_keys(catalog, model, resource, &self.terms, None))
    }

    /// The order of two matches, each given as its keys and its id.
    pub fn compare(
        &self,
        left: (&[Vec<u8>], &str),
        right: (&[Vec<u8>], &str),
    ) -> std::cmp::Ordering {
        compare_ranked(left, right, &self.descending)
    }
}

/// What a search of `type_name` with the parameters `names` reads from the definitions: it is the
/// same text as long as none of them changes.
pub fn definitions_stamp(catalog: &Catalog, type_name: &str, names: &[&str]) -> String {
    let mut stamp = format!("{:?}", catalog.reference_policy());
    let Ok(model) = catalog.get(type_name) else {
        return stamp;
    };
    for name in names {
        let (name, _) = split_modifier(name);
        for param in model.params.iter().filter(|param| param.name == name) {
            stamp.push_str(&format!(
                "|{}:{:?}:{:?}:{:?}",
                param.name, param.kind, param.status, param.extractor
            ));
        }
    }
    stamp
}

/// Drop what cannot be on the page: all but the `wanted` that sort first, once twice that many are
/// held. Pruning that late makes the work for a match a constant, since the part of `ranked` that
/// is kept is found without sorting it, and every match that is dropped was beaten by `wanted`.
fn trim_ranked(ranked: &mut Vec<Ranked>, wanted: usize, descending: &[bool]) {
    // Not worth a pass for a page of a few: sorting a few dozen costs nothing.
    let limit = wanted.saturating_mul(2).max(64);
    if ranked.len() < limit || wanted >= ranked.len() {
        return;
    }
    ranked.select_nth_unstable_by(wanted, |left, right| left.compare(right, descending));
    ranked.truncate(wanted);
}

struct SortHost;

impl refhir_fhirpath::Host for SortHost {}

fn project_resource(resource: &Value, controls: &Controls) -> Value {
    match controls.summary.as_deref() {
        Some("count") => json!({}),
        Some("text") => {
            let mut copy = json!({
                "resourceType": resource.get("resourceType"),
                "id": resource.get("id"),
                "meta": resource.get("meta"),
            });
            if let Some(text) = resource.get("text") {
                copy["text"] = text.clone();
            }
            copy
        }
        Some("data") => {
            let mut copy = resource.clone();
            if let Some(object) = copy.as_object_mut() {
                object.remove("text");
            }
            copy
        }
        Some("true") => {
            let mut copy = resource.clone();
            if let Some(object) = copy.as_object_mut() {
                object.remove("text");
                object.remove("extension");
                object.remove("modifierExtension");
            }
            copy
        }
        _ if !controls.elements.is_empty() => {
            let Some(object) = resource.as_object() else {
                return resource.clone();
            };
            let mut copy = serde_json::Map::new();
            for name in ["resourceType", "id", "meta"] {
                if let Some(value) = object.get(name) {
                    copy.insert(name.to_string(), value.clone());
                }
            }
            for name in &controls.elements {
                if let Some(value) = object.get(name) {
                    copy.insert(name.clone(), value.clone());
                }
            }
            Value::Object(copy)
        }
        _ => resource.clone(),
    }
}

/// Most resources the `:iterate` rules may add to one search. A round of an iterating rule can add
/// more than the round before, so a rule that follows every reference (`*`), or finds everything
/// that points at a resource, can reach much of a database. A search that would pass this is
/// refused, not answered with part of what it asked for.
const MAX_ITERATED: usize = 1000;

#[cfg(test)]
thread_local! {
    static ITERATED_CAP: std::cell::Cell<usize> =
        const { std::cell::Cell::new(MAX_ITERATED) };
}

/// Lowers the cap for the rest of the test (or until it is dropped), so a test reaches it without
/// creating a thousand resources.
#[cfg(test)]
pub(crate) struct LoweredCap;

#[cfg(test)]
impl LoweredCap {
    pub(crate) fn to(cap: usize) -> Self {
        ITERATED_CAP.with(|current| current.set(cap));
        Self
    }
}

#[cfg(test)]
impl Drop for LoweredCap {
    fn drop(&mut self) {
        ITERATED_CAP.with(|current| current.set(MAX_ITERATED));
    }
}

fn max_iterated() -> usize {
    #[cfg(test)]
    {
        ITERATED_CAP.with(|cap| cap.get())
    }
    #[cfg(not(test))]
    {
        MAX_ITERATED
    }
}

fn too_many_iterated() -> FhirError {
    FhirError::Invalid(format!(
        "the :iterate rules would reach more than {} resources: name the parameters to follow \
         instead of *, or search for fewer resources",
        max_iterated()
    ))
}

/// Most resources the plain `_include` and `_revinclude` rules may add to one page.
const MAX_INCLUDED: usize = 5000;

fn too_many_included() -> FhirError {
    FhirError::Invalid(format!(
        "_include and _revinclude would add more than {MAX_INCLUDED} resources: search for fewer \
         resources"
    ))
}

/// The resources the rules of one pass add. `room` is how many it may hold, and a pass that would
/// hold more is refused where it reads them, not after it has read them all.
struct Added {
    found: Vec<Value>,
    room: Option<usize>,
    /// The pass applies the `:iterate` rules, whose limit is their own.
    iterating: bool,
    /// Rows `prefetch_referencing` has read.
    referrers: usize,
    /// What refers to a resource through a reference index, for the resources and rules that were
    /// read ahead (`prefetch_referencing`), by index and `Type/id`. A rule finds its documents here
    /// before it asks storage.
    prefetched: BTreeMap<(String, String), Vec<Referrer>>,
    /// The documents `_include` rules will follow to, by type and id, read ahead
    /// (`prefetch_forward`): `None` for one that is not there.
    fetched: BTreeMap<(String, String), Fetched>,
    /// What each plain `_include` rule (by its place in the rules) follows to from each source
    /// (by `Type/id`), as `forward_targets` found it while reading ahead, so that following the rule
    /// does not work the references out again.
    targets: BTreeMap<(String, usize), Vec<(String, String)>>,
}

impl Added {
    fn new(room: Option<usize>, iterating: bool) -> Self {
        Self {
            found: Vec::new(),
            room,
            iterating,
            referrers: 0,
            prefetched: BTreeMap::new(),
            fetched: BTreeMap::new(),
            targets: BTreeMap::new(),
        }
    }

    /// Reads the documents the plain `_include` rules follow to from `sources`, a type at a time:
    /// one request to storage for everything the page points at, not one for each reference. The
    /// rules then run as they always did, in the same order, over what was read. A resource in
    /// `seen` is not read: it is a match already, or was added.
    fn prefetch_forward(
        &mut self,
        tx: &mut Transaction,
        catalog: &Catalog,
        controls: &Controls,
        sources: &[&Value],
        seen: &BTreeSet<String>,
    ) -> Result<(), FhirError> {
        let mut wanted: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for (at, spec) in controls.include.iter().enumerate() {
            if spec.iterate {
                continue;
            }
            for resource in sources {
                let Some((source_type, source_id)) = identity(resource) else {
                    continue;
                };
                let targets = forward_targets(tx, catalog, resource, spec);
                for (type_name, id) in &targets {
                    if !seen.contains(&format!("{type_name}/{id}")) {
                        wanted
                            .entry(type_name.clone())
                            .or_default()
                            .insert(id.clone());
                    }
                }
                self.targets
                    .insert((format!("{source_type}/{source_id}"), at), targets);
            }
        }
        for (type_name, ids) in wanted {
            let Ok(target) = catalog.get(&type_name) else {
                continue;
            };
            let ids: Vec<String> = ids.into_iter().collect();
            let intervals: Vec<Interval> = ids
                .iter()
                .map(|id| Interval::point(exact_key(id)))
                .collect();
            let lists = tx.index_ranges_text(&target.by_id(), &intervals)?;
            for (id, rows) in ids.into_iter().zip(lists) {
                let found = match rows.into_iter().next() {
                    Some(row) => Some((row.json()?, row.ts)),
                    None => None,
                };
                self.fetched.insert((type_name.clone(), id), found);
            }
        }
        Ok(())
    }

    /// Reads what refers to each of `sources` for every plain `_revinclude` rule, a rule and a type
    /// at a time: one request to storage for all of the page's resources, not one for each. The
    /// rules then run as they always did, in the same order, over what was read.
    fn prefetch_referencing(
        &mut self,
        tx: &mut Transaction,
        catalog: &Catalog,
        controls: &Controls,
        sources: &[&Value],
    ) -> Result<(), FhirError> {
        for spec in controls.revinclude.iter().filter(|spec| !spec.iterate) {
            let tokens: Vec<String> = sources
                .iter()
                .filter_map(|resource| {
                    let (type_name, id) = identity(resource)?;
                    if spec
                        .target
                        .as_deref()
                        .is_some_and(|target| target != type_name)
                    {
                        return None;
                    }
                    Some(format!("{type_name}/{id}"))
                })
                .collect();
            if tokens.is_empty() {
                continue;
            }
            for other in catalog.resource_models() {
                if spec
                    .source
                    .as_deref()
                    .is_some_and(|source| source != "*" && source != other.name)
                    || catalog.deny_response_read(&other.name).is_err()
                    || other.ready_param(&spec.param).is_none()
                {
                    continue;
                }
                let index = other.search_index(&spec.param);
                let intervals: Vec<Interval> =
                    tokens.iter().map(|token| token_interval(token)).collect();
                let lists = tx.index_ranges_text(&index, &intervals)?;
                self.referrers += lists.iter().map(Vec::len).sum::<usize>();
                if self.room.is_some_and(|room| self.referrers > room) {
                    return Err(self.too_many());
                }
                for (token, rows) in tokens.iter().zip(lists) {
                    let mut documents = Vec::with_capacity(rows.len());
                    for row in rows {
                        documents.push((
                            row.id.id_str().unwrap_or("").to_string(),
                            row.json()?,
                            row.ts,
                        ));
                    }
                    self.prefetched
                        .insert((index.as_str().to_string(), token.clone()), documents);
                }
            }
        }
        Ok(())
    }

    fn push(&mut self, resource: Value) -> Result<(), FhirError> {
        self.found.push(resource);
        match self.room {
            Some(room) if self.found.len() > room => Err(self.too_many()),
            _ => Ok(()),
        }
    }

    fn too_many(&self) -> FhirError {
        if self.iterating {
            too_many_iterated()
        } else {
            too_many_included()
        }
    }
}

/// What this server's search does that a client may not expect, and what it does not do: the
/// `documentation` of the CapabilityStatement's `rest`. R4 has no element that advertises
/// `:iterate`, or the limits of a comma or an escape, so a client reads it here.
pub(crate) fn capability_notes() -> String {
    format!(
        "Search: a comma between the values of one parameter is OR (`status=free,busy`), \
         and `\\,` is a literal comma; a value lists at most {MAX_ALTERNATIVES} alternatives. \
         `:not` and `:not-in` with several values leave out every one of them, and `:missing` \
         takes one value. A parameter given more than once is AND \
         (`date=ge2026-01-01&date=lt2026-02-01`) in a query string, a Bundle entry and \
         Subscription criteria, each occurrence judged on its own so one resource can satisfy \
         both through different elements of a repeating one; a live query gives the occurrences \
         as an array of strings, and a GraphQL argument has one value per name. A search GET \
         that names no `_count` returns one page with a `next` link, of a size the server sets. \
         `_include` and `_revinclude` take `Type:param` or `Type:param:TargetType`, once per \
         occurrence or comma-separated; `_include:iterate` and `_revinclude:iterate` apply a rule \
         to the matches and to every resource the rules have added, until none is added, and a \
         search that would add more than {MAX_ITERATED} resources that way is refused with a 400. \
         A value that cannot be read as its parameter's type (a date that is not one) is a 400, and \
         `Prefer: handling=lenient` on a search GET leaves that parameter out instead and says so \
         in the Bundle. \
         Not supported: `_revinclude=*` and `_revinclude=Type:*` (a 400), and the escapes `\\$` \
         and `\\|` in a search value (they are not interpreted)."
    )
}

/// The resources `_include` and `_revinclude` add to a page, as bundle entries.
///
/// The plain rules are applied to the matches. The `:iterate` rules are applied to the matches and
/// to everything the plain rules added, then to what those added, until a round adds nothing. A
/// resource is added once, and never when it is a match already, so references that lead back to
/// where they started end the search.
fn include_entries(
    tx: &mut Transaction,
    catalog: &Catalog,
    model: &ResourceModel,
    page: &[(String, Value)],
    controls: &Controls,
) -> Result<Vec<Value>, FhirError> {
    let mut seen: BTreeSet<String> = page
        .iter()
        .map(|(id, _)| format!("{}/{}", model.name, id))
        .collect();
    let matches: Vec<&Value> = page.iter().map(|(_, resource)| resource).collect();
    let mut plain = Added::new(Some(MAX_INCLUDED), false);
    plain.prefetch_forward(tx, catalog, controls, &matches, &seen)?;
    plain.prefetch_referencing(tx, catalog, controls, &matches)?;
    apply_rules(
        tx, catalog, controls, &mut seen, &matches, false, &mut plain,
    )?;
    let mut added = plain.found;
    if controls
        .include
        .iter()
        .chain(&controls.revinclude)
        .any(|spec| spec.iterate)
    {
        let mut fresh = Added::new(Some(max_iterated()), true);
        let sources: Vec<&Value> = matches.iter().copied().chain(added.iter()).collect();
        apply_rules(tx, catalog, controls, &mut seen, &sources, true, &mut fresh)?;
        let mut iterated = 0;
        while !fresh.found.is_empty() {
            iterated += fresh.found.len();
            let from = added.len();
            added.append(&mut fresh.found);
            fresh.room = Some(max_iterated() - iterated);
            let sources: Vec<&Value> = added[from..].iter().collect();
            apply_rules(tx, catalog, controls, &mut seen, &sources, true, &mut fresh)?;
        }
    }
    Ok(added
        .into_iter()
        .map(|resource| json!({"resource": resource, "search": {"mode": "include"}}))
        .collect())
}

/// Applies the plain rules (`iterating` false) or the `:iterate` rules to each of `sources`, and
/// puts the resources they add into `into`: what the `_include` rules add first, then what the
/// `_revinclude` rules add.
fn apply_rules(
    tx: &mut Transaction,
    catalog: &Catalog,
    controls: &Controls,
    seen: &mut BTreeSet<String>,
    sources: &[&Value],
    iterating: bool,
    into: &mut Added,
) -> Result<(), FhirError> {
    for resource in sources {
        for (at, spec) in controls.include.iter().enumerate() {
            if spec.iterate == iterating {
                push_forward(tx, catalog, controls, resource, (at, spec), into, seen)?;
            }
        }
    }
    for resource in sources {
        for spec in controls
            .revinclude
            .iter()
            .filter(|spec| spec.iterate == iterating)
        {
            push_reverse(tx, catalog, controls, resource, spec, into, seen)?;
        }
    }
    Ok(())
}

/// Whether a resource a rule would add is outside the compartment the server limited the caller
/// to. The limit holds for the types that belong to that compartment; a type that does not belong
/// to it (a Practitioner, for a patient's compartment) has never been kept out of an include.
fn outside_limit(
    tx: &mut Transaction,
    catalog: &Catalog,
    controls: &Controls,
    model: &ResourceModel,
    resource: &Value,
) -> bool {
    let Some(Within { type_name, id }) = &controls.limit else {
        return false;
    };
    if !belongs_to(catalog, model, type_name) {
        return false;
    }
    let host = TxHost::new(tx, catalog);
    !in_compartment(catalog, model, resource, type_name, id, &host)
}

/// `Type/id` of a resource, as the references that point at it are written.
fn identity(resource: &Value) -> Option<(&str, &str)> {
    Some((
        resource.get("resourceType")?.as_str()?,
        resource.get("id")?.as_str()?,
    ))
}

/// The `Type` and id of every resource `spec` follows out of `resource` (`_include`), in the order
/// it finds them: the references of the parameter, of a type the rule allows and the server lets be
/// read. A reference that was followed already is still here: `seen` is `push_forward`'s to keep.
fn forward_targets(
    tx: &mut Transaction,
    catalog: &Catalog,
    resource: &Value,
    spec: &IncludeSpec,
) -> Vec<(String, String)> {
    let Some((source_type, _)) = identity(resource) else {
        return Vec::new();
    };
    if spec
        .source
        .as_deref()
        .is_some_and(|source| source != "*" && source != source_type)
    {
        return Vec::new();
    }
    let Ok(source) = catalog.get(source_type) else {
        return Vec::new();
    };
    let params: Vec<&crate::catalog::SearchParam> = if spec.param == "*" {
        source
            .params
            .iter()
            .filter(|param| {
                param.status == refhir_persistence::ParamStatus::Ready
                    && param.kind == crate::extract::SearchKind::Reference
            })
            .collect()
    } else {
        source.ready_param(&spec.param).into_iter().collect()
    };
    let mut references = Vec::new();
    {
        let host = TxHost::new(tx, catalog);
        for param in &params {
            references.extend(
                param
                    .extractor
                    .indexed(resource, catalog.path_model(), &host),
            );
        }
    }
    let mut targets = Vec::new();
    for reference in references {
        let Some((type_name, id)) = reference.rsplit_once('/') else {
            continue;
        };
        let type_name = type_name.rsplit('/').next().unwrap_or(type_name);
        if spec
            .target
            .as_deref()
            .is_some_and(|target| target != type_name)
        {
            continue;
        }
        if catalog.deny_response_read(type_name).is_err() {
            continue;
        }
        targets.push((type_name.to_string(), id.to_string()));
    }
    targets
}

/// Follows the reference parameter of `spec` out of `resource` (`_include`), adding what it points
/// at.
fn push_forward(
    tx: &mut Transaction,
    catalog: &Catalog,
    controls: &Controls,
    resource: &Value,
    (at, spec): (usize, &IncludeSpec),
    into: &mut Added,
    seen: &mut BTreeSet<String>,
) -> Result<(), FhirError> {
    // Worked out already while the page was read ahead, or worked out now.
    let found = identity(resource).and_then(|(source_type, source_id)| {
        into.targets
            .remove(&(format!("{source_type}/{source_id}"), at))
    });
    let targets = match found {
        Some(targets) => targets,
        None => forward_targets(tx, catalog, resource, spec),
    };
    for (type_name, id) in targets {
        if !seen.insert(format!("{type_name}/{id}")) {
            continue;
        }
        let Ok(target) = catalog.get(&type_name) else {
            continue;
        };
        // Read ahead with the rest of the page (`prefetch_forward`), or read now.
        let stored = match into.fetched.remove(&(type_name.clone(), id.clone())) {
            Some(found) => found,
            None => tx
                .get(&target.tablet(), &id, &target.by_id())?
                .map(|stored| (stored.json, stored.ts)),
        };
        if let Some((json, ts)) = stored {
            let included = decorate(json, &id, ts);
            if !outside_limit(tx, catalog, controls, target, &included) {
                into.push(included)?;
            }
        }
    }
    Ok(())
}

/// A document read by id, with its revision timestamp, or nothing for an id that is not there.
type Fetched = Option<(Value, Option<Timestamp>)>;

/// A document found through a reference index: its id, its JSON and its revision timestamp.
type Referrer = (String, Value, Option<Timestamp>);

/// The documents that have a key for `token` in `index`, as their id, JSON and revision timestamp.
/// With a `room`, the range is read no further than one row past it, and `None` says it holds
/// more, so a resource that millions point at costs a few reads, not all of them.
fn referencing(
    tx: &mut Transaction,
    index: &IndexId,
    token: &str,
    room: Option<usize>,
) -> Result<Option<Vec<Referrer>>, FhirError> {
    let interval = token_interval(token);
    let Some(room) = room else {
        return Ok(Some(
            tx.index_range(index, interval)?
                .into_iter()
                .map(|row| (row.id.id_str().unwrap_or("").to_string(), row.json, row.ts))
                .collect(),
        ));
    };
    let (rows, _) = tx.index_range_first(index, interval, room.saturating_add(1))?;
    if rows.len() > room {
        return Ok(None);
    }
    let documents = tx.entries_json(&rows)?;
    Ok(Some(
        rows.iter()
            .zip(documents)
            .map(|(row, (json, ts))| (row.id.id_str().unwrap_or("").to_string(), json, ts))
            .collect(),
    ))
}

/// Finds what points at `resource` through the reference parameter of `spec` (`_revinclude`), and
/// adds it. A target type in the rule (`Provenance:target:Observation`) restricts it to references
/// to resources of that type.
fn push_reverse(
    tx: &mut Transaction,
    catalog: &Catalog,
    controls: &Controls,
    resource: &Value,
    spec: &IncludeSpec,
    into: &mut Added,
    seen: &mut BTreeSet<String>,
) -> Result<(), FhirError> {
    let Some((type_name, id)) = identity(resource) else {
        return Ok(());
    };
    if spec
        .target
        .as_deref()
        .is_some_and(|target| target != type_name)
    {
        return Ok(());
    }
    let token = format!("{type_name}/{id}");
    for other in catalog.resource_models() {
        if spec
            .source
            .as_deref()
            .is_some_and(|source| source != "*" && source != other.name)
        {
            continue;
        }
        if catalog.deny_response_read(&other.name).is_err() {
            continue;
        }
        let Some(param) = other.ready_param(&spec.param) else {
            continue;
        };
        let index = other.search_index(&spec.param);
        let documents = match into
            .prefetched
            .remove(&(index.as_str().to_string(), token.clone()))
        {
            Some(found) => found,
            None => match referencing(tx, &index, &token, into.room)? {
                Some(found) => found,
                None => return Err(into.too_many()),
            },
        };
        for (other_id, json, ts) in documents {
            if !param
                .extractor
                .indexed(&json, catalog.path_model(), &TxHost::new(tx, catalog))
                .iter()
                .any(|reference| reference == &token)
            {
                continue;
            }
            if !seen.insert(format!("{}/{}", other.name, other_id)) {
                continue;
            }
            let included = decorate(json, &other_id, ts);
            if !outside_limit(tx, catalog, controls, other, &included) {
                into.push(included)?;
            }
        }
    }
    Ok(())
}

/// Where the page starts, and the snapshot a `_cursor` reads.
fn page_offset(params: &BTreeMap<String, String>) -> Result<(usize, Option<Timestamp>), FhirError> {
    if let Some(token) = params.get("_cursor") {
        let Some((offset, at, canonical)) = decode_cursor(token) else {
            return Err(FhirError::Invalid("invalid _cursor".into()));
        };
        if canonical != cursor_canonical(params) {
            return Err(FhirError::Invalid(
                "cursor does not match this search".into(),
            ));
        }
        return Ok((checked_offset(offset)?, at));
    }
    let offset = params
        .get("_offset")
        .map(|text| parse_usize(text, "_offset"))
        .transpose()?
        .unwrap_or(0);
    Ok((checked_offset(offset)?, None))
}

fn checked_offset(offset: usize) -> Result<usize, FhirError> {
    if offset > MAX_OFFSET {
        return Err(FhirError::Invalid(format!(
            "a page cannot start past match {MAX_OFFSET}: narrow the search"
        )));
    }
    Ok(offset)
}

fn cursor_canonical(params: &BTreeMap<String, String>) -> String {
    let mut canonical = String::new();
    for (key, value) in params {
        if key == "_cursor" || key == "_offset" || is_compartment_param(key) {
            continue;
        }
        canonical.push_str(key);
        canonical.push('=');
        canonical.push_str(value);
        canonical.push('\n');
    }
    canonical
}

/// `offset@snapshot`, then the search. A cursor made before the snapshot was added has no `@`, and
/// reads the latest snapshot.
fn encode_cursor(offset: usize, at: Timestamp, params: &BTreeMap<String, String>) -> String {
    let canonical = cursor_canonical(params);
    base64url(format!("{offset}@{}\n{canonical}", at.as_u64()).as_bytes())
}

fn decode_cursor(token: &str) -> Option<(usize, Option<Timestamp>, String)> {
    let bytes = base64url_decode(token)?;
    let text = String::from_utf8(bytes).ok()?;
    let (position, canonical) = text.split_once('\n')?;
    let (offset, at) = match position.split_once('@') {
        Some((offset, at)) => (offset, Some(Timestamp::from_u64(at.parse().ok()?).ok()?)),
        None => (position, None),
    };
    Some((offset.parse().ok()?, at, canonical.to_string()))
}

fn base64url(bytes: &[u8]) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHABET[((triple >> 18) & 63) as usize] as char);
        out.push(ALPHABET[((triple >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[((triple >> 6) & 63) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[(triple & 63) as usize] as char);
        }
    }
    out
}

fn base64url_decode(text: &str) -> Option<Vec<u8>> {
    fn value(byte: u8) -> Option<u8> {
        match byte {
            b'A'..=b'Z' => Some(byte - b'A'),
            b'a'..=b'z' => Some(byte - b'a' + 26),
            b'0'..=b'9' => Some(byte - b'0' + 52),
            b'-' => Some(62),
            b'_' => Some(63),
            _ => None,
        }
    }
    let bytes = text.as_bytes();
    if bytes.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::new();
    for chunk in bytes.chunks(4) {
        let n0 = value(*chunk.first()?)?;
        let n1 = value(*chunk.get(1)?)?;
        let n2 = chunk.get(2).copied().and_then(value);
        let n3 = chunk.get(3).copied().and_then(value);
        out.push((n0 << 2) | (n1 >> 4));
        if let Some(n2) = n2 {
            out.push((n1 << 4) | (n2 >> 2));
            if let Some(n3) = n3 {
                out.push((n2 << 6) | n3);
            }
        }
    }
    Some(out)
}

fn links(
    model: &ResourceModel,
    params: &BTreeMap<String, String>,
    controls: &Controls,
    page_len: usize,
    total: usize,
    at: Timestamp,
) -> Value {
    let mut self_params = params.clone();
    self_params.remove("_offset");
    self_params.remove("_cursor");
    let self_url = query_url(&model.name, &self_params, controls.offset, at);
    let mut links = vec![json!({"relation": "self", "url": self_url})];
    if let Some(count) = controls.count {
        let filled = count > 0 && page_len == count;
        let more = controls.offset.saturating_add(page_len) < total;
        if filled && more {
            links.push(json!({
                "relation": "next",
                "url": query_url(&model.name, params, controls.offset + count, at)
            }));
        }
    }
    json!(links)
}

fn query_url(
    type_name: &str,
    params: &BTreeMap<String, String>,
    offset: usize,
    at: Timestamp,
) -> String {
    let mut parts = Vec::new();
    for (key, value) in params {
        if key == "_offset" || key == "_cursor" || is_compartment_param(key) {
            continue;
        }
        // A parameter given more than once is written as it was sent.
        for occurrence in value.split(AND) {
            parts.push(format!("{key}={occurrence}"));
        }
    }
    if offset > 0 {
        parts.push(format!("_cursor={}", encode_cursor(offset, at, params)));
    }
    if parts.is_empty() {
        type_name.to_string()
    } else {
        format!("{type_name}?{}", parts.join("&"))
    }
}

#[derive(Debug)]
pub(crate) enum Filter {
    /// Filters joined by `and` and `or`, with no precedence between the two: R4 reads them left to
    /// right, so each one joins the answer of all that come before it. They are a list and not a
    /// tree of pairs, so that only parentheses add depth, which `MAX_FILTER_DEPTH` limits.
    Joined(Box<Filter>, Vec<(Join, Filter)>),
    Not(Box<Filter>),
    Cmp {
        name: String,
        op: String,
        value: String,
    },
}

/// Longest `_filter` expression, in bytes.
const MAX_FILTER_LEN: usize = 4096;

/// Deepest nesting of parentheses in a `_filter` expression.
const MAX_FILTER_DEPTH: usize = 32;

#[derive(Debug, Clone, Copy)]
pub(crate) enum Join {
    And,
    Or,
}

pub(crate) fn parse_filter(input: &str) -> Result<Filter, String> {
    if input.len() > MAX_FILTER_LEN {
        return Err(format!("_filter is longer than {MAX_FILTER_LEN} bytes"));
    }
    let tokens = filter_tokens(input)?;
    let mut parser = FilterParser {
        tokens,
        pos: 0,
        depth: 0,
    };
    let filter = parser.parse_joined()?;
    if parser.pos != parser.tokens.len() {
        return Err("invalid _filter".into());
    }
    Ok(filter)
}

struct FilterParser {
    tokens: Vec<String>,
    pos: usize,
    depth: usize,
}

impl FilterParser {
    fn parse_joined(&mut self) -> Result<Filter, String> {
        let first = self.parse_primary()?;
        let mut rest = Vec::new();
        loop {
            let join = if self.eat("and") {
                Join::And
            } else if self.eat("or") {
                Join::Or
            } else {
                break;
            };
            rest.push((join, self.parse_primary()?));
        }
        if rest.is_empty() {
            Ok(first)
        } else {
            Ok(Filter::Joined(Box::new(first), rest))
        }
    }

    fn parse_primary(&mut self) -> Result<Filter, String> {
        // R4 writes it `not(filter)`. Without the parenthesis, `not` is the name of a parameter.
        if self.tokens.get(self.pos + 1).map(String::as_str) == Some("(") && self.eat("not") {
            return Ok(Filter::Not(Box::new(self.parse_primary()?)));
        }
        if self.eat("(") {
            self.depth += 1;
            if self.depth > MAX_FILTER_DEPTH {
                return Err(format!(
                    "_filter nests parentheses deeper than {MAX_FILTER_DEPTH}"
                ));
            }
            let inner = self.parse_joined()?;
            if !self.eat(")") {
                return Err("invalid _filter".into());
            }
            self.depth -= 1;
            return Ok(inner);
        }
        let name = self.next().ok_or_else(|| "invalid _filter".to_string())?;
        let op = self.next().ok_or_else(|| "invalid _filter".to_string())?;
        if !is_filter_op(&op) {
            return Err("invalid _filter".into());
        }
        let value = self.next().ok_or_else(|| "invalid _filter".to_string())?;
        Ok(Filter::Cmp { name, op, value })
    }

    fn eat(&mut self, word: &str) -> bool {
        if self.tokens.get(self.pos).map(String::as_str) == Some(word) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn next(&mut self) -> Option<String> {
        let token = self.tokens.get(self.pos).cloned();
        if token.is_some() {
            self.pos += 1;
        }
        token
    }
}

/// Every comparison in a `_filter` expression, as (parameter, operator, value).
pub(crate) fn filter_comparisons<'a>(
    filter: &'a Filter,
    found: &mut Vec<(&'a str, &'a str, &'a str)>,
) {
    match filter {
        Filter::Joined(first, rest) => {
            filter_comparisons(first, found);
            for (_, part) in rest {
                filter_comparisons(part, found);
            }
        }
        Filter::Not(part) => filter_comparisons(part, found),
        Filter::Cmp { name, op, value } => found.push((name, op, value)),
    }
}

fn is_filter_op(op: &str) -> bool {
    matches!(
        op,
        "eq" | "ne" | "gt" | "lt" | "ge" | "le" | "sa" | "eb" | "ap" | "co" | "sw" | "ew" | "pr"
    )
}

fn filter_tokens(input: &str) -> Result<Vec<String>, String> {
    let mut tokens = Vec::new();
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch.is_whitespace() {
            continue;
        }
        if ch == '(' || ch == ')' {
            tokens.push(ch.to_string());
            continue;
        }
        if ch == '"' {
            let mut text = String::new();
            let mut closed = false;
            for item in chars.by_ref() {
                if item == '"' {
                    closed = true;
                    break;
                }
                text.push(item);
            }
            if !closed {
                return Err("invalid _filter".into());
            }
            tokens.push(text);
            continue;
        }
        let mut text = String::from(ch);
        while let Some(item) = chars.peek() {
            if item.is_whitespace() || *item == '(' || *item == ')' {
                break;
            }
            text.push(chars.next().expect("peeked"));
        }
        tokens.push(text);
    }
    Ok(tokens)
}

fn eval_filter_expr(
    filter: &Filter,
    catalog: &Catalog,
    model: &ResourceModel,
    resource: &Value,
    host: &TxHost<'_>,
) -> bool {
    match filter {
        Filter::Joined(first, rest) => {
            let matches = |part| eval_filter_expr(part, catalog, model, resource, host);
            rest.iter()
                .fold(matches(first), |so_far, (join, part)| match join {
                    Join::And => so_far && matches(part),
                    Join::Or => so_far || matches(part),
                })
        }
        Filter::Not(part) => !eval_filter_expr(part, catalog, model, resource, host),
        Filter::Cmp { name, op, value } => model
            .ready_param(name)
            .map(|param| {
                param
                    .extractor
                    .matches_op(resource, op, value, catalog.path_model(), host)
            })
            .unwrap_or(false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Keeping only the first `wanted` matches while they arrive, in the batches `trim_ranked`
    /// chooses, leaves the same page as sorting them all and cutting it. Keys repeat on purpose,
    /// so the order of the ones that tie (their ids) is what is checked.
    #[test]
    fn trimming_the_ranked_matches_keeps_what_sorting_them_all_keeps() {
        // A small generator: the tests of this crate have no random source of their own.
        let mut state = 0x2545_f491_4f6c_dd1d_u64;
        let mut next = move |bound: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % bound
        };
        let terms: [&[bool]; 3] = [&[], &[false], &[true, false]];
        for sort in terms {
            for (count, offset) in [(0usize, 0usize), (1, 0), (3, 0), (3, 40), (10, 5), (200, 0)] {
                let wanted = count + offset;
                let make = |n: usize, next: &mut dyn FnMut(u64) -> u64| Ranked {
                    keys: sort
                        .iter()
                        .map(|_| format!("k{}", next(7)).into_bytes())
                        .collect(),
                    id: format!("id{n:05}"),
                    json: Some(json!({"n": n})),
                    ts: None,
                };
                let all: Vec<Ranked> = (0..1500).map(|n| make(n, &mut next)).collect();
                let mut want: Vec<&Ranked> = all.iter().collect();
                want.sort_by(|left, right| left.compare(right, sort));
                let want: Vec<&str> = want
                    .iter()
                    .skip(offset)
                    .take(count)
                    .map(|item| item.id.as_str())
                    .collect();
                let mut held = Vec::new();
                let mut most = 0;
                for item in &all {
                    held.push(Ranked {
                        keys: item.keys.clone(),
                        id: item.id.clone(),
                        json: item.json.clone(),
                        ts: None,
                    });
                    most = most.max(held.len());
                    if wanted > 0 {
                        trim_ranked(&mut held, wanted, sort);
                    } else {
                        held.clear();
                    }
                }
                held.sort_by(|left, right| left.compare(right, sort));
                let got: Vec<&str> = held
                    .iter()
                    .skip(offset)
                    .take(count)
                    .map(|item| item.id.as_str())
                    .collect();
                assert_eq!(got, want, "{} terms, {count} from {offset}", sort.len());
                assert!(
                    most <= (2 * wanted).max(64),
                    "held {most} for a page of {wanted}"
                );
            }
        }
    }

    /// With no page size every match is kept, as the page is all of them.
    #[test]
    fn a_page_of_everything_trims_nothing() {
        let sort = [false];
        let mut held: Vec<Ranked> = (0..300)
            .map(|n| Ranked {
                keys: vec![format!("k{}", n % 3).into_bytes()],
                id: format!("id{n:03}"),
                json: None,
                ts: None,
            })
            .collect();
        trim_ranked(&mut held, usize::MAX, &sort);
        assert_eq!(held.len(), 300);
    }

    fn or(text: &str) -> Vec<String> {
        or_values(text).unwrap()
    }

    #[test]
    fn a_value_with_no_comma_is_its_own_alternative() {
        assert_eq!(or("free"), ["free"]);
        assert_eq!(or(""), [""]);
        assert_eq!(or(r"a\|b"), [r"a\|b"]);
        assert_eq!(or("a|b"), ["a|b"]);
        assert_eq!(or(r"trailing\"), [r"trailing\"]);
    }

    #[test]
    fn a_comma_separates_alternatives() {
        assert_eq!(or("free,busy"), ["free", "busy"]);
        assert_eq!(or("a,b,c"), ["a", "b", "c"]);
        // Values are not trimmed, repeats are dropped and so are empty alternatives.
        assert_eq!(or("a, b"), ["a", " b"]);
        assert_eq!(or("a,a,b,a"), ["a", "b"]);
        assert_eq!(or("a,,b,"), ["a", "b"]);
        assert_eq!(or(",a"), ["a"]);
        // Nothing left is still one (empty) value, as an empty value always was.
        assert_eq!(or(","), [""]);
        assert_eq!(or(",,"), [""]);
    }

    #[test]
    fn an_escaped_comma_is_a_comma_in_the_value() {
        assert_eq!(or(r"a\,b"), ["a,b"]);
        assert_eq!(or(r"a\,b,c"), ["a,b", "c"]);
        assert_eq!(or(r"a\,\,b"), ["a,,b"]);
        assert_eq!(or(r"\,"), [","]);
    }

    #[test]
    fn a_backslash_pair_never_hides_the_comma_after_it() {
        assert_eq!(or(r"a\\,b"), [r"a\\", "b"]);
        assert_eq!(or(r"a\\\,b"), [r"a\\,b"]);
        // Escapes for other characters are left for whoever splits on them.
        assert_eq!(or(r"a\$b,c\|d"), [r"a\$b", r"c\|d"]);
        assert_eq!(or(r"a,\"), ["a", r"\"]);
    }

    #[test]
    fn a_list_of_alternatives_has_a_limit_and_repeats_do_not_count_toward_it() {
        let many: Vec<String> = (0..=MAX_ALTERNATIVES).map(|n| format!("v{n}")).collect();
        assert!(or_values(&many.join(",")).is_err());
        let at_the_limit = or_values(&many[..MAX_ALTERNATIVES].join(",")).unwrap();
        assert_eq!(at_the_limit.len(), MAX_ALTERNATIVES);
        let repeated = vec!["a"; MAX_ALTERNATIVES * 3].join(",");
        assert_eq!(or(&repeated), ["a"]);
    }

    #[test]
    fn add_param_joins_a_second_occurrence_as_join_repeated_does() {
        let mut params = BTreeMap::new();
        for (name, value) in [
            ("date", "ge1"),
            ("date", "lt2"),
            ("_include", "a"),
            ("_include", "b"),
            ("status", "free"),
        ] {
            add_param(&mut params, name.to_string(), value.to_string());
        }
        assert_eq!(params["date"], "ge1\u{1f}lt2");
        assert_eq!(params["_include"], "a,b");
        assert_eq!(params["status"], "free");
    }

    #[test]
    fn repeated_occurrences_are_joined_as_and_but_lists_stay_lists() {
        assert_eq!(join_repeated("date", "ge1", "lt2"), "ge1\u{1f}lt2");
        assert_eq!(join_repeated("status", "a,b", "c"), "a,b\u{1f}c");
        for list in [
            "_include",
            "_include:iterate",
            "_revinclude",
            "_revinclude:iterate",
            "_sort",
            "_elements",
        ] {
            assert_eq!(join_repeated(list, "a", "b"), "a,b", "{list}");
        }
        // The pieces come back apart as clauses: one per occurrence, each its own OR list.
        let joined = join_repeated("status", "a,b", "c");
        let pieces: Vec<&str> = joined.split(AND).collect();
        assert_eq!(pieces, ["a,b", "c"]);
    }

    #[test]
    fn include_rules_know_whether_they_iterate() {
        let spec = |text: &str, iterate: bool| parse_include(text, iterate).expect(text);
        let plain = spec("Slot:schedule", false);
        assert!(!plain.iterate);
        assert_eq!(plain.source.as_deref(), Some("Slot"));
        assert_eq!(plain.param, "schedule");
        assert_eq!(plain.target, None);
        assert!(spec("Slot:schedule", true).iterate);
        let marked = spec("Slot:schedule:iterate", false);
        assert!(marked.iterate);
        assert_eq!(marked.target, None);
        let targeted = spec("Schedule:actor:Location", true);
        assert_eq!(targeted.target.as_deref(), Some("Location"));
        assert!(spec("*", true).iterate);
    }

    #[test]
    fn the_iterate_forms_are_rules_of_their_own() {
        let params: BTreeMap<String, String> = [
            ("_include", "Slot:schedule"),
            ("_include:iterate", "Schedule:actor,Schedule:actor:Location"),
            ("_revinclude:iterate", "Slot:schedule"),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect();
        let include = include_specs(&params, "_include").unwrap();
        let iterating: Vec<bool> = include.iter().map(|spec| spec.iterate).collect();
        assert_eq!(iterating, [false, true, true]);
        let revinclude = include_specs(&params, "_revinclude").unwrap();
        assert_eq!(revinclude.len(), 1);
        assert!(revinclude[0].iterate);
        // Neither is a search parameter.
        assert!(is_control("_include:iterate") && is_control("_revinclude:iterate"));
    }
}
