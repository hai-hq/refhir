//! Stale-safe writes: a write that names the versions it rested on (`_basis`) is refused when one
//! of them has changed, and the check is part of the write's own transaction.

use serde_json::{json, Value};

use super::{apply, patient, ready, run_op, Harness};
use crate::error::FhirError;
use crate::run::RunError;

fn observation() -> Value {
    json!({
        "resourceType": "Observation",
        "status": "final",
        "subject": {"reference": "Patient/p1"},
        "code": {"coding": [{"system": "http://loinc.org", "code": "8480-6"}]}
    })
}

/// The basis token of the patient as it is now.
fn patient_token(harness: &Harness) -> String {
    let read = apply(harness, "Patient/read", json!({"id": "p1"}));
    crate::basis::token(&read).unwrap()
}

fn conflict(result: Result<crate::run::RunResult, RunError>) -> String {
    match result {
        Err(RunError::Fhir(FhirError::Conflict(message))) => message,
        other => panic!("expected a conflict, got {other:?}"),
    }
}

#[test]
fn a_write_on_a_basis_that_changed_is_refused_and_names_what_changed() {
    let harness = ready();
    apply(
        &harness,
        "Patient/create",
        json!({"resource": patient("p1", true, "Ann")}),
    );
    let seen = patient_token(&harness);
    // Someone else changes the patient after the decision was made.
    apply(
        &harness,
        "Patient/update",
        json!({"id": "p1", "resource": patient("p1", false, "Ann")}),
    );
    let message = conflict(run_op(
        &harness,
        "Observation/create",
        &json!({"resource": observation(), "_basis": [seen]}),
    ));
    assert!(message.contains("Patient/p1 is at version"), "{message}");
    // Nothing was written.
    let found = apply(&harness, "Observation/search", json!({}));
    assert_eq!(found["total"], 0);

    // On what is there now, it goes through.
    let current = patient_token(&harness);
    let created = run_op(
        &harness,
        "Observation/create",
        &json!({"resource": observation(), "_basis": [current]}),
    )
    .unwrap();
    assert_eq!(created.status, 201);
}

#[test]
fn a_basis_that_names_a_deleted_resource_is_refused() {
    let harness = ready();
    apply(
        &harness,
        "Patient/create",
        json!({"resource": patient("p2", true, "Bea")}),
    );
    apply(
        &harness,
        "Patient/create",
        json!({"resource": patient("p1", true, "Ann")}),
    );
    let read = apply(&harness, "Patient/read", json!({"id": "p2"}));
    let seen = crate::basis::token(&read).unwrap();
    apply(&harness, "Patient/delete", json!({"id": "p2"}));
    let message = conflict(run_op(
        &harness,
        "Observation/create",
        &json!({"resource": observation(), "_basis": [seen]}),
    ));
    assert!(message.contains("Patient/p2 has been deleted"), "{message}");
}

#[test]
fn an_update_between_the_check_and_the_commit_cannot_slip_through() {
    let harness = ready();
    apply(
        &harness,
        "Patient/create",
        json!({"resource": patient("p1", true, "Ann")}),
    );
    let seen = patient_token(&harness);
    let catalog = harness.catalog.read().expect("catalog");

    // The write checks its basis and stages the Observation, but has not committed.
    let mut write = harness.db.begin();
    crate::dispatch(
        &mut write,
        &catalog,
        "Observation/create",
        &json!({"resource": observation(), "_basis": [seen.clone()]}),
    )
    .unwrap();

    // The patient changes in between, and that commits first.
    let mut other = harness.db.begin();
    crate::dispatch(
        &mut other,
        &catalog,
        "Patient/update",
        &json!({"id": "p1", "resource": patient("p1", false, "Ann")}),
    )
    .unwrap();
    harness
        .db
        .commit_with(other, crate::stamp_stored_json)
        .unwrap();

    // The basis was read inside the write's transaction, so its commit fails.
    let err = harness
        .db
        .commit_with(write, crate::stamp_stored_json)
        .unwrap_err();
    assert!(err.is_occ(), "{err}");
    drop(catalog);

    // Run as a server runs it, the retry reads the patient again and refuses the write.
    let message = conflict(run_op(
        &harness,
        "Observation/create",
        &json!({"resource": observation(), "_basis": [seen]}),
    ));
    assert!(message.contains("Patient/p1"), "{message}");
}

#[test]
fn a_basis_token_that_is_not_one_is_invalid() {
    let harness = ready();
    apply(
        &harness,
        "Patient/create",
        json!({"resource": patient("p1", true, "Ann")}),
    );
    let err = run_op(
        &harness,
        "Observation/create",
        &json!({"resource": observation(), "_basis": ["Patient/p1"]}),
    )
    .unwrap_err();
    assert!(
        matches!(err, RunError::Fhir(FhirError::Invalid(_))),
        "{err:?}"
    );
}
