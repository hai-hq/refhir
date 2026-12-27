//! The limits on what one search may ask for, the sub-searches of a limited caller, and the
//! de-identified view of the parts of a resource it once passed through.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, RwLock};

use refhir_database::Database;
use refhir_sqlite::SqlitePersistence;
use serde_json::{json, Value};

use crate::catalog::Catalog;
use crate::deidentify::{check_search, Deidentifier, ResourceDeidentifier};
use crate::package::{install_package_dir, minir4_dir, r4_dir};
use crate::run::{run, RunError};

struct Harness {
    store: SqlitePersistence,
    db: Database,
    catalog: RwLock<Catalog>,
}

fn harness(dir: &Path) -> Harness {
    let store = SqlitePersistence::open_in_memory().unwrap();
    let db = Database::open(Arc::new(store.clone())).unwrap();
    let harness = Harness {
        store,
        db,
        catalog: RwLock::new(Catalog::empty()),
    };
    install_package_dir(&harness.store, &harness.db, &harness.catalog, dir).unwrap();
    harness
}

fn seed(harness: &Harness, resource: Value) {
    let catalog = harness.catalog.read().unwrap();
    crate::run::import_resource(&harness.db, &catalog, &resource).unwrap();
}

fn op(harness: &Harness, path: &str, args: Value) -> Result<Value, RunError> {
    let catalog = harness.catalog.read().unwrap();
    run(&harness.db, &catalog, path, &args).map(|result| result.value)
}

fn refusal(harness: &Harness, path: &str, args: Value) -> String {
    match op(harness, path, args.clone()) {
        Ok(value) => panic!("{path} {args} was answered: {value}"),
        Err(err) => err.to_string(),
    }
}

fn ids(bundle: &Value) -> Vec<String> {
    bundle["entry"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.pointer("/resource/id")?.as_str())
        .map(str::to_string)
        .collect()
}

#[test]
fn a_search_that_asks_too_much_of_one_request_is_refused() {
    let harness = harness(minir4_dir());
    let long = format!("name eq {}", "a".repeat(5000));
    let deep = format!("{}name eq a{}", "(".repeat(40), ")".repeat(40));
    for (args, expected) in [
        (json!({"_filter": long}), "longer than"),
        (json!({"_filter": deep}), "deeper than"),
        (json!({"_offset": "100001"}), "past match"),
        (
            json!({"_has:Observation:subject:_has:Observation:subject:_has:Observation:subject:_has:Observation:subject:_has:Observation:subject:code": "x"}),
            "more than 4",
        ),
        (
            json!({"_has:Observation:subject:_count": "1"}),
            "cannot chain",
        ),
    ] {
        let message = refusal(&harness, "Patient/search", args.clone());
        assert!(message.contains(expected), "{args}: {message}");
    }
    let message = refusal(
        &harness,
        "Observation/search",
        json!({"subject:Patient._sort": "name"}),
    );
    assert!(message.contains("cannot chain"), "{message}");
    let nested = format!("{}name eq a{}", "(".repeat(30), ")".repeat(30));
    op(&harness, "Patient/search", json!({"_filter": nested})).unwrap();
}

#[test]
fn a_limited_caller_cannot_chain_past_its_compartment() {
    let harness = harness(r4_dir());
    seed(
        &harness,
        json!({"resourceType": "Patient", "id": "p1", "name": [{"family": "Own"}]}),
    );
    seed(
        &harness,
        json!({"resourceType": "Patient", "id": "p2", "name": [{"family": "Other"}]}),
    );
    seed(
        &harness,
        json!({"resourceType": "Observation", "id": "o1", "status": "final",
            "code": {"text": "x"}, "subject": {"reference": "Patient/p1"},
            "performer": [{"reference": "Patient/p2"}]}),
    );
    let chain = json!({"performer:Patient.name": "Other"});
    let open = op(&harness, "Observation/search", chain.clone()).unwrap();
    assert_eq!(ids(&open), ["o1"]);
    let mut limited = chain;
    limited["_patientCompartment"] = json!("Patient/p1");
    let found = op(&harness, "Observation/search", limited).unwrap();
    assert!(ids(&found).is_empty(), "{found}");
    let has = json!({"_has:Observation:subject:performer": "Patient/p2",
        "_patientCompartment": "Patient/p1"});
    assert_eq!(ids(&op(&harness, "Patient/search", has).unwrap()), ["p1"]);

    // A scope limited by a search is not applied inside a sub-search, so it is refused there.
    let scoped = json!({"performer:Patient.name": "Other",
        "_readScopes": ["system/Observation.rs", "system/Patient.rs?name=Own"]});
    let message = refusal(&harness, "Observation/search", scoped);
    assert!(message.contains("only some Patient"), "{message}");
}

#[test]
fn a_reference_to_another_server_is_not_in_a_compartment() {
    let harness = harness(r4_dir());
    harness
        .catalog
        .write()
        .unwrap()
        .set_reference_policy(crate::catalog::ReferencePolicy::Fhir);
    seed(&harness, json!({"resourceType": "Patient", "id": "p1"}));
    seed(
        &harness,
        json!({"resourceType": "Observation", "id": "own", "status": "final",
            "code": {"text": "x"}, "subject": {"reference": "Patient/p1"}}),
    );
    seed(
        &harness,
        json!({"resourceType": "Observation", "id": "far", "status": "final",
            "code": {"text": "x"},
            "subject": {"reference": "https://other.example/fhir/Patient/p1"}}),
    );
    let limited = json!({"_patientCompartment": "Patient/p1"});
    let found = op(&harness, "Observation/search", limited).unwrap();
    assert_eq!(ids(&found), ["own"]);
    let catalog = harness.catalog.read().unwrap();
    let mut tx = harness.db.begin();
    let far = json!({"resourceType": "Observation", "id": "far",
        "subject": {"reference": "https://other.example/fhir/Patient/p1"}});
    let own = json!({"resourceType": "Observation", "id": "own",
        "subject": {"reference": "Patient/p1"}});
    assert!(!super::resource_in_compartment(
        &catalog, &mut tx, &far, "Patient", "p1"
    ));
    assert!(super::resource_in_compartment(
        &catalog, &mut tx, &own, "Patient", "p1"
    ));
}

#[test]
fn the_deidentified_view_leaves_nothing_identifying_in_the_parts_it_once_passed() {
    let harness = harness(r4_dir());
    let catalog = harness.catalog.read().unwrap();
    let view = ResourceDeidentifier::new(&catalog, "key".into());

    let mut patient = json!({
        "resourceType": "Patient",
        "id": "p1",
        "_id": {"extension": [{"url": "https://example.org/note", "valueString": "Ann Smith"}]},
        "meta": {"versionId": "1", "source": "https://example.org/clinic/dr-jones",
            "extension": [{"url": "https://example.org/who", "valueString": "Ann Smith"}]},
        "gender": "female",
        "_gender": {"id": "ann-smith-gender"},
        "maritalStatus": {"id": "ann-smith", "text": "x"},
        "modifierExtension": [{"url": "https://example.org/flag",
            "valueString": "Ann Smith, 12 High Street"}]
    });
    view.apply(&mut patient);
    let text = patient.to_string();
    for hidden in ["Ann Smith", "dr-jones", "ann-smith", "High Street"] {
        assert!(!text.contains(hidden), "{hidden}: {patient}");
    }
    assert_eq!(patient["id"], "p1");
    assert_eq!(patient["meta"]["versionId"], "1");
    assert_eq!(
        patient["modifierExtension"][0]["url"],
        "https://example.org/flag"
    );
    assert_eq!(patient["gender"], "female");

    let mut device = json!({"resourceType": "Device", "id": "d1",
        "udiCarrier": [{"deviceIdentifier": "x", "carrierAIDC": "QW5uIFNtaXRo"}]});
    view.apply(&mut device);
    assert!(!device.to_string().contains("QW5uIFNtaXRo"), "{device}");

    let mut parameters = json!({"resourceType": "Parameters", "parameter": [
        {"name": "display", "valueString": "Systolic blood pressure"},
        {"name": "who", "valueHumanName": {"family": "Smith", "given": ["Ann"]}},
        {"name": "mrn", "valueIdentifier": {"system": "urn:mrn", "value": "MRN-12345"}},
        {"name": "meta", "valueMeta": {"source": "https://example.org/dr-jones"}}
    ]});
    view.apply(&mut parameters);
    let text = parameters.to_string();
    for hidden in ["Smith", "MRN-12345", "dr-jones"] {
        assert!(!text.contains(hidden), "{hidden}: {parameters}");
    }
    assert!(text.contains("Systolic blood pressure"), "{parameters}");

    let mut bundle = json!({"resourceType": "Bundle", "type": "history",
    "identifier": {"system": "urn:x", "value": "MRN-12345"},
    "signature": {"who": {"display": "Dr Jones"}, "data": "c2ln"},
    "entry": [{
        "resource": {"resourceType": "Patient", "id": "p1", "name": [{"family": "Smith"}]},
        "request": {"method": "POST", "url": "Patient?identifier=MRN-12345",
            "ifNoneExist": "name=Smith"},
        "response": {"status": "201"}
    }]});
    view.apply(&mut bundle);
    let text = bundle.to_string();
    for hidden in ["Smith", "MRN-12345", "Dr Jones", "c2ln"] {
        assert!(!text.contains(hidden), "{hidden}: {bundle}");
    }
    assert_eq!(bundle["entry"][0]["request"]["url"], "Patient");
}

#[test]
fn the_deidentified_view_refuses_searches_on_what_it_now_hides() {
    let harness = harness(r4_dir());
    let catalog = harness.catalog.read().unwrap();
    let view = Deidentifier::with_key(
        catalog.deidentify_policy(),
        catalog.path_model(),
        "k".into(),
    );
    let refused = |params: &[(&str, &str)]| {
        let params: BTreeMap<String, String> = params
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect();
        check_search(&view, &catalog, "Observation", &params).is_err()
    };
    assert!(refused(&[("_source", "https://example.org/dr-jones")]));
    let long = "subject.".repeat(6) + "gender";
    assert!(refused(&[(long.as_str(), "female")]));
    assert!(!refused(&[("code", "8480-6")]));
}
