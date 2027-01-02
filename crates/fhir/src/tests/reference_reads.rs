//! A compartment search, a `_has`, and a chain read the resources that refer to what they name, not
//! the whole type.
//!
//! `Patient/p1/Condition` read every Condition and kept those of `p1`. `Patient?_has:Condition:
//! patient:code=x` asked each Patient what refers to it. A chain decoded every row of the other
//! parameter. On a data set of 1,000 patients each took 0.3 to 1.7 s. These tests hold each search
//! to the resources it names: its work does not grow when other patients are added, its answer is
//! the answer of the search that reads the whole type, and a live query of it wakes for its own
//! resources only.

use refhir_database::{Invalidation, ReadSet, SubToken};
use refhir_types::Timestamp;
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};

use super::*;
use crate::search::{search_counted, search_reference, Handling, Work, PATIENT_COMPARTMENT};

const COMMON: &str = "http://snomed.info/sct|444814009";

fn params(query: &[(&str, &str)]) -> BTreeMap<String, String> {
    let mut params = BTreeMap::new();
    for (name, value) in query {
        crate::search::add_param(&mut params, name.to_string(), value.to_string());
    }
    params
}

fn create(harness: &Harness, resource: Value) {
    let path = format!("{}/create", resource["resourceType"].as_str().unwrap());
    apply(harness, &path, json!({"resource": resource}));
}

fn update(harness: &Harness, resource: Value) {
    let path = format!("{}/update", resource["resourceType"].as_str().unwrap());
    apply(
        harness,
        &path,
        json!({"id": resource["id"], "resource": resource}),
    );
}

fn patient(n: usize) -> Value {
    json!({"resourceType": "Patient", "id": format!("p{n:03}"),
        "name": [{"family": format!("Family p{n:03}")}]})
}

fn condition(id: &str, patient: &str, code: &str) -> Value {
    let (system, code) = code.split_once('|').unwrap();
    json!({"resourceType": "Condition", "id": id,
        "code": {"coding": [{"system": system, "code": code}]},
        "subject": {"reference": format!("Patient/{patient}")}})
}

/// The code that only the Conditions of patient `n` have.
fn own_code(n: usize) -> String {
    format!("http://example.org/code|c{n:03}")
}

/// Patients `from..to`, each with two Conditions of the common code and one of a code of its own.
fn add_patients(harness: &Harness, from: usize, to: usize) {
    for n in from..to {
        create(harness, patient(n));
        let id = format!("p{n:03}");
        create(harness, condition(&format!("{id}-a"), &id, COMMON));
        create(harness, condition(&format!("{id}-b"), &id, COMMON));
        create(harness, condition(&format!("{id}-c"), &id, &own_code(n)));
    }
}

fn clinic(patients: usize) -> Harness {
    let harness = r4();
    add_patients(&harness, 0, patients);
    harness
}

/// The bundle, the work, and what the search read, with the snapshot it read at.
fn search(
    harness: &Harness,
    type_name: &str,
    query: &[(&str, &str)],
) -> (Value, Work, ReadSet, Timestamp) {
    let catalog = harness.catalog.read().unwrap();
    let model = catalog.get(type_name).unwrap();
    let mut tx = harness.db.begin();
    let (bundle, work) =
        search_counted(&mut tx, &catalog, model, &params(query), Handling::Strict).unwrap();
    let reads = tx.read_set().clone();
    (bundle, work, reads, tx.begin_timestamp())
}

/// The bundle of the search that reads the whole type, or the range of the first parameter.
fn reference(harness: &Harness, type_name: &str, query: &[(&str, &str)]) -> Value {
    let catalog = harness.catalog.read().unwrap();
    let model = catalog.get(type_name).unwrap();
    let mut tx = harness.db.begin();
    search_reference(&mut tx, &catalog, model, &params(query)).unwrap()
}

fn in_order(bundle: &Value) -> Vec<String> {
    bundle["entry"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|entry| entry["search"]["mode"] == "match")
        .map(|entry| entry["resource"]["id"].as_str().unwrap().to_string())
        .collect()
}

/// Whether the search read the document `id` of `type_name` by its id.
fn read_by_id(harness: &Harness, reads: &ReadSet, type_name: &str, id: &str) -> bool {
    let catalog = harness.catalog.read().unwrap();
    let by_id = catalog.get(type_name).unwrap().by_id();
    reads.overlaps(&by_id, &exact_key(id))
}

const PAGES: [&[(&str, &str)]; 5] = [
    &[],
    &[("_count", "2")],
    &[("_count", "2"), ("_offset", "2")],
    &[("_summary", "count")],
    &[("_sort", "-_id")],
];

#[test]
fn a_compartment_search_reads_the_resources_of_its_patient() {
    for limit in ["_compartment", PATIENT_COMPARTMENT] {
        let harness = clinic(20);
        let measure = || {
            PAGES.map(|page| {
                let query: Vec<(&str, &str)> = [(limit, "Patient/p007")]
                    .iter()
                    .chain(page)
                    .copied()
                    .collect();
                let (mut bundle, work, reads, _) = search(&harness, "Condition", &query);
                assert_eq!(bundle["total"], 3, "{query:?}");
                assert_eq!(work.rows, 3, "{query:?}: {work:?}");
                assert!(!read_by_id(&harness, &reads, "Condition", "p008-a"));
                assert_eq!(
                    bundle,
                    reference(&harness, "Condition", &query),
                    "{query:?}"
                );
                // A `next` link holds the snapshot, which the writes below move.
                bundle.as_object_mut().unwrap().remove("link");
                (bundle, work)
            })
        };
        let few = measure();
        add_patients(&harness, 20, 220);
        assert_eq!(few, measure(), "{limit}");
    }
}

/// With another parameter, the search reads the fewer of the two, and answers in the same order as
/// the search that reads the range of that parameter.
#[test]
fn a_compartment_search_with_a_parameter_reads_no_more_than_the_compartment() {
    let harness = clinic(220);
    for query in [
        vec![("_compartment", "Patient/p007"), ("code", COMMON)],
        vec![
            ("_compartment", "Patient/p007"),
            ("code", COMMON),
            ("_count", "1"),
        ],
        vec![
            ("_compartment", "Patient/p007"),
            ("code", "http://example.org/code|c007"),
        ],
        vec![
            ("_compartment", "Patient/p007"),
            ("code", "http://example.org/code|c008"),
        ],
        vec![("_compartment", "Patient/p007"), ("_id", "p007-a,p008-a")],
        vec![
            ("_compartment", "Patient/p007"),
            (PATIENT_COMPARTMENT, "Patient/p008"),
        ],
    ] {
        let (bundle, work, _, _) = search(&harness, "Condition", &query);
        assert!(work.rows <= 3, "{query:?}: {work:?}");
        assert_eq!(
            bundle,
            reference(&harness, "Condition", &query),
            "{query:?}"
        );
    }
}

#[test]
fn has_searches_the_other_type_first_when_it_holds_less() {
    let harness = clinic(20);
    let query = [(
        "_has:Condition:patient:code",
        "http://example.org/code|c007",
    )];
    let measure = || {
        let (bundle, work, reads, _) = search(&harness, "Patient", &query);
        assert_eq!(in_order(&bundle), ["p007"]);
        assert_eq!(
            (work.rows, work.searched, work.probed),
            (1, 1, 0),
            "{work:?}"
        );
        assert!(!read_by_id(&harness, &reads, "Patient", "p008"));
        assert_eq!(bundle, reference(&harness, "Patient", &query));
        bundle
    };
    let few = measure();
    add_patients(&harness, 20, 220);
    assert_eq!(few, measure());
    // What most patients have is still asked of the patients a search leaves.
    for query in [
        vec![
            ("_has:Condition:patient:code", COMMON),
            ("_id", "p001,p002"),
        ],
        vec![("_has:Condition:patient:code", COMMON), ("_count", "5")],
        vec![
            (
                "_has:Condition:patient:code",
                "http://example.org/code|c007",
            ),
            ("_has:Condition:patient:code", COMMON),
        ],
        vec![
            (
                "_has:Condition:patient:code",
                "http://example.org/code|c007",
            ),
            ("family", "Family p008"),
        ],
        vec![
            (
                "_has:Condition:patient:code",
                "http://example.org/code|nobody",
            ),
            ("_sort", "family"),
        ],
    ] {
        let (bundle, work, _, _) = search(&harness, "Patient", &query);
        assert_eq!(bundle, reference(&harness, "Patient", &query), "{query:?}");
        assert!(
            work.rows <= 2 || query[1].0 == "_count",
            "{query:?}: {work:?}"
        );
    }
}

/// `_has:Condition:patient` reads `Condition.subject.where(resolve() is Patient)`. A search of a
/// code that every patient has reads no Patient to resolve a reference, and decodes only the page.
#[test]
fn has_of_a_code_every_patient_has_decodes_only_the_page() {
    let harness = clinic(20);
    create(&harness, patient(999));
    create(&harness, condition("ghost", "p999", COMMON));
    apply(&harness, "Patient/delete", json!({"id": "p999"}));
    create(
        &harness,
        json!({"resourceType": "Group", "id": "g1", "type": "person", "actual": true}),
    );
    create(
        &harness,
        json!({"resourceType": "Condition", "id": "group",
            "code": {"coding": [{"system": "http://snomed.info/sct", "code": "444814009"}]},
            "subject": {"reference": "Group/g1"}}),
    );
    let everyone: Vec<String> = (0..20).map(|n| format!("p{n:03}")).collect();
    for page in PAGES {
        let query: Vec<(&str, &str)> = [("_has:Condition:patient:code", COMMON)]
            .iter()
            .chain(page)
            .copied()
            .collect();
        let (bundle, work, _, _) = search(&harness, "Patient", &query);
        assert_eq!(bundle["total"], 20, "{query:?}");
        assert_eq!(bundle, reference(&harness, "Patient", &query), "{query:?}");
        assert_eq!(work.searched, 1, "{query:?}: {work:?}");
        let shown = in_order(&bundle).len();
        if page.iter().all(|(name, _)| *name != "_sort") {
            assert_eq!(
                (work.decoded, work.checked),
                (shown, 0),
                "{query:?}: {work:?}"
            );
        }
    }
    let (bundle, _, _, _) = search(
        &harness,
        "Patient",
        &[("_has:Condition:patient:code", COMMON)],
    );
    let mut found = in_order(&bundle);
    found.sort();
    assert_eq!(found, everyone);
}

#[test]
fn a_chain_reads_what_refers_to_the_resources_it_found() {
    let harness = clinic(220);
    for query in [
        vec![("subject:Patient.family", "Family p007"), ("code", COMMON)],
        vec![("patient:Patient.family", "Family p007")],
        vec![
            ("subject:Patient.family", "Family p007"),
            ("code", COMMON),
            ("_count", "1"),
        ],
        vec![
            ("subject:Patient.family", "Family nobody"),
            ("code", COMMON),
        ],
    ] {
        let (bundle, work, _, _) = search(&harness, "Condition", &query);
        assert!(work.rows <= 3, "{query:?}: {work:?}");
        assert_eq!(
            bundle,
            reference(&harness, "Condition", &query),
            "{query:?}"
        );
    }
    // A chain that finds most patients reads as it did.
    let query = [("subject:Patient.family", "Family"), ("code", COMMON)];
    let (bundle, _, _, _) = search(&harness, "Condition", &query);
    assert_eq!(bundle["total"], 440);
    assert_eq!(bundle, reference(&harness, "Condition", &query));
}

/// A live query of the Conditions of `p007`, subscribed with what the search read.
struct Live<'a> {
    harness: &'a Harness,
    token: SubToken,
    woken: UnboundedReceiver<Invalidation>,
    shown: Vec<String>,
    query: Vec<(&'a str, &'a str)>,
    type_name: &'a str,
}

impl<'a> Live<'a> {
    fn open(harness: &'a Harness, type_name: &'a str, query: Vec<(&'a str, &'a str)>) -> Self {
        let (bundle, _, reads, ts) = search(harness, type_name, &query);
        let (sender, woken) = unbounded_channel();
        Self {
            harness,
            token: harness.db.subscribe(reads, ts, 1, sender).unwrap(),
            woken,
            shown: in_order(&bundle),
            query,
            type_name,
        }
    }

    /// Whether anything woke the query since it last ran. If so it runs again.
    fn runs_again(&mut self) -> bool {
        let mut woken = false;
        while self.woken.try_recv().is_ok() {
            woken = true;
        }
        if woken {
            let (bundle, _, reads, ts) = search(self.harness, self.type_name, &self.query);
            self.harness
                .db
                .refresh_subscription(self.token, reads, ts)
                .unwrap();
            self.shown = in_order(&bundle);
            assert_eq!(bundle, reference(self.harness, self.type_name, &self.query));
        }
        woken
    }
}

#[test]
fn a_live_compartment_wakes_for_its_own_patient_only() {
    let harness = clinic(20);
    let mut live = Live::open(
        &harness,
        "Condition",
        vec![("_compartment", "Patient/p007")],
    );
    assert_eq!(live.shown, ["p007-a", "p007-b", "p007-c"]);
    create(&harness, condition("p008-d", "p008", COMMON));
    update(&harness, condition("p009-a", "p009", &own_code(9)));
    apply(&harness, "Condition/delete", json!({"id": "p010-a"}));
    assert!(!live.runs_again(), "none of those is in the compartment");

    create(&harness, condition("p007-d", "p007", COMMON));
    assert!(live.runs_again(), "created");
    assert_eq!(live.shown, ["p007-a", "p007-b", "p007-c", "p007-d"]);
    update(&harness, condition("p007-a", "p008", COMMON));
    assert!(live.runs_again(), "moved out");
    assert_eq!(live.shown, ["p007-b", "p007-c", "p007-d"]);
    update(&harness, condition("p008-a", "p007", COMMON));
    assert!(live.runs_again(), "moved in");
    assert_eq!(live.shown, ["p007-b", "p007-c", "p007-d", "p008-a"]);
    apply(&harness, "Condition/delete", json!({"id": "p007-b"}));
    assert!(live.runs_again(), "deleted");
    assert_eq!(live.shown, ["p007-c", "p007-d", "p008-a"]);
}

#[test]
fn a_live_has_wakes_when_what_it_asks_about_changes() {
    let harness = clinic(20);
    let mut live = Live::open(
        &harness,
        "Patient",
        vec![(
            "_has:Condition:patient:code",
            "http://example.org/code|c007",
        )],
    );
    assert_eq!(live.shown, ["p007"]);
    create(&harness, condition("p008-d", "p008", COMMON));
    update(&harness, patient(9));
    assert!(!live.runs_again(), "neither is asked about");

    create(&harness, condition("p003-d", "p003", &own_code(7)));
    assert!(live.runs_again(), "another patient has the code");
    assert_eq!(live.shown, ["p003", "p007"]);
    update(&harness, condition("p007-c", "p007", COMMON));
    assert!(live.runs_again(), "the code changed");
    assert_eq!(live.shown, ["p003"]);
    let mut renamed = patient(3);
    renamed["name"][0]["family"] = json!("Renamed");
    update(&harness, renamed);
    assert!(live.runs_again(), "the patient changed");
    assert_eq!(live.shown, ["p003"]);
}
