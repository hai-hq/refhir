//! A write's assumptions are checked in its own transaction, so there is no window between the
//! check and the commit: a commit into what an assumed query read, landing in between, makes the
//! write's commit fail, and the operation runs again from the check.

use refhir_database::CommitError;
use serde_json::{json, Value};

use super::{apply, ready, run_op, Harness};
use crate::assume::{fingerprint, ASSUMPTIONS};
use crate::error::FhirError;
use crate::run::{dispatch, RunError};

fn observation(id: &str, subject: &str, code: &str) -> Value {
    json!({
        "resourceType": "Observation",
        "id": id,
        "status": "final",
        "subject": {"reference": format!("Patient/{subject}")},
        "code": {"coding": [{"system": "http://loinc.org", "code": code}]}
    })
}

fn seeded() -> Harness {
    let harness = ready();
    for id in ["p1", "p2"] {
        apply(
            &harness,
            "Patient/create",
            json!({"resource": {"resourceType": "Patient", "id": id}}),
        );
    }
    apply(
        &harness,
        "Observation/create",
        json!({"resource": observation("o1", "p1", "8480-6")}),
    );
    harness
}

/// The query the write rests on: `p1`'s blood pressure readings.
fn query() -> Value {
    json!({"subject": "Patient/p1", "code": "8480-6"})
}

fn assumed(harness: &Harness) -> Value {
    let result = run_op(harness, "Observation/search", &query())
        .unwrap()
        .value;
    json!([{
        "udfPath": "Observation/search",
        "args": query(),
        "fingerprint": fingerprint(Some(&result))
    }])
}

/// What the client writes on the strength of the query: a note that the reading was reviewed.
fn write_args(assumptions: Value) -> Value {
    json!({
        "resource": {"resourceType": "Patient", "active": true},
        (ASSUMPTIONS): assumptions
    })
}

/// Run the write's handler in a transaction of its own, then commit `between` before the write
/// commits, and say how the write's commit went.
fn commit_after(
    harness: &Harness,
    assumptions: Value,
    between: &[Value],
) -> Result<(), CommitError> {
    let catalog = harness.catalog.read().expect("catalog");
    let mut tx = harness.db.begin();
    dispatch(
        &mut tx,
        &catalog,
        "Patient/create",
        &write_args(assumptions),
    )
    .expect("the assumption holds when it is checked");
    drop(catalog);
    for resource in between {
        let path = format!("{}/create", resource["resourceType"].as_str().unwrap());
        run_op(harness, &path, &json!({"resource": resource})).expect("the other write commits");
    }
    harness.db.commit(tx).map(|_| ())
}

#[test]
fn a_commit_that_joins_the_result_between_check_and_commit_fails_the_write_and_the_retry_refuses_it(
) {
    let harness = seeded();
    // Without the assumption the same write and the same other commit do not touch: what
    // conflicts below is what the assumed query read, not the write itself.
    let unguarded = commit_after(&harness, json!([]), &[observation("o9", "p1", "8480-6")]);
    assert!(unguarded.is_ok(), "{unguarded:?}");
    let assumptions = assumed(&harness);
    let joining = observation("o2", "p1", "8480-6");
    let commit = commit_after(&harness, assumptions.clone(), &[joining]);
    assert!(
        matches!(commit, Err(CommitError::Occ(_))),
        "the query's reads guard the commit: {commit:?}"
    );
    // The operation runs again from the start, and the assumption no longer holds.
    match run_op(&harness, "Patient/create", &write_args(assumptions)) {
        Err(RunError::Fhir(FhirError::Precondition(message))) => {
            assert!(message.contains("assumption 1"), "{message}");
            assert!(message.contains("Observation?"), "{message}");
        }
        other => panic!("expected the retry to be refused, got {other:?}"),
    }
}

#[test]
fn a_commit_near_the_result_that_leaves_it_as_it_was_makes_the_write_retry_and_succeed() {
    let harness = seeded();
    let assumptions = assumed(&harness);
    // Whichever index the search reads, one of these lands in what it read: another patient's
    // reading of the same code, and this patient's reading of another code. Neither is in the
    // result.
    let near = [
        observation("o3", "p2", "8480-6"),
        observation("o4", "p1", "8462-4"),
    ];
    let commit = commit_after(&harness, assumptions.clone(), &near);
    assert!(
        matches!(commit, Err(CommitError::Occ(_))),
        "a write into what the query read conflicts, changed result or not: {commit:?}"
    );
    let retried = run_op(&harness, "Patient/create", &write_args(assumptions))
        .expect("the result is unchanged, so the retry commits");
    assert!(retried.wrote);
}

#[test]
fn a_batch_cannot_carry_assumptions() {
    let harness = seeded();
    let args = json!({
        "resource": {"resourceType": "Bundle", "type": "batch", "entry": []},
        (ASSUMPTIONS): assumed(&harness)
    });
    match run_op(&harness, "Bundle/batch", &args) {
        Err(RunError::Fhir(FhirError::Invalid(message))) => {
            assert!(message.contains("transaction"), "{message}")
        }
        other => panic!("expected a batch with assumptions to be refused, got {other:?}"),
    }
}

#[test]
fn an_assumption_is_a_search_or_a_read_with_a_fingerprint() {
    let harness = seeded();
    let refused =
        |assumptions: Value| match run_op(&harness, "Patient/create", &write_args(assumptions)) {
            Err(RunError::Fhir(FhirError::Invalid(message))) => message,
            other => panic!("expected an invalid assumption to be refused, got {other:?}"),
        };
    let message =
        refused(json!([{"udfPath": "Observation/create", "fingerprint": "0".repeat(64)}]));
    assert!(message.contains("not a search or a read"), "{message}");
    let message = refused(json!([{"udfPath": "Observation/search", "args": query()}]));
    assert!(message.contains("fingerprint"), "{message}");
    let message = refused(json!({"udfPath": "Observation/search"}));
    assert!(message.contains("array"), "{message}");
    // A read of a resource that is not there is an empty result, which a client may rely on.
    let missing = json!([{
        "udfPath": "Patient/read",
        "args": {"id": "nobody"},
        "fingerprint": fingerprint(None)
    }]);
    run_op(&harness, "Patient/create", &write_args(missing)).expect("nobody is still missing");
}

/// An assumed search that names no page is held to the largest page a search returns: one that
/// matches more is refused rather than read whole on every attempt. A search that names its page
/// rests on that page.
#[test]
fn an_assumed_search_with_no_page_that_matches_more_than_a_page_is_refused() {
    let harness = seeded();
    let many = crate::run::MAX_PAGE + 1;
    {
        let catalog = harness.catalog.read().expect("catalog");
        for n in 0..many {
            let reading = observation(&format!("m{n}"), "p2", "8462-4");
            crate::run::import_resource(&harness.db, &catalog, &reading).unwrap();
        }
    }
    let readings = json!({"subject": "Patient/p2"});
    let whole = json!([{
        "udfPath": "Observation/search",
        "args": readings,
        "fingerprint": fingerprint(None)
    }]);
    match run_op(&harness, "Patient/create", &write_args(whole)) {
        Err(RunError::Fhir(FhirError::Invalid(message))) => {
            assert!(message.contains("more than 1000"), "{message}");
            assert!(message.contains("_count"), "{message}");
        }
        other => panic!("expected the search to be refused for its size, got {other:?}"),
    }

    let paged = json!({"subject": "Patient/p2", "_count": "5"});
    let page = run_op(&harness, "Observation/search", &paged)
        .unwrap()
        .value;
    let on_page = json!([{
        "udfPath": "Observation/search",
        "args": paged,
        "fingerprint": fingerprint(Some(&page))
    }]);
    run_op(&harness, "Patient/create", &write_args(on_page)).expect("the page is unchanged");
}
