//! `Bundle.entry.request.ifMatch` is that entry's If-Match (FHIR R4).
//!
//! A version that no longer matches fails the entry with 412 Precondition Failed. In a
//! transaction that fails the whole bundle and nothing is written; in a batch only that entry
//! fails.

use serde_json::{json, Value};

use super::{apply, patient, ready, run_op, Harness};
use crate::error::FhirError;
use crate::run::RunError;

struct Case {
    name: &'static str,
    bundle_type: &'static str,
    method: &'static str,
    stale: bool,
    /// The status of the entry that carries `ifMatch`.
    status: &'static str,
    /// Whether the bundle's other entry, a POST, is written.
    others_written: bool,
}

#[test]
fn an_entry_if_match_is_checked_against_the_current_version() {
    let cases = [
        Case {
            name: "transaction PUT, current version",
            bundle_type: "transaction",
            method: "PUT",
            stale: false,
            status: "200 OK",
            others_written: true,
        },
        Case {
            name: "transaction PUT, stale version",
            bundle_type: "transaction",
            method: "PUT",
            stale: true,
            status: "412 Precondition Failed",
            others_written: false,
        },
        Case {
            name: "transaction DELETE, current version",
            bundle_type: "transaction",
            method: "DELETE",
            stale: false,
            status: "204 No Content",
            others_written: true,
        },
        Case {
            name: "transaction DELETE, stale version",
            bundle_type: "transaction",
            method: "DELETE",
            stale: true,
            status: "412 Precondition Failed",
            others_written: false,
        },
        Case {
            name: "batch PUT, current version",
            bundle_type: "batch",
            method: "PUT",
            stale: false,
            status: "200 OK",
            others_written: true,
        },
        Case {
            name: "batch PUT, stale version",
            bundle_type: "batch",
            method: "PUT",
            stale: true,
            status: "412 Precondition Failed",
            others_written: true,
        },
        Case {
            name: "batch DELETE, stale version",
            bundle_type: "batch",
            method: "DELETE",
            stale: true,
            status: "412 Precondition Failed",
            others_written: true,
        },
    ];
    for case in cases {
        check(&case);
    }
}

fn check(case: &Case) {
    let name = case.name;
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
        "request": {"method": case.method, "url": "Patient/p1", "ifMatch": tag}
    });
    if case.method == "PUT" {
        target["resource"] = patient("p1", true, "Changed");
    }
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
            if case.status.starts_with("412") {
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
    assert_eq!(status, case.status, "{name}");

    let written = !case.stale;
    let current = run_op(&harness, "Patient/read", &json!({"id": "p1"}));
    match (case.method, written) {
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
    assert_eq!(
        family_count(&harness, "Other") == 1,
        case.others_written,
        "{name}"
    );
}

fn family_count(harness: &Harness, family: &str) -> u64 {
    let found: Value = apply(harness, "Patient/search", json!({"name": family}));
    found["total"].as_u64().unwrap()
}
