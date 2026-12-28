//! A live query that keeps its last result and applies to it the resources a commit changed,
//! instead of running the whole search again.
//!
//! Only a search whose result is a function of its own type's documents alone is kept, and only
//! while its page holds every match. Anything else, and any step that cannot be proven to give
//! what a full run gives, falls back to a full run.

use std::collections::BTreeSet;
use std::sync::RwLock;

use refhir_database::{Database, ReadSet};
use refhir_fhir::{Catalog, SortOrder};
use refhir_types::{TabletId, Timestamp};
use serde_json::{json, Value};

use super::{execute_keyed, Source};

#[cfg(test)]
thread_local! {
    /// The steps applied on this thread, for tests that check a step was taken.
    pub(crate) static APPLIED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The most changed resources one step applies. More is a full run.
const MOST_CHANGED: usize = 64;

/// The largest page a search returns (`refhir_fhir`'s `MAX_PAGE`).
const MAX_PAGE: usize = 1000;

/// Parameters other than plain ones that a kept search may have.
const BASE_PARAMS: &[&str] = &[
    "_id",
    "_lastUpdated",
    "_tag",
    "_profile",
    "_security",
    "_source",
];

/// Modifiers that are answered from the resource alone.
const OWN_MODIFIERS: &[&str] = &["exact", "contains", "missing", "not"];

/// How a live query's search may be kept, decided once from its operation and arguments.
pub(super) struct Plan {
    type_name: String,
    tablet: TabletId,
    order: SortOrder,
    /// The page size. `None` pages every match.
    count: Option<usize>,
    names: Vec<String>,
}

impl Plan {
    /// A plain sorted search of one type, on the first page, with nothing included and a total
    /// that counts the matches. `None` for anything else.
    pub(super) fn new(catalog: &Catalog, path: &str, args: &Value) -> Option<Self> {
        let type_name = path.strip_suffix("/search")?;
        let object = args.as_object()?;
        let mut sort = None;
        let mut count = None;
        let mut default_count = None;
        let mut names = Vec::new();
        for (key, value) in object {
            match key.as_str() {
                "_sort" => sort = Some(value.as_str()?),
                "_count" => count = Some(value.as_str()?.parse::<usize>().ok()?),
                refhir_fhir::DEFAULT_COUNT => {
                    default_count = Some(value.as_str()?.parse::<usize>().ok()?);
                }
                // A scope that de-identifies changes each entry, and one limited by a search
                // filters the page after it is cut.
                "_readScopes" => {
                    let plain = value.as_array()?.iter().all(|scope| {
                        scope.as_str().is_some_and(|scope| {
                            scope != refhir_fhir::DEIDENTIFIED_SCOPE && !scope.contains('?')
                        })
                    });
                    if !plain {
                        return None;
                    }
                }
                _ => {
                    let (name, modifier) = key.split_once(':').unwrap_or((key, ""));
                    if name.contains('.')
                        || (name.starts_with('_') && !BASE_PARAMS.contains(&name))
                        || !(modifier.is_empty() || OWN_MODIFIERS.contains(&modifier))
                    {
                        return None;
                    }
                    let plain = match value {
                        Value::String(_) => true,
                        Value::Array(items) => items.iter().all(Value::is_string),
                        _ => false,
                    };
                    if !plain {
                        return None;
                    }
                    names.push(key.clone());
                }
            }
        }
        let count = count.or(default_count.filter(|size| *size > 0));
        let count = count.map(|count| count.min(MAX_PAGE));
        if count == Some(0) {
            return None;
        }
        let sort = sort?;
        let order = SortOrder::parse(catalog, type_name, sort)?;
        names.extend(
            sort.split(',')
                .map(|term| term.trim_start_matches(['-', '+']).to_string()),
        );
        Some(Self {
            type_name: type_name.to_string(),
            tablet: TabletId::new(type_name),
            order,
            count,
            names,
        })
    }

    fn stamp(&self, catalog: &Catalog) -> String {
        let names: Vec<&str> = self.names.iter().map(String::as_str).collect();
        refhir_fhir::definitions_stamp(catalog, &self.type_name, &names)
    }

    /// Whether every index `reads` names belongs to the searched type.
    fn reads_own_type(&self, reads: &ReadSet) -> bool {
        reads.indexes().all(|index| {
            index
                .as_str()
                .strip_prefix(self.type_name.as_str())
                .is_some_and(|rest| rest.starts_with('/'))
        })
    }

    /// Whether a page of `len` matches holds every match.
    fn holds_all(&self, len: usize) -> bool {
        self.count.is_none_or(|count| len < count)
    }
}

/// The sort keys and the id of one entry.
type Rank = (Vec<Vec<u8>>, String);

/// The last result of a kept live query, at the snapshot it was taken at.
pub(super) struct Kept {
    at: Timestamp,
    value: Value,
    /// The sort keys and the id of each entry, in the order of the entries. Worked out at the
    /// first step that needs them.
    ranked: Option<Vec<Rank>>,
    /// What the last full run read. It holds every match at any snapshot, as long as the
    /// definitions are the same.
    reads: ReadSet,
    stamp: String,
}

/// The matches of a search bundle, when it is a page that holds all of them and nothing else.
fn all_matches<'v>(plan: &Plan, value: &'v Value) -> Option<&'v [Value]> {
    if value.get("resourceType")? != "Bundle" || value.get("type")? != "searchset" {
        return None;
    }
    let entries = value.get("entry")?.as_array()?;
    let matches = entries.iter().all(|entry| {
        entry.pointer("/search/mode").and_then(Value::as_str) == Some("match")
            && entry.pointer("/resource/id").is_some_and(Value::is_string)
    });
    let total = value.get("total")?.as_u64()?;
    (matches && total == entries.len() as u64 && plan.holds_all(entries.len()))
        .then_some(entries.as_slice())
}

impl Kept {
    /// Keeps the result of a full run, when a step can start from it.
    pub(super) fn from_run(
        plan: &Plan,
        catalog: &RwLock<Catalog>,
        value: &Value,
        ts: Timestamp,
        reads: &ReadSet,
    ) -> Option<Self> {
        if !plan.reads_own_type(reads) {
            return None;
        }
        all_matches(plan, value)?;
        let stamp = plan.stamp(&catalog.read().expect("catalog"));
        Some(Self {
            at: ts,
            value: value.clone(),
            ranked: None,
            reads: reads.clone(),
            stamp,
        })
    }

    /// The kept result as JSON text.
    pub(super) fn text(&self) -> String {
        self.value.to_string()
    }
}

/// A step that gave the result a full run would give, at `ts`.
pub(super) struct Step {
    /// The kept result changed. It is false when nothing it depends on changed.
    pub changed: bool,
    pub ts: Timestamp,
    pub reads: ReadSet,
}

fn ranked_of(plan: &Plan, catalog: &Catalog, entries: &[Value]) -> Option<Vec<Rank>> {
    entries
        .iter()
        .map(|entry| {
            let resource = entry.get("resource")?;
            let id = resource.get("id")?.as_str()?.to_string();
            Some((plan.order.keys(catalog, &plan.type_name, resource)?, id))
        })
        .collect()
}

/// Whether `ranked` is in the order the search gives, with no id twice.
fn in_order(plan: &Plan, ranked: &[Rank]) -> bool {
    ranked.windows(2).all(|pair| {
        plan.order
            .compare((&pair[0].0, &pair[0].1), (&pair[1].0, &pair[1].1))
            == std::cmp::Ordering::Less
    })
}

/// The search of `args`, limited to the resources `ids`.
fn limited(args: &Value, ids: &BTreeSet<String>) -> Value {
    let mut args = args.clone();
    let joined = ids.iter().cloned().collect::<Vec<_>>().join(",");
    let object = args.as_object_mut().expect("checked by Plan::new");
    let id = match object.remove("_id") {
        None => json!(joined),
        Some(Value::Array(mut items)) => {
            items.push(json!(joined));
            Value::Array(items)
        }
        Some(other) => json!([other, joined]),
    };
    object.insert("_id".into(), id);
    object.insert("_count".into(), json!(ids.len().to_string()));
    args
}

/// Applies to `kept` what the commits since it changed, and gives the result a full run would
/// give now. `None` when that cannot be proven: the caller then runs the search in full.
pub(super) async fn step(
    source: &Source,
    plan: &Plan,
    kept: &mut Kept,
    path: &str,
    args: &Value,
    key: &str,
) -> Option<Step> {
    let db: &Database = &source.db;
    {
        let catalog = source.catalog.read().expect("catalog");
        if plan.stamp(&catalog) != kept.stamp {
            return None;
        }
        if kept.ranked.is_none() {
            let entries = all_matches(plan, &kept.value)?;
            let ranked = ranked_of(plan, &catalog, entries)?;
            // Keys worked out here that disagree with the order the search gave are not trusted.
            if !in_order(plan, &ranked) {
                return None;
            }
            kept.ranked = Some(ranked);
        }
    }
    let latest = db.latest_ts();
    let mut ids = db.changed_ids(&plan.tablet, kept.at, latest)?;
    if ids.is_empty() {
        kept.at = latest;
        #[cfg(test)]
        APPLIED.set(APPLIED.get() + 1);
        return Some(Step {
            changed: false,
            ts: latest,
            reads: kept.reads.clone(),
        });
    }
    // A commit may land while the limited search runs. It is run once more for what it missed.
    for _ in 0..2 {
        if ids.len() > MOST_CHANGED {
            return None;
        }
        let result = execute_keyed(source, path, limited(args, &ids), key)
            .await
            .ok()?;
        if result.wrote || !plan.reads_own_type(&result.reads) {
            return None;
        }
        let since = db.changed_ids(&plan.tablet, kept.at, result.ts)?;
        if !since.is_subset(&ids) {
            ids.extend(since);
            continue;
        }
        let found_ranked = {
            let found = all_matches(plan, &result.value)?;
            let catalog = source.catalog.read().expect("catalog");
            ranked_of(plan, &catalog, found)?
        };
        if found_ranked.iter().any(|(_, id)| !ids.contains(id)) {
            return None;
        }
        // From here on `kept` is taken apart: a step that fails leaves it to the full run to
        // replace.
        let mut value = result.value;
        let Value::Array(found) = value["entry"].take() else {
            return None;
        };
        let old_ranked = kept.ranked.take()?;
        let Value::Array(old_entries) = kept.value["entry"].take() else {
            return None;
        };
        let mut merged: Vec<(Rank, Value)> = old_ranked
            .into_iter()
            .zip(old_entries)
            .filter(|((_, id), _)| !ids.contains(id))
            .chain(found_ranked.into_iter().zip(found))
            .collect();
        merged.sort_by(|left, right| {
            plan.order
                .compare((&left.0 .0, &left.0 .1), (&right.0 .0, &right.0 .1))
        });
        if !plan.holds_all(merged.len()) {
            return None;
        }
        let (ranked, entries): (Vec<_>, Vec<_>) = merged.into_iter().unzip();
        kept.value["total"] = json!(entries.len());
        kept.value["entry"] = Value::Array(entries);
        kept.ranked = Some(ranked);
        kept.at = result.ts;
        let mut reads = kept.reads.clone();
        reads.extend(result.reads);
        #[cfg(test)]
        APPLIED.set(APPLIED.get() + 1);
        return Some(Step {
            changed: true,
            ts: result.ts,
            reads,
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use serde_json::json;

    use super::{limited, Plan};

    #[test]
    fn only_a_plain_sorted_first_page_is_kept() {
        let (_, catalog, _) = crate::tests::strict();
        let catalog = catalog.read().unwrap();
        let kept = |path: &str, args: serde_json::Value| Plan::new(&catalog, path, &args).is_some();
        assert!(kept(
            "Patient/search",
            json!({"active": "true", "_sort": "family", "_count": "1000"})
        ));
        assert!(kept(
            "Observation/search",
            json!({"subject": "Patient/p", "date": ["ge2020", "lt2021"], "_sort": "-date"})
        ));
        for args in [
            json!({"active": "true"}),
            json!({"active": "true", "_sort": "family", "_include": "Patient:organization"}),
            json!({"active": "true", "_sort": "family", "_revinclude": "Observation:subject"}),
            json!({"general-practitioner.name": "x", "_sort": "family"}),
            json!({"_has:Observation:subject:code": "x", "_sort": "family"}),
            json!({"active": "true", "_sort": "family", "_total": "accurate"}),
            json!({"active": "true", "_sort": "family", "_offset": "10"}),
            json!({"active": "true", "_sort": "family", "_cursor": "abc"}),
            json!({"active": "true", "_sort": "family", "_elements": "id"}),
            json!({"active": "true", "_sort": "family", "_summary": "true"}),
            json!({"active": "true", "_sort": "family", "_compartment": "Patient/p"}),
            json!({"active": "true", "_sort": "family", "_patientCompartment": "Patient/p"}),
            json!({"active": "true", "_sort": "family", "_deidentify": "true"}),
            json!({"active": "true", "_sort": "family", "_readScopes": ["deidentified"]}),
            json!({"active": "true", "_sort": "family", "_readScopes": ["user/Patient.rs?active=true"]}),
            json!({"code:in": "http://x/vs", "_sort": "family"}),
            json!({"active": "true", "_sort": "family", "_count": "0"}),
        ] {
            assert!(!kept("Patient/search", args.clone()), "{args}");
        }
        assert!(!kept("Patient/read", json!({"id": "p", "_sort": "family"})));
    }

    #[test]
    fn a_limited_search_adds_its_ids_to_those_asked_for() {
        let ids: BTreeSet<String> = ["a".to_string(), "b".to_string()].into();
        let args = limited(&json!({"active": "true", "_count": "5"}), &ids);
        assert_eq!(args["_id"], "a,b");
        assert_eq!(args["_count"], "2");
        let args = limited(&json!({"_id": "a,c"}), &ids);
        assert_eq!(args["_id"], json!(["a,c", "a,b"]));
    }
}
