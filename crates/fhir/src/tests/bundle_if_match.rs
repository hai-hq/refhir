//! `Bundle.entry.request.ifMatch` is that entry's If-Match (FHIR R4).
//!
//! A version that no longer matches fails the entry with 412 Precondition Failed. In a
//! transaction that fails the whole bundle and nothing is written; in a batch only that entry
//! fails. An entry that finds its resource by a search is held to the version of the one it finds.

use serde_json::{json, Value};

use super::{apply, patient, ready, run_op, Harness};
use crate::error::FhirError;
use crate::run::RunError;

struct Case {
    bundle_type: &'static str,
    method: &'static str,
    url: &'static str,
    stale: bool,
    /// Whether the entry's `ifMatch` lets it be applied.
    applied: bool,
}

const BY_ID: &str = "Patient/p1";
const FOUND: &str = "Patient?identifier=http://hospital.example|mrn-p1";
const NOT_FOUND: &str = "Patient?identifier=http://hospital.example|mrn-none";

#[test]
fn an_entry_if_match_is_checked_against_the_current_version() {
    for bundle_type in ["transaction", "batch"] {
        for method in ["PUT", "DELETE"] {
            for (url, stale, applied) in [
                (BY_ID, false, true),
                (BY_ID, true, false),
                (FOUND, false, true),
                (FOUND, true, false),
                // Nothing is there to be at the version, so a PUT does not create it.
                (NOT_FOUND, false, false),
            ] {
                check(&Case {
                    bundle_type,
                    method,
                    url,
                    stale,
                    applied,
                });
            }
        }
    }
}

fn check(case: &Case) {
    let name = format!(
        "{} {} {}, stale: {}",
        case.bundle_type, case.method, case.url, case.stale
    );
    let harness = ready();
    apply(
        &harness,
        "Patient/create",
        json!({"resource": patient("p1", true, "Ann")}),
    );
    let version = apply(&harness, "Patient/read", json!({"id": "p1"}))["meta"]["versionId"]
        .as_str()
        .unwrap()
        .to_string();
    let tag = if case.stale {
        "W/\"999\"".to_string()
    } else {
        format!("W/\"{version}\"")
    };
    let mut target = json!({
        "request": {"method": case.method, "url": case.url, "ifMatch": tag}
    });
    if case.method == "PUT" {
        target["resource"] = patient("p1", true, "Changed");
        if case.url != BY_ID {
            target["resource"].as_object_mut().unwrap().remove("id");
        }
    }
    let expected = match (case.applied, case.method) {
        (false, _) => "412 Precondition Failed",
        (true, "PUT") => "200 OK",
        (true, _) => "204 No Content",
    };
    let bundle = json!({
        "resourceType": "Bundle",
        "type": case.bundle_type,
        "entry": [
            target,
            {"request": {"method": "POST", "url": "Patient"}, "resource": patient("p2", true, "Other")}
        ]
    });
    let path = format!("Bundle/{}", case.bundle_type);
    let status = match run_op(&harness, &path, &json!({"resource": bundle})) {
        Ok(result) => {
            let entry = &result.value["entry"][0]["response"];
            if !case.applied {
                assert_eq!(
                    entry["outcome"]["resourceType"], "OperationOutcome",
                    "{name}: {entry}"
                );
            }
            entry["status"].as_str().unwrap_or("").to_string()
        }
        Err(RunError::Fhir(FhirError::Precondition(message))) => {
            assert!(message.starts_with("entry 0:"), "{name}: {message}");
            "412 Precondition Failed".to_string()
        }
        Err(err) => panic!("{name}: {err}"),
    };
    assert_eq!(status, expected, "{name}");

    let current = run_op(&harness, "Patient/read", &json!({"id": "p1"}));
    match (case.method, case.applied) {
        ("PUT", true) => assert_eq!(
            current.unwrap().value["name"][0]["family"],
            "Changed",
            "{name}"
        ),
        ("DELETE", true) => assert!(current.is_err(), "{name}: p1 is still there"),
        _ => {
            let current = current.unwrap().value;
            assert_eq!(current["name"][0]["family"], "Ann", "{name}");
            assert_eq!(current["meta"]["versionId"], version, "{name}");
        }
    }
    let changed = u64::from(case.applied && case.method == "PUT");
    assert_eq!(family_count(&harness, "Changed"), changed, "{name}");
    // The bundle's other entry, a POST, goes with it in a transaction and by itself in a batch.
    let other = u64::from(case.applied || case.bundle_type == "batch");
    assert_eq!(family_count(&harness, "Other"), other, "{name}");
}

fn family_count(harness: &Harness, family: &str) -> u64 {
    let found: Value = apply(harness, "Patient/search", json!({"name": family}));
    found["total"].as_u64().unwrap()
}
