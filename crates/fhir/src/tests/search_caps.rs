//! The caps on the sub-search behind a chain or `_has`, and on the includes of one page, at their
//! production values.

use super::*;
use crate::catalog::index_keys;
use crate::resolve::TxHost;

/// Stores `resources` with their index keys in one commit.
fn store_indexed(harness: &Harness, resources: impl IntoIterator<Item = Value>) {
    let catalog = harness.catalog.read().unwrap();
    let mut tx = harness.db.begin();
    for resource in resources {
        let model = catalog
            .get(resource["resourceType"].as_str().unwrap())
            .unwrap();
        let keys = {
            let host = TxHost::new(&mut tx, &catalog);
            index_keys(catalog.path_model(), model, &resource, &host).unwrap()
        };
        tx.stage_put(Put {
            tablet: model.tablet(),
            id: resource["id"].as_str().unwrap().to_string(),
            json: resource,
            new_keys: keys,
            old_keys: Vec::new(),
            prev_ts: None,
        })
        .unwrap();
    }
    harness.db.commit(tx).unwrap();
}

fn patient(n: usize) -> Value {
    json!({"resourceType": "Patient", "id": format!("p{n:05}"), "name": [{"family": "Same"}]})
}

fn observation(n: usize, subject: &str) -> Value {
    json!({
        "resourceType": "Observation", "id": format!("o{n:05}"), "status": "final",
        "code": {"text": "x"}, "subject": {"reference": subject}
    })
}

fn invalid(result: Result<crate::run::RunResult, RunError>) -> String {
    match result {
        Err(RunError::Fhir(FhirError::Invalid(message))) => message,
        other => panic!("expected an invalid request, got {other:?}"),
    }
}

#[test]
fn a_chain_past_ten_thousand_matches_is_refused() {
    let harness = ready();
    store_indexed(
        &harness,
        (0..10_000)
            .map(patient)
            .chain([observation(0, "Patient/p00000")]),
    );
    let query = json!({"subject:Patient.name": "Same"});

    let at_cap = apply(&harness, "Observation/search", query.clone());
    assert_eq!(matched_ids(&at_cap), ["o00000"]);

    store_indexed(&harness, [patient(10_000)]);
    let message = invalid(run_op(&harness, "Observation/search", &query));
    assert!(
        message.contains("a chain or _has finds more than 10000 Patient resources"),
        "{message}"
    );
}

#[test]
fn includes_past_five_thousand_resources_are_refused() {
    let harness = ready();
    store_indexed(
        &harness,
        std::iter::once(patient(0)).chain((0..5000).map(|n| observation(n, "Patient/p00000"))),
    );
    let query = json!({"_id": "p00000", "_revinclude": "Observation:subject"});

    let at_cap = apply(&harness, "Patient/search", query.clone());
    let entries = at_cap["entry"].as_array().unwrap();
    assert_eq!(entries.len(), 5001);
    assert_eq!(
        entries
            .iter()
            .filter(|entry| entry["search"]["mode"] == "include")
            .count(),
        5000
    );

    store_indexed(&harness, [observation(5000, "Patient/p00000")]);
    let message = invalid(run_op(&harness, "Patient/search", &query));
    assert!(
        message.contains("_include and _revinclude would add more than 5000 resources"),
        "{message}"
    );
}
