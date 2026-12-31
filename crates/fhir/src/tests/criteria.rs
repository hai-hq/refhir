//! `Criteria` answers for one resource what a search answers for all of them. Each query here is
//! asked both ways of every resource, at every commit of a small history, under both reference
//! policies.

use std::collections::{BTreeMap, BTreeSet};

use refhir_types::{Interval, Timestamp};
use serde_json::{json, Value};

use super::{empty, Harness};
use crate::catalog::ReferencePolicy;
use crate::package::{install_package_dir, minir4_dir};
use crate::search::{add_param, search, Criteria};

fn params(query: &str) -> BTreeMap<String, String> {
    let mut params = BTreeMap::new();
    for pair in query.split('&').filter(|pair| !pair.is_empty()) {
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        add_param(&mut params, name.to_string(), value.to_string());
    }
    params
}

const PATIENTS: &[&str] = &[
    "",
    "active=true",
    "active=false",
    "active:not=true",
    "active:missing=true",
    "name=Ann",
    "name=Ann,Bee",
    "name=An&name=Le",
    "name:exact=Ann",
    "name:contains=n",
    "name=Nobody",
    "identifier=http://example.org/mrn|1",
    "identifier=http://example.org/mrn|&active=true",
    "identifier=|2",
    "identifier=|2,http://example.org/mrn|1",
    "identifier:not=|2",
    "_id=p1",
    "_id=p1,p3&active=true",
    "_filter=name eq Ann or active eq false",
    // How a result is shown says nothing about what matches.
    "active=true&_sort=-name&_total=none",
    "_has:Observation:subject:code=8480-6",
    "_has:Observation:subject:code=8480-6,other&active=true",
    "_has:Observation:subject:code:not=8480-6",
    "_has:Observation:subject:code=8480-6&_has:Observation:subject:code=other",
    "_has:Observation:subject:code=http://loinc.org|",
    "_has:Observation:subject:code=|8480-6",
    "_has:Observation:subject:code=nothing",
];

const OBSERVATIONS: &[&str] = &[
    "",
    "code=8480-6",
    "code=http://loinc.org|8480-6",
    "code=http://loinc.org|",
    "code:not=urn:local|",
    "code=|8480-6",
    "code:not=|8480-6",
    "code:not=8480-6",
    "date=ge2026-01-02",
    "date=ge2026-01-01&date=lt2026-01-03",
    "subject=Patient/p1",
    "subject:Patient.name=Ann",
    "subject:Patient.active=true",
    "subject:Patient.identifier=|2",
    "subject:Patient.active=true&code=8480-6",
    "subject:Patient.active=true&subject:Patient.name=Ann",
    "subject:Patient._has:Observation:subject:code=other",
    "subject:Patient.name:exact=Nobody",
];

/// Refused by a search, so nothing matches them.
const REFUSED: &[(&str, &str)] = &[
    ("Patient", "bogus=1"),
    ("Patient", "_has:Observation:subject:bogus=1"),
    ("Patient", "_query=named"),
    ("Patient", "_sort=bogus"),
    ("Patient", "_count=many"),
    ("Observation", "date=notadate"),
    ("Observation", "bogus.name=Ann"),
    ("Observation", "subject:Patient.bogus=1"),
];

fn write(harness: &Harness, op: &str, args: Value) -> Timestamp {
    let catalog = harness.catalog.read().unwrap();
    crate::run::run(&harness.db, &catalog, op, &args)
        .unwrap_or_else(|err| panic!("{op} {args}: {err}"))
        .ts
}

/// Patients and Observations that come, change and go, and the time of each commit.
fn history(harness: &Harness, urls: bool) -> Vec<Timestamp> {
    let patient = |id: &str, active: Option<bool>, names: &[&str]| {
        let mut patient = json!({
            "resourceType": "Patient", "id": id,
            "identifier": [{"system": "http://example.org/mrn", "value": &id[1..]}],
            "name": names.iter().map(|name| json!({"family": name})).collect::<Vec<_>>()
        });
        if let Some(active) = active {
            patient["active"] = json!(active);
        }
        ("Patient/update", json!({"id": id, "resource": patient}))
    };
    let observation = |id: &str, subject: &str, code: &str, day: u8| {
        let observation = json!({
            "resourceType": "Observation", "id": id, "status": "final",
            "subject": {"reference": subject},
            "code": {"coding": [{"system": "http://loinc.org", "code": code}]},
            "effectiveDateTime": format!("2026-01-{day:02}T10:00:00Z")
        });
        (
            "Observation/update",
            json!({"id": id, "resource": observation}),
        )
    };
    let mut steps = vec![
        patient("p1", Some(true), &["Ann", "Lee"]),
        patient("p2", Some(false), &["Bee"]),
        patient("p3", None, &["Cal"]),
        observation("o1", "Patient/p1", "8480-6", 1),
        observation("o2", "Patient/p1", "other", 2),
        observation("o3", "Patient/p2", "8480-6", 3),
        patient("p1", Some(false), &["Ann"]),
        observation("o1", "Patient/p3", "8480-6", 1),
        ("Observation/delete", json!({"id": "o2"})),
        patient("p2", Some(true), &["Bee", "Ann"]),
        observation("o4", "Patient/p1", "other", 4),
    ];
    // The same value and the same code, with no system any more.
    let mut plain = [
        patient("p2", Some(true), &["Bee"]),
        observation("o3", "Patient/p2", "8480-6", 3),
    ];
    for (path, (_, args)) in ["/resource/identifier/0", "/resource/code/coding/0"]
        .iter()
        .zip(&mut plain)
    {
        let element = args.pointer_mut(path).and_then(Value::as_object_mut);
        element.unwrap().remove("system").unwrap();
    }
    steps.extend(plain);
    if urls {
        // Only this policy takes a reference written as a URL, or to what is not there.
        steps.push(observation(
            "o5",
            "http://elsewhere.example/fhir/Patient/p3",
            "other",
            5,
        ));
        steps.push(observation("o6", "Patient/absent", "8480-6", 6));
    }
    steps
        .into_iter()
        .map(|(op, args)| write(harness, op, args))
        .collect()
}

#[test]
fn a_resource_matches_criteria_exactly_when_the_search_finds_it() {
    for policy in [ReferencePolicy::Strict, ReferencePolicy::Fhir] {
        let harness = empty();
        install_package_dir(&harness.store, &harness.db, &harness.catalog, minir4_dir()).unwrap();
        {
            let mut catalog = harness.catalog.write().unwrap();
            catalog.set_update_create(true);
            catalog.set_reference_policy(policy);
        }
        let commits = history(&harness, policy == ReferencePolicy::Fhir);
        let catalog = harness.catalog.read().unwrap();
        for (type_name, queries) in [("Patient", PATIENTS), ("Observation", OBSERVATIONS)] {
            let model = catalog.get(type_name).unwrap();
            for query in queries {
                let query = params(query);
                let criteria = Criteria::parse(&catalog, type_name, &query)
                    .unwrap_or_else(|err| panic!("{type_name}?{query:?}: {err}"));
                let mut ever = BTreeSet::new();
                for ts in &commits {
                    let mut tx = harness.db.begin_at(*ts);
                    let found: BTreeSet<String> =
                        super::matched_ids(&search(&mut tx, &catalog, model, &query).unwrap())
                            .into_iter()
                            .collect();
                    let stored = tx.index_range(&model.by_id(), Interval::all()).unwrap();
                    let matched: BTreeSet<String> = stored
                        .iter()
                        .filter(|row| {
                            let mut tx = harness.db.begin_at(*ts);
                            criteria
                                .matches(&mut tx, &catalog, type_name, &row.json)
                                .unwrap()
                        })
                        .map(|row| row.id.id_str().unwrap().to_string())
                        .collect();
                    assert_eq!(matched, found, "{policy:?} {type_name}?{query:?} at {ts:?}");
                    ever.extend(found);
                }
                // The queries say something about this data, except those made to find nothing.
                let nothing = query
                    .values()
                    .any(|value| value.contains("Nobody") || value == "nothing");
                assert_eq!(ever.is_empty(), nothing, "{type_name}?{query:?}: {ever:?}");
            }
        }
        for (type_name, query) in REFUSED {
            let model = catalog.get(type_name).unwrap();
            let query = params(query);
            let mut tx = harness.db.begin();
            assert!(search(&mut tx, &catalog, model, &query).is_err());
            assert!(
                Criteria::parse(&catalog, type_name, &query).is_err(),
                "{type_name}?{query:?}"
            );
        }
    }
}
