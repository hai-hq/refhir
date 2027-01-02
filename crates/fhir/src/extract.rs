//! Compile a SearchParameter into index keys and a match function.
//!
//! Token, string, reference, date, uri, number, quantity, and composite
//! parameters from the R4 set all compile. `memberOf()` stays out of the
//! index expression. Number and quantity prefixes narrow to a sortable range.
//! The matcher still applies implicit precision.

use std::borrow::Cow;
use std::collections::BTreeMap;

use refhir_fhirpath::{days_in_month, Expr, Host, Model};
use refhir_types::{
    identifier_interval, identifier_key, number_key, number_range, pair_key, pair_range,
    quantity_key, quantity_range, string_at_most, string_exact, string_interval, string_key,
    string_span, token_key, valid_id, wide_end_pair_key, wide_end_pair_range, wide_pair_key,
    wide_pair_range, IndexId, Interval,
};
use serde_json::Value;

use crate::spatial::{self, Near, UCUM};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchKind {
    Token,
    String,
    Reference,
    Date,
    Uri,
    Number,
    Quantity,
    Composite,
    Special,
}

impl SearchKind {
    pub fn fhir_type(self) -> &'static str {
        match self {
            SearchKind::Token => "token",
            SearchKind::String => "string",
            SearchKind::Reference => "reference",
            SearchKind::Date => "date",
            SearchKind::Uri => "uri",
            SearchKind::Number => "number",
            SearchKind::Quantity => "quantity",
            SearchKind::Composite => "composite",
            SearchKind::Special => "special",
        }
    }
}

/// How a search can order its matches by a parameter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sorting {
    /// By the first value the parameter reads from the resource, as text.
    Text,
    /// By distance from the point of the search's own `near`.
    Distance,
    /// Not at all: the parameter's values are not ordered as text (numbers, quantities, an age) or
    /// are not values of the resource (full text, a filter).
    No,
}

/// The version of what `Extractor::keys` makes of a resource. Bump it when the keys change: a search
/// index on disk that an older release wrote is then built again. (The database's own index rows
/// are written again by a schema migration.)
/// 1: 0.2.1 and before. 2: a token by its system alone, a phone number by its digits, and a reference
/// by its identifier.
pub(crate) const KEYS: u32 = 2;

/// A bare id stands for at most this many resource types. A reference parameter that can point at
/// more (`Task?subject` points at any resource) would read an index range for each of them, and an
/// id alone says little about which was meant, so it has to be given as `Type/id`.
const MAX_BARE_ID_TARGETS: usize = 16;

/// What a query value for a reference parameter says about the resource it names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReferenceId {
    /// A reference as it is stored (`Patient/123`, a URL), or a parameter that is not a reference:
    /// compared as written.
    AsWritten,
    /// A bare id (`123`): the references it stands for, `Type/123` for each type the parameter can
    /// point at.
    Typed(Vec<String>),
    /// A bare id the parameter cannot place: it declares no target types, or more than
    /// `MAX_BARE_ID_TARGETS`. Carries how many it declares.
    Open(usize),
}

/// How a query value can narrow the index. `Scan` leaves that to `matches`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Probe<'a> {
    Token(&'a str),
    /// Any of these tokens. Each one is a range of its own.
    Tokens(Vec<String>),
    Prefix(&'a str),
    /// Any of these ranges of date keys. They hold every date the query can match and some it
    /// cannot, so matching still decides.
    Dates(Vec<Interval>),
    /// Inclusive start, exclusive end, over number or quantity keys.
    Range(Interval),
    /// Any of these quantity ranges: a code with no system, under the UCUM keys and its own.
    Ranges(Vec<Interval>),
    /// Ranges of the pair keys of a composite (`pair_keys`): one token, and the values of the
    /// second component that can match.
    Pairs(Vec<Interval>),
    /// The ranges of a position index that hold every place within a distance: more than the
    /// places within it, never fewer. `narrow` says the circle is small.
    Cells {
        ranges: Vec<Interval>,
        narrow: bool,
    },
    Scan,
}

#[derive(Clone, Debug)]
enum Source {
    Path(Expr),
    Composite { focus: Expr, parts: Vec<Part> },
    Narrative,
    Content,
    Age,
    MultipleBirth,
    Near,
    Filter,
    Query,
}

#[derive(Clone, Debug)]
struct Part {
    kind: SearchKind,
    expr: Expr,
}

#[derive(Clone, Debug)]
pub struct Extractor {
    kind: SearchKind,
    source: Source,
    /// The resource types a reference parameter can point at, as its `SearchParameter` lists them.
    targets: Vec<String>,
    /// `reads_world`, decided on the expression as written, before `specialize` drops operands.
    world: bool,
    /// Whether this token parameter reads phone numbers, which are compared by their digits too
    /// (`phone_query`).
    phones: bool,
}

impl Extractor {
    pub fn kind(&self) -> SearchKind {
        self.kind
    }

    /// Whether this is the `near` parameter, which finds places by their distance from a point.
    pub fn is_near(&self) -> bool {
        matches!(self.source, Source::Near)
    }

    /// What text rows this parameter writes, if any (see `crate::text`).
    pub(crate) fn text_source(&self) -> Option<crate::text::TextSource> {
        match &self.source {
            Source::Narrative => Some(crate::text::TextSource::Narrative),
            Source::Content => Some(crate::text::TextSource::Content),
            Source::Path(_) if self.kind == SearchKind::String => {
                Some(crate::text::TextSource::Trigrams)
            }
            _ => None,
        }
    }

    /// The resource types a reference parameter can point at, as its `SearchParameter` lists them.
    pub(crate) fn targets(&self) -> &[String] {
        &self.targets
    }

    /// The elements of a `base` resource this parameter reads, as paths below it (`name`,
    /// `telecom`, `value`), each with the type a cast narrows it to (`(Observation.value as
    /// Quantity)` reads `value` as a `Quantity`). `None` when that cannot be told from the
    /// expression: a parameter that reads every string (`_content`), one that runs a search of its
    /// own (`_query`, `_filter`), or one with no branch that starts at `base`.
    ///
    /// A de-identified search uses it to refuse a parameter that would find resources by what
    /// the de-identified view hides: `Patient?name=Smith` tells whether a Smith is there, whatever
    /// the answer shows of the name.
    pub(crate) fn read_paths(&self, base: &str) -> Option<Vec<(String, Option<String>)>> {
        let mut paths = Vec::new();
        match &self.source {
            Source::Path(expr) => rooted_paths(expr, base, &mut paths),
            Source::Composite { focus, parts } => {
                let mut focus_paths = Vec::new();
                rooted_paths(focus, base, &mut focus_paths);
                for (focus_path, _) in &focus_paths {
                    for part in parts {
                        let mut relative = Vec::new();
                        relative_paths(&part.expr, &mut relative);
                        if relative.is_empty() {
                            // A part that reads the focus itself, or what it cannot follow.
                            paths.push((focus_path.clone(), None));
                        }
                        for (path, cast) in relative {
                            if path.is_empty() {
                                paths.push((focus_path.clone(), cast));
                            } else {
                                paths.push((format!("{focus_path}.{path}"), cast));
                            }
                        }
                    }
                }
            }
            Source::Narrative => paths.push(("text".to_string(), None)),
            Source::Age => paths.push(("birthDate".to_string(), None)),
            Source::MultipleBirth => paths.push(("multipleBirth".to_string(), None)),
            Source::Near => paths.push(("position".to_string(), None)),
            Source::Content | Source::Filter | Source::Query => return None,
        }
        (!paths.is_empty()).then_some(paths)
    }

    /// How a search can order its matches by this parameter.
    pub fn sorting(&self) -> Sorting {
        let text = |kind: SearchKind| {
            matches!(
                kind,
                SearchKind::Token
                    | SearchKind::Reference
                    | SearchKind::Uri
                    | SearchKind::String
                    | SearchKind::Date
            )
        };
        match &self.source {
            Source::Near => Sorting::Distance,
            Source::MultipleBirth => Sorting::Text,
            Source::Path(_) if text(self.kind) => Sorting::Text,
            Source::Composite { parts, .. }
                if parts.first().is_some_and(|part| text(part.kind)) =>
            {
                Sorting::Text
            }
            _ => Sorting::No,
        }
    }

    /// What `query` names, for a reference parameter read from a path.
    ///
    /// A reference is stored as `Type/id`, so `patient=Patient/123` compares whole tokens. FHIR also
    /// lets a search give just the id, and the parameter's target types supply the rest. The types
    /// are the `SearchParameter`'s own, wider than what an element allows (`patient` lists `Patient`
    /// and `Group`), which is safe because the parameter's expression decides what is indexed under
    /// it: `Observation.subject.where(resolve() is Patient)` never holds a `Group/123`.
    pub fn reference_id(&self, query: &str) -> ReferenceId {
        if let Some(types) = self.typed_targets(query) {
            return ReferenceId::Typed(
                types
                    .iter()
                    .map(|type_name| format!("{type_name}/{query}"))
                    .collect(),
            );
        }
        if self.is_bare_id(query) {
            return ReferenceId::Open(self.targets.len());
        }
        ReferenceId::AsWritten
    }

    /// Limits the target types of a reference parameter to those it can hold in a resource of type
    /// `base`.
    ///
    /// `SearchParameter.target` is one list for every base the parameter has. The shared `patient`
    /// parameter lists `Patient` and `Group` for all thirty-odd of them, although most read an
    /// element that can only hold a Patient, and some add `.where(resolve() is Patient)`. So for
    /// each branch of the expression that reads from `base`, a reference can only be to a listed
    /// type that the element allows (`element_targets`, which is given the element's path) and,
    /// if the branch resolves, to the type it resolves to. A bare id then stands for those types,
    /// and the usual search (`patient=123`) reads one index range, not one for each listed type.
    ///
    /// A branch this cannot read, a cast or a function, may hold any listed type, and an
    /// expression with no branch that reads from `base` is left as it is.
    pub fn narrow_targets<'a>(
        &mut self,
        base: &str,
        element_targets: impl Fn(&str) -> Option<&'a [String]>,
    ) {
        let Source::Path(expr) = &self.source else {
            return;
        };
        if self.kind != SearchKind::Reference || self.targets.is_empty() {
            return;
        }
        let mut held: Vec<String> = Vec::new();
        let mut read_from_base = false;
        for branch in expr.union_operands() {
            if branch.root_name() != Some(base) {
                continue;
            }
            read_from_base = true;
            let (path, resolved) = match branch.resolve_filter() {
                Some((focus, type_name)) => (focus, Some(type_name)),
                None => (branch, None),
            };
            // An element that can point at any resource restricts nothing.
            let element = path
                .member_path()
                .and_then(|(_, members)| element_targets(&members.join(".")))
                .filter(|types| !types.is_empty() && !types.iter().any(|item| item == "Resource"));
            for type_name in &self.targets {
                let allowed = element.is_none_or(|types| types.contains(type_name));
                let resolves = resolved.is_none_or(|resolved| resolved == type_name);
                if allowed && resolves && !held.contains(type_name) {
                    held.push(type_name.clone());
                }
            }
        }
        if read_from_base && !held.is_empty() {
            self.targets.retain(|type_name| held.contains(type_name));
        }
    }

    /// Whether `query` is an id given to a reference parameter read from a path.
    fn is_bare_id(&self, query: &str) -> bool {
        self.kind == SearchKind::Reference
            && matches!(self.source, Source::Path(_))
            && valid_id(query)
    }

    /// The types a bare id `query` stands for, when this parameter can place one.
    fn typed_targets(&self, query: &str) -> Option<&[String]> {
        (self.is_bare_id(query) && (1..=MAX_BARE_ID_TARGETS).contains(&self.targets.len()))
            .then_some(self.targets.as_slice())
    }

    pub fn probe<'a>(&self, query: &'a str) -> Probe<'a> {
        if let ReferenceId::Typed(tokens) = self.reference_id(query) {
            return Probe::Tokens(tokens);
        }
        match &self.source {
            Source::Composite { parts, .. } => match pair_probe(parts, query) {
                Some(intervals) => Probe::Pairs(intervals),
                None => {
                    let first = query.split('$').next().unwrap_or(query);
                    match parts.first().map(|part| part.kind) {
                        // `keys` writes no row for a first component of these, so no range holds it.
                        Some(SearchKind::Number | SearchKind::Quantity) => Probe::Scan,
                        // Only a parameter of its own is indexed by the system alone.
                        Some(SearchKind::Token) if names_a_system(first) => Probe::Scan,
                        kind => probe_kind(kind, first),
                    }
                }
            },
            Source::Near => match Near::parse(query).and_then(|near| near.cells()) {
                Some(cells) => Probe::Cells {
                    ranges: cells.ranges,
                    narrow: cells.narrow,
                },
                None => Probe::Scan,
            },
            Source::Narrative | Source::Content | Source::Age | Source::Filter | Source::Query => {
                Probe::Scan
            }
            Source::MultipleBirth => Probe::Token(query),
            Source::Path(_) => match self.digits(query) {
                Some(digits) => Probe::Tokens(vec![query.to_string(), digits]),
                None => probe_kind(Some(self.kind), query),
            },
        }
    }

    /// The key of the phone numbers that `query` asks for however they are written, for a parameter
    /// that reads phone numbers and a value that can be one.
    fn digits(&self, query: &str) -> Option<String> {
        self.phones.then(|| phone_query(query)).flatten()
    }

    /// Whether `value` can be read as a query value for this parameter, and if not, why.
    ///
    /// `matches` answers `false` for a value it cannot read, so a search for a date that is not one
    /// looks the same as a search that matches nothing. This tells them apart from the value alone:
    /// it never looks at what is stored, so a search of an empty table, and a live query before
    /// anything is written, refuse a value exactly as a full table does. A string, token, uri or
    /// reference is free text and always reads; what can be wrong with one is its modifier's
    /// operand (`:missing`, `:of-type`).
    pub fn check_value(&self, modifier: Option<&str>, value: &str) -> Result<(), String> {
        match modifier {
            Some("missing") => return check_missing(value),
            Some("of-type") => return check_of_type(value),
            // The operand of these is text, a prefix or a value set URL: any value reads.
            Some(
                "exact" | "contains" | "text" | "identifier" | "above" | "below" | "in" | "not-in",
            ) => return Ok(()),
            // No modifier, or `:not`, which reads the value as the parameter's own type.
            _ => {}
        }
        match &self.source {
            Source::Composite { parts, .. } => check_composite(parts, value),
            Source::Age => check_number(value),
            Source::Near => check_near(value),
            Source::Path(_) => check_kind(self.kind, value),
            Source::Narrative
            | Source::Content
            | Source::MultipleBirth
            | Source::Filter
            | Source::Query => Ok(()),
        }
    }

    /// Whether finding a resource through the index range that `probe(query)` selects already
    /// proves that `matches(.., query)` holds, so a search need not evaluate the parameter against
    /// the resource a second time.
    ///
    /// That is so for a string, token, reference or uri parameter read from a path. The keys are
    /// written from `path_strings`, which is the list of values `path_match` compares; a token key
    /// holds the whole token behind its length, and a string key the lowercased value followed by
    /// a NUL; so the range holds exactly the resources with a value equal to the token, or starting
    /// with the lowercased prefix. A system alone (`[system]|`), the digits of a phone number
    /// (`phone_query`) and the identifier of a reference (`identifier_range`) are texts of their own
    /// (`path_tokens`), keyed and compared the same way.
    /// (A bare id for a reference parameter selects several token ranges, one for each type it can
    /// point at. That holds only because `matches_op` reads the id as the same set of `Type/id`
    /// references: the probe and the matcher must expand it alike.)
    /// Three things break that and are refused. An expression that asks the world something when it
    /// is read (a referenced resource, the clock, a profile, a value set) can disagree with keys
    /// saved earlier. A NUL in a string query would match the NUL that ends every string key. And a
    /// code with no system (`|[code]`) reads the keys of the code in any system.
    ///
    /// A quantity search in the UCUM system is proven too (`quantity_proves`), and a composite of a
    /// token and a quantity compared at one end (`pair_proves`).
    ///
    /// This trusts the keys: they are as the code that reads them would write them. After a release
    /// that changes how a value is turned into keys, rows saved by the old release keep their old
    /// keys until they are written again, and a search no longer sets aside the ones that would
    /// not match now, as its second check did. Nothing guards against that but re-indexing.
    pub fn index_proves(&self, query: &str) -> bool {
        if let Source::Composite { parts, .. } = &self.source {
            return !self.world && pair_proves(parts, query);
        }
        if !matches!(self.source, Source::Path(_)) || self.world {
            return false;
        }
        match self.kind {
            SearchKind::Token | SearchKind::Reference => code_with_no_system(query).is_none(),
            SearchKind::Uri => true,
            SearchKind::String => !query.contains('\0'),
            SearchKind::Quantity => quantity_proves(query),
            _ => false,
        }
    }

    /// Whether, on a resource of type `base`, every value this parameter reads is one that `other`
    /// reads too, without reading another resource: `X.subject.where(resolve() is Patient)` and
    /// `X.subject`. Operands rooted at another type read nothing from `base`.
    pub fn reads_subset_of(&self, base: &str, other: &Extractor) -> bool {
        let (Source::Path(mine), Source::Path(theirs)) = (&self.source, &other.source) else {
            return false;
        };
        if self.kind != other.kind || other.reads_world() {
            return false;
        }
        let theirs: Vec<(&str, Vec<&str>)> = theirs
            .union_operands()
            .into_iter()
            .filter_map(|operand| operand.member_path())
            .filter(|(root, _)| *root == base)
            .collect();
        mine.union_operands().into_iter().all(|operand| {
            let Some(root) = operand.root_name() else {
                return false;
            };
            if root != base {
                let other_type = root.starts_with(|c: char| c.is_ascii_uppercase())
                    && !matches!(root, "Resource" | "DomainResource");
                return other_type;
            }
            let focus = operand.resolve_filter().map_or(operand, |(focus, _)| focus);
            focus
                .member_path()
                .is_some_and(|path| theirs.contains(&path))
        })
    }

    /// Whether what the parameter reads from a resource can change while the resource does not: a
    /// referenced resource, the clock, a profile, or a value set.
    pub fn reads_world(&self) -> bool {
        self.world
    }

    /// This reference parameter with each `focus.where(resolve() is T)` read as `focus`, for a
    /// caller that keeps only the references to `T` that name a stored `T`: such a reference
    /// resolves to a `T`, so the filter keeps it. It reads no other resource. `None` when the
    /// expression asks the host anything else, or filters to another type.
    pub fn without_resolve_to(&self, target: &str) -> Option<Extractor> {
        let Source::Path(expr) = &self.source else {
            return None;
        };
        if self.kind != SearchKind::Reference {
            return None;
        }
        let mut operands = Vec::new();
        for operand in expr.union_operands() {
            let focus = match operand.resolve_filter() {
                Some((focus, type_name)) if type_name.trim_start_matches("FHIR.") == target => {
                    focus
                }
                Some(_) => return None,
                None => operand,
            };
            if focus.depends_on_host() {
                return None;
            }
            operands.push(focus.clone());
        }
        Some(Extractor {
            kind: self.kind,
            source: Source::Path(Expr::union_of(operands)?),
            targets: self.targets.clone(),
            world: false,
            phones: self.phones,
        })
    }

    /// Whether the index range that `probe(query)` selects holds every resource of type `base` that
    /// matches, whenever it was stored. A search may then read that range in place of another
    /// parameter's and find the same matches.
    ///
    /// It is a weaker claim than `index_proves`, which also says that the range holds nothing else,
    /// and it is about one type: `AllergyIntolerance.patient | Observation.subject.where(resolve()
    /// is Patient)` asks about a referenced resource for an Observation only. What it asks can have
    /// another answer now than when the key was, or was not, saved: an Observation stored before
    /// its patient has no key as a `patient`, and matches once the patient is there.
    ///
    /// A date is left out too. A period with no end that was stored by a release before `keys` gave
    /// it `OPEN_END_KEY` has only the key of its start until it is written again.
    ///
    /// A composite is complete for a query that its pair keys narrow (`pair_probe`). Schema
    /// migration 5 (6 on Postgres) rebuilt each composite index when pair keys were added, and
    /// migration 11 each token and reference index when `KEYS` became 2.
    pub fn index_is_complete(&self, base: &str, query: &str) -> bool {
        if let Source::Composite { focus, parts } = &self.source {
            return pair_probe(parts, query).is_some()
                && !self.world
                && focus
                    .union_operands()
                    .iter()
                    .any(|operand| operand.root_name().is_none_or(|root| root == base));
        }
        let kept = match self.kind {
            SearchKind::Token | SearchKind::Reference | SearchKind::Uri => true,
            SearchKind::String => !query.contains('\0'),
            _ => false,
        };
        kept && self.operands_for(base).is_some_and(|operands| {
            !operands.is_empty() && operands.iter().all(|operand| !operand.depends_on_host())
        })
    }

    /// Whether every reference that `other` reads from a resource of type `base` is one that this
    /// parameter reads too, whatever `other` asks about it: `Observation.subject` reads all that
    /// `Observation.subject.where(resolve() is Patient)` can. The index of this parameter then holds
    /// every match of `other` under the same token.
    pub fn reads_all_of(&self, other: &Extractor, base: &str) -> bool {
        if self.kind != SearchKind::Reference || other.kind != SearchKind::Reference {
            return false;
        }
        let (Some(own), Some(theirs)) = (self.operands_for(base), other.operands_for(base)) else {
            return false;
        };
        let own: Vec<_> = own.iter().filter_map(|expr| expr.member_path()).collect();
        !theirs.is_empty()
            && theirs.iter().all(|operand| {
                let element = operand
                    .resolve_filter()
                    .map_or(*operand, |(focus, _)| focus);
                element
                    .member_path()
                    .is_some_and(|path| own.contains(&path))
            })
    }

    /// The operands of the expression's `|` that can read something from a resource of type `base`:
    /// those that start from it, and those that name no type to start from. `None` for a parameter
    /// that is not read from a path.
    fn operands_for(&self, base: &str) -> Option<Vec<&Expr>> {
        let Source::Path(expr) = &self.source else {
            return None;
        };
        Some(
            expr.union_operands()
                .into_iter()
                .filter(|operand| operand.root_name().is_none_or(|root| root == base))
                .collect(),
        )
    }

    /// Drops the operands of the expression's `|` that start from a resource type other than
    /// `base`, which read nothing from a `base` resource. `is_resource_type` names the concrete
    /// resource types. An expression with no operand left for `base` is kept as written.
    pub fn specialize(&mut self, base: &str, is_resource_type: impl Fn(&str) -> bool) {
        let expr = match &mut self.source {
            Source::Path(expr) => expr,
            Source::Composite { focus, .. } => focus,
            _ => return,
        };
        let operands = expr.union_operands();
        let kept: Vec<&Expr> = operands
            .iter()
            .copied()
            .filter(|operand| {
                operand
                    .root_name()
                    .is_none_or(|root| root == base || !is_resource_type(root))
            })
            .collect();
        if kept.len() == operands.len() {
            return;
        }
        if let Some(specialized) = Expr::union_of(kept.into_iter().cloned()) {
            *expr = specialized;
        }
    }

    #[cfg(test)]
    pub(crate) fn union_operands(&self) -> usize {
        match &self.source {
            Source::Path(expr) | Source::Composite { focus: expr, .. } => {
                expr.union_operands().len()
            }
            _ => 0,
        }
    }

    pub fn keys(
        &self,
        resource: &Value,
        id: &str,
        index: &IndexId,
        path_model: &Model,
        host: &dyn Host,
    ) -> Vec<(IndexId, Vec<u8>)> {
        if self.kind == SearchKind::Number {
            return number_values(self, resource, path_model, host)
                .into_iter()
                .filter(|value| value.is_finite())
                .map(|value| (index.clone(), number_key(value, id)))
                .collect();
        }
        if self.kind == SearchKind::Quantity {
            return quantity_values(self, resource, path_model, host)
                .into_iter()
                .filter(|span| span.exact.is_finite())
                .map(|span| (index.clone(), indexed_quantity_key(&span, id)))
                .collect();
        }
        if matches!(self.source, Source::Near) {
            return spatial::key(resource, id)
                .map(|key| (index.clone(), key))
                .into_iter()
                .collect();
        }
        if let (Source::Path(expr), SearchKind::Token | SearchKind::Reference) =
            (&self.source, self.kind)
        {
            let PathTokens { values, others, .. } =
                path_tokens(self.kind, expr, resource, path_model, host);
            let mut rows = token_rows(index, id, &values);
            if self.keys_identifiers() {
                rows.extend(
                    others
                        .iter()
                        .map(|token| (index.clone(), identifier_key(token, id))),
                );
            } else {
                rows.extend(token_rows(index, id, &others));
            }
            return rows;
        }
        let (values, open, pairs) = self.key_reads(resource, id, path_model, host);
        let mut rows = match self.probe("") {
            Probe::Token(_) | Probe::Tokens(_) => token_rows(index, id, &values),
            Probe::Prefix(_) | Probe::Dates(_) => string_rows(index, id, &values),
            Probe::Range(_)
            | Probe::Ranges(_)
            | Probe::Pairs(_)
            | Probe::Cells { .. }
            | Probe::Scan => Vec::new(),
        };
        rows.extend(pairs.into_iter().map(|key| (index.clone(), key)));
        if self.indexes_spans() {
            let texts = values
                .iter()
                .map(String::as_str)
                .chain(open.iter().copied());
            if let Some(span) = span_text(texts) {
                rows.push((index.clone(), string_key(&span, id)));
            }
        }
        rows.extend(
            open.iter()
                .map(|text| (index.clone(), string_key(text, id))),
        );
        rows
    }

    /// Whether `keys` gives a resource a span key (`span_text`), which `window` reads.
    fn indexes_spans(&self) -> bool {
        self.kind == SearchKind::Date && matches!(self.source, Source::Path(_))
    }

    /// Which end of a window `query` bounds, when this parameter can read a window (`window`).
    pub fn date_bound(&self, query: &str) -> Option<Bound> {
        if !self.indexes_spans() {
            return None;
        }
        let (op, rest) = split_prefix(query);
        let bound = match op {
            "gt" | "ge" | "sa" => Bound::Lower,
            "lt" | "le" | "eb" => Bound::Upper,
            _ => return None,
        };
        probe_days(rest).map(|_| bound)
    }

    /// The index ranges that hold every resource that matches each of `lower` and each of `upper`,
    /// which `date_bound` sorts. `None` when either list is empty, or the window is too narrow to
    /// leave a span outside it at both ends (`SPAN_MIN_DAYS`): the probe of each value is read then.
    ///
    /// A match has a key in what the probe of the lower bound reads, and one in what the probe of
    /// the upper bound reads. Either one of them lies between the two (or is a year or a month the
    /// lower probe reads by its own key), or the resource has keys below the window and above it.
    /// Its span key then names the first day it reaches, in the class of how far it reaches, and
    /// each class is read from as far back as a span of that class can start and still reach past
    /// the window.
    pub fn window(&self, lower: &[&str], upper: &[&str]) -> Option<Vec<Interval>> {
        if !self.indexes_spans() {
            return None;
        }
        let first = lower
            .iter()
            .filter_map(|query| probe_days(split_prefix(query).1))
            .map(|(first, _)| first)
            .max()?;
        let last = upper
            .iter()
            .filter_map(|query| probe_days(split_prefix(query).1))
            .map(|(_, last)| last)
            .min()?;
        date_window(&first, &last)
    }

    /// What `keys` reads from a resource, evaluating each expression once: the indexed values
    /// (`indexed_values`), the open-period texts, and the pair keys of a composite.
    ///
    /// The open-period texts let a search find a period that has no end, or no start. A date is indexed by
    /// the text it was written as, and a search reads the keys near the value it asks for; a period
    /// that never ends reaches above every value, and its own start may be far below them, so it
    /// is also indexed as `OPEN_END_KEY`, which no value is above, and one with no start as
    /// `OPEN_START_KEY`, which none is below.
    ///
    /// Pair keys are for a composite whose first component is a token and whose second is a number,
    /// a quantity, or a date: for each item the focus reads, each token of it with each value of
    /// the second component (`pair_key`). A search of both then reads the values that can match
    /// within the token (`pair_probe`), not every resource with the token.
    ///
    /// A number and a quantity are keyed by their value (`number_key`), whatever the unit: a query
    /// with a unit reads the values and the match checks the unit. A quantity that is a range has
    /// a wide key in place of a value, which every probe of the token reads. A date is keyed as the
    /// date index keys it (`string_key` of its text, and the keys of an open period).
    fn key_reads(
        &self,
        resource: &Value,
        id: &str,
        path_model: &Model,
        host: &dyn Host,
    ) -> (Vec<String>, Vec<&'static str>, Vec<Vec<u8>>) {
        match &self.source {
            Source::Path(expr) if self.kind == SearchKind::Date => {
                let (values, ranges) = date_reads(expr, resource, path_model, host);
                (values, open_texts(&ranges), Vec::new())
            }
            Source::Composite { focus, parts } => {
                let Some(first) = parts.first() else {
                    return (Vec::new(), Vec::new(), Vec::new());
                };
                let second = pair_parts(parts).map(|(_, second)| second);
                let mut values = Vec::new();
                let mut ranges = Vec::new();
                let mut pairs = Vec::new();
                for node in focus_nodes(focus, resource, path_model, host) {
                    let (node_values, node_ranges) = match first.kind {
                        SearchKind::Date => date_reads(&first.expr, &node, path_model, host),
                        _ => (
                            path_strings(first.kind, &first.expr, &node, path_model, host),
                            Vec::new(),
                        ),
                    };
                    if let Some(second) = second {
                        pair_keys_at(
                            &node_values,
                            second,
                            &node,
                            id,
                            path_model,
                            host,
                            &mut pairs,
                        );
                    }
                    values.extend(node_values);
                    ranges.extend(node_ranges);
                }
                pairs.sort();
                pairs.dedup();
                (values, open_texts(&ranges), pairs)
            }
            _ => (
                self.indexed_values(resource, path_model, host),
                Vec::new(),
                Vec::new(),
            ),
        }
    }

    pub fn indexed(&self, resource: &Value, path_model: &Model, host: &dyn Host) -> Vec<String> {
        self.indexed_values(resource, path_model, host)
    }

    /// The codes a token parameter reads, each once, with the system and the version it comes with.
    /// `indexed` gives a code that has a system in both ways, so that a search finds it by either.
    /// A value set or a hierarchy must not be asked about the one without: it would answer for that
    /// code in any system.
    pub(crate) fn codes(
        &self,
        resource: &Value,
        path_model: &Model,
        host: &dyn Host,
    ) -> Vec<ElementCode> {
        let (Source::Path(expr), SearchKind::Token) = (&self.source, self.kind) else {
            let tokens = self.indexed_values(resource, path_model, host);
            return tokens.iter().map(|token| token_code(token)).collect();
        };
        if let Some(found) = refhir_fhirpath::member_values(expr, resource, path_model) {
            return found.into_iter().flat_map(element_codes).collect();
        }
        eval_items(expr, resource, path_model, host)
            .iter()
            .flat_map(|item| match item {
                refhir_fhirpath::Value::Node { json, .. } => element_codes(json),
                other => encode_value(self.kind, other)
                    .iter()
                    .map(|token| token_code(token))
                    .collect(),
            })
            .collect()
    }

    pub fn matches_modifier(
        &self,
        resource: &Value,
        modifier: &str,
        expected: &str,
        path_model: &Model,
        host: &dyn Host,
    ) -> bool {
        match modifier {
            "missing" => match expected {
                "true" => !self.has_value(resource, path_model, host),
                "false" => self.has_value(resource, path_model, host),
                _ => false,
            },
            "exact" => self.exact_match(resource, expected, path_model, host),
            "contains" => self.contains_match(resource, expected, path_model, host),
            "not" => !self.matches(resource, expected, path_model, host),
            "text" => self.display_match(resource, expected, path_model, host),
            "of-type" => self.of_type_match(resource, expected, path_model, host),
            "identifier" => self.identifier_match(resource, expected, path_model, host),
            _ => false,
        }
    }

    /// `matches_modifier` for each of `expected`, true when any is: the resource is read once,
    /// not once per value. `not` is true when none of them matches.
    pub fn matches_modifier_any(
        &self,
        resource: &Value,
        modifier: &str,
        expected: &[String],
        path_model: &Model,
        host: &dyn Host,
    ) -> bool {
        match modifier {
            "exact" => {
                let values = self.indexed_values(resource, path_model, host);
                expected
                    .iter()
                    .any(|wanted| values.iter().any(|text| text == wanted))
            }
            "contains" => {
                let values: Vec<String> = self
                    .indexed_values(resource, path_model, host)
                    .iter()
                    .map(|text| text.to_lowercase())
                    .collect();
                expected.iter().any(|wanted| {
                    let needle = wanted.to_lowercase();
                    values.iter().any(|text| text.contains(&needle))
                })
            }
            "not" => !self.matches_any(resource, expected, path_model, host),
            _ => expected
                .iter()
                .any(|wanted| self.matches_modifier(resource, modifier, wanted, path_model, host)),
        }
    }

    fn exact_match(
        &self,
        resource: &Value,
        expected: &str,
        path_model: &Model,
        host: &dyn Host,
    ) -> bool {
        self.indexed_values(resource, path_model, host)
            .iter()
            .any(|text| text == expected)
    }

    fn contains_match(
        &self,
        resource: &Value,
        expected: &str,
        path_model: &Model,
        host: &dyn Host,
    ) -> bool {
        let needle = expected.to_lowercase();
        self.indexed_values(resource, path_model, host)
            .iter()
            .any(|text| text.to_lowercase().contains(&needle))
    }

    fn display_match(
        &self,
        resource: &Value,
        expected: &str,
        path_model: &Model,
        host: &dyn Host,
    ) -> bool {
        let needle = expected.to_lowercase();
        let Source::Path(expr) = &self.source else {
            return self.contains_match(resource, expected, path_model, host);
        };
        display_strings(&eval_items(expr, resource, path_model, host))
            .iter()
            .any(|text| text.to_lowercase().contains(&needle))
    }

    fn of_type_match(
        &self,
        resource: &Value,
        expected: &str,
        path_model: &Model,
        host: &dyn Host,
    ) -> bool {
        let mut parts = expected.split('|');
        let Some(system) = parts.next() else {
            return false;
        };
        let Some(code) = parts.next() else {
            return false;
        };
        let Some(value) = parts.next() else {
            return false;
        };
        let Source::Path(expr) = &self.source else {
            return false;
        };
        focus_nodes(expr, resource, path_model, host)
            .iter()
            .any(|node| identifier_of_type(node, system, code, value))
    }

    fn identifier_match(
        &self,
        resource: &Value,
        expected: &str,
        path_model: &Model,
        host: &dyn Host,
    ) -> bool {
        let (Source::Path(expr), SearchKind::Reference) = (&self.source, self.kind) else {
            return false;
        };
        let read = path_tokens(self.kind, expr, resource, path_model, host);
        if let Some(value) = code_with_no_system(expected) {
            return read.no_system.iter().any(|text| text == value);
        }
        let expected = identifier_query(expected);
        read.others.iter().any(|token| *token == expected)
    }

    /// The range of this parameter's index that holds the resources whose reference has the
    /// identifier `query` asks for (`owner:identifier=system|value`). For a value with no system
    /// (`|value`) it is the range of the value in any, and `index_proves` is false. `None` for a
    /// parameter that is not a reference.
    pub fn identifier_range(&self, query: &str) -> Option<Interval> {
        self.keys_identifiers()
            .then(|| identifier_interval(&identifier_query(query)))
    }

    /// Whether `keys` gives a resource a key for the identifier of each reference.
    fn keys_identifiers(&self) -> bool {
        self.kind == SearchKind::Reference && matches!(self.source, Source::Path(_))
    }

    pub fn matches(
        &self,
        resource: &Value,
        expected: &str,
        path_model: &Model,
        host: &dyn Host,
    ) -> bool {
        self.matches_op(resource, "eq", expected, path_model, host)
    }

    /// `matches` for each of `expected`, true when any is: the resource is read once, not once per
    /// value.
    pub fn matches_any(
        &self,
        resource: &Value,
        expected: &[String],
        path_model: &Model,
        host: &dyn Host,
    ) -> bool {
        match &self.source {
            Source::Path(expr) if self.kind == SearchKind::Reference => {
                let values = path_strings(self.kind, expr, resource, path_model, host);
                expected
                    .iter()
                    .any(|wanted| self.names_a_reference(&values, wanted))
            }
            Source::Path(expr) => {
                let digits: Vec<String> = expected
                    .iter()
                    .filter_map(|wanted| self.digits(wanted))
                    .collect();
                path_match(self.kind, expr, "eq", resource, expected, path_model, host)
                    || (!digits.is_empty()
                        && path_match(self.kind, expr, "eq", resource, &digits, path_model, host))
            }
            _ => expected
                .iter()
                .any(|wanted| self.matches(resource, wanted, path_model, host)),
        }
    }

    /// Whether one of `values`, the references a resource holds, is the one `wanted` names: for a
    /// bare id a `Type/id` of a type this parameter points at, otherwise the same text. This runs
    /// for every resource a search checks, so it builds no tokens.
    fn names_a_reference(&self, values: &[String], wanted: &str) -> bool {
        match self.typed_targets(wanted) {
            Some(types) => values.iter().any(|value| {
                value.split_once('/').is_some_and(|(type_name, id)| {
                    id == wanted && types.iter().any(|item| item == type_name)
                })
            }),
            None => values.iter().any(|value| value == wanted),
        }
    }

    pub fn matches_op(
        &self,
        resource: &Value,
        op: &str,
        expected: &str,
        path_model: &Model,
        host: &dyn Host,
    ) -> bool {
        if op == "pr" {
            // Whether there is a value, so the opposite of `:missing` with the same operand.
            return present_operand(expected)
                .is_ok_and(|wanted| self.has_value(resource, path_model, host) == wanted);
        }
        match &self.source {
            Source::Filter | Source::Query => false,
            Source::Narrative => {
                let text = narrative_text(resource);
                match op {
                    "ne" => !text_match("co", &text, expected),
                    _ => text_match("co", &text, expected),
                }
            }
            Source::Content => content_match(op, resource, expected),
            Source::Age => number_match(op, &age_years(resource, host), expected),
            Source::MultipleBirth => token_match(op, &multiple_birth_tokens(resource), expected),
            Source::Near => near_match(resource, expected),
            Source::Composite { focus, parts } => {
                composite_match(focus, parts, resource, expected, path_model, host)
            }
            Source::Path(expr) => {
                if self.kind == SearchKind::Reference && matches!(op, "eq" | "ne") {
                    let values = path_strings(self.kind, expr, resource, path_model, host);
                    return self.names_a_reference(&values, expected) == (op == "eq");
                }
                let as_written =
                    path_match(self.kind, expr, op, resource, &[expected], path_model, host);
                let Some(digits) = self.digits(expected) else {
                    return as_written;
                };
                let by_digits =
                    || path_match(self.kind, expr, op, resource, &[&digits], path_model, host);
                match op {
                    "eq" | "sw" => as_written || by_digits(),
                    "ne" => as_written && by_digits(),
                    _ => as_written,
                }
            }
        }
    }

    fn indexed_values(&self, resource: &Value, path_model: &Model, host: &dyn Host) -> Vec<String> {
        match &self.source {
            Source::Path(expr) => path_strings(self.kind, expr, resource, path_model, host),
            Source::MultipleBirth => multiple_birth_tokens(resource),
            Source::Composite { focus, parts } => {
                let Some(part) = parts.first() else {
                    return Vec::new();
                };
                if !matches!(
                    part.kind,
                    SearchKind::Token
                        | SearchKind::Reference
                        | SearchKind::Uri
                        | SearchKind::String
                        | SearchKind::Date
                ) {
                    return Vec::new();
                }
                focus_nodes(focus, resource, path_model, host)
                    .into_iter()
                    .flat_map(|node| path_strings(part.kind, &part.expr, &node, path_model, host))
                    .collect()
            }
            _ => Vec::new(),
        }
    }

    /// Whether the resource has a value for the parameter, for `:missing`. An element that is there
    /// with an extension and no value is missing (R4 search.html 3.1.1.4.4).
    fn has_value(&self, resource: &Value, path_model: &Model, host: &dyn Host) -> bool {
        !self.indexed_values(resource, path_model, host).is_empty()
            || match &self.source {
                Source::Path(expr) => eval_items(expr, resource, path_model, host)
                    .iter()
                    .any(|item| !item.lacks_value()),
                Source::Age => !age_years(resource, host).is_empty(),
                Source::Narrative => !narrative_text(resource).is_empty(),
                Source::Content => resource_strings(resource).next().is_some(),
                // What `near` can find: a position without both coordinates is not a place.
                Source::Near => spatial::position(resource).is_some(),
                // `indexed_values` holds a first component that is text, and no other.
                Source::Composite { focus, parts } => parts.first().is_some_and(|part| {
                    focus_nodes(focus, resource, path_model, host)
                        .iter()
                        .any(|node| {
                            let items = eval_items(&part.expr, node, path_model, host);
                            match part.kind {
                                SearchKind::Number => !numbers_of(&items).is_empty(),
                                SearchKind::Quantity => !quantities_of(&items).is_empty(),
                                _ => false,
                            }
                        })
                }),
                Source::MultipleBirth | Source::Filter | Source::Query => false,
            }
    }
}

pub fn compile_parameter(
    parameter: &Value,
    component_types: &BTreeMap<String, String>,
) -> Option<Extractor> {
    let param_type = parameter.get("type").and_then(|value| value.as_str())?;
    let kind = search_kind(param_type)?;
    let code = parameter
        .get("code")
        .and_then(|value| value.as_str())
        .unwrap_or("");
    let expression = parameter
        .get("expression")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty());
    if expression.is_none() {
        return builtin(code, kind);
    }
    if kind == SearchKind::Composite {
        return compile_composite(parameter, expression?, component_types);
    }
    if kind == SearchKind::Special && code == "near" {
        return Some(Extractor {
            kind,
            source: Source::Near,
            targets: Vec::new(),
            world: true,
            phones: false,
        });
    }
    let expr = refhir_fhirpath::parse(expression?).ok()?;
    if expr.calls("memberOf") {
        return None;
    }
    Some(Extractor {
        kind,
        world: expr.depends_on_host(),
        phones: kind == SearchKind::Token && reads_contact_points(&expr),
        source: Source::Path(expr),
        targets: target_types(parameter),
    })
}

/// The resource types a `SearchParameter` says a reference can point at, each once.
fn target_types(parameter: &Value) -> Vec<String> {
    let mut targets: Vec<String> = Vec::new();
    for type_name in parameter
        .get("target")
        .and_then(|value| value.as_array())
        .into_iter()
        .flatten()
        .filter_map(|item| item.as_str())
    {
        if !targets.iter().any(|seen| seen == type_name) {
            targets.push(type_name.to_string());
        }
    }
    targets
}

fn builtin(code: &str, kind: SearchKind) -> Option<Extractor> {
    let source = match code {
        "_text" => Source::Narrative,
        "_content" => Source::Content,
        "_filter" => Source::Filter,
        "_query" => Source::Query,
        "age" => Source::Age,
        "birthOrderBoolean" => Source::MultipleBirth,
        "near" => Source::Near,
        _ => return None,
    };
    Some(Extractor {
        kind,
        source,
        targets: Vec::new(),
        world: true,
        phones: false,
    })
}

fn compile_composite(
    parameter: &Value,
    focus: &str,
    component_types: &BTreeMap<String, String>,
) -> Option<Extractor> {
    let focus = refhir_fhirpath::parse(focus).ok()?;
    if focus.calls("memberOf") {
        return None;
    }
    let mut parts = Vec::new();
    for component in parameter
        .get("component")
        .and_then(|value| value.as_array())?
    {
        let definition = component
            .get("definition")
            .and_then(|value| value.as_str())?;
        let url = definition.split('|').next().unwrap_or(definition);
        let param_type = component_types.get(url)?;
        let kind = search_kind(param_type)?;
        if matches!(kind, SearchKind::Composite | SearchKind::Special) {
            return None;
        }
        let expr = refhir_fhirpath::parse(component.get("expression")?.as_str()?).ok()?;
        if expr.calls("memberOf") {
            return None;
        }
        parts.push(Part { kind, expr });
    }
    if parts.is_empty() {
        return None;
    }
    let world = focus.depends_on_host() || parts.iter().any(|part| part.expr.depends_on_host());
    Some(Extractor {
        kind: SearchKind::Composite,
        source: Source::Composite { focus, parts },
        targets: Vec::new(),
        world,
        phones: false,
    })
}

fn search_kind(param_type: &str) -> Option<SearchKind> {
    Some(match param_type {
        "token" => SearchKind::Token,
        "string" => SearchKind::String,
        "reference" => SearchKind::Reference,
        "date" => SearchKind::Date,
        "uri" => SearchKind::Uri,
        "number" => SearchKind::Number,
        "quantity" => SearchKind::Quantity,
        "composite" => SearchKind::Composite,
        "special" => SearchKind::Special,
        _ => return None,
    })
}

/// The first and second component of a composite that has pair keys (`Extractor::pair_keys`): a
/// token, then a number, a quantity, or a date.
fn pair_parts(parts: &[Part]) -> Option<(&Part, &Part)> {
    match parts {
        [first, second]
            if first.kind == SearchKind::Token
                && matches!(
                    second.kind,
                    SearchKind::Number | SearchKind::Quantity | SearchKind::Date
                ) =>
        {
            Some((first, second))
        }
        _ => None,
    }
}

/// The pair keys of one item a composite's focus reads, given the `tokens` of its first component.
fn pair_keys_at(
    tokens: &[String],
    second: &Part,
    node: &Value,
    id: &str,
    path_model: &Model,
    host: &dyn Host,
    keys: &mut Vec<Vec<u8>>,
) {
    if tokens.is_empty() {
        return;
    }
    if second.kind == SearchKind::Quantity {
        let spans = quantities_of(&eval_items(&second.expr, node, path_model, host));
        for token in tokens {
            for span in &spans {
                quantity_pair_keys(token, span, id, keys);
                if let Some(unit) = unit_token(token, span.system.as_deref(), span.code.as_deref())
                {
                    quantity_pair_keys(&unit, span, id, keys);
                }
            }
        }
        return;
    }
    let mut values = Vec::new();
    match second.kind {
        SearchKind::Number => {
            let items = eval_items(&second.expr, node, path_model, host);
            values.extend(
                numbers_of(&items)
                    .into_iter()
                    .filter(|value| value.is_finite())
                    .map(|value| number_key(value, id)),
            );
        }
        SearchKind::Date => {
            let (texts, ranges) = date_reads(&second.expr, node, path_model, host);
            values.extend(
                texts
                    .iter()
                    .map(String::as_str)
                    .chain(open_texts(&ranges))
                    .map(|text| string_key(text, id)),
            );
        }
        _ => {}
    }
    for token in tokens {
        keys.extend(values.iter().map(|value| pair_key(token, value)));
    }
}

/// The pair keys of `token` and one quantity: a point by its value, and a range by where it starts
/// and where it ends, so that a prefix reads the end it compares.
fn quantity_pair_keys(token: &str, span: &Span, id: &str, keys: &mut Vec<Vec<u8>>) {
    if span.start == span.end && span.exact == span.start {
        if span.exact.is_finite() {
            keys.push(pair_key(token, &number_key(span.exact, id)));
        }
    } else if !span.start.is_nan() && !span.end.is_nan() {
        keys.push(wide_pair_key(token, &number_key(span.start, id)));
        keys.push(wide_end_pair_key(token, &number_key(span.end, id)));
    }
}

/// The token that the pair keys of a quantity with both a system and a code are also held under,
/// so that a search in that unit reads only its values. Only a token with a system has one: each
/// coding has a token with its system and one without, and one extra key is enough.
fn unit_token(token: &str, system: Option<&str>, code: Option<&str>) -> Option<String> {
    let (system, code) = (system?, code?);
    if !token.contains('|') {
        return None;
    }
    Some(format!(
        "{token}{UNIT_TOKEN_MARK}{system}{UNIT_TOKEN_MARK}{code}"
    ))
}

/// Parts a `unit_token`. No code or system holds it.
const UNIT_TOKEN_MARK: char = '\u{1}';

/// The ranges of pair keys that hold every item that matches `query`, a token and a value: the
/// probe of the value as its own kind would read it, within the token. A quantity is read as
/// `quantity_pair_probe` says. `None` when the composite has no pair keys, or the probe of the value
/// cannot narrow (`ne`, a date `ap`).
fn pair_probe(parts: &[Part], query: &str) -> Option<Vec<Interval>> {
    let (first, second) = pair_parts(parts)?;
    let (token, value) = query.split_once('$')?;
    if value.contains('$') || names_a_system(token) {
        return None;
    }
    let Probe::Token(token) = probe_kind(Some(first.kind), token) else {
        return None;
    };
    let values = match second.kind {
        SearchKind::Number => match number_probe(value) {
            Probe::Range(interval) => vec![interval],
            _ => return None,
        },
        SearchKind::Quantity => return quantity_pair_probe(token, value),
        SearchKind::Date => match date_probe(value) {
            Probe::Dates(intervals) => intervals,
            Probe::Prefix(text) => vec![string_interval(text)],
            _ => return None,
        },
        _ => return None,
    };
    Some(
        values
            .iter()
            .map(|interval| pair_range(token, interval))
            .collect(),
    )
}

/// The pair ranges of `token` that hold every item whose quantity matches `value`: the points the
/// prefix reads, and the ranges of quantities by the end it compares. `eq` and `ap` read each range
/// that starts early enough. A value with a system and a code reads the keys of that unit alone.
fn quantity_pair_probe(token: &str, value: &str) -> Option<Vec<Interval>> {
    let (op, rest) = split_prefix(value);
    let (span, system, code) = quantity_query(rest)?;
    let Probe::Range(points) = bound_probe(op, &span, "") else {
        return None;
    };
    let token =
        unit_token(token, system.as_deref(), code.as_deref()).unwrap_or_else(|| token.to_string());
    let ranges = match op {
        "gt" | "sa" | "ge" => wide_end_pair_range(&token, &points),
        "lt" | "eb" | "le" => wide_pair_range(&token, &points),
        "eq" => wide_pair_range(&token, &number_range(None, Some(span.end))),
        _ => wide_pair_range(&token, &Interval::all()),
    };
    Some(vec![pair_range(&token, &points), ranges])
}

/// Whether the pair ranges of `query` hold only its matches (`index_proves`): a token that a token
/// index proves, and a quantity with a prefix that compares one end of it. No unit reads every
/// unit, and a unit with a `unit_token` reads the keys of that unit. Any other unit reads values
/// that do not match.
fn pair_proves(parts: &[Part], query: &str) -> bool {
    if !pair_parts(parts).is_some_and(|(_, second)| second.kind == SearchKind::Quantity) {
        return false;
    }
    let Some((token, value)) = query.split_once('$') else {
        return false;
    };
    let (op, rest) = split_prefix(value);
    !token.is_empty()
        && code_with_no_system(token).is_none()
        && matches!(op, "gt" | "ge" | "lt" | "le" | "sa" | "eb")
        && quantity_query(rest).is_some_and(|(_, system, code)| {
            (system.is_none() && code.is_none())
                || unit_token(token, system.as_deref(), code.as_deref()).is_some()
        })
        && pair_probe(parts, query).is_some()
}

fn probe_kind(kind: Option<SearchKind>, query: &str) -> Probe<'_> {
    match kind {
        // The keys of a code say nothing of a missing system, so they are read for the code in any.
        Some(SearchKind::Token) => Probe::Token(code_with_no_system(query).unwrap_or(query)),
        Some(SearchKind::Reference | SearchKind::Uri) => Probe::Token(query),
        Some(SearchKind::String) => Probe::Prefix(query),
        Some(SearchKind::Date) => date_probe(query),
        Some(SearchKind::Number) => number_probe(query),
        Some(SearchKind::Quantity) => quantity_probe(query),
        _ => Probe::Scan,
    }
}

/// The open period keys (`OPEN_START_KEY`, `OPEN_END_KEY`) that dates read as `ranges` are also
/// indexed under.
fn open_texts(ranges: &[Range]) -> Vec<&'static str> {
    let mut texts = Vec::new();
    if ranges.iter().any(|range| range.0 == NO_START) {
        texts.push(OPEN_START_KEY);
    }
    if ranges.iter().any(|range| range.1 == NO_END) {
        texts.push(OPEN_END_KEY);
    }
    texts
}

/// The keys a period with no start, and a period with no end, are also indexed under: dates that
/// sort before and after every date a search can ask for (see `date_probe`, which reads the end
/// of the index for `gt` and `ge`, and the start of it for `lt` and `le`).
const OPEN_START_KEY: &str = "0000-01-01";
const OPEN_END_KEY: &str = "9999-12-31T23:59:59.999Z";

/// How far a stored time can be from the day its text names. A stored zone is at most 14 hours
/// from UTC, and a stored time names its second (`primitive.rs` refuses any other on write). One
/// day is more than both.
const DATE_SLACK_MS: i64 = DAY_MS;

/// The index ranges that hold every stored date a date query can match.
///
/// A date is indexed as the text it was written as, and that is in text order, not time order:
/// `...:53.065Z` sorts before `...:53Z`, and `T23:00-05:00` is a later time than `T23:00Z` that
/// sorts after it. So a range is cut at a day, which every date with a time begins with, and is
/// widened by `DATE_SLACK_MS` so that no zone and no precision can put a match outside it. A date
/// written to the year or the month sorts before every day inside it, so the ones that might match
/// are read by their own keys. A period is indexed by the text of its start and of its end, and
/// one with an end open also by `OPEN_END_KEY`, and one with an open start by `OPEN_START_KEY`, so
/// what reaches above a value is found by its end, and what reaches below it by its start. What is
/// read is a superset, which is what lets `date_ranges_match`, which does read times as times and
/// a period as the range it is, have the last word.
fn date_probe(query: &str) -> Probe<'_> {
    let (op, rest) = split_prefix(query);
    if matches!(op, "ap" | "ne") {
        return Probe::Scan;
    }
    // A value that is not a date matches nothing, and nothing begins with it.
    if date_period(rest).is_none() {
        return Probe::Prefix(rest);
    }
    let Some((first, last)) = probe_days(rest) else {
        return Probe::Scan;
    };
    let coarser = [string_exact(&first[..4]), string_exact(&first[..7])];
    Probe::Dates(match op {
        "gt" | "ge" | "sa" => {
            let [year, month] = coarser;
            vec![year, month, dates_from(&first)]
        }
        "lt" | "le" | "eb" => vec![string_at_most(&last)],
        _ => {
            let [year, month] = coarser;
            vec![year, month, string_span(&first, &last)]
        }
    })
}

/// The first and last day that the index ranges of the date value `rest` reach: its own period
/// widened by `DATE_SLACK_MS` at each end. `None` when it is not a date, or reaches out of the
/// years 0000 to 9999.
fn probe_days(rest: &str) -> Option<(String, String)> {
    let (from, to) = date_period(rest)?;
    Some((
        day_text(from - DATE_SLACK_MS)?,
        day_text(to + DATE_SLACK_MS)?,
    ))
}

/// The date keys from the day `first` on. It ends before the span keys, which sort after every
/// date.
fn dates_from(first: &str) -> Interval {
    Interval {
        start: first.to_lowercase().into_bytes(),
        end: Some(SPAN_MARK.to_string().into_bytes()),
    }
}

/// Which end of a window a date value bounds (`Extractor::date_bound`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bound {
    /// `gt`, `ge` and `sa`.
    Lower,
    /// `lt`, `le` and `eb`.
    Upper,
}

/// What a span key begins with. It sorts after every digit, so after every date key.
const SPAN_MARK: char = '~';

/// A span of fewer days than this has no span key. No window is narrower (each end is widened by
/// `DATE_SLACK_MS`), and a span outside a window at both ends reaches further than the window.
const SPAN_MIN_DAYS: i64 = 2 * DATE_SLACK_MS / DAY_MS;

/// How many span classes there are. Class `c` holds the spans of at most `4^c` days, and the last
/// one holds every span from the year 0000 to the year 9999.
const SPAN_CLASSES: u32 = 12;

const DAY_MS: i64 = 86_400_000;

/// The days from the first to the last that the text of a stored date names by its own digits,
/// not by its zone: `2026` is 2026-01-01 to 2026-12-31. Text that is not a date is every day.
fn key_days(text: &str) -> (i64, i64) {
    let every = (
        refhir_fhirpath::days_from_civil(0, 1, 1),
        refhir_fhirpath::days_from_civil(9999, 12, 31),
    );
    let date = text.split(['T', 't']).next().unwrap_or("");
    let mut parts = date.split('-');
    let number = |part: &str, digits: usize| {
        (part.len() == digits && part.bytes().all(|byte| byte.is_ascii_digit()))
            .then(|| part.parse::<i32>().ok())
            .flatten()
    };
    let Some(year) = parts.next().and_then(|part| number(part, 4)) else {
        return every;
    };
    let month = match parts.next() {
        None => None,
        Some(part) => match number(part, 2) {
            Some(month @ 1..=12) => Some(month as u8),
            _ => return every,
        },
    };
    let day = match parts.next() {
        None => None,
        Some(part) => match (month, number(part, 2)) {
            (Some(month), Some(day)) if day >= 1 && day <= days_in_month(year, month) as i32 => {
                Some(day as u8)
            }
            _ => return every,
        },
    };
    if parts.next().is_some() {
        return every;
    }
    let civil = refhir_fhirpath::days_from_civil;
    match (month, day) {
        (None, _) => (civil(year, 1, 1), civil(year, 12, 31)),
        (Some(month), None) => (
            civil(year, month, 1),
            civil(year, month, days_in_month(year, month)),
        ),
        (Some(month), Some(day)) => (civil(year, month, day), civil(year, month, day)),
    }
}

/// The span key text of a resource whose date keys are `texts`: `~`, the class of the days from
/// the first to the last, and the first day. `None` for a single key, or a span shorter than
/// `SPAN_MIN_DAYS`, which no window can lie inside.
fn span_text<'a>(texts: impl IntoIterator<Item = &'a str>) -> Option<String> {
    let mut distinct = std::collections::BTreeSet::new();
    let mut reach: Option<(i64, i64)> = None;
    for text in texts {
        distinct.insert(text);
        let (low, high) = key_days(text);
        reach = Some(match reach {
            None => (low, high),
            Some((first, last)) => (first.min(low), last.max(high)),
        });
    }
    let (low, high) = reach?;
    if distinct.len() < 2 || high - low < SPAN_MIN_DAYS {
        return None;
    }
    let class = (0..SPAN_CLASSES).find(|class| 4_i64.pow(*class) >= high - low)?;
    Some(format!("{SPAN_MARK}{class:02}{}", day_text(low * DAY_MS)?))
}

/// The index ranges of a window from the day `first` to the day `last` (`Extractor::window`).
fn date_window(first: &str, last: &str) -> Option<Vec<Interval>> {
    let (low, _) = key_days(first);
    let (high, _) = key_days(last);
    let width = high - low;
    if width < SPAN_MIN_DAYS {
        return None;
    }
    let mut ranges = vec![
        string_exact(&first[..4]),
        string_exact(&first[..7]),
        string_span(first, last),
    ];
    let earliest = refhir_fhirpath::days_from_civil(0, 1, 1);
    for class in 0..SPAN_CLASSES {
        let reach = 4_i64.pow(class);
        if reach < width {
            continue;
        }
        let from = day_text((high - reach).max(earliest) * DAY_MS)?;
        ranges.push(string_span(
            &format!("{SPAN_MARK}{class:02}{from}"),
            &format!("{SPAN_MARK}{class:02}{first}"),
        ));
    }
    Some(ranges)
}

/// The day of a time as `2026-10-18`, or `None` when the year is not four digits.
fn day_text(ms: i64) -> Option<String> {
    let (year, month, day) = refhir_fhirpath::civil_from_days(ms.div_euclid(86_400_000));
    (0..=9999)
        .contains(&year)
        .then(|| format!("{year:04}-{month:02}-{day:02}"))
}

fn number_values(
    extractor: &Extractor,
    resource: &Value,
    path_model: &Model,
    host: &dyn Host,
) -> Vec<f64> {
    let Source::Path(expr) = &extractor.source else {
        return Vec::new();
    };
    numbers_of(&eval_items(expr, resource, path_model, host))
}

fn quantity_values(
    extractor: &Extractor,
    resource: &Value,
    path_model: &Model,
    host: &dyn Host,
) -> Vec<Span> {
    let Source::Path(expr) = &extractor.source else {
        return Vec::new();
    };
    quantities_of(&eval_items(expr, resource, path_model, host))
}

fn number_probe(query: &str) -> Probe<'_> {
    let (op, rest) = split_prefix(query);
    let Some(span) = number_span(rest) else {
        return Probe::Scan;
    };
    bound_probe(op, &span, "")
}

fn quantity_probe(query: &str) -> Probe<'_> {
    let (op, rest) = split_prefix(query);
    let Some((span, system, code)) = quantity_query(rest) else {
        return Probe::Scan;
    };
    let Some(code) = code else {
        return Probe::Range(Interval::all());
    };
    let ucum = match canonical_unit(&code) {
        Some((unit, factor)) => bound_probe(op, &scaled(&span, factor), &unit),
        None => bound_probe(op, &span, &ucum_code(&code)),
    };
    match system.as_deref() {
        Some(UCUM) => ucum,
        Some(_) => bound_probe(op, &span, &code),
        // The code in any system: the UCUM values under the UCUM keys, the others under the code.
        None => match (ucum, bound_probe(op, &span, &code)) {
            (Probe::Range(ucum), Probe::Range(own)) => Probe::Ranges(vec![ucum, own]),
            _ => Probe::Scan,
        },
    }
}

/// Whether the quantity range of `query` holds only its matches (`index_proves`). A search in the
/// UCUM system reads the UCUM keys, which hold UCUM values alone, each at a point of its span.
/// `ap` compares the distance, which the range does not give exactly.
fn quantity_proves(query: &str) -> bool {
    let (op, rest) = split_prefix(query);
    if !matches!(op, "eq" | "gt" | "ge" | "lt" | "le" | "sa" | "eb") {
        return false;
    }
    quantity_query(rest)
        .is_some_and(|(_, system, code)| system.as_deref() == Some(UCUM) && code.is_some())
}

/// A UCUM value is indexed under a UCUM key: in the canonical unit of its dimension when its code
/// has one, so that a search in another unit of that dimension reads it, and in its own unit when
/// not. Any other value is indexed under its own code.
fn indexed_quantity_key(span: &Span, id: &str) -> Vec<u8> {
    let code = span.code.as_deref().unwrap_or("");
    let point = canonical_point(span)
        .filter(|_| span.system.as_deref() == Some(UCUM) && span.code.is_some());
    let Some(point) = point else {
        return quantity_key(code, span.exact, id);
    };
    match canonical_unit(code) {
        Some((unit, factor)) => quantity_key(&unit, point * factor, id),
        None => quantity_key(&ucum_code(code), point, id),
    }
}

/// Where a UCUM key puts `span`: its value, or for a range the nearest point of it. Every prefix
/// but `ap` matches the span when it matches that point. `None` for a range that ends before it
/// starts.
fn canonical_point(span: &Span) -> Option<f64> {
    (span.start <= span.end).then(|| span.exact.clamp(span.start, span.end))
}

/// The index code of a UCUM unit that has no canonical unit (`{score}`, `mm[Hg]`).
fn ucum_code(code: &str) -> String {
    format!("{UCUM_MARK}{code}")
}

/// Starts the code of a UCUM value whose unit has no canonical unit, apart from the same code in
/// another system.
const UCUM_MARK: char = '\u{2}';

/// Starts the code of a canonical unit in the index, apart from the codes of other units.
const CANONICAL_MARK: char = '\u{1}';

/// Most unit codes `canonical_unit` keeps for each thread.
const MAX_CACHED_UNITS: usize = 256;

thread_local! {
    static UNITS: std::cell::RefCell<std::collections::HashMap<String, Option<(String, f64)>>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

/// The index code of the canonical unit of `code`, and the factor to it. A write and each row a
/// search checks ask this of the same few codes, so it is worked out once for each thread.
fn canonical_unit(code: &str) -> Option<(String, f64)> {
    if let Some(found) = UNITS.with(|units| units.borrow().get(code).cloned()) {
        return found;
    }
    let found = refhir_fhirpath::ucum_canonical(code)
        .map(|(unit, factor)| (format!("{CANONICAL_MARK}{unit}"), factor));
    UNITS.with(|units| {
        let mut units = units.borrow_mut();
        if units.len() >= MAX_CACHED_UNITS {
            units.clear();
        }
        units.insert(code.to_string(), found.clone());
    });
    found
}

fn scaled(span: &Span, factor: f64) -> Span {
    Span {
        start: span.start * factor,
        end: span.end * factor,
        exact: span.exact * factor,
        system: None,
        code: None,
    }
}

fn bound_probe(op: &str, span: &Span, code: &str) -> Probe<'static> {
    let (start, end) = match op {
        "gt" | "sa" => (Some(span.exact.next_up()), None),
        "ge" => (Some(span.exact), None),
        "lt" | "eb" => (None, Some(span.exact)),
        "le" => (None, Some(span.exact.next_up())),
        "eq" => (Some(span.start), Some(span.end)),
        "ap" => {
            let width = (span.exact.abs() * 0.1).max(span.end - span.start);
            (
                Some(span.exact - width),
                Some((span.exact + width).next_up()),
            )
        }
        _ => return Probe::Scan,
    };
    let interval = if code.is_empty() {
        number_range(start, end)
    } else {
        quantity_range(code, start, end)
    };
    Probe::Range(interval)
}

fn display_strings(items: &[refhir_fhirpath::Value]) -> Vec<String> {
    let mut found = Vec::new();
    for item in items {
        let refhir_fhirpath::Value::Node { json, .. } = item else {
            continue;
        };
        collect_display(json, &mut found);
    }
    found
}

fn collect_display(value: &Value, found: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            for name in ["display", "text"] {
                if let Some(text) = map.get(name).and_then(|item| item.as_str()) {
                    found.push(text.to_string());
                }
            }
            for item in map.values() {
                collect_display(item, found);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_display(item, found);
            }
        }
        _ => {}
    }
}

fn identifier_of_type(node: &Value, system: &str, code: &str, value: &str) -> bool {
    let Some(actual) = node.get("value").and_then(|item| item.as_str()) else {
        return false;
    };
    if actual != value {
        return false;
    }
    let Some(codings) = node
        .pointer("/type/coding")
        .and_then(|item| item.as_array())
    else {
        return false;
    };
    codings.iter().any(|coding| {
        coding.get("system").and_then(|item| item.as_str()) == Some(system)
            && coding.get("code").and_then(|item| item.as_str()) == Some(code)
    })
}

/// The value that asks a token parameter for every element of `system`, whatever its code
/// (`[system]|`). An element is also indexed under it.
fn system_token(system: &str) -> String {
    format!("{system}|")
}

/// Whether `query` is a system with no code after it (`[system]|`).
pub(crate) fn names_a_system(query: &str) -> bool {
    query.len() > 1 && query.ends_with('|')
}

/// The code that `query` asks for on an element that has no system (`|[code]`). A code with nothing
/// before it (`[code]`) is for that code in any system, or in none.
fn code_with_no_system(query: &str) -> Option<&str> {
    query.strip_prefix('|').filter(|code| !code.is_empty())
}

/// The elements that `json` holds: each coding of a `CodeableConcept`, or the `Identifier`, `Coding`
/// or `ContactPoint` itself.
fn token_elements(json: &Value) -> &[Value] {
    match json.get("coding").and_then(|item| item.as_array()) {
        Some(codings) => codings,
        None => std::slice::from_ref(json),
    }
}

/// A code as an element of a resource has it.
pub(crate) struct ElementCode {
    pub system: Option<String>,
    /// The version of the system it was chosen from. Only a `Coding` says one.
    pub version: Option<String>,
    pub code: String,
}

/// The code of each element that `json` holds. `token_json` gives an element the code alone first.
fn element_codes(json: &Value) -> Vec<ElementCode> {
    let text = |node: &Value, name: &str| text_of(node, name).map(str::to_string);
    token_elements(json)
        .iter()
        .filter_map(|node| {
            Some(ElementCode {
                system: text(node, "system"),
                version: text(node, "version"),
                code: token_json(node).into_iter().next()?,
            })
        })
        .collect()
}

/// The code that `system|code`, or the code alone, stands for.
fn token_code(token: &str) -> ElementCode {
    let (system, code) = match token.split_once('|') {
        Some((system, code)) => (Some(system.to_string()), code),
        None => (None, token),
    };
    ElementCode {
        system,
        version: None,
        code: code.to_string(),
    }
}

/// The text of an element's `name`, when it has one.
fn text_of<'a>(node: &'a Value, name: &str) -> Option<&'a str> {
    node.get(name)
        .and_then(|item| item.as_str())
        .filter(|text| !text.is_empty())
}

/// Adds the `system_token` of each element that `json` holds. An element needs no code for it, and
/// a system is added once however many elements have it.
fn push_systems(systems: &mut Vec<String>, json: &Value) {
    for system in token_elements(json)
        .iter()
        .filter_map(|node| text_of(node, "system"))
    {
        let token = system_token(system);
        if !systems.contains(&token) {
            systems.push(token);
        }
    }
}

/// Adds the value of an `Identifier` or a `ContactPoint`, or the code of a `Coding`, of each element
/// that `json` holds and that has no system. A plain `code` (`Patient.gender`) is not such an
/// element: its value set gives it a system, which the resource does not write.
fn push_no_system(codes: &mut Vec<String>, json: &Value) {
    codes.extend(
        token_elements(json)
            .iter()
            .filter(|node| text_of(node, "system").is_none())
            .filter_map(|node| text_of(node, "value").or_else(|| text_of(node, "code")))
            .map(str::to_string),
    );
}

/// Starts the key of a phone number read by its digits alone, apart from every value as it is written.
const DIGITS_MARK: char = '\u{1}';

/// The systems of a `ContactPoint` whose value is a number to dial. R4 requires a system beside a
/// value (`cpt-2`), so an element with none is compared as written.
const DIALLED: &[&str] = &["phone", "fax", "pager", "sms"];

/// The digits of a phone number, without the spaces and punctuation it is written with: the digits
/// of `+234 803-123-4567` are `2348031234567`. `None` for a text that is not only a number. What the
/// number dials is not worked out: `0803 123 4567` has other digits, and is another number here.
fn phone_digits(text: &str) -> Option<String> {
    if text.chars().any(char::is_alphabetic) {
        return None;
    }
    let digits: String = text.chars().filter(char::is_ascii_digit).collect();
    (!digits.is_empty()).then_some(digits)
}

/// The key that `push_phones` gives the phone numbers `query` asks for: `[value]` in any of the
/// systems that are dialled, or `[system]|[value]` in one. FHIR R4 (search, token) lets a server
/// ignore punctuation in a `ContactPoint`.
fn phone_query(query: &str) -> Option<String> {
    match query.split_once('|') {
        Some((system, value)) if DIALLED.contains(&system) => {
            Some(format!("{DIGITS_MARK}{system}|{}", phone_digits(value)?))
        }
        Some(_) => None,
        None => Some(format!("{DIGITS_MARK}{}", phone_digits(query)?)),
    }
}

/// Adds the digits of a `ContactPoint` that is dialled, in any system and in its own.
fn push_phones(tokens: &mut Vec<String>, json: &Value) {
    let text = |name: &str| json.get(name).and_then(|item| item.as_str());
    let (Some(system), Some(value)) = (text("system"), text("value")) else {
        return;
    };
    if !DIALLED.contains(&system) {
        return;
    }
    if let Some(digits) = phone_digits(value) {
        tokens.push(format!("{DIGITS_MARK}{digits}"));
        tokens.push(format!("{DIGITS_MARK}{system}|{digits}"));
    }
}

/// Whether `expr` reads a `ContactPoint`: a `telecom`, or an element cast to one.
fn reads_contact_points(expr: &Expr) -> bool {
    let mut chains = Vec::new();
    member_chains(expr, &mut chains);
    chains.iter().any(|(chain, cast)| {
        cast.as_deref() == Some("ContactPoint")
            || chain.last().is_some_and(|member| member == "telecom")
    })
}

/// Adds what a search with `:identifier` can ask of a reference: the value of its identifier in any
/// system (`|value`), the value in its own (`system|value`), and the system alone (`system|`).
fn push_identifier(tokens: &mut Vec<String>, identifier: &Value) {
    let (system, value) = (text_of(identifier, "system"), text_of(identifier, "value"));
    if let Some(value) = value {
        tokens.push(format!("|{value}"));
    }
    if let Some(system) = system {
        tokens.push(system_token(system));
        if let Some(value) = value {
            tokens.push(format!("{system}|{value}"));
        }
    }
}

/// The value of an `:identifier` search as `push_identifier` writes it. `value` is for the value in
/// any system, whose key is `|value`. A search for `|value`, the value with no system, reads that
/// key too, and then asks each reference whether its identifier has a system.
fn identifier_query(query: &str) -> Cow<'_, str> {
    if query.contains('|') {
        Cow::Borrowed(query)
    } else {
        Cow::Owned(format!("|{query}"))
    }
}

/// What a token or a reference parameter reads from a resource (`path_tokens`).
#[derive(Default)]
struct PathTokens {
    /// Its values, as `path_strings` gives them.
    values: Vec<String>,
    /// What else has a key: the system alone (`push_systems`) and the digits of a phone number
    /// (`push_phones`) for a token, and the identifier for a reference (`push_identifier`).
    others: Vec<String>,
    /// The codes with no system (`push_no_system`), of the identifiers for a reference. They have no
    /// key of their own: the keys of the code in any system hold them, and a search checks each row.
    no_system: Vec<String>,
}

/// What a search can ask of the elements of a token or a reference parameter, from one read of the
/// resource.
fn path_tokens(
    kind: SearchKind,
    expr: &Expr,
    resource: &Value,
    path_model: &Model,
    host: &dyn Host,
) -> PathTokens {
    let mut tokens = PathTokens::default();
    let read = |tokens: &mut PathTokens, json: &Value| match kind {
        SearchKind::Token => {
            push_systems(&mut tokens.others, json);
            push_phones(&mut tokens.others, json);
            push_no_system(&mut tokens.no_system, json);
        }
        SearchKind::Reference => {
            if let Some(identifier) = json.get("identifier") {
                push_identifier(&mut tokens.others, identifier);
                push_no_system(&mut tokens.no_system, identifier);
            }
        }
        _ => {}
    };
    if let Some(found) = refhir_fhirpath::member_values(expr, resource, path_model) {
        for json in found {
            tokens.values.extend(encode_json(kind, json));
            read(&mut tokens, json);
        }
        return tokens;
    }
    for item in &eval_items(expr, resource, path_model, host) {
        tokens.values.extend(encode_value(kind, item));
        if let refhir_fhirpath::Value::Node { json, .. } = item {
            read(&mut tokens, json);
        }
    }
    tokens
}

fn path_strings(
    kind: SearchKind,
    expr: &Expr,
    resource: &Value,
    path_model: &Model,
    host: &dyn Host,
) -> Vec<String> {
    if !matches!(
        kind,
        SearchKind::Token
            | SearchKind::String
            | SearchKind::Reference
            | SearchKind::Date
            | SearchKind::Uri
    ) {
        return Vec::new();
    }
    // A plain path of members is read straight from the JSON: evaluating it copies the resource,
    // which is most of what checking a row, or working out its sort key, costs.
    if let Some(found) = refhir_fhirpath::member_values(expr, resource, path_model) {
        return found
            .into_iter()
            .flat_map(|json| encode_json(kind, json))
            .collect();
    }
    path_strings_by_evaluating(kind, expr, resource, path_model, host)
}

/// `path_strings` for any expression, found by evaluating it. What `path_strings` gives for a
/// plain path of members has to be what this gives.
fn path_strings_by_evaluating(
    kind: SearchKind,
    expr: &Expr,
    resource: &Value,
    path_model: &Model,
    host: &dyn Host,
) -> Vec<String> {
    eval_items(expr, resource, path_model, host)
        .iter()
        .flat_map(|item| encode_value(kind, item))
        .collect()
}

/// Whether any of `expected` matches what the expression finds in the resource, which is read
/// once whatever the number of values.
fn path_match<S: AsRef<str>>(
    kind: SearchKind,
    expr: &Expr,
    op: &str,
    resource: &Value,
    expected: &[S],
    path_model: &Model,
    host: &dyn Host,
) -> bool {
    match kind {
        SearchKind::Token | SearchKind::Reference => {
            let token = kind == SearchKind::Token;
            let no_system = |wanted| code_with_no_system(wanted).filter(|_| token);
            // The value asks for more of an element than its own text.
            let others = token
                && expected.iter().map(AsRef::as_ref).any(|wanted| {
                    names_a_system(wanted)
                        || wanted.starts_with(DIGITS_MARK)
                        || no_system(wanted).is_some()
                });
            let mut read = if others {
                path_tokens(kind, expr, resource, path_model, host)
            } else {
                PathTokens {
                    values: path_strings(kind, expr, resource, path_model, host),
                    ..PathTokens::default()
                }
            };
            read.values.append(&mut read.others);
            expected
                .iter()
                .map(AsRef::as_ref)
                .any(|wanted| match no_system(wanted) {
                    Some(code) => token_match(op, &read.no_system, code),
                    None => token_match(op, &read.values, wanted),
                })
        }
        SearchKind::Uri => {
            let values = path_strings(kind, expr, resource, path_model, host);
            expected
                .iter()
                .any(|wanted| uri_match(op, &values, wanted.as_ref()))
        }
        SearchKind::String => {
            let values = path_strings(kind, expr, resource, path_model, host);
            expected.iter().any(|wanted| {
                values
                    .iter()
                    .any(|text| text_match(op, text, wanted.as_ref()))
            })
        }
        SearchKind::Date => {
            let ranges = date_ranges(expr, resource, path_model, host);
            expected
                .iter()
                .any(|wanted| date_ranges_match(op, &ranges, wanted.as_ref()))
        }
        SearchKind::Number => {
            let items = eval_items(expr, resource, path_model, host);
            let numbers = numbers_of(&items);
            expected
                .iter()
                .any(|wanted| number_match(op, &numbers, wanted.as_ref()))
        }
        SearchKind::Quantity => {
            let items = eval_items(expr, resource, path_model, host);
            let quantities = quantities_of(&items);
            expected
                .iter()
                .any(|wanted| quantity_match(op, &quantities, wanted.as_ref()))
        }
        SearchKind::Composite | SearchKind::Special => false,
    }
}

fn eval_items<'a>(
    expr: &Expr,
    resource: &'a Value,
    path_model: &Model,
    host: &dyn Host,
) -> Vec<refhir_fhirpath::Value<'a>> {
    refhir_fhirpath::evaluate_search(expr, resource, path_model, host).unwrap_or_default()
}

fn focus_nodes(expr: &Expr, resource: &Value, path_model: &Model, host: &dyn Host) -> Vec<Value> {
    eval_items(expr, resource, path_model, host)
        .into_iter()
        .filter_map(|item| match item {
            refhir_fhirpath::Value::Node { json, .. } => Some(json.into_owned()),
            _ => None,
        })
        .collect()
}

fn composite_match(
    focus: &Expr,
    parts: &[Part],
    resource: &Value,
    expected: &str,
    path_model: &Model,
    host: &dyn Host,
) -> bool {
    let pieces: Vec<&str> = expected.split('$').collect();
    if pieces.len() != parts.len() {
        return false;
    }
    focus_nodes(focus, resource, path_model, host)
        .into_iter()
        .any(|node| {
            parts.iter().zip(pieces.iter()).all(|(part, piece)| {
                if part.kind == SearchKind::Quantity {
                    let items = eval_items(&part.expr, &node, path_model, host);
                    return quantity_match_in_unit(&quantities_of(&items), piece);
                }
                path_match(
                    part.kind,
                    &part.expr,
                    "eq",
                    &node,
                    &[*piece],
                    path_model,
                    host,
                )
            })
        })
}

fn encode_value(kind: SearchKind, item: &refhir_fhirpath::Value) -> Vec<String> {
    match item {
        refhir_fhirpath::Value::Node { json, .. } => encode_json(kind, json),
        refhir_fhirpath::Value::String(text) => vec![text.clone()],
        refhir_fhirpath::Value::Boolean { value, .. } => vec![value.to_string()],
        refhir_fhirpath::Value::Date(_) | refhir_fhirpath::Value::DateTime(_) => {
            vec![item.render().trim_start_matches('@').to_string()]
        }
        _ => Vec::new(),
    }
}

/// What a node of the resource is as the values of a parameter of this kind.
fn encode_json(kind: SearchKind, json: &Value) -> Vec<String> {
    match kind {
        SearchKind::Token => token_json(json),
        SearchKind::String => string_json(json),
        SearchKind::Reference => reference_tokens(json, &[]),
        SearchKind::Date => date_json(json),
        SearchKind::Uri => string_tokens(json, &[]),
        SearchKind::Number | SearchKind::Quantity | SearchKind::Composite | SearchKind::Special => {
            Vec::new()
        }
    }
}

fn token_match(op: &str, values: &[String], expected: &str) -> bool {
    match op {
        "eq" | "sw" => values.iter().any(|token| token == expected),
        "ne" => values.iter().all(|token| token != expected),
        "co" => values.iter().any(|token| token.contains(expected)),
        _ => false,
    }
}

fn uri_match(op: &str, values: &[String], expected: &str) -> bool {
    match op {
        "eq" => values.iter().any(|token| token == expected),
        "ne" => !values.iter().any(|token| token == expected),
        "sw" => values.iter().any(|token| token.starts_with(expected)),
        "ew" => values.iter().any(|token| token.ends_with(expected)),
        "co" => values.iter().any(|token| token.contains(expected)),
        _ => false,
    }
}

fn text_match(op: &str, text: &str, expected: &str) -> bool {
    let text = text.to_lowercase();
    let expected = expected.to_lowercase();
    match op {
        "eq" | "sw" => text.starts_with(&expected),
        "co" => text.contains(&expected),
        "ew" => text.ends_with(&expected),
        "ne" => !text.starts_with(&expected),
        _ => false,
    }
}

fn content_match(op: &str, resource: &Value, expected: &str) -> bool {
    let needle = expected.to_lowercase();
    let hit = resource_strings(resource).any(|text| text.to_lowercase().contains(&needle));
    match op {
        "eq" | "sw" | "co" => hit,
        "ne" => !hit,
        _ => false,
    }
}

fn resource_strings(value: &Value) -> impl Iterator<Item = String> {
    let mut found = Vec::new();
    collect_strings(value, &mut found);
    found.into_iter()
}

fn collect_strings(value: &Value, found: &mut Vec<String>) {
    match value {
        Value::String(text) => found.push(text.clone()),
        Value::Array(items) => {
            for item in items {
                collect_strings(item, found);
            }
        }
        Value::Object(map) => {
            for item in map.values() {
                collect_strings(item, found);
            }
        }
        _ => {}
    }
}

pub(crate) fn narrative_text(resource: &Value) -> String {
    resource
        .get("text")
        .and_then(|text| text.get("div"))
        .and_then(|div| div.as_str())
        .map(strip_tags)
        .unwrap_or_default()
}

pub(crate) fn strip_tags(html: &str) -> String {
    let mut out = String::new();
    let mut inside = false;
    for ch in html.chars() {
        if ch == '<' {
            inside = true;
            out.push(' ');
            continue;
        }
        if ch == '>' {
            inside = false;
            continue;
        }
        if !inside {
            out.push(ch);
        }
    }
    out
}

fn age_years(resource: &Value, host: &dyn Host) -> Vec<f64> {
    if resource
        .get("deceasedBoolean")
        .and_then(|value| value.as_bool())
        == Some(true)
        || resource
            .get("deceasedDateTime")
            .and_then(|value| value.as_str())
            .is_some()
    {
        return Vec::new();
    }
    let Some(birth) = resource.get("birthDate").and_then(|value| value.as_str()) else {
        return Vec::new();
    };
    let Some(years) = completed_years(birth, &host.now()) else {
        return Vec::new();
    };
    vec![years]
}

fn completed_years(birth: &str, now: &refhir_fhirpath::Temporal) -> Option<f64> {
    let (year, month, day) = parse_ymd(birth)?;
    let now_year = now.year?;
    let now_month = now.month.unwrap_or(1);
    let now_day = now.day.unwrap_or(1);
    let mut age = now_year - year;
    if (now_month, now_day) < (month, day) {
        age -= 1;
    }
    if age < 0 {
        return None;
    }
    Some(age as f64)
}

fn multiple_birth_tokens(resource: &Value) -> Vec<String> {
    if let Some(value) = resource
        .get("multipleBirthBoolean")
        .and_then(|item| item.as_bool())
    {
        return vec![value.to_string()];
    }
    if resource
        .get("multipleBirthInteger")
        .and_then(|item| item.as_i64())
        .is_some()
    {
        return vec!["true".to_string()];
    }
    Vec::new()
}

fn near_match(resource: &Value, expected: &str) -> bool {
    Near::parse(expected).is_some_and(|near| near.matches(resource))
}

struct Span {
    start: f64,
    end: f64,
    exact: f64,
    system: Option<String>,
    code: Option<String>,
}

fn number_match(op: &str, values: &[f64], expected: &str) -> bool {
    let (prefix, number) = prefixed(op, expected);
    let Some(span) = number_span(number) else {
        return false;
    };
    values
        .iter()
        .any(|value| compare_number(prefix, *value, &span))
}

/// A search in a UCUM unit compares a stored UCUM value of the same dimension in canonical units.
/// Any other search compares the values in the unit of the search, as the index holds them.
fn quantity_match(op: &str, values: &[Span], expected: &str) -> bool {
    let (prefix, rest) = prefixed(op, expected);
    let Some((span, system, code)) = quantity_query(rest) else {
        return false;
    };
    let Some((unit, factor)) = code.as_deref().and_then(canonical_unit) else {
        return values.iter().any(|value| {
            unit_ok(value, system.as_deref(), code.as_deref()) && compare_span(prefix, value, &span)
        });
    };
    let ucum = system.as_deref() == Some(UCUM);
    let query = scaled(&span, factor);
    values.iter().any(|value| {
        if system.is_some() && value.system != system {
            return false;
        }
        let stored_factor = if value.code == code {
            factor
        } else if ucum {
            match value.code.as_deref().and_then(canonical_unit) {
                Some((stored, stored_factor)) if stored == unit => stored_factor,
                _ => return false,
            }
        } else {
            return false;
        };
        compare_span(prefix, &scaled(value, stored_factor), &query)
    })
}

/// Compares in the unit of the search only: a composite index holds each value in its own unit.
fn quantity_match_in_unit(values: &[Span], expected: &str) -> bool {
    let (prefix, rest) = prefixed("eq", expected);
    let Some((span, system, code)) = quantity_query(rest) else {
        return false;
    };
    values.iter().any(|value| {
        unit_ok(value, system.as_deref(), code.as_deref()) && compare_span(prefix, value, &span)
    })
}

fn numbers_of(items: &[refhir_fhirpath::Value]) -> Vec<f64> {
    items.iter().filter_map(as_f64).collect()
}

fn quantities_of(items: &[refhir_fhirpath::Value]) -> Vec<Span> {
    let mut spans = Vec::new();
    for item in items {
        match item {
            refhir_fhirpath::Value::Quantity { value, unit, .. } => {
                if let Ok(exact) = value.to_string().parse::<f64>() {
                    spans.push(point_span(exact, None, unit_code(unit)));
                }
            }
            refhir_fhirpath::Value::Integer(value) => {
                spans.push(point_span(*value as f64, None, None))
            }
            refhir_fhirpath::Value::Decimal { value, .. } => {
                if let Ok(exact) = value.to_string().parse::<f64>() {
                    spans.push(point_span(exact, None, None));
                }
            }
            refhir_fhirpath::Value::Node { json, .. } => spans.extend(spans_from_json(json)),
            _ => {}
        }
    }
    spans
}

fn spans_from_json(json: &Value) -> Vec<Span> {
    if json.get("low").is_some() || json.get("high").is_some() {
        let low = json.get("low").and_then(quantity_point);
        let high = json.get("high").and_then(quantity_point);
        let system = low
            .as_ref()
            .and_then(|item| item.1.clone())
            .or_else(|| high.as_ref().and_then(|item| item.1.clone()));
        let code = low
            .as_ref()
            .and_then(|item| item.2.clone())
            .or_else(|| high.as_ref().and_then(|item| item.2.clone()));
        return vec![Span {
            start: low.as_ref().map(|item| item.0).unwrap_or(f64::NEG_INFINITY),
            end: high.as_ref().map(|item| item.0).unwrap_or(f64::INFINITY),
            exact: low.as_ref().map(|item| item.0).unwrap_or(0.0),
            system,
            code,
        }];
    }
    quantity_point(json)
        .map(|(exact, system, code)| vec![point_span(exact, system, code)])
        .unwrap_or_default()
}

fn quantity_point(json: &Value) -> Option<(f64, Option<String>, Option<String>)> {
    let exact = json.get("value").and_then(as_json_f64)?;
    let system = json
        .get("system")
        .and_then(|value| value.as_str())
        .map(str::to_string);
    let code = json
        .get("code")
        .or_else(|| json.get("unit"))
        .and_then(|value| value.as_str())
        .map(str::to_string);
    Some((exact, system, code))
}

fn point_span(exact: f64, system: Option<String>, code: Option<String>) -> Span {
    Span {
        start: exact,
        end: exact,
        exact,
        system,
        code,
    }
}

fn unit_code(unit: &str) -> Option<String> {
    if unit.is_empty() || unit == "1" {
        None
    } else {
        Some(unit.to_string())
    }
}

fn unit_ok(value: &Span, system: Option<&str>, code: Option<&str>) -> bool {
    if let Some(code) = code {
        if value.code.as_deref() != Some(code) {
            return false;
        }
    }
    if let Some(system) = system {
        if value.system.as_deref() != Some(system) {
            return false;
        }
    }
    true
}

fn quantity_query(text: &str) -> Option<(Span, Option<String>, Option<String>)> {
    let mut parts = text.split('|');
    let number = parts.next()?;
    let second = parts.next();
    let third = parts.next();
    let (system, code) = match (second, third) {
        (None, _) => (None, None),
        (Some(system), Some(code)) => (empty_none(system), empty_none(code)),
        (Some(code), None) => {
            if code.contains("://") || code.starts_with("urn:") {
                (Some(code.to_string()), None)
            } else {
                (None, empty_none(code))
            }
        }
    };
    let span = number_span(number)?;
    Some((span, system, code))
}

fn number_span(text: &str) -> Option<Span> {
    let exact = text.parse::<f64>().ok()?;
    let decimals = text.split('.').nth(1).map(|part| part.len()).unwrap_or(0) as i32;
    let delta = 0.5 * 10f64.powi(-decimals);
    Some(Span {
        start: exact - delta,
        end: exact + delta,
        exact,
        system: None,
        code: None,
    })
}

fn compare_number(op: &str, value: f64, span: &Span) -> bool {
    compare_span(
        op,
        &Span {
            start: value,
            end: value,
            exact: value,
            system: None,
            code: None,
        },
        span,
    )
}

fn compare_span(op: &str, value: &Span, query: &Span) -> bool {
    match op {
        "eq" => value.start < query.end && value.end >= query.start,
        "ne" => !(value.start < query.end && value.end >= query.start),
        "gt" | "sa" => value.end > query.exact,
        "lt" | "eb" => value.start < query.exact,
        "ge" => value.end >= query.exact,
        "le" => value.start <= query.exact,
        "ap" => {
            let width = (query.exact.abs() * 0.1).max(query.end - query.start);
            (value.exact - query.exact).abs() <= width
        }
        _ => false,
    }
}

/// A stretch of time, in milliseconds since 1970: from where it starts up to where it stops, the
/// first moment after it. A period with no start begins at `NO_START` and one with no end ends at
/// `NO_END`, which lie beyond any moment a date can name.
type Range = (i64, i64);

const NO_START: i64 = i64::MIN;
const NO_END: i64 = i64::MAX;

/// Whether a stored range answers the prefix for the range the search value names. These are the
/// rules of R4 for a date search, on ranges:
///
/// - `eq` takes what lies wholly inside the value, and `ne` what does not;
/// - `gt` takes what reaches above the value, and `lt` what reaches below it;
/// - `ge` and `le` take those and what lies wholly inside the value;
/// - `sa` takes what lies wholly after the value, and `eb` what lies wholly before it;
/// - `ap` takes what overlaps it.
fn range_matches(prefix: &str, stored: Range, query: Range) -> bool {
    let inside = query.0 <= stored.0 && stored.1 <= query.1;
    match prefix {
        "eq" => inside,
        "ne" => !inside,
        "ap" => stored.0 < query.1 && stored.1 > query.0,
        "gt" => stored.1 > query.1,
        "sa" => stored.0 >= query.1,
        "lt" => stored.0 < query.0,
        "eb" => stored.1 <= query.0,
        "ge" => stored.1 > query.1 || inside,
        "le" => stored.0 < query.0 || inside,
        _ => false,
    }
}

/// Whether any of the stored ranges answers `expected`, a date after an optional prefix.
fn date_ranges_match(op: &str, stored: &[Range], expected: &str) -> bool {
    let (prefix, query) = prefixed(op, expected);
    let Some(query) = date_period(query) else {
        return false;
    };
    stored
        .iter()
        .any(|range| range_matches(prefix, *range, query))
}

fn prefixed<'a>(op: &'a str, expected: &'a str) -> (&'a str, &'a str) {
    let (prefix, rest) = split_prefix(expected);
    if prefix != "eq" || expected.starts_with("eq") {
        (prefix, rest)
    } else {
        (op, expected)
    }
}

/// The period a date, or a date and time, stands for, in milliseconds since 1970: from where it
/// starts to where the next one of the same width would. `1990` is the year, `1990-06-01` the day,
/// `1990-06-01T10:30` the minute, `...:00` the second and `...:00.5` the tenth of a second. A time
/// is taken to the zone it is written in, `Z` or an offset, and is UTC when it has none.
fn date_period(text: &str) -> Option<(i64, i64)> {
    const DAY: i64 = 86_400_000;
    let text = text.trim().trim_start_matches('@');
    // One grammar for the search and for the check of its value: a date the check refuses is not
    // one this reads, so a value cannot pass the check and then match nothing.
    if !is_date(text) {
        return None;
    }
    let (date, time) = text.split_once('T').unwrap_or((text, ""));
    let mut parts = date.split('-');
    let year: i32 = parts.next()?.parse().ok()?;
    let month = parts.next().and_then(|text| text.parse::<u8>().ok());
    let day = parts.next().and_then(|text| text.parse::<u8>().ok());
    let start_month = month.unwrap_or(1);
    let start = refhir_fhirpath::days_from_civil(year, start_month, day.unwrap_or(1)) * DAY;
    if time.is_empty() {
        let end = match (month, day) {
            (None, _) => refhir_fhirpath::days_from_civil(year + 1, 1, 1) * DAY,
            (Some(_), None) => {
                let (next_year, next_month) = if start_month == 12 {
                    (year + 1, 1)
                } else {
                    (year, start_month + 1)
                };
                refhir_fhirpath::days_from_civil(next_year, next_month, 1) * DAY
            }
            (Some(_), Some(_)) => start + DAY,
        };
        return Some((start, end));
    }
    let (clock, offset) = match time.find(['Z', '+', '-']) {
        Some(at) => (&time[..at], zone_offset(&time[at..])?),
        None => (time, 0),
    };
    let mut fields = clock.split(':');
    let hour: i64 = fields.next()?.parse().ok()?;
    let minute: Option<i64> = fields.next().and_then(|text| text.parse().ok());
    let seconds = fields.next();
    let (second, fraction) = match seconds {
        None => (None, None),
        Some(text) => match text.split_once('.') {
            Some((whole, fraction)) => (Some(whole.parse::<i64>().ok()?), Some(fraction)),
            None => (Some(text.parse::<i64>().ok()?), None),
        },
    };
    let millis = match fraction {
        None => 0,
        Some(digits) => format!("{digits:0<3}")[..3].parse::<i64>().ok()?,
    };
    // How long what is written lasts: its last place is the width of the period.
    let width = match (fraction, second, minute) {
        (Some(digits), _, _) => 10_i64.pow(3_u32.saturating_sub(digits.len() as u32)),
        (None, Some(_), _) => 1_000,
        (None, None, Some(_)) => 60_000,
        (None, None, None) => 3_600_000,
    };
    let start =
        start + ((hour * 60 + minute.unwrap_or(0)) * 60 + second.unwrap_or(0)) * 1_000 + millis
            - offset;
    Some((start, start + width))
}

/// What a date is ordered by under `_sort`: the moment it starts, as a number written to a fixed
/// width, so that the order of the text is the order of time. The text of a date is not: it is in
/// the zone it was written in, and `T23:30:00+01:00` is earlier than `T23:00:00Z`. `None` for text
/// that is no date.
pub(crate) fn date_sort_key(text: &str) -> Option<String> {
    // The year is four digits, so a moment is within 2.6e14 ms of 1970; this puts every one above
    // zero and below sixteen digits.
    const SHIFT: i64 = 1_000_000_000_000_000;
    let (start, _) = date_period(text)?;
    Some(format!("{:016}", start + SHIFT))
}

/// How far ahead of UTC a zone (`Z`, `+01:00`, `-05`) is, in milliseconds.
fn zone_offset(zone: &str) -> Option<i64> {
    if zone == "Z" {
        return Some(0);
    }
    let sign = if zone.starts_with('-') { -1 } else { 1 };
    let (hours, minutes) = zone[1..].split_once(':').unwrap_or((&zone[1..], "00"));
    let (hours, minutes): (i64, i64) = (hours.parse().ok()?, minutes.parse().ok()?);
    Some(sign * (hours * 60 + minutes) * 60_000)
}

fn split_prefix(query: &str) -> (&str, &str) {
    for prefix in ["eq", "ne", "gt", "lt", "ge", "le", "sa", "eb", "ap"] {
        if let Some(rest) = query.strip_prefix(prefix) {
            if rest.starts_with(|ch: char| ch.is_ascii_digit() || ch == '-' || ch == '.') {
                return (prefix, rest);
            }
        }
    }
    ("eq", query)
}

fn parse_ymd(text: &str) -> Option<(i32, u8, u8)> {
    let mut parts = text.split('-');
    let year = parts.next()?.parse().ok()?;
    let month = parts.next().and_then(|text| text.parse().ok()).unwrap_or(1);
    let day = parts.next().and_then(|text| text.parse().ok()).unwrap_or(1);
    Some((year, month, day))
}

const PREFIX_NOTE: &str = ", optionally after a prefix (eq, ne, gt, lt, ge, le, sa, eb or ap)";

/// What a value that fails to read may have meant, when `reads` says that is what it takes: a `+`
/// in a URL query is a space, which is easy to send by accident in a time zone.
fn read_hint(value: &str, reads: impl Fn(&str) -> bool) -> &'static str {
    if value.contains(' ') && reads(&value.replace(' ', "+")) {
        ". A + in a URL query reads as a space: write it %2B"
    } else {
        ""
    }
}

fn check_kind(kind: SearchKind, value: &str) -> Result<(), String> {
    match kind {
        SearchKind::Date => check_date(value),
        SearchKind::Number => check_number(value),
        SearchKind::Quantity => check_quantity(value),
        SearchKind::Token
        | SearchKind::String
        | SearchKind::Reference
        | SearchKind::Uri
        | SearchKind::Composite
        | SearchKind::Special => Ok(()),
    }
}

fn check_missing(value: &str) -> Result<(), String> {
    match value {
        "true" | "false" => Ok(()),
        _ => Err("expected true or false after :missing".into()),
    }
}

/// What `pr` in a `_filter` asks for: `true` for a resource that has a value, `false` for one that
/// has none. R4 says the values of a filter are never case sensitive.
pub(crate) fn present_operand(value: &str) -> Result<bool, String> {
    if value.eq_ignore_ascii_case("true") {
        Ok(true)
    } else if value.eq_ignore_ascii_case("false") {
        Ok(false)
    } else {
        Err("expected true or false after pr".into())
    }
}

fn check_of_type(value: &str) -> Result<(), String> {
    // The matcher reads three parts and no more, so a fourth would be dropped without a word.
    if value.split('|').count() == 3 {
        Ok(())
    } else {
        Err("expected system|code|value after :of-type".into())
    }
}

fn check_composite(parts: &[Part], value: &str) -> Result<(), String> {
    let pieces: Vec<&str> = value.split('$').collect();
    if pieces.len() != parts.len() {
        return Err(format!(
            "expected {} values separated by $, one for each component",
            parts.len()
        ));
    }
    pieces
        .into_iter()
        .zip(parts)
        .try_for_each(|(piece, part)| check_kind(part.kind, piece))
}

fn is_date_value(value: &str) -> bool {
    is_date(split_prefix(value).1)
}

fn is_number_value(value: &str) -> bool {
    is_decimal(split_prefix(value).1)
}

/// `number`, `number|code` or `number|system|code`, after an optional prefix.
fn is_quantity_value(value: &str) -> bool {
    let mut parts = split_prefix(value).1.split('|');
    is_decimal(parts.next().unwrap_or("")) && parts.count() <= 2
}

fn check_date(value: &str) -> Result<(), String> {
    if is_date_value(value) {
        return Ok(());
    }
    Err(format!(
        "expected a date such as 2020, 2020-01, 2020-01-31 or 2020-01-31T10:30:00Z{PREFIX_NOTE}{}",
        read_hint(value, is_date_value)
    ))
}

fn check_number(value: &str) -> Result<(), String> {
    if is_number_value(value) {
        return Ok(());
    }
    Err(format!(
        "expected a number{PREFIX_NOTE}{}",
        read_hint(value, is_number_value)
    ))
}

fn check_quantity(value: &str) -> Result<(), String> {
    if is_quantity_value(value) {
        return Ok(());
    }
    Err(format!(
        "expected number, number|code or number|system|code{PREFIX_NOTE}{}",
        read_hint(value, is_quantity_value)
    ))
}

fn check_near(value: &str) -> Result<(), String> {
    let mut parts = value.split('|');
    let place = parts.next().is_some_and(is_decimal) && parts.next().is_some_and(is_decimal);
    // The distance is optional, and an empty one means the default.
    let distance = parts
        .next()
        .is_none_or(|text| text.is_empty() || is_decimal(text));
    if place && distance {
        return Ok(());
    }
    Err("expected latitude|longitude, optionally followed by |distance and |units".into())
}

/// A number as FHIR writes one, with an optional exponent. Rust reads more than that (`inf`,
/// `NaN`), and a number that overflows is no number to compare with, so those are refused.
fn is_decimal(text: &str) -> bool {
    text.bytes()
        .all(|byte| byte.is_ascii_digit() || matches!(byte, b'+' | b'-' | b'.' | b'e' | b'E'))
        && text.parse::<f64>().is_ok_and(f64::is_finite)
}

/// `YYYY`, `YYYY-MM`, `YYYY-MM-DD`, or a day with a time after a `T`: see `is_time`. The month and
/// the day must exist, in that year.
fn is_date(text: &str) -> bool {
    let (date, time) = match text.split_once('T') {
        Some((date, time)) => (date, Some(time)),
        None => (text, None),
    };
    let mut parts = date.split('-');
    // R4 has no year 0: a year is 0001 to 9999, as the validator reads the same value.
    let Some(year) = parts
        .next()
        .and_then(|part| digits(part, 4))
        .filter(|year| *year >= 1)
    else {
        return false;
    };
    let month = match parts.next() {
        None => None,
        Some(part) => match digits(part, 2) {
            Some(month @ 1..=12) => Some(month),
            _ => return false,
        },
    };
    let day = match (month, parts.next()) {
        (_, None) => None,
        (Some(month), Some(part)) => match digits(part, 2) {
            Some(day)
                if (1..=u32::from(days_in_month(year as i32, month as u8))).contains(&day) =>
            {
                Some(day)
            }
            _ => return false,
        },
        (None, Some(_)) => return false,
    };
    if parts.next().is_some() {
        return false;
    }
    match time {
        None => true,
        Some(time) => day.is_some() && is_time(time),
    }
}

/// `hh`, `hh:mm`, `hh:mm:ss` or `hh:mm:ss.fff`, then optionally `Z`, `+hh`, `+hh:mm`, `-hh` or
/// `-hh:mm`.
fn is_time(text: &str) -> bool {
    let (clock, zone) = match text.find(['Z', '+', '-']) {
        Some(at) => text.split_at(at),
        None => (text, ""),
    };
    let mut parts = clock.split(':');
    // The first part is there even when the clock is empty, and then it is not two digits.
    if !digits_up_to(parts.next().unwrap_or(""), 2, 23) {
        return false;
    }
    if let Some(minute) = parts.next() {
        if !digits_up_to(minute, 2, 59) {
            return false;
        }
    }
    if let Some(second) = parts.next() {
        let (whole, fraction) = second.split_once('.').unwrap_or((second, "0"));
        let fraction_ok =
            !fraction.is_empty() && fraction.bytes().all(|byte| byte.is_ascii_digit());
        // 60 is a leap second.
        if !digits_up_to(whole, 2, 60) || !fraction_ok {
            return false;
        }
    }
    if parts.next().is_some() {
        return false;
    }
    match zone.strip_prefix(['+', '-']) {
        Some(offset) => {
            let (hours, minutes) = offset.split_once(':').unwrap_or((offset, "00"));
            digits_up_to(hours, 2, 23) && digits_up_to(minutes, 2, 59)
        }
        None => zone.is_empty() || zone == "Z",
    }
}

/// Whether `text` is exactly `width` ASCII digits that make a number no greater than `max`.
fn digits_up_to(text: &str, width: usize, max: u32) -> bool {
    digits(text, width).is_some_and(|number| number <= max)
}

/// `text` as a number, when it is exactly `width` ASCII digits.
fn digits(text: &str, width: usize) -> Option<u32> {
    if text.len() == width && text.bytes().all(|byte| byte.is_ascii_digit()) {
        text.parse().ok()
    } else {
        None
    }
}

fn as_f64(item: &refhir_fhirpath::Value) -> Option<f64> {
    match item {
        refhir_fhirpath::Value::Integer(value) => Some(*value as f64),
        refhir_fhirpath::Value::Decimal { value, .. } => value.to_string().parse().ok(),
        refhir_fhirpath::Value::Quantity { value, .. } => value.to_string().parse().ok(),
        refhir_fhirpath::Value::String(text) => text.parse().ok(),
        refhir_fhirpath::Value::Node { json, .. } => as_json_f64(json),
        _ => None,
    }
}

fn as_json_f64(json: &Value) -> Option<f64> {
    json.as_f64()
        .or_else(|| json.as_i64().map(|value| value as f64))
        .or_else(|| json.get("value").and_then(|value| value.as_f64()))
        .or_else(|| {
            json.get("value")
                .and_then(|value| value.as_i64())
                .map(|value| value as f64)
        })
}

fn empty_none(text: &str) -> Option<String> {
    if text.is_empty() {
        None
    } else {
        Some(text.to_string())
    }
}

fn token_json(json: &Value) -> Vec<String> {
    if json.as_bool().is_some() {
        return boolean_tokens(json, &[]);
    }
    if json.get("value").and_then(|item| item.as_str()).is_some() {
        return identifier_tokens(json, &[]);
    }
    if json.get("coding").is_some() || json.get("code").is_some() {
        return coding_tokens(json, &[]);
    }
    string_tokens(json, &[])
}

fn string_json(json: &Value) -> Vec<String> {
    if json.get("family").is_some() || json.get("given").is_some() || json.get("text").is_some() {
        let names = name_strings(json, &[]);
        if !names.is_empty() {
            return names;
        }
    }
    string_tokens(json, &[])
}

/// The stretch of time each date in a resource stands for: a date or a time is the period it is
/// written to, and a `Period` is the range from where its `start` begins to where its `end` stops.
/// A Period with no `end` has not ended and one with no `start` has no beginning, so each runs
/// without limit that way; one with neither says nothing, and so does a value that is not a date,
/// and a Period that ends before it starts.
fn date_ranges(expr: &Expr, resource: &Value, path_model: &Model, host: &dyn Host) -> Vec<Range> {
    // A plain path of members is read straight from the JSON, as `path_strings` reads it.
    if let Some(found) = refhir_fhirpath::member_values(expr, resource, path_model) {
        return found.into_iter().flat_map(date_ranges_json).collect();
    }
    eval_items(expr, resource, path_model, host)
        .iter()
        .flat_map(item_date_ranges)
        .collect()
}

fn item_date_ranges(item: &refhir_fhirpath::Value) -> Vec<Range> {
    match item {
        refhir_fhirpath::Value::Node { json, .. } => date_ranges_json(json),
        other => encode_value(SearchKind::Date, other)
            .iter()
            .filter_map(|text| date_period(text))
            .collect(),
    }
}

/// `path_strings` and `date_ranges` of a date expression, from one evaluation.
fn date_reads(
    expr: &Expr,
    resource: &Value,
    path_model: &Model,
    host: &dyn Host,
) -> (Vec<String>, Vec<Range>) {
    if let Some(found) = refhir_fhirpath::member_values(expr, resource, path_model) {
        let texts = found.iter().flat_map(|json| date_json(json)).collect();
        let ranges = found.into_iter().flat_map(date_ranges_json).collect();
        return (texts, ranges);
    }
    let items = eval_items(expr, resource, path_model, host);
    let texts = items
        .iter()
        .flat_map(|item| encode_value(SearchKind::Date, item))
        .collect();
    let ranges = items.iter().flat_map(item_date_ranges).collect();
    (texts, ranges)
}

fn date_ranges_json(json: &Value) -> Vec<Range> {
    if let Some(text) = json.as_str() {
        return date_period(text).into_iter().collect();
    }
    let bound = |name: &str| json.get(name).and_then(|item| item.as_str());
    let (start, end) = (bound("start"), bound("end"));
    if start.is_none() && end.is_none() {
        return Vec::new();
    }
    // A bound that is no date leaves the whole period unreadable, and it matches nothing.
    let low = match start {
        Some(text) => match date_period(text) {
            Some((low, _)) => low,
            None => return Vec::new(),
        },
        None => NO_START,
    };
    let high = match end {
        Some(text) => match date_period(text) {
            Some((_, high)) => high,
            None => return Vec::new(),
        },
        None => NO_END,
    };
    // A period that ends before it starts (R4 refuses one, `per-1`) is no stretch of time.
    if low >= high {
        return Vec::new();
    }
    vec![(low, high)]
}

fn date_json(json: &Value) -> Vec<String> {
    if let Some(text) = json.as_str() {
        return vec![text.to_string()];
    }
    let mut values = Vec::new();
    if let Some(start) = json.get("start").and_then(|item| item.as_str()) {
        values.push(start.to_string());
    }
    if let Some(end) = json.get("end").and_then(|item| item.as_str()) {
        values.push(end.to_string());
    }
    values
}

fn token_rows(index: &IndexId, id: &str, tokens: &[String]) -> Vec<(IndexId, Vec<u8>)> {
    tokens
        .iter()
        .map(|token| (index.clone(), token_key(token, id)))
        .collect()
}

fn string_rows(index: &IndexId, id: &str, values: &[String]) -> Vec<(IndexId, Vec<u8>)> {
    values
        .iter()
        .map(|value| (index.clone(), string_key(value, id)))
        .collect()
}

fn identifier_tokens(resource: &Value, path: &[String]) -> Vec<String> {
    let mut tokens = Vec::new();
    for node in nodes_at(resource, path) {
        let Some(value) = node.get("value").and_then(|item| item.as_str()) else {
            continue;
        };
        tokens.push(value.to_string());
        if let Some(system) = node.get("system").and_then(|item| item.as_str()) {
            tokens.push(format!("{system}|{value}"));
        }
    }
    tokens
}

fn coding_tokens(resource: &Value, path: &[String]) -> Vec<String> {
    let mut tokens = Vec::new();
    for node in nodes_at(resource, path) {
        if let Some(codings) = node.get("coding").and_then(|item| item.as_array()) {
            for coding in codings {
                push_coding(&mut tokens, coding);
            }
            continue;
        }
        push_coding(&mut tokens, node);
    }
    tokens
}

fn push_coding(tokens: &mut Vec<String>, node: &Value) {
    let Some(code) = node.get("code").and_then(|item| item.as_str()) else {
        return;
    };
    tokens.push(code.to_string());
    if let Some(system) = node.get("system").and_then(|item| item.as_str()) {
        tokens.push(format!("{system}|{code}"));
    }
}

fn boolean_tokens(resource: &Value, path: &[String]) -> Vec<String> {
    nodes_at(resource, path)
        .into_iter()
        .filter_map(|node| node.as_bool())
        .map(|value| {
            if value {
                "true".to_string()
            } else {
                "false".to_string()
            }
        })
        .collect()
}

fn string_tokens(resource: &Value, path: &[String]) -> Vec<String> {
    nodes_at(resource, path)
        .into_iter()
        .filter_map(|node| node.as_str().map(|text| text.to_string()))
        .collect()
}

fn name_strings(resource: &Value, path: &[String]) -> Vec<String> {
    let mut parts = Vec::new();
    for node in nodes_at(resource, path) {
        let Some(name) = node.as_object() else {
            continue;
        };
        if let Some(family) = name.get("family").and_then(|value| value.as_str()) {
            parts.push(family.to_string());
        }
        if let Some(text) = name.get("text").and_then(|value| value.as_str()) {
            parts.push(text.to_string());
        }
        if let Some(given) = name.get("given").and_then(|value| value.as_array()) {
            for item in given {
                if let Some(text) = item.as_str() {
                    parts.push(text.to_string());
                }
            }
        }
    }
    parts
}

/// The references a node holds, as a reference parameter indexes and matches them. A `#id` names
/// a resource contained in the one that holds it, which is not a record of its own (R4 references
/// 2.3.0.4): it is no value of the parameter, so nothing is indexed for it and `_include` does not
/// follow it.
fn reference_tokens(resource: &Value, path: &[String]) -> Vec<String> {
    nodes_at(resource, path)
        .into_iter()
        .filter_map(|node| {
            node.get("reference")
                .and_then(|item| item.as_str())
                .or_else(|| node.as_str())
                .filter(|text| !text.starts_with('#'))
                .map(|text| text.to_string())
        })
        .collect()
}

fn nodes_at<'a>(root: &'a Value, path: &[String]) -> Vec<&'a Value> {
    let mut current = vec![root];
    for segment in path {
        let mut next = Vec::new();
        for value in current {
            match value {
                Value::Array(items) => {
                    for item in items {
                        if let Some(child) = item.get(segment) {
                            next.push(child);
                        }
                    }
                }
                other => {
                    if let Some(child) = other.get(segment) {
                        next.push(child);
                    }
                }
            }
        }
        current = next;
    }
    let mut flat = Vec::new();
    for value in current {
        if let Value::Array(items) = value {
            flat.extend(items.iter());
        } else {
            flat.push(value);
        }
    }
    flat
}

/// The member paths of `expr` that start at the resource type `base`, below it, with the type a
/// cast narrows each to; see [`Extractor::read_paths`].
fn rooted_paths(expr: &Expr, base: &str, out: &mut Vec<(String, Option<String>)>) {
    let mut chains = Vec::new();
    member_chains(expr, &mut chains);
    for (chain, cast) in chains {
        if chain.first().map(String::as_str) == Some(base) && chain.len() > 1 {
            out.push((chain[1..].join("."), cast));
        }
    }
}

/// The member paths of `expr` read from the node it is evaluated on (a composite's part, read
/// from its focus): `code`, `value.as(Quantity)`. A path that reads the node itself is empty.
fn relative_paths(expr: &Expr, out: &mut Vec<(String, Option<String>)>) {
    let mut chains = Vec::new();
    member_chains(expr, &mut chains);
    for (chain, cast) in chains {
        out.push((chain.join("."), cast));
    }
}

/// Every chain of members in `expr` that reads from a name (or `$this`), with the cast that
/// narrows its last member. A function keeps the chain it is called on (`telecom.where(..)` reads
/// `telecom`) and its arguments, read from what it filters, are left out: they choose among what
/// the chain reads, they do not read further.
fn member_chains(expr: &Expr, out: &mut Vec<(Vec<String>, Option<String>)>) {
    if let Some(chain) = chain_of(expr) {
        out.push(chain);
        return;
    }
    match expr {
        Expr::Binary(_, left, right) => {
            member_chains(left, out);
            member_chains(right, out);
        }
        Expr::Unary(_, inner) | Expr::Is(inner, _) => member_chains(inner, out),
        Expr::Call {
            focus: Some(focus), ..
        } => member_chains(focus, out),
        _ => {}
    }
}

fn chain_of(expr: &Expr) -> Option<(Vec<String>, Option<String>)> {
    match expr {
        Expr::Ident(name) | Expr::TypeName(name) => Some((vec![name.clone()], None)),
        Expr::This => Some((Vec::new(), None)),
        Expr::Member(inner, name) => {
            let (mut chain, _) = chain_of(inner)?;
            chain.push(name.clone());
            Some((chain, None))
        }
        Expr::Index(inner, _) => chain_of(inner),
        Expr::As(inner, type_name) => {
            let (chain, _) = chain_of(inner)?;
            Some((chain, Some(simple_type(type_name))))
        }
        Expr::Call {
            focus: Some(focus),
            name,
            args,
            ..
        } => {
            let (mut chain, cast) = chain_of(focus)?;
            match name.as_str() {
                "as" | "ofType" => {
                    let type_name = match args.first() {
                        Some(Expr::Ident(type_name) | Expr::TypeName(type_name)) => {
                            Some(simple_type(type_name))
                        }
                        _ => None,
                    };
                    Some((chain, type_name))
                }
                "extension" => {
                    chain.push("extension".to_string());
                    Some((chain, None))
                }
                _ => Some((chain, cast)),
            }
        }
        _ => None,
    }
}

/// `FHIR.Quantity` is `Quantity`.
fn simple_type(name: &str) -> String {
    name.rsplit('.').next().unwrap_or(name).to_string()
}

/// The JSON files of the R4 package in `fixtures/r4` whose names start with `prefix`.
#[cfg(test)]
pub(crate) fn r4_fixtures(prefix: &str) -> Vec<Value> {
    let dir = std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/r4"));
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("");
        if name.starts_with(prefix) && name.ends_with(".json") {
            found.push(serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap());
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use refhir_fhirpath::{EmptyHost, Model};
    use serde_json::{json, Value};

    use refhir_types::{string_key, token_interval, IndexId};

    use super::{compile_parameter, date_probe, number_match, Probe, ReferenceId};

    /// Whether a stored date, as the text it was written as, answers `expected`.
    fn date_match(op: &str, stored: &str, expected: &str) -> bool {
        let stored: Vec<super::Range> = super::date_period(stored).into_iter().collect();
        super::date_ranges_match(op, &stored, expected)
    }

    #[test]
    fn every_r4_search_parameter_compiles() {
        let parameters = super::r4_fixtures("SearchParameter-");
        assert!(parameters.len() > 1000);
        let mut kinds = BTreeMap::new();
        for parameter in &parameters {
            let url = parameter["url"].as_str().unwrap().to_string();
            let param_type = parameter["type"].as_str().unwrap().to_string();
            kinds.entry(url).or_insert(param_type);
        }
        let mut failed = Vec::new();
        for parameter in &parameters {
            if compile_parameter(parameter, &kinds).is_none() {
                failed.push(format!(
                    "{} {} {}",
                    parameter["code"].as_str().unwrap_or(""),
                    parameter["type"].as_str().unwrap_or(""),
                    parameter["expression"].as_str().unwrap_or("")
                ));
            }
        }
        assert!(failed.is_empty(), "{}", failed.join("\n"));
    }

    #[test]
    fn number_equality_uses_decimal_precision() {
        assert!(number_match("eq", &[100.0], "100"));
        assert!(number_match("eq", &[99.5], "100"));
        assert!(!number_match("eq", &[100.5], "100"));
        assert!(number_match("eq", &[100.0], "100.00"));
        assert!(!number_match("eq", &[100.01], "100.00"));
        assert!(number_match("gt", &[100.1], "100"));
        assert!(!number_match("gt", &[100.0], "100"));
    }

    #[test]
    fn number_and_quantity_prefixes_use_an_index_range() {
        let host = EmptyHost;
        let model = Model::new();
        let number = compile_parameter(
            &json!({
                "code": "probability",
                "type": "number",
                "expression": "RiskAssessment.prediction.probabilityDecimal"
            }),
            &BTreeMap::new(),
        )
        .unwrap();
        let above = json!({"resourceType": "RiskAssessment", "prediction": [{"probabilityDecimal": 100.1}]});
        let equal = json!({"resourceType": "RiskAssessment", "prediction": [{"probabilityDecimal": 100.0}]});
        let index = IndexId::new("RiskAssessment/probability");
        let above_key = &number.keys(&above, "a", &index, &model, &host)[0].1;
        let equal_key = &number.keys(&equal, "b", &index, &model, &host)[0].1;
        let Probe::Range(interval) = number.probe("gt100") else {
            panic!("gt100 should be a range");
        };
        assert!(interval.contains(above_key));
        assert!(!interval.contains(equal_key));

        let quantity = compile_parameter(
            &json!({
                "code": "value-quantity",
                "type": "quantity",
                "expression": "Observation.valueQuantity"
            }),
            &BTreeMap::new(),
        )
        .unwrap();
        let resource = json!({
            "resourceType": "Observation",
            "valueQuantity": {"value": 5.4, "system": "http://unitsofmeasure.org", "code": "mg"}
        });
        assert!(quantity.matches(&resource, "5.4||mg", &model, &host));
        let keys = quantity.keys(
            &resource,
            "o1",
            &IndexId::new("Observation/value-quantity"),
            &model,
            &host,
        );
        assert_eq!(keys.len(), 1, "quantity was not indexed");
        let key = &keys[0].1;
        let ucum = "|http://unitsofmeasure.org|mg";
        let Probe::Range(interval) = quantity.probe(&format!("gt5{ucum}")) else {
            panic!("gt5{ucum} should be a range");
        };
        assert!(interval.contains(key));
        let Probe::Range(low) = quantity.probe(&format!("gt6{ucum}")) else {
            panic!("gt6{ucum} should be a range");
        };
        assert!(!low.contains(key));
    }

    #[test]
    fn quantity_requires_the_code_when_one_is_given() {
        let host = EmptyHost;
        let model = Model::new();
        let parameter = json!({
            "code": "value-quantity",
            "type": "quantity",
            "expression": "Observation.valueQuantity"
        });
        let extractor = compile_parameter(&parameter, &BTreeMap::new()).unwrap();
        let resource = json!({
            "resourceType": "Observation",
            "valueQuantity": {"value": 5.4, "system": "http://unitsofmeasure.org", "code": "mg"}
        });
        assert!(extractor.matches(&resource, "5.4|http://unitsofmeasure.org|mg", &model, &host));
        assert!(extractor.matches(&resource, "5.4||mg", &model, &host));
        assert!(!extractor.matches(&resource, "5.4||g", &model, &host));
    }

    #[test]
    fn composite_matches_one_item() {
        let host = EmptyHost;
        let model = Model::new();
        let mut kinds = BTreeMap::new();
        kinds.insert(
            "http://example.org/SearchParameter/code".to_string(),
            "token".to_string(),
        );
        kinds.insert(
            "http://example.org/SearchParameter/value".to_string(),
            "token".to_string(),
        );
        let parameter = json!({
            "code": "code-value",
            "type": "composite",
            "expression": "Observation.component",
            "component": [
                {"definition": "http://example.org/SearchParameter/code", "expression": "code"},
                {"definition": "http://example.org/SearchParameter/value", "expression": "value"}
            ]
        });
        let extractor = compile_parameter(&parameter, &kinds).unwrap();
        let resource = json!({
            "resourceType": "Observation",
            "component": [
                {"code": {"coding": [{"code": "a"}]}, "value": {"coding": [{"code": "1"}]}},
                {"code": {"coding": [{"code": "b"}]}, "value": {"coding": [{"code": "2"}]}}
            ]
        });
        assert!(!extractor.matches(&resource, "a$2", &model, &host));
        assert!(extractor.matches(&resource, "b$2", &model, &host));
    }

    /// A composite of a token `code` and a `kind` read from `amount`, on each component.
    fn pair_composite(kind: &str) -> super::Extractor {
        let mut kinds = BTreeMap::new();
        kinds.insert(
            "http://example.org/sp/code".to_string(),
            "token".to_string(),
        );
        kinds.insert("http://example.org/sp/amount".to_string(), kind.to_string());
        compile_parameter(
            &json!({
                "code": "code-amount",
                "type": "composite",
                "expression": "Observation.component",
                "component": [
                    {"definition": "http://example.org/sp/code", "expression": "code"},
                    {"definition": "http://example.org/sp/amount", "expression": "amount"}
                ]
            }),
            &kinds,
        )
        .unwrap()
    }

    fn with_amounts(amounts: &[Value]) -> Value {
        let component: Vec<Value> = amounts
            .iter()
            .map(|amount| {
                json!({"code": {"coding": [{"system": "http://loinc.org", "code": "72514-3"}]},
                    "amount": amount})
            })
            .collect();
        json!({"resourceType": "Observation", "component": component})
    }

    /// `:missing` and `pr` go by the first component, which can be a number or a quantity too.
    #[test]
    fn a_composite_has_a_value_when_its_first_component_has_one() {
        let model = Model::new();
        for (kind, amount) in [
            ("number", json!(0.4)),
            ("quantity", json!({"value": 72, "code": "/min"})),
            ("date", json!("2026-12-28")),
        ] {
            let kinds = BTreeMap::from([
                (
                    "http://example.org/sp/code".to_string(),
                    "token".to_string(),
                ),
                ("http://example.org/sp/amount".to_string(), kind.to_string()),
            ]);
            let extractor = compile_parameter(
                &json!({
                    "code": "amount-code",
                    "type": "composite",
                    "expression": "Observation.component",
                    "component": [
                        {"definition": "http://example.org/sp/amount", "expression": "amount"},
                        {"definition": "http://example.org/sp/code", "expression": "code"}
                    ]
                }),
                &kinds,
            )
            .unwrap();
            let mut without = with_amounts(&[json!(null)]);
            without["component"][0]
                .as_object_mut()
                .unwrap()
                .remove("amount");
            assert!(
                extractor.has_value(&with_amounts(&[amount]), &model, &EmptyHost),
                "{kind}"
            );
            assert!(!extractor.has_value(&without, &model, &EmptyHost), "{kind}");
        }
    }

    /// Checks that every stored value a query matches has a key in the ranges its probe reads, and
    /// that a proven query reads no key of a value it does not match. Returns how many proven reads
    /// there were.
    fn pair_probe_holds_every_match(kind: &str, stored: &[Value], queries: &[String]) -> usize {
        let host = EmptyHost;
        let model = Model::new();
        let extractor = pair_composite(kind);
        let index = IndexId::new("Observation/code-amount");
        let (mut matched, mut proven) = (0, 0);
        for amount in stored {
            let resource = with_amounts(std::slice::from_ref(amount));
            let keys: Vec<Vec<u8>> = extractor
                .keys(&resource, "o1", &index, &model, &host)
                .into_iter()
                .map(|(_, key)| key)
                .collect();
            for query in queries {
                let Probe::Pairs(ranges) = extractor.probe(query) else {
                    panic!("{query} does not read pair keys");
                };
                let read = keys
                    .iter()
                    .any(|key| ranges.iter().any(|range| range.contains(key)));
                let matches = extractor.matches(&resource, query, &model, &host);
                if matches {
                    matched += 1;
                    assert!(read, "{query} matches {amount} but reads none of its keys");
                }
                if read && extractor.index_proves(query) {
                    proven += 1;
                    assert!(
                        matches,
                        "{query} is proven and reads {amount}, which it does not match"
                    );
                }
            }
        }
        assert!(
            matched > queries.len(),
            "too few matches to test: {matched}"
        );
        proven
    }

    fn pair_queries(values: &[&str], ops: &[&str], tokens: &[&str], units: &[&str]) -> Vec<String> {
        let mut queries = Vec::new();
        for token in tokens {
            for op in ops {
                for value in values {
                    for unit in units {
                        queries.push(format!("{token}${op}{value}{unit}"));
                    }
                }
            }
        }
        queries
    }

    const PAIR_OPS: [&str; 9] = ["", "eq", "gt", "lt", "ge", "le", "sa", "eb", "ap"];
    const PAIR_TOKENS: [&str; 2] = ["http://loinc.org|72514-3", "72514-3"];

    #[test]
    fn a_quantity_probe_reads_every_match_and_a_proven_one_reads_nothing_else() {
        let host = EmptyHost;
        let model = Model::new();
        let extractor = compile_parameter(
            &json!({"code": "value-quantity", "type": "quantity", "expression": "Observation.valueQuantity"}),
            &BTreeMap::new(),
        )
        .unwrap();
        let index = IndexId::new("Observation/value-quantity");
        let ucum = |value: f64, code: &str| json!({"value": value, "system": crate::spatial::UCUM, "code": code});
        let mut stored = Vec::new();
        for value in [
            0.0, 0.08, 72.0, 79.999, 80.0, 80.001, 88.0, 176.37, 80000.0, 85000.0,
        ] {
            for code in ["kg", "g", "mg", "[lb_av]", "mm[Hg]", "{score}"] {
                stored.push(ucum(value, code));
            }
            stored.push(json!({"value": value, "unit": "kg"}));
            stored.push(json!({"value": value, "system": "http://example.org", "code": "kg"}));
            stored.push(json!({"value": value, "code": "g"}));
            stored.push(json!({"value": value, "system": "http://example.org", "code": "{score}"}));
            stored.push(json!({"low": ucum(value, "kg"), "high": ucum(value + 9.0, "kg")}));
            stored.push(json!({"low": ucum(value, "g")}));
            stored.push(json!({"high": ucum(value - 90.0, "kg")}));
            stored.push(json!({"low": ucum(value + 9.0, "kg"), "high": ucum(value, "kg")}));
        }
        let mut queries = Vec::new();
        for op in ["", "eq", "gt", "lt", "ge", "le", "sa", "eb", "ap"] {
            for value in ["80", "80.0", "80000", "176.37"] {
                for unit in [
                    "",
                    "|http://unitsofmeasure.org|kg",
                    "|http://unitsofmeasure.org|g",
                    "|http://unitsofmeasure.org|[lb_av]",
                    "|http://unitsofmeasure.org|mm[Hg]",
                    "|http://unitsofmeasure.org|{score}",
                    "||kg",
                    "||g",
                    "||{score}",
                    "|http://example.org|kg",
                ] {
                    queries.push(format!("{op}{value}{unit}"));
                }
            }
        }
        let (mut matched, mut proven) = (0, 0);
        for amount in &stored {
            let resource = json!({"resourceType": "Observation", "valueQuantity": amount});
            let keys = extractor.keys(&resource, "o1", &index, &model, &host);
            assert_eq!(keys.len(), 1, "{amount}");
            for query in &queries {
                let ranges = match extractor.probe(query) {
                    Probe::Range(range) => vec![range],
                    Probe::Ranges(ranges) => ranges,
                    _ => panic!("{query} is not a range"),
                };
                let read = ranges.iter().any(|range| range.contains(&keys[0].1));
                let matches = extractor.matches(&resource, query, &model, &host);
                // A range is keyed at one point, so `eq` can match it elsewhere.
                if matches && amount.get("value").is_some() {
                    matched += 1;
                    assert!(read, "{query} matches {amount} but does not read it");
                }
                if read && extractor.index_proves(query) {
                    proven += 1;
                    assert!(
                        matches,
                        "{query} is proven and reads {amount}, which it does not match"
                    );
                }
            }
        }
        assert!(
            matched > queries.len(),
            "too few matches to test: {matched}"
        );
        assert!(
            proven > queries.len(),
            "too few proven reads to test: {proven}"
        );
    }

    #[test]
    fn only_a_quantity_search_in_the_ucum_system_is_proven() {
        let extractor = compile_parameter(
            &json!({"code": "value-quantity", "type": "quantity", "expression": "Observation.valueQuantity"}),
            &BTreeMap::new(),
        )
        .unwrap();
        for query in [
            "gt0.635|http://unitsofmeasure.org|ug/mL",
            "5|http://unitsofmeasure.org|kg",
            "le5|http://unitsofmeasure.org|{score}",
            "gt5|http://unitsofmeasure.org|mm[Hg]",
        ] {
            assert!(extractor.index_proves(query), "{query}");
        }
        for query in [
            "gt5",
            "gt5||kg",
            "gt5|http://example.org|kg",
            "ap5|http://unitsofmeasure.org|kg",
            "ne5|http://unitsofmeasure.org|kg",
            "gt5|http://unitsofmeasure.org|",
        ] {
            assert!(!extractor.index_proves(query), "{query}");
        }
    }

    #[test]
    fn a_search_in_a_ucum_unit_compares_ucum_values_in_canonical_units() {
        let host = EmptyHost;
        let model = Model::new();
        let extractor = compile_parameter(
            &json!({"code": "value-quantity", "type": "quantity", "expression": "Observation.valueQuantity"}),
            &BTreeMap::new(),
        )
        .unwrap();
        const UCUM: &str = crate::spatial::UCUM;
        let weight =
            |amount: Value| json!({"resourceType": "Observation", "valueQuantity": amount});
        let grams = weight(json!({"value": 85000, "system": UCUM, "code": "g"}));
        let pounds = weight(json!({"value": 190, "system": UCUM, "code": "[lb_av]"}));
        let text = weight(json!({"value": 85000, "unit": "g"}));
        let pressure = weight(json!({"value": 90, "system": UCUM, "code": "mm[Hg]"}));
        let kg = "|http://unitsofmeasure.org|kg";
        assert!(extractor.matches(&grams, &format!("gt80{kg}"), &model, &host));
        assert!(extractor.matches(&pounds, &format!("gt80{kg}"), &model, &host));
        assert!(!extractor.matches(&pounds, &format!("gt90{kg}"), &model, &host));
        assert!(extractor.matches(&grams, &format!("ap80{kg}"), &model, &host));
        assert!(extractor.matches(&grams, &format!("85{kg}"), &model, &host));
        assert!(!extractor.matches(&text, &format!("gt80{kg}"), &model, &host));
        assert!(!extractor.matches(&grams, "gt80||kg", &model, &host));
        assert!(!extractor.matches(&pressure, &format!("gt80{kg}"), &model, &host));
        assert!(extractor.matches(
            &pressure,
            "gt80|http://unitsofmeasure.org|mm[Hg]",
            &model,
            &host
        ));
    }

    #[test]
    fn a_unit_with_an_exponent_out_of_range_is_not_a_ucum_unit() {
        let host = EmptyHost;
        let model = Model::new();
        let extractor = compile_parameter(
            &json!({"code": "value-quantity", "type": "quantity", "expression": "Observation.valueQuantity"}),
            &BTreeMap::new(),
        )
        .unwrap();
        const UCUM: &str = crate::spatial::UCUM;
        let started = std::time::Instant::now();
        for code in ["g2147483647", "kg10", "mg-10"] {
            let stored = json!({"resourceType": "Observation",
                "valueQuantity": {"value": 5, "system": UCUM, "code": code}});
            let query = format!("5|{UCUM}|{code}");
            assert!(extractor.matches(&stored, &query, &model, &host), "{code}");
            assert!(!extractor.matches(&stored, &format!("5|{UCUM}|g"), &model, &host));
            let _ = super::quantity_probe(&query);
        }
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
    }

    #[test]
    fn a_quantity_pair_probe_reads_every_value_that_matches() {
        let point = |value: f64, unit: &str| json!({"value": value, "unit": unit, "system": "http://unitsofmeasure.org", "code": unit});
        let mut stored = Vec::new();
        for value in [
            -3.0, 0.0, 0.5, 4.0, 4.99, 5.0, 5.004, 5.005, 5.0051, 5.01, 5.5, 6.0, 10.0, 100.0,
        ] {
            stored.push(point(value, "{score}"));
            stored.push(point(value, "mg"));
            stored.push(json!({"value": value, "system": "http://example.org", "code": "mg"}));
            stored.push(json!({"value": value, "unit": "mg"}));
        }
        stored.push(json!({"value": 5.005}));
        stored.push(json!({"low": point(2.0, "mg"), "high": point(8.0, "mg")}));
        stored.push(json!({"low": point(6.0, "mg")}));
        stored.push(json!({"high": point(1.0, "mg")}));
        stored.push(json!({"low": {"value": 4.0}, "high": {"value": 7.0}}));
        let queries = pair_queries(
            &["5", "5.0", "5.005", "-3", "0", "100", "4.995"],
            &PAIR_OPS,
            &PAIR_TOKENS,
            &[
                "",
                "|mg",
                "|http://unitsofmeasure.org|mg",
                "|http://example.org|mg",
                "|http://unitsofmeasure.org|{score}",
                "||mg",
            ],
        );
        let proven = pair_probe_holds_every_match("quantity", &stored, &queries);
        assert!(
            proven > queries.len(),
            "too few proven reads to test: {proven}"
        );
    }

    #[test]
    fn only_a_composite_quantity_compared_at_one_end_is_proven() {
        let extractor = pair_composite("quantity");
        for query in [
            "http://loinc.org|72514-3$gt5.005",
            "72514-3$le5",
            "http://loinc.org|72514-3$sa5|http://unitsofmeasure.org|mg",
            "http://loinc.org|72514-3$lt5|http://example.org|{score}",
        ] {
            assert!(extractor.index_proves(query), "{query}");
        }
        for query in [
            "http://loinc.org|72514-3$5",
            "http://loinc.org|72514-3$eq5",
            "http://loinc.org|72514-3$ap5",
            "http://loinc.org|72514-3$ne5",
            "http://loinc.org|72514-3$gt5||mg",
            "http://loinc.org|72514-3$gt5|mg",
            "http://loinc.org|72514-3$gt5|http://unitsofmeasure.org|",
            "72514-3$gt5|http://unitsofmeasure.org|mg",
            "|72514-3$gt5",
            "http://loinc.org|$gt5",
            "$gt5",
        ] {
            assert!(!extractor.index_proves(query), "{query}");
        }
        assert!(!pair_composite("number").index_proves("72514-3$gt5"));
    }

    #[test]
    fn a_number_pair_probe_reads_every_value_that_matches() {
        let stored: Vec<Value> = [-3.0, 0.0, 0.5, 4.99, 5.0, 5.004, 5.005, 5.01, 6.0, 100.0]
            .iter()
            .map(|value| json!(value))
            .chain([json!(5), json!(-3)])
            .collect();
        let queries = pair_queries(
            &["5", "5.0", "5.005", "-3", "0", "100"],
            &PAIR_OPS,
            &PAIR_TOKENS,
            &[""],
        );
        assert_eq!(pair_probe_holds_every_match("number", &stored, &queries), 0);
    }

    #[test]
    fn a_date_pair_probe_reads_every_value_that_matches() {
        let stored = vec![
            json!("2019"),
            json!("2019-10"),
            json!("2019-10-03"),
            json!("2019-10-03T23:30:00-05:00"),
            json!("2019-10-03T00:30:00+14:00"),
            json!("2019-10-04T00:00:00Z"),
            json!("2020-01-01"),
            json!({"start": "2019-10-01", "end": "2019-10-10"}),
            json!({"start": "2019-10-05"}),
            json!({"end": "2019-10-02"}),
            json!({"start": "2010", "end": "2030"}),
        ];
        let ops: Vec<&str> = PAIR_OPS.into_iter().filter(|op| *op != "ap").collect();
        let queries = pair_queries(
            &[
                "2019-10-03",
                "2019-10",
                "2019",
                "2019-10-03T12:00:00Z",
                "2020",
            ],
            &ops,
            &PAIR_TOKENS,
            &[""],
        );
        assert_eq!(pair_probe_holds_every_match("date", &stored, &queries), 0);
    }

    #[test]
    fn a_pair_probe_reads_one_token_and_falls_back_when_it_cannot_narrow() {
        let host = EmptyHost;
        let model = Model::new();
        let extractor = pair_composite("quantity");
        let index = IndexId::new("Observation/code-amount");
        let resource = with_amounts(&[json!({"value": 6.0, "code": "mg"})]);
        let keys: Vec<Vec<u8>> = extractor
            .keys(&resource, "o1", &index, &model, &host)
            .into_iter()
            .map(|(_, key)| key)
            .collect();
        let Probe::Pairs(other) = extractor.probe("http://loinc.org|8867-4$gt5") else {
            panic!("no pair probe");
        };
        assert!(!keys
            .iter()
            .any(|key| other.iter().any(|range| range.contains(key))));
        // The token keys stay, for a search of the token alone.
        assert!(keys
            .iter()
            .any(|key| token_interval("72514-3").contains(key)));
        for query in ["72514-3$ne5", "72514-3$gt5$1", "72514-3"] {
            assert!(
                !matches!(extractor.probe(query), Probe::Pairs(_)),
                "{query}"
            );
        }
        let concept = {
            let mut kinds = BTreeMap::new();
            kinds.insert("u/code".to_string(), "token".to_string());
            kinds.insert("u/value".to_string(), "token".to_string());
            compile_parameter(
                &json!({"code": "code-value", "type": "composite", "expression": "Observation",
                    "component": [{"definition": "u/code", "expression": "code"},
                        {"definition": "u/value", "expression": "value"}]}),
                &kinds,
            )
            .unwrap()
        };
        assert_eq!(concept.probe("a$b"), Probe::Token("a"));
    }

    /// R4 refuses a `ContactPoint` that has a value and no system (`cpt-2`), so a search of what is
    /// stored (`tests/token_systems.rs`) cannot show that one is found.
    #[test]
    fn a_contact_point_with_no_system_is_found_by_its_value_and_not_one_that_has_one() {
        let host = EmptyHost;
        let model = Model::new();
        let index = IndexId::new("Patient/telecom");
        let telecom = parameter("telecom", "token", "Patient.telecom");
        for (points, no_system) in [
            (json!([{"value": "1"}]), true),
            (
                json!([{"system": "sms", "value": "1"}, {"value": "1"}]),
                true,
            ),
            (json!([{"system": "sms", "value": "1"}]), false),
            (
                json!([{"system": "sms", "value": "1"}, {"value": "2"}]),
                false,
            ),
        ] {
            let patient = json!({"resourceType": "Patient", "telecom": points});
            for (query, expected) in [("|1", no_system), ("1", true)] {
                assert_eq!(
                    telecom.matches(&patient, query, &model, &host),
                    expected,
                    "{query} {points}"
                );
            }
            // The range that `|1` reads holds them all, so a match is one that is checked.
            assert_eq!(telecom.probe("|1"), Probe::Token("1"));
            assert!(telecom
                .keys(&patient, "p1", &index, &model, &host)
                .iter()
                .any(|(_, key)| token_interval("1").contains(key)));
        }
        assert!(telecom.index_proves("1") && !telecom.index_proves("|1"));
    }

    #[test]
    fn uri_match_is_exact() {
        let host = EmptyHost;
        let model = Model::new();
        let parameter = json!({
            "code": "url",
            "type": "uri",
            "expression": "ValueSet.url"
        });
        let extractor = compile_parameter(&parameter, &BTreeMap::new()).unwrap();
        let resource = json!({"resourceType": "ValueSet", "url": "http://example.org/vs"});
        assert!(extractor.matches(&resource, "http://example.org/vs", &model, &host));
        assert!(!extractor.matches(&resource, "http://example.org", &model, &host));
    }

    fn parameter(code: &str, kind: &str, expression: &str) -> super::Extractor {
        compile_parameter(
            &json!({"code": code, "type": kind, "expression": expression}),
            &BTreeMap::new(),
        )
        .unwrap()
    }

    #[test]
    fn a_value_that_cannot_be_read_is_told_from_one_that_matches_nothing() {
        let date = parameter("birthdate", "date", "Patient.birthDate");
        for good in [
            "1990",
            "1990-06",
            "1990-06-01",
            "2024-02-29",
            "ge1990-06-01",
            "ne1990",
            "sa2020-01-01T10:30",
            "2020-01-01T10:30:00Z",
            "2020-01-01T10:30:00.123+01:00",
            "lt2020-01-01T23:59:60-05",
        ] {
            assert_eq!(date.check_value(None, good), Ok(()), "{good}");
        }
        for bad in [
            "",
            "notadate",
            "gt",
            "19900601",
            "90-06-01",
            "1990-13",
            "1990-00-10",
            "1990-02-30",
            "2023-02-29",
            "1990-06-01-02",
            "1990T10:00",
            "1990-06-01T",
            "1990-06-01T24:00",
            "1990-06-01T10:60",
            "1990-06-01T10:00:00+25:00",
            "1990-06-01T10:00:00 01:00",
            "ge1990,le2000",
            "@1990",
        ] {
            assert!(date.check_value(None, bad).is_err(), "{bad:?}");
        }

        let number = parameter(
            "probability",
            "number",
            "RiskAssessment.prediction.probabilityDecimal",
        );
        for good in ["5", "-5", "5.40", "1e3", "gt0.5", "le-2", "ap100"] {
            assert_eq!(number.check_value(None, good), Ok(()), "{good}");
        }
        for bad in ["", "abc", "nan", "inf", "1e999", "5x", "gt", "1,2", "0x10"] {
            assert!(number.check_value(None, bad).is_err(), "{bad:?}");
        }

        let quantity = parameter("value-quantity", "quantity", "Observation.valueQuantity");
        for good in [
            "5.4",
            "gt5.4",
            "5.4|mg",
            "5.4||mg",
            "5.4|http://unitsofmeasure.org|mg",
        ] {
            assert_eq!(quantity.check_value(None, good), Ok(()), "{good}");
        }
        for bad in ["", "abc", "|mg", "mg|5.4", "5.4|a|b|c", "ge"] {
            assert!(quantity.check_value(None, bad).is_err(), "{bad:?}");
        }

        // Text is text: whatever it says, it is a value to look for.
        let token = parameter("gender", "token", "Patient.gender");
        for text in ["", "female", "a|b|c", "ge1", "notadate", "1,2"] {
            assert_eq!(token.check_value(None, text), Ok(()), "{text}");
            assert_eq!(token.check_value(Some("not"), text), Ok(()), "{text}");
        }
        let reference = parameter("subject", "reference", "Observation.subject");
        let string = parameter("name", "string", "Patient.name");
        for text in ["", "Patient/1", "http://example.org/Patient/1", "ann,bob"] {
            assert_eq!(reference.check_value(None, text), Ok(()), "{text}");
            assert_eq!(string.check_value(Some("exact"), text), Ok(()), "{text}");
        }
    }

    #[test]
    fn a_modifier_checks_its_own_operand() {
        let token = parameter("gender", "token", "Patient.gender");
        assert_eq!(token.check_value(Some("missing"), "true"), Ok(()));
        assert_eq!(token.check_value(Some("missing"), "false"), Ok(()));
        for bad in ["", "maybe", "TRUE", "1"] {
            assert!(token.check_value(Some("missing"), bad).is_err(), "{bad:?}");
        }
        // `:missing` takes true or false whatever the type, and a date given to it is not a date.
        let date = parameter("birthdate", "date", "Patient.birthDate");
        assert_eq!(date.check_value(Some("missing"), "true"), Ok(()));
        assert!(date.check_value(Some("missing"), "1990").is_err());
        // `:not` reads the value as the parameter's own type.
        assert_eq!(date.check_value(Some("not"), "1990"), Ok(()));
        assert!(date.check_value(Some("not"), "notadate").is_err());

        let identifier = parameter("identifier", "token", "Patient.identifier");
        assert_eq!(identifier.check_value(Some("of-type"), "s|c|v"), Ok(()));
        assert_eq!(identifier.check_value(Some("of-type"), "s|c|"), Ok(()));
        assert!(identifier.check_value(Some("of-type"), "s|c").is_err());
        assert!(identifier.check_value(Some("of-type"), "v").is_err());
        // The matcher reads three parts, so a fourth would be dropped silently.
        assert!(identifier.check_value(Some("of-type"), "s|c|v|x").is_err());
        // These read the value as text, whatever the type.
        for modifier in [
            "exact",
            "contains",
            "text",
            "identifier",
            "above",
            "below",
            "in",
            "not-in",
        ] {
            assert_eq!(identifier.check_value(Some(modifier), "anything"), Ok(()));
        }
    }

    #[test]
    fn a_composite_reads_each_component_by_its_own_type() {
        let mut kinds = BTreeMap::new();
        kinds.insert("http://example.org/code".to_string(), "token".to_string());
        kinds.insert(
            "http://example.org/value".to_string(),
            "quantity".to_string(),
        );
        let extractor = compile_parameter(
            &json!({
                "code": "code-value-quantity",
                "type": "composite",
                "expression": "Observation.component",
                "component": [
                    {"definition": "http://example.org/code", "expression": "code"},
                    {"definition": "http://example.org/value", "expression": "value"}
                ]
            }),
            &kinds,
        )
        .unwrap();
        assert_eq!(
            extractor.check_value(None, "http://loinc.org|8480-6$gt100|mm[Hg]"),
            Ok(())
        );
        assert_eq!(extractor.check_value(None, "8480-6$100"), Ok(()));
        let one_piece = extractor.check_value(None, "8480-6").unwrap_err();
        assert!(
            one_piece.contains("expected 2 values separated by $"),
            "{one_piece}"
        );
        assert!(extractor.check_value(None, "a$b$c").is_err());
        let not_a_number = extractor.check_value(None, "8480-6$high").unwrap_err();
        assert!(not_a_number.contains("expected number"), "{not_a_number}");
    }

    #[test]
    fn near_and_age_are_read_like_the_numbers_they_hold() {
        let near = compile_parameter(
            &json!({"code": "near", "type": "special", "expression": "Location.position"}),
            &BTreeMap::new(),
        )
        .unwrap();
        for good in [
            "51.5|-0.12",
            "51.5|-0.12|10",
            "51.5|-0.12|10|km",
            "51.5|-0.12||mi",
        ] {
            assert_eq!(near.check_value(None, good), Ok(()), "{good}");
        }
        for bad in ["", "51.5", "51.5|", "north|south", "51.5|-0.12|far"] {
            assert!(near.check_value(None, bad).is_err(), "{bad:?}");
        }
        let age = super::builtin("age", super::SearchKind::Number).unwrap();
        assert_eq!(age.check_value(None, "ge18"), Ok(()));
        assert!(age.check_value(None, "adult").is_err());
    }

    #[test]
    fn the_reason_names_the_commonest_slips() {
        let date = parameter("birthdate", "date", "Patient.birthDate");
        let plus = date
            .check_value(None, "1990-06-01T10:00:00 01:00")
            .unwrap_err();
        assert!(plus.contains("%2B"), "{plus}");
        // A hint is for a value that would read once the slip is mended, not for any space.
        for value in ["notadate", "last week", "ge1990 01", "1990, 1991"] {
            let said = date.check_value(None, value).unwrap_err();
            assert!(!said.contains("%2B"), "{value}: {said}");
        }
    }

    #[test]
    fn the_matcher_reads_only_what_the_check_accepts() {
        // One grammar: a value the check lets through is one `date_period` reads, and the reverse.
        let date = parameter("birthdate", "date", "Patient.birthDate");
        for text in [
            "1990",
            "1990-06",
            "1990-06-01",
            "1990-06-01T10:30",
            "1990-06-01T10:30:00.5+01:00",
            "",
            "notadate",
            "90-06-01",
            "1990-6-1",
            "1990-13",
            "1990-02-30",
            "1990-06-01T25:00",
        ] {
            assert_eq!(
                date.check_value(None, text).is_ok(),
                super::date_period(text).is_some(),
                "{text:?}"
            );
        }
        assert!(!date_match("eq", "1990-01-01", "1990-02-30"));
        assert!(!date_match("eq", "1990-02-30", "1990"));
    }

    #[test]
    fn a_time_is_compared_to_the_millisecond_and_in_its_own_zone() {
        // Two times in one second, 33 ms apart.
        assert!(date_match(
            "eq",
            "2026-10-18T05:20:59.019Z",
            "lt2026-10-18T05:20:59.052Z"
        ));
        assert!(!date_match(
            "eq",
            "2026-10-18T05:20:59.052Z",
            "lt2026-10-18T05:20:59.019Z"
        ));
        assert!(date_match(
            "eq",
            "2026-10-18T05:20:59.052Z",
            "ge2026-10-18T05:20:59.052Z"
        ));
        assert!(!date_match(
            "eq",
            "2026-10-18T05:20:59.051Z",
            "ge2026-10-18T05:20:59.052Z"
        ));
        assert!(date_match(
            "eq",
            "2026-10-18T05:20:59.052Z",
            "gt2026-10-18T05:20:59.051Z"
        ));
        // A value says how exact it is: a second holds every millisecond in it, a tenth holds a
        // hundred of them.
        assert!(date_match(
            "eq",
            "2026-10-18T05:20:59.052Z",
            "2026-10-18T05:20:59Z"
        ));
        assert!(date_match(
            "eq",
            "2026-10-18T05:20:59.052Z",
            "2026-10-18T05:20:59.0Z"
        ));
        assert!(!date_match(
            "eq",
            "2026-10-18T05:20:59.152Z",
            "2026-10-18T05:20:59.0Z"
        ));
        assert!(date_match(
            "eq",
            "2026-10-18T05:20:59.152Z",
            "2026-10-18T05:20"
        ));
        assert!(!date_match(
            "eq",
            "2026-10-18T05:21:00Z",
            "2026-10-18T05:20"
        ));
        // The same moment is the same in any zone, and a zone moves a time to where it is.
        assert!(date_match(
            "eq",
            "2026-10-18T06:00:00+01:00",
            "2026-10-18T05:00:00Z"
        ));
        assert!(date_match(
            "eq",
            "2026-10-18T00:00:00-05:00",
            "2026-10-18T05:00:00Z"
        ));
        assert!(
            date_match("eq", "2026-10-18T05:00:00", "2026-10-18T05:00:00Z"),
            "no zone is UTC"
        );
        assert!(date_match(
            "eq",
            "2026-10-18T06:00:00+02:00",
            "lt2026-10-18T05:00:00Z"
        ));
        assert!(!date_match(
            "eq",
            "2026-10-18T06:00:00+02:00",
            "ge2026-10-18T05:00:00Z"
        ));
        // A day is the day in UTC.
        assert!(date_match("eq", "2026-10-18T23:59:59.999Z", "2026-10-18"));
        assert!(!date_match("eq", "2026-10-19T00:00:00Z", "2026-10-18"));
    }

    /// Whether the index ranges a date query reads include the key of a stored date.
    fn date_probe_reads(query: &str, stored: &str) -> bool {
        match date_probe(query) {
            Probe::Dates(ranges) => {
                let key = string_key(stored, "id");
                ranges.iter().any(|range| range.contains(&key))
            }
            Probe::Prefix(prefix) => {
                string_key(stored, "id").starts_with(prefix.to_lowercase().as_bytes())
            }
            Probe::Scan => true,
            other => panic!("{query}: {other:?}"),
        }
    }

    /// Dates are indexed as the text they were written as, and text order is not time order. So
    /// what the index reads for a query must hold every stored date the query matches, however
    /// either is written: to the year, to the millisecond, in any zone a write accepts.
    #[test]
    fn a_date_query_reads_every_stored_date_it_matches() {
        let days = [
            "2025-12-31",
            "2026-01-01",
            "2026-02-28",
            "2026-10-17",
            "2026-10-18",
            "2026-10-19",
            "2026-12-31",
            "2027-01-01",
        ];
        // What a write accepts: a time to the second at least, in a zone at most 14 hours from
        // UTC. A time with no zone is what an early release stored, and is read as UTC.
        let clocks = [
            "",
            "T00:00:00",
            "T04:45:53.065",
            "T10:00:00",
            "T23:59:59.999",
        ];
        let zones = ["", "Z", "+14:00", "-14:00", "-12:00", "+05:30"];
        let mut stored: Vec<String> = [
            "2025", "2026", "2027", "2025-12", "2026-09", "2026-10", "2026-11", "2027-01",
        ]
        .iter()
        .map(|text| text.to_string())
        .collect();
        for day in days {
            stored.push(day.to_string());
            for clock in clocks.iter().filter(|clock| !clock.is_empty()) {
                for zone in zones {
                    stored.push(format!("{day}{clock}{zone}"));
                }
            }
        }
        let mut asked: Vec<String> = [
            "2026", "2025", "2027", "2026-10", "2026-01", "2026-12", "2026-09",
        ]
        .iter()
        .map(|text| text.to_string())
        .collect();
        for day in days {
            asked.push(day.to_string());
            for clock in ["T00:00:00", "T04:45:53", "T04:45", "T23:59:59.999", "T10"] {
                for zone in ["", "Z", "+14:00", "-12:00", "-23:59"] {
                    asked.push(format!("{day}{clock}{zone}"));
                }
            }
        }
        let mut matched = 0;
        for value in &asked {
            for prefix in ["", "eq", "gt", "ge", "lt", "le", "sa", "eb"] {
                let query = format!("{prefix}{value}");
                for date in &stored {
                    if date_match("eq", date, &query) {
                        matched += 1;
                        assert!(
                            date_probe_reads(&query, date),
                            "{query} matches {date}, and what it reads from the index does not hold it"
                        );
                    }
                }
            }
        }
        assert!(
            matched > 50_000,
            "{matched}: the check has to have something to check"
        );
    }

    /// A period is indexed by the text of its start and of its end, a period with no end also by
    /// an end of the index and one with no start by a start of it. What a query reads must hold a
    /// key of every period it matches: one that reaches above the value by its end, one that
    /// reaches below it by its start, and one inside it by either. The keys are the ones the
    /// extractor writes, and the match is its own.
    #[test]
    fn a_date_query_reads_every_period_it_matches() {
        let host = EmptyHost;
        let model = Model::new();
        let date = parameter("date", "date", "Encounter.period");
        let index = IndexId::new("Encounter/date");
        let bounds = [
            "2025-12-31T23:59:59-12:00",
            "2026",
            "2026-10",
            "2026-10-29",
            "2026-10-29T09:00:00+01:00",
            "2026-10-31",
            "2026-10-31T12:00:00Z",
            "2026-10-31T07:00:00-05:00",
            "2026-11-01",
            "2026-12-31T23:59:59.999Z",
            "2027-01-01T00:00:00+14:00",
        ];
        let mut periods: Vec<(Option<&str>, Option<&str>)> = Vec::new();
        for start in std::iter::once(None).chain(bounds.iter().copied().map(Some)) {
            for end in std::iter::once(None).chain(bounds.iter().copied().map(Some)) {
                if start.is_some() || end.is_some() {
                    periods.push((start, end));
                }
            }
        }
        let mut asked: Vec<String> = ["2025", "2026", "2027", "2026-10", "2026-11", "2026-12"]
            .iter()
            .map(|text| text.to_string())
            .collect();
        for day in [
            "2025-12-31",
            "2026-10-28",
            "2026-10-29",
            "2026-10-30",
            "2026-10-31",
            "2026-11-01",
            "2027-01-01",
        ] {
            asked.push(day.to_string());
            for clock in ["T00:00:00", "T12:00:00", "T23:59:59.999"] {
                for zone in ["Z", "+14:00", "-12:00"] {
                    asked.push(format!("{day}{clock}{zone}"));
                }
            }
        }
        let mut matched = 0;
        for (start, end) in &periods {
            let mut period = serde_json::Map::new();
            for (name, bound) in [("start", start), ("end", end)] {
                if let Some(text) = bound {
                    period.insert(name.to_string(), json!(text));
                }
            }
            let resource = json!({"resourceType": "Encounter", "period": period});
            let keys = date.keys(&resource, "id", &index, &model, &host);
            for value in &asked {
                for prefix in ["", "eq", "gt", "ge", "lt", "le", "sa", "eb"] {
                    let query = format!("{prefix}{value}");
                    if !date.matches(&resource, &query, &model, &host) {
                        continue;
                    }
                    matched += 1;
                    let read = match date.probe(&query) {
                        Probe::Dates(ranges) => ranges
                            .iter()
                            .any(|range| keys.iter().any(|(_, key)| range.contains(key))),
                        Probe::Scan => true,
                        other => panic!("{query}: {other:?}"),
                    };
                    assert!(
                        read,
                        "{query} matches {start:?} to {end:?}, and what it reads from the index holds none of its keys"
                    );
                }
            }
        }
        assert!(
            matched > 5_000,
            "{matched}: the check has to have something to check"
        );
    }

    /// A window, a lower and an upper bound on one parameter, reads the days between them and the
    /// span keys. It must still hold a key of every resource that matches both bounds: a period
    /// that begins before the window and ends after it, one with an open end, and a resource whose
    /// dates lie on both sides of the window and none in it. The keys are the ones the extractor
    /// writes, and the match is its own.
    #[test]
    fn a_window_reads_every_resource_that_matches_both_of_its_bounds() {
        let host = EmptyHost;
        let model = Model::new();
        let date = parameter(
            "date",
            "date",
            "Encounter.period | Encounter.statusHistory.period",
        );
        let index = IndexId::new("Encounter/date");
        let stored = [
            "1950",
            "2019-06",
            "2026-10-20",
            "2026-10-30T23:30:00-05:00",
            "2026-11-01T00:30:00+14:00",
            "2026-11-15",
            "2027-03-01T08:00:00Z",
            "2090-01-01",
        ];
        let mut resources: Vec<Value> = Vec::new();
        let ends = std::iter::once(None).chain(stored.iter().copied().map(Some));
        for start in ends.clone() {
            for end in ends.clone() {
                if start.is_none() && end.is_none() {
                    continue;
                }
                let mut period = serde_json::Map::new();
                for (name, bound) in [("start", start), ("end", end)] {
                    if let Some(text) = bound {
                        period.insert(name.to_string(), json!(text));
                    }
                }
                resources.push(json!({"resourceType": "Encounter", "period": period}));
            }
        }
        // Two dates each, as points, and a point beside a period that has no end.
        for (at, first) in stored.iter().enumerate() {
            for second in &stored[at + 1..] {
                resources.push(json!({
                    "resourceType": "Encounter",
                    "period": {"start": first, "end": first},
                    "statusHistory": [{"period": {"start": second, "end": second}}]
                }));
                resources.push(json!({
                    "resourceType": "Encounter",
                    "period": {"start": first, "end": first},
                    "statusHistory": [{"period": {"start": second}}]
                }));
            }
        }
        let mut asked: Vec<String> = ["2026", "2026-10", "2026-11"]
            .iter()
            .map(|text| text.to_string())
            .collect();
        for day in ["2026-10-29", "2026-10-31", "2026-11-01", "2026-11-10"] {
            asked.push(day.to_string());
            for moment in ["T00:00:00+14:00", "T23:59:59.999-12:00"] {
                asked.push(format!("{day}{moment}"));
            }
        }
        let side = |prefixes: [&str; 3]| -> Vec<String> {
            prefixes
                .iter()
                .flat_map(|prefix| asked.iter().map(move |value| format!("{prefix}{value}")))
                .collect()
        };
        let lower = side(["gt", "ge", "sa"]);
        let upper = side(["lt", "le", "eb"]);
        let mut windows = Vec::new();
        for low in &lower {
            for high in &upper {
                if let Some(ranges) = date.window(&[low.as_str()], &[high.as_str()]) {
                    windows.push((low.as_str(), high.as_str(), ranges));
                }
            }
        }
        assert!(windows.len() > 300, "{}", windows.len());
        let mut matched = 0;
        for resource in &resources {
            let keys = date.keys(resource, "id", &index, &model, &host);
            let above: BTreeMap<&str, bool> = lower
                .iter()
                .map(|query| (query.as_str(), date.matches(resource, query, &model, &host)))
                .collect();
            let below: BTreeMap<&str, bool> = upper
                .iter()
                .map(|query| (query.as_str(), date.matches(resource, query, &model, &host)))
                .collect();
            for (low, high, ranges) in &windows {
                if !(above[low] && below[high]) {
                    continue;
                }
                matched += 1;
                assert!(
                    ranges
                        .iter()
                        .any(|range| keys.iter().any(|(_, key)| range.contains(key))),
                    "{low}&{high} matches {resource}, and the window holds none of its keys {keys:?}"
                );
            }
        }
        assert!(
            matched > 20_000,
            "{matched}: the check has to have something to check"
        );
    }

    /// A window reads a few days of dates, not every date on one side of it, and the spans that
    /// can reach across it. The lower bound alone reads no span key.
    #[test]
    fn a_window_reads_the_days_between_its_bounds() {
        let host = EmptyHost;
        let model = Model::new();
        let date = parameter("date", "date", "Encounter.period");
        let index = IndexId::new("Encounter/date");
        let ranges = date
            .window(&["ge2019-10-03T00:00:00Z"], &["lt2019-10-04T00:00:00Z"])
            .unwrap();
        let read = |resource: Value| {
            let keys = date.keys(&resource, "id", &index, &model, &host);
            ranges
                .iter()
                .any(|range| keys.iter().any(|(_, key)| range.contains(key)))
        };
        let point = |text: &str| json!({"resourceType": "Encounter", "period": {"start": text, "end": text}});
        let period = |start: &str, end: &str| json!({"resourceType": "Encounter", "period": {"start": start, "end": end}});
        assert!(read(point("2019-10-03T10:00:00Z")));
        assert!(read(point("2019-10-05T10:00:00Z")), "within the slack");
        assert!(!read(point("2019-10-10T10:00:00Z")));
        assert!(!read(point("2019-09-20T10:00:00Z")));
        assert!(!read(point("2025-01-01")));
        assert!(read(period("2019-09-01", "2019-11-01")), "a span across it");
        assert!(
            !read(period("2018-01-01", "2018-06-01")),
            "a span that ends long before it"
        );
        assert!(
            !read(period("2019-10-10T08:00:00Z", "2019-10-10T09:00:00Z")),
            "a short period after it"
        );
        // A window narrower than any span key is read as its bounds are.
        assert!(date.window(&["ge2019-10-05"], &["lt2019-10-03"]).is_none());
        assert!(date.window(&["ge2019-10-03"], &[]).is_none());
        // `ge` stops below the span keys, which sort after every date.
        let Probe::Dates(ge) = date.probe("ge2019-10-03") else {
            panic!("ge reads dates");
        };
        let span = date
            .keys(
                &period("2019-09-01", "2019-11-01"),
                "id",
                &index,
                &model,
                &host,
            )
            .into_iter()
            .map(|(_, key)| key)
            .find(|key| key.starts_with(b"~"))
            .expect("a period of two months has a span key");
        assert!(!ge.iter().any(|range| range.contains(&span)));
    }

    #[test]
    fn what_a_date_query_reads_is_still_a_narrow_part_of_the_index() {
        let near = "2026-10-18T04:45:53.065Z";
        // `ge` and `gt` read what is not before, `le` and `lt` what is not after, `eq` a few days.
        assert!(date_probe_reads("ge2026-10-18T04:45:53Z", near));
        assert!(!date_probe_reads(
            "ge2026-10-18T04:45:53Z",
            "2026-10-01T00:00:00Z"
        ));
        assert!(!date_probe_reads("ge2026-10-18T04:45:53Z", "2026-10-15"));
        assert!(!date_probe_reads(
            "gt2026-10-18T04:45:53Z",
            "2025-01-01T00:00:00Z"
        ));
        assert!(date_probe_reads("le2026-10-18T04:45:53Z", near));
        assert!(!date_probe_reads(
            "le2026-10-18T04:45:53Z",
            "2026-10-25T00:00:00Z"
        ));
        assert!(!date_probe_reads("lt2026-10-18T04:45:53Z", "2027-01-01"));
        assert!(date_probe_reads("2026-10-18T04:45:53Z", near));
        assert!(!date_probe_reads(
            "2026-10-18T04:45:53Z",
            "2026-10-25T00:00:00Z"
        ));
        assert!(!date_probe_reads(
            "eq2026-10-18T04:45:53Z",
            "2026-10-10T00:00:00Z"
        ));
        // A date to the year or the month is read by its own key, so it is found.
        assert!(date_probe_reads("2026-10-18", "2026"));
        assert!(date_probe_reads("ge2026-10-18", "2026-10"));
        assert!(date_probe_reads("2026-10-18T04:45:53Z", "2026-10"));
        // A value that is not a date reads nothing, and a comparison that has no range reads all.
        assert!(!date_probe_reads("2026-13-45", "2026-10-18"));
        assert!(date_probe_reads("ne2026-10-18", "2000-01-01"));
        assert!(date_probe_reads("ap2026-10-18", "2000-01-01"));
    }

    /// The index holds the text of a date, so what a window reads from it has to reach the text of
    /// the same moment in any zone: the one that is on the other side of a day or a month in
    /// the text from where it is in time.
    #[test]
    fn the_index_ranges_of_a_window_reach_the_same_moment_in_every_zone() {
        // The window 2026-09-30T23:00:00Z up to 2026-10-31T23:00:00Z, and 2026-10-31T22:30:00Z
        // written the ways a clinic might.
        for stored in [
            "2026-10-31T22:30:00Z",
            "2026-10-31T23:30:00+01:00",
            "2026-10-31T17:30:00-05:00",
            "2026-11-01T04:00:00+05:30",
            "2026-11-01T12:30:00+14:00",
            "2026-10-31T10:30:00-12:00",
        ] {
            for query in [
                "ge2026-09-30T23:00:00Z",
                "ge2026-10-01T00:00:00+01:00",
                "ge2026-09-30T11:00:00-12:00",
                "lt2026-10-31T23:00:00Z",
                "lt2026-11-01T00:00:00+01:00",
                "lt2026-11-01T13:00:00+14:00",
            ] {
                assert!(
                    date_probe_reads(query, stored),
                    "{query} does not read {stored}"
                );
            }
        }
    }

    #[test]
    fn a_stored_date_is_the_range_it_stands_for() {
        let range = |text: &str| super::date_period(text).unwrap();
        let ranges = |json: serde_json::Value| super::date_ranges_json(&json);
        // A date or a time is the stretch it names.
        assert_eq!(ranges(json!("2026-10-31")), [range("2026-10-31")]);
        assert_eq!(
            ranges(json!("2026-10-31T23:30:00+01:00")),
            [range("2026-10-31T22:30:00Z")]
        );
        // A period runs from where its start begins to where its end stops.
        let (start, end) = ("2026-10-29T08:00:00Z", "2026-10-31");
        assert_eq!(
            ranges(json!({"start": start, "end": end})),
            [(range(start).0, range(end).1)]
        );
        // With no end it has not ended, and with no start it has no beginning.
        assert_eq!(
            ranges(json!({"start": start})),
            [(range(start).0, super::NO_END)]
        );
        assert_eq!(
            ranges(json!({"end": end})),
            [(super::NO_START, range(end).1)]
        );
        // With neither, with a bound that is no date, and one that ends before it starts, it says
        // nothing.
        assert!(ranges(json!({})).is_empty());
        assert!(ranges(json!({"start": "yesterday"})).is_empty());
        assert!(ranges(json!({"start": start, "end": "2026-02-30"})).is_empty());
        assert!(ranges(json!({"start": "2026-10-31", "end": "2026-10-29"})).is_empty());
        assert!(ranges(json!(true)).is_empty());
    }

    #[test]
    fn dates_are_ordered_by_the_moment_they_start() {
        let key = |text: &str| super::date_sort_key(text).unwrap_or_else(|| panic!("{text}"));
        // In the order of time, though not of the text.
        let in_time = [
            "2026-10-31T10:30:00-12:00", // 22:30Z
            "2026-10-31T22:30:00Z",
            "2026-10-31T23:30:00+01:00", // the same moment as the one before
            "2026-10-31T22:30:00.001Z",
            "2026-10-31T22:30:01Z",
            "2026-11-01T04:00:00+05:30", // 22:30Z on the 31st, again
        ];
        assert_eq!(key(in_time[0]), key(in_time[1]));
        assert_eq!(key(in_time[1]), key(in_time[2]));
        assert!(key(in_time[2]) < key(in_time[3]));
        assert!(key(in_time[3]) < key(in_time[4]));
        assert_eq!(key(in_time[1]), key(in_time[5]));
        // A date is where it starts, and one that begins first sorts first.
        assert!(key("2026") < key("2026-10"));
        assert_eq!(key("2026-10-31"), key("2026-10-31T00:00:00Z"));
        assert!(key("2026-10-31T23:59:59Z") < key("2026-11-01"));
        // Far from 1970 either way, and the text of the key is as wide as the text of another.
        assert!(key("0001-01-01") < key("1969-12-31T23:59:59Z"));
        assert!(key("1969-12-31T23:59:59Z") < key("1970-01-01"));
        assert!(key("1970-01-01") < key("9999-12-31T23:59:59Z"));
        assert_eq!(key("0001-01-01").len(), key("9999-12-31").len());
        assert_eq!(super::date_sort_key("not a date"), None);
        assert_eq!(super::date_sort_key(""), None);
    }

    #[test]
    fn gt_and_lt_take_what_reaches_beyond_the_query_and_sa_and_eb_what_lies_wholly_beyond_it() {
        let matches = |prefix: &str, stored: &str, query: &str| {
            date_match("eq", stored, &format!("{prefix}{query}"))
        };
        // A year holds days after a day of it, and days before.
        assert!(matches("gt", "2026", "2026-10-18"));
        assert!(matches("lt", "2026", "2026-10-18"));
        assert!(!matches("sa", "2026", "2026-10-18"));
        assert!(!matches("eb", "2026", "2026-10-18"));
        // The same year lies wholly after the year before, and wholly before the year after.
        assert!(matches("sa", "2026", "2025") && matches("gt", "2026", "2025"));
        assert!(matches("eb", "2026", "2027") && matches("lt", "2026", "2027"));
        // The day itself reaches neither above nor below it.
        assert!(!matches("gt", "2026-10-18", "2026-10-18"));
        assert!(!matches("lt", "2026-10-18", "2026-10-18"));
        // And one after it is above it in both senses.
        assert!(
            matches("gt", "2026-10-19", "2026-10-18") && matches("sa", "2026-10-19", "2026-10-18")
        );
        assert!(
            matches("lt", "2026-10-17", "2026-10-18") && matches("eb", "2026-10-17", "2026-10-18")
        );
    }

    #[test]
    fn date_comparator_is_not_part_of_the_value() {
        assert!(date_match("eq", "1990-01-01", "1990-01-01"));
        assert!(date_match("eq", "1990-06-01", "1990"));
        assert!(!date_match("eq", "1990-01-01T10:00:00", "gt1990-01-01"));
        assert!(date_match("eq", "1990-01-02", "gt1990-01-01"));
    }

    fn reference_parameter(kind: &str, targets: Value) -> super::Extractor {
        compile_parameter(
            &json!({
                "code": "subject",
                "type": kind,
                "expression": "Observation.subject",
                "target": targets
            }),
            &BTreeMap::new(),
        )
        .unwrap()
    }

    fn typed(tokens: &[&str]) -> ReferenceId {
        ReferenceId::Typed(tokens.iter().map(|token| token.to_string()).collect())
    }

    #[test]
    fn a_bare_id_stands_for_a_reference_to_each_type_the_parameter_can_point_at() {
        let one = reference_parameter("reference", json!(["Patient"]));
        assert_eq!(one.reference_id("123"), typed(&["Patient/123"]));
        assert_eq!(one.reference_id("a-1.b"), typed(&["Patient/a-1.b"]));
        // A type listed twice is one type, and the order is the parameter's.
        let several = reference_parameter("reference", json!(["Patient", "Group", "Patient"]));
        assert_eq!(several.reference_id("1"), typed(&["Patient/1", "Group/1"]));
        // Sixteen types is the most a bare id stands for.
        let sixteen: Vec<String> = (0..16).map(|n| format!("T{n}")).collect();
        assert!(matches!(
            reference_parameter("reference", json!(sixteen)).reference_id("1"),
            ReferenceId::Typed(types) if types.len() == 16
        ));
    }

    #[test]
    fn a_reference_to_a_stored_resource_of_the_type_is_read_without_resolving_it() {
        let parameter = |expression: &str| {
            compile_parameter(
                &json!({"code": "p", "type": "reference", "expression": expression}),
                &BTreeMap::new(),
            )
            .unwrap()
        };
        let model = Model::new();
        let condition = json!({"resourceType": "Condition",
            "subject": {"reference": "Patient/p1"}, "asserter": {"reference": "Practitioner/d1"}});
        let patient = parameter("Condition.subject.where(resolve() is Patient)");
        assert!(patient.reads_world());
        let plain = patient.without_resolve_to("Patient").unwrap();
        assert!(!plain.reads_world());
        assert_eq!(
            plain.indexed(&condition, &model, &EmptyHost),
            ["Patient/p1"]
        );
        assert!(patient.without_resolve_to("Group").is_none());
        let either =
            parameter("Condition.subject.where(resolve() is Patient) | Condition.asserter")
                .without_resolve_to("Patient")
                .unwrap();
        let mut read = either.indexed(&condition, &model, &EmptyHost);
        read.sort();
        assert_eq!(read, ["Patient/p1", "Practitioner/d1"]);
        for expression in [
            "Condition.subject.where(resolve() is Patient) | Condition.asserter.where(resolve() is Practitioner)",
            "Condition.subject.where(resolve().active)",
        ] {
            assert!(
                parameter(expression).without_resolve_to("Patient").is_none(),
                "{expression}"
            );
        }
    }

    #[test]
    fn an_index_is_complete_unless_its_keys_can_miss_a_match() {
        let parameter = |kind: &str, expression: &str| {
            compile_parameter(
                &json!({"code": "p", "type": kind, "expression": expression, "target": ["Patient"]}),
                &BTreeMap::new(),
            )
            .unwrap()
        };
        let patient = parameter(
            "reference",
            "AllergyIntolerance.patient | Observation.subject.where(resolve() is Patient)",
        );
        // It asks about the patient for an Observation only.
        assert!(patient.index_is_complete("AllergyIntolerance", "Patient/1"));
        assert!(!patient.index_is_complete("Observation", "Patient/1"));
        assert!(
            !patient.index_is_complete("Basic", "Patient/1"),
            "reads nothing"
        );
        assert!(parameter("token", "Patient.active").index_is_complete("Patient", "true"));
        let family = parameter("string", "Patient.name.family");
        assert!(family.index_is_complete("Patient", "smith"));
        assert!(!family.index_is_complete("Patient", "a\0b"));
        assert!(!parameter("date", "Encounter.period").index_is_complete("Encounter", "2026"));

        let subject = parameter("reference", "Observation.subject");
        assert!(subject.reads_all_of(&patient, "Observation"));
        assert!(!subject.reads_all_of(&patient, "AllergyIntolerance"));
        assert!(
            !parameter("reference", "Observation.performer").reads_all_of(&patient, "Observation")
        );
        // Every element it reads has to be covered.
        let either = parameter(
            "reference",
            "Observation.subject.where(resolve() is Patient) | Observation.performer",
        );
        assert!(!subject.reads_all_of(&either, "Observation"));
        // A step that is not a plain path is not known to be the same element.
        let first = parameter(
            "reference",
            "Observation.subject.first().where(resolve() is Patient)",
        );
        assert!(!subject.reads_all_of(&first, "Observation"));
    }

    #[test]
    fn a_parameter_shared_by_several_types_is_narrowed_to_what_each_can_hold() {
        let patient_only = ["Patient".to_string()];
        let patient_or_group = ["Patient".to_string(), "Group".to_string()];
        let any = ["Resource".to_string()];
        let elements = |path: &str| match path {
            "patient" => Some(&patient_only[..]),
            "subject" => Some(&patient_or_group[..]),
            "for" => Some(&any[..]),
            _ => None,
        };
        let parameter = |expression: &str, targets: Value| {
            compile_parameter(
                &json!({
                    "code": "patient",
                    "type": "reference",
                    "target": targets,
                    "expression": expression
                }),
                &BTreeMap::new(),
            )
            .unwrap()
        };
        let narrowed = |expression: &str, targets: Value, base: &str| {
            let mut extractor = parameter(expression, targets);
            extractor.narrow_targets(base, elements);
            extractor.reference_id("1")
        };
        let shared =
            "AllergyIntolerance.patient | Observation.subject.where(resolve() is Patient) \
            | DeviceUseStatement.subject | Task.for";
        let both = || json!(["Patient", "Group"]);
        // The element holds a Patient only.
        assert_eq!(
            narrowed(shared, both(), "AllergyIntolerance"),
            typed(&["Patient/1"])
        );
        // The element holds a Patient or a Group, and the branch keeps the Patients.
        assert_eq!(
            narrowed(shared, both(), "Observation"),
            typed(&["Patient/1"])
        );
        // The element holds either, and nothing is filtered.
        assert_eq!(
            narrowed(shared, both(), "DeviceUseStatement"),
            typed(&["Patient/1", "Group/1"])
        );
        // An element that can point at any resource restricts nothing, and nor does a type the
        // expression does not read from.
        for base in ["Task", "Condition"] {
            assert_eq!(
                narrowed(shared, both(), base),
                typed(&["Patient/1", "Group/1"]),
                "{base}"
            );
        }
        // Branches add up: this type can hold what either of them can.
        assert_eq!(
            narrowed(
                "Observation.patient | Observation.subject.where(resolve() is Group)",
                both(),
                "Observation"
            ),
            typed(&["Patient/1", "Group/1"])
        );
        // A resolved type the parameter does not list leaves the list as it was, and a branch this
        // cannot read (here a `where` on something else) may hold any of them.
        assert_eq!(
            narrowed(
                "Observation.subject.where(resolve() is Device)",
                both(),
                "Observation"
            ),
            typed(&["Patient/1", "Group/1"])
        );
        assert_eq!(
            narrowed(
                "Observation.focus.where(status = 'x')",
                both(),
                "Observation"
            ),
            typed(&["Patient/1", "Group/1"])
        );
        // The listed order is kept, and only reference parameters are touched.
        assert_eq!(
            narrowed(
                "Observation.subject.where(resolve() is Group)",
                json!(["Patient", "Group", "Device"]),
                "Observation"
            ),
            typed(&["Group/1"])
        );
        let mut token = compile_parameter(
            &json!({"code": "x", "type": "token", "target": ["Patient"],
                    "expression": "Observation.patient"}),
            &BTreeMap::new(),
        )
        .unwrap();
        token.narrow_targets("Observation", elements);
        assert_eq!(token.reference_id("1"), ReferenceId::AsWritten);
    }

    #[test]
    fn a_value_that_is_more_than_an_id_is_compared_as_written() {
        let one = reference_parameter("reference", json!(["Patient"]));
        for value in [
            "Patient/123",
            "http://example.org/fhir/Patient/123",
            "urn:uuid:11111111-1111-4111-8111-111111111111",
            "",
            "a b",
        ] {
            assert_eq!(one.reference_id(value), ReferenceId::AsWritten, "{value}");
            assert!(!matches!(one.probe(value), Probe::Tokens(_)), "{value}");
        }
        // Only a reference parameter reads an id as a reference.
        let token = reference_parameter("token", json!(["Patient"]));
        assert_eq!(token.reference_id("123"), ReferenceId::AsWritten);
    }

    #[test]
    fn a_bare_id_the_parameter_cannot_place_is_open() {
        assert_eq!(
            reference_parameter("reference", json!([])).reference_id("1"),
            ReferenceId::Open(0)
        );
        let compiled = compile_parameter(
            &json!({"code": "x", "type": "reference", "expression": "Observation.subject"}),
            &BTreeMap::new(),
        )
        .unwrap();
        assert_eq!(compiled.reference_id("1"), ReferenceId::Open(0));
        let any: Vec<String> = (0..17).map(|n| format!("T{n}")).collect();
        assert_eq!(
            reference_parameter("reference", json!(any)).reference_id("1"),
            ReferenceId::Open(17)
        );
        // What is not an id is still read as written.
        assert_eq!(
            reference_parameter("reference", json!([])).reference_id("Patient/1"),
            ReferenceId::AsWritten
        );
    }

    #[test]
    fn a_bare_id_is_matched_and_probed_like_each_of_its_typed_references() {
        let host = EmptyHost;
        let model = Model::new();
        let parameter = reference_parameter("reference", json!(["Patient", "Group"]));
        let patient = json!({"resourceType": "Observation", "subject": {"reference": "Patient/1"}});
        let group = json!({"resourceType": "Observation", "subject": {"reference": "Group/1"}});
        let device = json!({"resourceType": "Observation", "subject": {"reference": "Device/1"}});
        let other = json!({"resourceType": "Observation", "subject": {"reference": "Patient/10"}});

        for (resource, expected) in [
            (&patient, true),
            (&group, true),
            (&device, false),
            (&other, false),
        ] {
            assert_eq!(parameter.matches(resource, "1", &model, &host), expected);
            // The negation says the opposite, however the id is given.
            assert_eq!(
                parameter.matches_op(resource, "ne", "1", &model, &host),
                !expected
            );
        }
        assert!(parameter.matches(&patient, "Patient/1", &model, &host));
        assert!(!parameter.matches(&group, "Patient/1", &model, &host));

        // The index has a key for each reference, and the probe covers the ones the id stands for.
        let index = IndexId::new("Observation/subject");
        let Probe::Tokens(tokens) = parameter.probe("1") else {
            panic!("a bare id should probe one token for each type");
        };
        assert_eq!(tokens, ["Patient/1", "Group/1"]);
        let intervals: Vec<_> = tokens.iter().map(|token| token_interval(token)).collect();
        let covered = |resource: &Value| {
            let keys = parameter.keys(resource, "o1", &index, &model, &host);
            keys.iter()
                .any(|(_, key)| intervals.iter().any(|interval| interval.contains(key)))
        };
        assert!(covered(&patient));
        assert!(covered(&group));
        assert!(!covered(&device));
        assert!(!covered(&other));
    }
}

/// A plain path of members is read straight from the JSON instead of evaluated. The two have to
/// give the same values for every search parameter of every resource type, whatever shape the
/// resource has, because the keys of the index and every match are made from them.
#[cfg(test)]
mod direct_reads {
    use std::collections::{BTreeMap, BTreeSet};

    use refhir_fhirpath::{EmptyHost, Model};
    use serde_json::{json, Map, Value};

    use super::{
        compile_parameter, eval_items, path_strings, path_strings_by_evaluating, IndexId, Source,
    };

    /// What the StructureDefinitions say of one element.
    struct Element {
        types: Vec<String>,
        repeats: bool,
        content_reference: Option<String>,
    }

    struct Shapes {
        elements: BTreeMap<String, Element>,
        definitions: Vec<Value>,
    }

    /// How a generated resource is filled in.
    #[derive(Clone, Copy)]
    struct Variant {
        /// Every element, with two of each that repeats; otherwise every other element, and one.
        full: bool,
        /// Booleans and numbers written as strings, which the evaluator reads as what they should be.
        stringly: bool,
    }

    fn load() -> Shapes {
        let definitions = super::r4_fixtures("StructureDefinition-");
        let mut elements = BTreeMap::new();
        for definition in &definitions {
            for element in definition
                .pointer("/snapshot/element")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let Some(path) = element["path"].as_str() else {
                    continue;
                };
                elements.insert(
                    path.to_string(),
                    Element {
                        types: element["type"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|item| item["code"].as_str().map(str::to_string))
                            .collect(),
                        repeats: element["max"].as_str() == Some("*"),
                        content_reference: element["contentReference"]
                            .as_str()
                            .map(|reference| reference.trim_start_matches('#').to_string()),
                    },
                );
            }
        }
        Shapes {
            elements,
            definitions,
        }
    }

    impl Shapes {
        /// The names directly below `path`, and the paths they are at.
        fn children(&self, path: &str) -> Vec<(String, String)> {
            let prefix = format!("{path}.");
            self.elements
                .range(prefix.clone()..)
                .take_while(|(key, _)| key.starts_with(&prefix))
                .filter(|(key, _)| !key[prefix.len()..].contains('.'))
                .map(|(key, _)| (key[prefix.len()..].to_string(), key.clone()))
                .collect()
        }

        fn primitive(code: &str, salt: usize, variant: Variant) -> Option<Value> {
            Some(match code {
                "boolean" if variant.stringly => json!("true"),
                "boolean" => json!(salt % 2 == 0),
                "integer" | "unsignedInt" | "positiveInt" if variant.stringly => {
                    json!(format!("{}", salt + 1))
                }
                "integer" | "unsignedInt" | "positiveInt" => json!(salt + 1),
                "decimal" if variant.stringly => json!("1.5"),
                "decimal" => json!(1.5),
                "date" => json!("2030-01-02"),
                "dateTime" | "instant" => json!(format!("2030-01-02T03:04:0{}Z", salt % 10)),
                "time" => json!("03:04:05"),
                "base64Binary" => json!("AAAA"),
                "string"
                | "code"
                | "id"
                | "markdown"
                | "oid"
                | "uuid"
                | "xhtml"
                | "http://hl7.org/fhirpath/System.String" => json!(format!("v{salt}")),
                "uri" | "url" | "canonical" => json!(format!("http://example.org/{salt}")),
                _ => return None,
            })
        }

        /// A value of `code` for the element at `path`.
        fn value(
            &self,
            path: &str,
            code: &str,
            salt: usize,
            depth: usize,
            variant: Variant,
        ) -> Value {
            if let Some(value) = Self::primitive(code, salt, variant) {
                return value;
            }
            if code == "Reference" {
                return json!({"reference": format!("Patient/p{salt}"), "display": "d"});
            }
            if depth > 4 {
                return json!({});
            }
            // A complex type's elements are under its own name; a backbone's, under its path.
            let base = if matches!(code, "BackboneElement" | "Element") {
                path.to_string()
            } else {
                code.to_string()
            };
            self.object(&base, salt, depth + 1, variant)
        }

        fn object(&self, path: &str, salt: usize, depth: usize, variant: Variant) -> Value {
            let mut object = Map::new();
            for (position, (name, child)) in self.children(path).into_iter().enumerate() {
                if matches!(
                    name.as_str(),
                    "extension" | "modifierExtension" | "contained"
                ) {
                    continue;
                }
                if !variant.full && position % 2 == 1 {
                    continue;
                }
                let element = &self.elements[&child];
                // A repeated backbone points at the element it repeats.
                let (source, element) = match &element.content_reference {
                    Some(target) if self.elements.contains_key(target) => {
                        (target.as_str(), &self.elements[target])
                    }
                    _ => (child.as_str(), element),
                };
                // A choice is given two of its types; an element with none is a backbone.
                let wanted = if name.ends_with("[x]") { 2 } else { 1 };
                let mut types: Vec<String> = element.types.iter().take(wanted).cloned().collect();
                if types.is_empty() {
                    types.push("BackboneElement".to_string());
                }
                for code in types {
                    let key = match name.strip_suffix("[x]") {
                        Some(stem) => format!("{stem}{}{}", code[..1].to_uppercase(), &code[1..]),
                        None => name.clone(),
                    };
                    let count = if element.repeats && variant.full {
                        2
                    } else {
                        1
                    };
                    let values: Vec<Value> = (0..count)
                        .map(|n| self.value(source, &code, salt + n + position, depth, variant))
                        .collect();
                    object.insert(
                        key,
                        if element.repeats {
                            Value::Array(values)
                        } else {
                            values.into_iter().next().unwrap()
                        },
                    );
                }
            }
            Value::Object(object)
        }

        fn resource(&self, type_name: &str, variant: Variant) -> Value {
            let mut resource = self.object(type_name, 0, 0, variant);
            let object = resource.as_object_mut().unwrap();
            object.insert("resourceType".into(), json!(type_name));
            object.insert("id".into(), json!("r1"));
            resource
        }
    }

    #[test]
    fn a_plain_path_reads_the_same_whether_walked_or_evaluated() {
        let shapes = load();
        let model = Model::from_definitions(&shapes.definitions);
        let unloaded = Model::new();
        let parameters = super::r4_fixtures("SearchParameter-");
        let kinds: BTreeMap<String, String> = parameters
            .iter()
            .map(|parameter| {
                (
                    parameter["url"].as_str().unwrap().to_string(),
                    parameter["type"].as_str().unwrap().to_string(),
                )
            })
            .collect();
        let variants = [
            Variant {
                full: true,
                stringly: false,
            },
            Variant {
                full: false,
                stringly: false,
            },
            Variant {
                full: true,
                stringly: true,
            },
        ];
        let mut resources: BTreeMap<(String, usize), Value> = BTreeMap::new();
        let (mut compared, mut walked, mut absent) = (0, 0, 0);
        let mut walked_codes = BTreeSet::new();
        for parameter in &parameters {
            let Some(extractor) = compile_parameter(parameter, &kinds) else {
                continue;
            };
            let Source::Path(expr) = &extractor.source else {
                continue;
            };
            for base in parameter["base"].as_array().into_iter().flatten() {
                let Some(base) = base.as_str() else { continue };
                for (number, variant) in variants.iter().enumerate() {
                    let resource = resources
                        .entry((base.to_string(), number))
                        .or_insert_with(|| shapes.resource(base, *variant));
                    for model in [&model, &unloaded] {
                        let walked_values =
                            path_strings(extractor.kind, expr, resource, model, &EmptyHost);
                        let evaluated = path_strings_by_evaluating(
                            extractor.kind,
                            expr,
                            resource,
                            model,
                            &EmptyHost,
                        );
                        assert_eq!(
                            walked_values, evaluated,
                            "{base}.{} ({:?}) over {resource}",
                            parameter["code"], expr
                        );
                    }
                    compared += 1;
                    if refhir_fhirpath::member_values(expr, resource, &model).is_some() {
                        walked += 1;
                        walked_codes
                            .insert(format!("{base}.{}", parameter["code"].as_str().unwrap()));
                        if evaluated_is_empty(&extractor, expr, resource, &model) {
                            absent += 1;
                        }
                    }
                }
            }
        }
        // The test is worth something only if the walk was used for much of what it compares,
        // and the walked values were not all empty.
        assert!(compared > 3000, "{compared}");
        assert!(walked > compared / 3, "walked {walked} of {compared}");
        assert!(
            absent < walked / 2,
            "{absent} of {walked} walked reads found nothing"
        );
        for wanted in [
            "Slot.start",
            "Slot.status",
            "Slot.schedule",
            "Schedule.actor",
            "Appointment.actor",
        ] {
            assert!(walked_codes.contains(wanted), "{wanted} was not walked");
        }
    }

    /// `resource` with every other primitive left without its value, in place: an extension says why
    /// in `_name`, and `null` stands for it where the element repeats.
    fn without_some_values(resource: &Value, position: &mut usize) -> Value {
        let unknown = json!({"extension": [{
            "url": "http://hl7.org/fhir/StructureDefinition/data-absent-reason",
            "valueCode": "unknown"
        }]});
        match resource {
            Value::Object(members) => {
                let mut kept = Map::new();
                for (name, value) in members {
                    let primitive = |value: &Value| !value.is_object() && !value.is_array();
                    let list = value.as_array().filter(|items| items.iter().all(primitive));
                    if matches!(name.as_str(), "resourceType" | "id") {
                        kept.insert(name.clone(), value.clone());
                    } else if let Some(items) = list {
                        let mut items = items.clone();
                        let mut siblings = vec![Value::Null; items.len()];
                        items[0] = Value::Null;
                        siblings[0] = unknown.clone();
                        kept.insert(name.clone(), Value::Array(items));
                        kept.insert(format!("_{name}"), Value::Array(siblings));
                    } else if primitive(value) {
                        *position += 1;
                        if *position % 2 == 0 {
                            kept.insert(name.clone(), value.clone());
                        } else {
                            kept.insert(format!("_{name}"), unknown.clone());
                        }
                    } else {
                        kept.insert(name.clone(), without_some_values(value, position));
                    }
                }
                Value::Object(kept)
            }
            Value::Array(items) => Value::Array(
                items
                    .iter()
                    .map(|item| without_some_values(item, position))
                    .collect(),
            ),
            other => other.clone(),
        }
    }

    /// `resource` as it is with only the elements that have a value.
    fn only_values(resource: &Value) -> Value {
        match resource {
            Value::Object(members) => Value::Object(
                members
                    .iter()
                    .filter(|(name, _)| !name.starts_with('_'))
                    .map(|(name, value)| (name.clone(), only_values(value)))
                    .collect(),
            ),
            Value::Array(items) => Value::Array(
                items
                    .iter()
                    .filter(|item| !item.is_null())
                    .map(only_values)
                    .collect(),
            ),
            other => other.clone(),
        }
    }

    #[test]
    fn an_element_without_a_value_is_no_value_of_any_parameter() {
        let shapes = load();
        let model = Model::from_definitions(&shapes.definitions);
        let parameters = super::r4_fixtures("SearchParameter-");
        let kinds: BTreeMap<String, String> = parameters
            .iter()
            .map(|parameter| {
                (
                    parameter["url"].as_str().unwrap().to_string(),
                    parameter["type"].as_str().unwrap().to_string(),
                )
            })
            .collect();
        let variant = Variant {
            full: true,
            stringly: false,
        };
        let mut resources: BTreeMap<String, (Value, Value)> = BTreeMap::new();
        let index = IndexId::new("any");
        let (mut compared, mut missing) = (0, 0);
        let mut differ = BTreeSet::new();
        for parameter in &parameters {
            let Some(extractor) = compile_parameter(parameter, &kinds) else {
                continue;
            };
            for base in parameter["base"].as_array().into_iter().flatten() {
                let Some(base) = base.as_str() else { continue };
                let (marked, plain) = resources.entry(base.to_string()).or_insert_with(|| {
                    let marked = without_some_values(&shapes.resource(base, variant), &mut 0);
                    let plain = only_values(&marked);
                    (marked, plain)
                });
                let read = |resource: &Value| {
                    (
                        extractor.keys(resource, "r1", &index, &model, &EmptyHost),
                        extractor.has_value(resource, &model, &EmptyHost),
                    )
                };
                let found = read(marked);
                if found != read(plain) {
                    differ.insert(format!("{base}.{}", parameter["code"].as_str().unwrap()));
                }
                // A path that is walked gives the element where evaluating it does.
                if let Source::Path(expr) = &extractor.source {
                    if let Some(walked) = refhir_fhirpath::member_values(expr, marked, &model) {
                        let evaluated = eval_items(expr, marked, &model, &EmptyHost);
                        let evaluated: Vec<_> = evaluated
                            .iter()
                            .filter_map(refhir_fhirpath::Value::node_json)
                            .collect();
                        assert_eq!(walked, evaluated, "{base}.{}", parameter["code"]);
                    }
                }
                compared += 1;
                missing += usize::from(!found.1);
            }
        }
        assert!(compared > 1000, "{compared}");
        assert!(
            missing > compared / 20,
            "{missing} of {compared} are missing"
        );
        // The one parameter that asks whether its element exists: `Patient.deceased.exists() and
        // Patient.deceased != false` is `false` where there is no element, and has no answer where
        // there is one that does not say.
        assert_eq!(differ, BTreeSet::from(["Patient.deceased".to_string()]));
    }

    fn evaluated_is_empty(
        extractor: &super::Extractor,
        expr: &refhir_fhirpath::Expr,
        resource: &Value,
        model: &Model,
    ) -> bool {
        path_strings_by_evaluating(extractor.kind, expr, resource, model, &EmptyHost).is_empty()
    }

    #[test]
    fn what_the_walk_is_unsure_of_it_leaves_to_the_evaluator() {
        let shapes = load();
        let model = Model::from_definitions(&shapes.definitions);
        let walk = |expression: &str, resource: &Value| {
            let expr = refhir_fhirpath::parse(expression).unwrap();
            refhir_fhirpath::member_values(&expr, resource, &model).map(|found| found.len())
        };
        let observation = json!({
            "resourceType": "Observation", "id": "o1", "status": "final",
            "valueQuantity": {"value": 1}, "code": {"coding": [{"code": "a"}, {"code": "b"}]}
        });
        // A bare path of elements the model holds is walked, however many values it finds.
        assert_eq!(walk("Observation.status", &observation), Some(1));
        assert_eq!(walk("Observation.code.coding.code", &observation), Some(2));
        assert_eq!(
            walk("Observation.code.coding.system", &observation),
            Some(0)
        );
        assert_eq!(walk("Observation.subject", &observation), Some(0));
        // A choice element, an element the model does not hold, `id`, a function, a union, another
        // type's name and a supertype's are the evaluator's.
        assert_eq!(walk("Observation.value", &observation), None);
        assert_eq!(walk("Observation.nothing", &observation), None);
        assert_eq!(walk("Observation.id", &observation), None);
        assert_eq!(walk("Observation.code.coding.first()", &observation), None);
        assert_eq!(
            walk("Observation.status | Observation.code", &observation),
            None
        );
        assert_eq!(walk("Patient.active", &observation), None);
        assert_eq!(walk("Resource.id", &observation), None);
        assert_eq!(walk("Observation.status.where(1 = 1)", &observation), None);
        // A boolean or a number written as a string is turned into one by the evaluator.
        let slot = json!({"resourceType": "Slot", "overbooked": "true"});
        assert_eq!(walk("Slot.overbooked", &slot), None);
        assert_eq!(
            walk(
                "Slot.overbooked",
                &json!({"resourceType": "Slot", "overbooked": true})
            ),
            Some(1)
        );
        // With no model loaded nothing is known, so nothing is walked.
        let expr = refhir_fhirpath::parse("Observation.status").unwrap();
        assert!(refhir_fhirpath::member_values(&expr, &observation, &Model::new()).is_none());
    }
}
