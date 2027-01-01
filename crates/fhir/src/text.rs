//! Text and trigram rows: index rows that let `_text` and `:contains` read an index range, on
//! SQLite and Postgres alike, and so keep a live query on them live. `_content` matches folded
//! words too, but writes no rows and checks each resource.
//!
//! Text is folded first ([`fold`]). `_text` writes one row for each word of the narrative. A
//! string parameter writes one row for each three-character
//! sequence (trigram) of each value, in an index of its own (`Type/name:contains`). A key is the
//! term, a 0 byte, and the resource id. A resource with more than [`MAX_TERMS`] terms for one
//! index writes only an overflow row (a 0 byte and the id), and every search reads those rows too.
//!
//! The rows only find candidates: a search checks each candidate in memory, so the answer is exact.

use std::collections::BTreeSet;
use std::sync::RwLock;

use refhir_database::{CommitError, Database, IndexPut};
use refhir_fhirpath::{Host, Model};
use refhir_persistence::PersistenceGlobalKey;
use refhir_types::{IndexId, Interval, TabletId};
use serde_json::Value;
use unicode_normalization::char::is_combining_mark;
use unicode_normalization::UnicodeNormalization;

use crate::backfill::{DocumentIds, Limits, StoredKeys};
use crate::catalog::{Catalog, ResourceModel, SearchParam};
use crate::error::FhirError;
use crate::extract::{narrative_text, strip_tags, Extractor};
use crate::resolve::TxHost;

/// The version of the rules that make the rows. A change to [`fold`], the word rules, or the key
/// layout raises it, and the next start with text rows on builds them again.
pub const TEXT_ROWS_VERSION: u64 = 1;

/// Most distinct terms one resource writes to one text index.
pub const MAX_TERMS: usize = 1000;

/// A word is indexed by at most this many characters.
pub const MAX_WORD_CHARS: usize = 40;

/// How many characters a `:contains` value needs to read trigram rows.
pub const TRIGRAM_CHARS: usize = 3;

/// Whether text rows are written and read. `on` is the `[search] text_rows` setting: writes add the
/// rows, and `_text`, `_content`, and `:contains` match folded text. `ready` says the rows of every
/// stored resource are built, so a search may read them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TextRows {
    pub on: bool,
    pub ready: bool,
}

/// What a parameter's text rows are made of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TextSource {
    /// `_text`: the words of the narrative.
    Narrative,
    /// `_content`: the words of every string in the resource.
    Content,
    /// A string parameter: the trigrams of each value.
    Trigrams,
}

/// Lowercase, without accents, in compatibility form (NFKD), and without control characters.
pub fn fold(text: &str) -> String {
    text.nfkd()
        .filter(|c| !is_combining_mark(*c) && !c.is_control())
        .flat_map(char::to_lowercase)
        .collect()
}

/// The words of folded text: runs of letters and digits.
fn words(folded: &str) -> impl Iterator<Item = &str> {
    folded
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
}

/// The words of a query, folded, each once.
pub(crate) fn query_words(query: &str) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for word in words(&fold(query)) {
        if !found.iter().any(|seen| seen == word) {
            found.push(word.to_string());
        }
    }
    found
}

fn truncated(word: &str) -> &str {
    match word.char_indices().nth(MAX_WORD_CHARS) {
        Some((at, _)) => &word[..at],
        None => word,
    }
}

/// The trigrams of folded text, each once.
fn trigrams(folded: &str) -> Vec<String> {
    let chars: Vec<char> = folded.chars().collect();
    let mut found: Vec<String> = chars
        .windows(TRIGRAM_CHARS)
        .map(|window| window.iter().collect())
        .collect();
    found.sort();
    found.dedup();
    found
}

fn term_key(term: &str, id: &str) -> Vec<u8> {
    let mut key = term.as_bytes().to_vec();
    key.push(0);
    key.extend_from_slice(id.as_bytes());
    key
}

fn overflow_key(id: &str) -> Vec<u8> {
    let mut key = vec![0];
    key.extend_from_slice(id.as_bytes());
    key
}

/// The rows of resources past [`MAX_TERMS`].
pub(crate) fn overflow_interval() -> Interval {
    Interval::prefix(vec![0])
}

/// The rows of every word that starts with `word`.
fn word_interval(word: &str) -> Interval {
    Interval::prefix(truncated(word).as_bytes().to_vec())
}

fn trigram_interval(trigram: &str) -> Interval {
    let mut prefix = trigram.as_bytes().to_vec();
    prefix.push(0);
    Interval::prefix(prefix)
}

/// The index of a string parameter's trigram rows.
pub(crate) fn trigram_index(model: &ResourceModel, name: &str) -> IndexId {
    IndexId::new(format!("{}/{name}:contains", model.name))
}

/// The index that holds `param`'s text rows. `_content` has none: a row for each word of every
/// string grew the XS index log by 244%.
pub(crate) fn text_index(model: &ResourceModel, param: &SearchParam) -> Option<IndexId> {
    match param.extractor.text_source()? {
        TextSource::Trigrams => Some(trigram_index(model, &param.name)),
        TextSource::Narrative => Some(param.index.clone()),
        TextSource::Content => None,
    }
}

/// Every string of a resource, with the markup taken out of an XHTML narrative.
fn content_strings(value: &Value, found: &mut Vec<String>) {
    match value {
        Value::String(text) if text.starts_with("<div") => found.push(strip_tags(text)),
        Value::String(text) => found.push(text.clone()),
        Value::Array(items) => items.iter().for_each(|item| content_strings(item, found)),
        Value::Object(map) => map.values().for_each(|item| content_strings(item, found)),
        _ => {}
    }
}

/// The folded words a source reads from a resource, whole.
fn resource_words(source: TextSource, resource: &Value) -> BTreeSet<String> {
    let texts = match source {
        TextSource::Narrative => vec![narrative_text(resource)],
        TextSource::Content => {
            let mut found = Vec::new();
            content_strings(resource, &mut found);
            found
        }
        TextSource::Trigrams => Vec::new(),
    };
    let mut set = BTreeSet::new();
    for text in texts {
        for word in words(&fold(&text)) {
            set.insert(word.to_string());
        }
    }
    set
}

/// The terms a parameter writes for a resource.
fn terms(
    param: &SearchParam,
    source: TextSource,
    resource: &Value,
    path_model: &Model,
    host: &dyn Host,
) -> BTreeSet<String> {
    match source {
        TextSource::Trigrams => param
            .extractor
            .indexed(resource, path_model, host)
            .iter()
            .flat_map(|value| trigrams(&fold(value)))
            .collect(),
        _ => resource_words(source, resource)
            .iter()
            .map(|word| truncated(word).to_string())
            .collect(),
    }
}

/// The text rows of `params` for a resource.
pub(crate) fn text_keys<'a>(
    model: &ResourceModel,
    params: impl Iterator<Item = &'a SearchParam>,
    resource: &Value,
    id: &str,
    path_model: &Model,
    host: &dyn Host,
) -> Vec<(IndexId, Vec<u8>)> {
    let mut keys = Vec::new();
    for param in params {
        let Some(source) = param.extractor.text_source() else {
            continue;
        };
        let Some(index) = text_index(model, param) else {
            continue;
        };
        let terms = terms(param, source, resource, path_model, host);
        if terms.len() > MAX_TERMS {
            keys.push((index, overflow_key(id)));
            continue;
        }
        keys.extend(terms.iter().map(|term| (index.clone(), term_key(term, id))));
    }
    keys
}

thread_local! {
    /// The last query `words_match` folded, and its words: a search asks the same of every row.
    static LAST_QUERY: std::cell::RefCell<(String, std::rc::Rc<Vec<String>>)> =
        std::cell::RefCell::new((String::new(), std::rc::Rc::new(Vec::new())));
}

/// `query_words(query)`, folded once for all the rows a search checks.
fn cached_query_words(query: &str) -> std::rc::Rc<Vec<String>> {
    LAST_QUERY.with(|last| {
        let mut last = last.borrow_mut();
        if last.0 != query {
            *last = (query.to_string(), std::rc::Rc::new(query_words(query)));
        }
        last.1.clone()
    })
}

/// Whether every word of `query` starts a word of `words`. A query with no word matches nothing.
fn words_match(words: &BTreeSet<String>, query: &str) -> bool {
    let wanted = cached_query_words(query);
    !wanted.is_empty()
        && wanted.iter().all(|word| {
            words
                .range(word.clone()..)
                .next()
                .is_some_and(|found| found.starts_with(word.as_str()))
        })
}

/// `_text` or `_content` with text rows on: whether any of `values` matches the resource.
pub(crate) fn text_match(source: TextSource, resource: &Value, values: &[String]) -> bool {
    let words = resource_words(source, resource);
    values.iter().any(|value| words_match(&words, value))
}

/// `:contains` with text rows on: whether a folded value holds any folded `wanted`.
pub(crate) fn contains_match(
    extractor: &Extractor,
    resource: &Value,
    wanted: &[String],
    path_model: &Model,
    host: &dyn Host,
) -> bool {
    let values: Vec<String> = extractor
        .indexed(resource, path_model, host)
        .iter()
        .map(|value| fold(value))
        .collect();
    wanted.iter().any(|needle| {
        let needle = fold(needle);
        values.iter().any(|value| value.contains(&needle))
    })
}

/// The ranges a text clause reads: for each alternative of the value (a comma is OR), the ranges of
/// its terms (all of them must match). An alternative with no term matches nothing.
pub(crate) struct TextProbe {
    pub index: IndexId,
    pub alternatives: Vec<Vec<Interval>>,
}

/// Most term ranges one alternative of a text clause reads. Every row is checked, so a subset of
/// the terms still finds every match.
const MAX_PROBE_TERMS: usize = 16;

/// Most term ranges a text clause reads over all its alternatives.
const MAX_PROBE_RANGES: usize = 256;

/// At most [`MAX_PROBE_TERMS`] of `terms`, spread over them.
fn some_terms(terms: Vec<Interval>) -> Vec<Interval> {
    let step = terms.len().div_ceil(MAX_PROBE_TERMS).max(1);
    terms.into_iter().step_by(step).collect()
}

/// The text probe of a clause, when its rows can find every match.
pub(crate) fn probe(
    model: &ResourceModel,
    param: &SearchParam,
    modifier: Option<&str>,
    values: &[String],
) -> Option<TextProbe> {
    let source = param.extractor.text_source()?;
    let alternatives = match (source, modifier) {
        (TextSource::Narrative, None) => values
            .iter()
            .map(|value| {
                query_words(value)
                    .iter()
                    .map(|word| word_interval(word))
                    .collect()
            })
            .collect(),
        (TextSource::Trigrams, Some("contains")) => {
            let mut alternatives = Vec::new();
            for value in values {
                let folded = fold(value);
                if folded.chars().count() < TRIGRAM_CHARS {
                    return None;
                }
                alternatives.push(
                    trigrams(&folded)
                        .iter()
                        .map(|t| trigram_interval(t))
                        .collect(),
                );
            }
            alternatives
        }
        _ => return None,
    };
    let alternatives: Vec<Vec<Interval>> = alternatives.into_iter().map(some_terms).collect();
    if alternatives.iter().map(Vec::len).sum::<usize>() > MAX_PROBE_RANGES {
        return None;
    }
    Some(TextProbe {
        index: text_index(model, param)?,
        alternatives,
    })
}

/// Resources whose text rows one commit of the build writes.
const BUILD_BATCH: usize = 64;

/// What the database says about its text rows.
fn stored_state(db: &Database) -> Result<(u64, bool), FhirError> {
    let value = db.global(PersistenceGlobalKey::TextRows)?;
    let field = |name: &str| value.as_ref().and_then(|value| value.get(name).cloned());
    Ok((
        field("version").and_then(|item| item.as_u64()).unwrap_or(0),
        field("built")
            .and_then(|item| item.as_bool())
            .unwrap_or(false),
    ))
}

fn store_state(db: &Database, built: bool) -> Result<(), FhirError> {
    let value = serde_json::json!({"version": TEXT_ROWS_VERSION, "built": built});
    Ok(db.set_global(PersistenceGlobalKey::TextRows, &value)?)
}

/// Sets up text rows at start, before the server serves: `on` is `[search] text_rows`, and
/// `writer` says this process writes. A writer with text rows on builds the rows of every stored
/// resource unless the database says they are built by the current rules. A writer with them off
/// records that the rows are no longer kept. A reader uses the rows only when they are built.
pub fn start_text_rows(
    db: &Database,
    catalog: &RwLock<Catalog>,
    on: bool,
    writer: bool,
) -> Result<(), FhirError> {
    let limits = Limits {
        batch: BUILD_BATCH,
        ..Limits::default()
    };
    start_text_rows_within(db, catalog, on, writer, limits)
}

/// [`start_text_rows`], with a build that keeps within the given limits.
pub fn start_text_rows_within(
    db: &Database,
    catalog: &RwLock<Catalog>,
    on: bool,
    writer: bool,
    limits: Limits,
) -> Result<(), FhirError> {
    let (version, built) = stored_state(db)?;
    let current = built && version == TEXT_ROWS_VERSION;
    if !writer {
        let ready = on && current;
        if on && !ready {
            tracing::warn!(
                target: "refhir_engine",
                "text rows are on but not built; searches check each resource until this process starts again after the writer builds them"
            );
        }
        catalog
            .write()
            .expect("catalog")
            .set_text_rows(TextRows { on, ready });
        return Ok(());
    }
    if !on {
        if built {
            store_state(db, false)?;
        }
        catalog
            .write()
            .expect("catalog")
            .set_text_rows(TextRows::default());
        return Ok(());
    }
    catalog.write().expect("catalog").set_text_rows(TextRows {
        on: true,
        ready: current,
    });
    if current {
        return Ok(());
    }
    store_state(db, false)?;
    let started = std::time::Instant::now();
    let types: Vec<String> = catalog
        .read()
        .expect("catalog")
        .resource_models()
        .map(|model| model.name.clone())
        .collect();
    let mut written = 0;
    for type_name in types {
        written += build_type(db, catalog, &type_name, limits)?;
    }
    store_state(db, true)?;
    catalog.write().expect("catalog").set_text_rows(TextRows {
        on: true,
        ready: true,
    });
    tracing::info!(
        target: "refhir_engine",
        "built text rows for {written} resources in {:.1?}",
        started.elapsed()
    );
    Ok(())
}

/// Writes the text rows of every resource of one type, and removes the rows of resources that
/// are gone or have changed. Returns how many resources it wrote rows for.
fn build_type(
    db: &Database,
    catalog: &RwLock<Catalog>,
    type_name: &str,
    limits: Limits,
) -> Result<usize, FhirError> {
    let indexes: Vec<IndexId> = {
        let guard = catalog.read().expect("catalog");
        let model = guard.get(type_name)?;
        let indexes: BTreeSet<IndexId> = model
            .writer_params()
            .filter_map(|param| text_index(model, param))
            .collect();
        indexes.into_iter().collect()
    };
    if indexes.is_empty() {
        return Ok(0);
    }
    let mut live = DocumentIds::after(db, type_name, None, limits.page)?;
    let mut from = String::new();
    let mut written = 0;
    loop {
        let stored = StoredKeys::load(db, &indexes, &from, limits)?;
        // The live resources and those with rows, in one order: a resource written while the rows
        // were not kept has none, and one deleted then has left its rows.
        let mut with_rows = stored.ids().peekable();
        loop {
            let mut batch = Vec::with_capacity(limits.batch);
            while batch.len() < limits.batch {
                let next = with_rows.peek().copied();
                let id = live.next_if(|id| {
                    stored.covers(id) && next.is_none_or(|next| id <= next.as_str())
                })?;
                match id {
                    Some(id) => {
                        with_rows.next_if(|next| **next == id);
                        batch.push(id);
                    }
                    None => match with_rows.next() {
                        Some(gone) => batch.push(gone.clone()),
                        None => break,
                    },
                }
            }
            if batch.is_empty() {
                break;
            }
            let mut attempt = 0;
            written += loop {
                match build_batch(db, catalog, type_name, &batch, &stored) {
                    Ok(count) => break count,
                    Err(CommitError::Occ(_)) if attempt < crate::run::MAX_OCC_FAILURES => {
                        attempt += 1;
                    }
                    Err(err) => return Err(FhirError::Storage(err.to_string())),
                }
            };
            // The server does not serve yet, so no transaction is open that would be checked
            // against this commit, and the write log need not keep every key it wrote.
            db.forget_writes_through(db.latest_ts());
        }
        // The next window starts where this one ends, not at the next live resource: one that is
        // gone may be between them.
        match &stored.before {
            Some(before) => from.clone_from(before),
            None => return Ok(written),
        }
    }
}

fn build_batch(
    db: &Database,
    catalog: &RwLock<Catalog>,
    type_name: &str,
    ids: &[String],
    stored: &StoredKeys,
) -> Result<usize, CommitError> {
    let invalid = |err: &dyn std::fmt::Display| CommitError::Invalid(err.to_string());
    let mut tx = db.begin();
    tx.skip_cache();
    let guard = catalog.read().expect("catalog");
    let model = guard.get(type_name).map_err(|err| invalid(&err))?;
    let tablet = model.tablet();
    let wanted: Vec<(TabletId, String)> =
        ids.iter().map(|id| (tablet.clone(), id.clone())).collect();
    tx.prefetch(&wanted).map_err(|err| invalid(&err))?;
    let mut written = 0;
    for id in ids {
        let document = tx
            .get(&tablet, id, &model.by_id())
            .map_err(|err| invalid(&err))?;
        let keys: BTreeSet<(IndexId, Vec<u8>)> = match document {
            Some(document) => {
                let host = TxHost::new(&mut tx, &guard);
                text_keys(
                    model,
                    model.writer_params(),
                    &document.json,
                    id,
                    guard.path_model(),
                    &host,
                )
                .into_iter()
                .collect()
            }
            None => BTreeSet::new(),
        };
        let old_keys = stored.of(id);
        let added: Vec<_> = keys.difference(&old_keys).cloned().collect();
        let removed: Vec<_> = old_keys.difference(&keys).cloned().collect();
        if added.is_empty() && removed.is_empty() {
            continue;
        }
        written += usize::from(!keys.is_empty());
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
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folding_drops_case_accents_and_compatibility_forms() {
        assert_eq!(fold("José MÜLLER"), "jose muller");
        assert_eq!(fold("ﬁnal Ｃａｓｅ"), "final case");
        assert_eq!(fold("İstanbul"), "istanbul");
        assert_eq!(fold("a\u{0}b"), "ab");
    }

    #[test]
    fn a_query_word_matches_the_start_of_a_word() {
        let words: BTreeSet<String> = ["chest", "pain", "acute"].map(String::from).into();
        assert!(words_match(&words, "Pain chest"));
        assert!(words_match(&words, "ches"));
        assert!(!words_match(&words, "hest"));
        assert!(!words_match(&words, "pain fever"));
        assert!(!words_match(&words, "!!"));
    }

    #[test]
    fn a_long_word_is_indexed_by_its_first_characters() {
        let long = "a".repeat(MAX_WORD_CHARS + 10);
        assert_eq!(truncated(&long).chars().count(), MAX_WORD_CHARS);
        assert!(word_interval(&long).contains(&term_key(truncated(&long), "id")));
    }

    #[test]
    fn a_long_contains_value_reads_a_spread_of_its_trigrams() {
        let folded = fold(&"abcdefghij".repeat(200));
        let terms: Vec<Interval> = trigrams(&folded)
            .iter()
            .map(|trigram| trigram_interval(trigram))
            .collect();
        assert_eq!(terms.len(), 10);
        let all = (0..2000)
            .map(|at| trigram_interval(&format!("{at:03}")))
            .collect();
        let some = some_terms(all);
        assert!(some.len() <= MAX_PROBE_TERMS, "{}", some.len());
        assert_eq!(some[0], trigram_interval("000"));
        assert_eq!(some_terms(terms.clone()), terms);
    }

    #[test]
    fn each_trigram_of_a_value_is_a_term() {
        assert_eq!(trigrams("smith"), ["ith", "mit", "smi"]);
        assert!(trigrams("ab").is_empty());
        let key = term_key("mit", "p1");
        assert!(trigram_interval("mit").contains(&key));
        assert!(!trigram_interval("mi").contains(&key));
        assert!(overflow_interval().contains(&overflow_key("p1")));
        assert!(!overflow_interval().contains(&key));
    }
}
