//! A `GET Type/id/_history/version` entry of a Bundle is a vread (FHIR R4 http.html#vread): it
//! answers what the same read answers when it is sent by itself, to whoever may send that.

use serde_json::{json, Value};

use super::{apply, patient, ready, run_op, Harness};
use crate::error::FhirError;
use crate::run::RunError;

/// `Patient/p1` stored as Old and then as New, and the version of each.
fn stored_twice() -> (Harness, String, String) {
    let harness = ready();
    let old = apply(
        &harness,
        "Patient/create",
        json!({"resource": patient("p1", false, "Old")}),
    );
    let new = apply(
        &harness,
        "Patient/update",
        json!({"id": "p1", "resource": patient("p1", true, "New")}),
    );
    (harness, version(&old), version(&new))
}

fn version(resource: &Value) -> String {
    resource["meta"]["versionId"].as_str().unwrap().to_string()
}

fn get(url: &str) -> Value {
    json!({"request": {"method": "GET", "url": url}})
}

/// The entries `kind` answers `entries` with, sent by the caller that `controls` describe.
fn send(
    harness: &Harness,
    kind: &str,
    entries: Value,
    controls: &Value,
) -> Result<Value, RunError> {
    let mut args = controls.clone();
    args["resource"] = json!({"resourceType": "Bundle", "type": kind, "entry": entries});
    run_op(harness, &format!("Bundle/{kind}"), &args).map(|result| result.value["entry"].clone())
}

#[test]
fn an_entry_reads_the_version_its_url_names() {
    let (harness, old, new) = stored_twice();
    let url = format!("Patient/p1/_history/{old}");
    let direct = apply(
        &harness,
        "Patient/vread",
        json!({"id": "p1", "versionId": old}),
    );
    assert_eq!(direct["name"][0]["family"], "Old");
    for kind in ["batch", "transaction"] {
        for url in [&url, &format!("/{url}"), &format!("{url}?_format=json")] {
            let answered = send(
                &harness,
                kind,
                json!([get(url), get("Patient/p1")]),
                &json!({}),
            )
            .unwrap();
            assert_eq!(answered[0]["response"]["status"], "200 OK", "{kind} {url}");
            assert_eq!(answered[0]["response"]["etag"], format!("W/\"{old}\""));
            assert_eq!(answered[0]["resource"], direct, "{kind} {url}");
            assert_eq!(answered[1]["resource"]["name"][0]["family"], "New");
            assert_eq!(answered[1]["response"]["etag"], format!("W/\"{new}\""));
        }
    }

    // A version that never was fails its own entry of a batch, and a transaction as a whole.
    let missing = json!([get("Patient/p1/_history/9999"), get(&url)]);
    let answered = send(&harness, "batch", missing.clone(), &json!({})).unwrap();
    assert_eq!(answered[0]["response"]["status"], "404 Not Found");
    assert!(answered[0].get("resource").is_none(), "{answered}");
    assert_eq!(answered[1]["resource"], direct);
    let failed = send(&harness, "transaction", missing, &json!({}));
    assert!(matches!(
        failed,
        Err(RunError::Fhir(FhirError::NotFound(_)))
    ));
}

/// The commit gives its version to what the transaction wrote, in the answer too. The version an
/// entry read by name is not that one, though it is of the same resource.
#[test]
fn a_transaction_that_writes_a_resource_reads_its_old_version_as_it_was() {
    let (harness, old, current) = stored_twice();
    let mut newest = patient("p1", true, "Newest");
    newest["meta"] = json!({"versionId": current});
    let answered = send(
        &harness,
        "transaction",
        json!([
            {"request": {"method": "PUT", "url": "Patient/p1"}, "resource": newest},
            get(&format!("Patient/p1/_history/{old}")),
            get("Patient/p1")
        ]),
        &json!({}),
    )
    .unwrap();
    assert_eq!(answered[1]["resource"]["name"][0]["family"], "Old");
    assert_eq!(version(&answered[1]["resource"]), old);
    assert_eq!(answered[1]["response"]["etag"], format!("W/\"{old}\""));

    let committed = version(&apply(&harness, "Patient/read", json!({"id": "p1"})));
    assert_ne!(committed, current);
    for entry in [&answered[0], &answered[2]] {
        assert_eq!(entry["resource"]["name"][0]["family"], "Newest");
        assert_eq!(version(&entry["resource"]), committed);
        assert_eq!(entry["response"]["etag"], format!("W/\"{committed}\""));
    }

    // A read listed before a conditional update has what it wrote too: reads come last.
    let mut found = patient("p1", true, "Found");
    found.as_object_mut().unwrap().remove("id");
    let answered = send(
        &harness,
        "transaction",
        json!([
            get("Patient/p1"),
            {"request": {"method": "PUT",
                         "url": "Patient?identifier=http://hospital.example|mrn-p1"},
             "resource": found}
        ]),
        &json!({}),
    )
    .unwrap();
    let found = version(&apply(&harness, "Patient/read", json!({"id": "p1"})));
    assert_ne!(found, committed);
    for entry in answered.as_array().unwrap() {
        assert_eq!(entry["resource"]["name"][0]["family"], "Found");
        assert_eq!(version(&entry["resource"]), found);
        assert_eq!(entry["response"]["etag"], format!("W/\"{found}\""));
    }
}

/// A conditional create that finds a resource writes nothing, so it says the version of the one it
/// found, whatever else the transaction writes.
#[test]
fn a_conditional_create_says_the_version_of_what_it_finds() {
    let (harness, _, current) = stored_twice();
    let create = |id: &str| {
        let mut resource = patient(id, true, "Sent");
        resource.as_object_mut().unwrap().remove("id");
        json!({"request": {"method": "POST", "url": "Patient",
                           "ifNoneExist": format!("identifier=http://hospital.example|mrn-{id}")},
               "resource": resource})
    };
    let plain = |id: &str| {
        let mut entry = create(id);
        entry["request"]
            .as_object_mut()
            .unwrap()
            .remove("ifNoneExist");
        entry
    };
    let changed = json!({"request": {"method": "PUT", "url": "Patient/p1"},
                         "resource": patient("p1", true, "Newest")});
    for (kind, entries) in [
        ("batch", json!([create("p1")])),
        ("transaction", json!([create("p1")])),
        ("transaction", json!([create("p1"), plain("p2")])),
        ("transaction", json!([create("p1"), changed])),
    ] {
        let answered = send(&harness, kind, entries.clone(), &json!({})).unwrap();
        let (found, case) = (&answered[0], format!("{kind} {entries}: {answered}"));
        assert_eq!(found["response"]["status"], "200 OK", "{case}");
        assert_eq!(found["resource"]["name"][0]["family"], "New", "{case}");
        assert_eq!(version(&found["resource"]), current, "{case}");
        assert_eq!(
            found["response"]["etag"],
            format!("W/\"{current}\""),
            "{case}"
        );
        if kind == "transaction" {
            let location = format!("Patient/p1/_history/{current}");
            assert_eq!(found["response"]["location"], location, "{case}");
        }
    }

    // One that finds what the same transaction makes says the version of the commit.
    let entries = json!([create("p3"), plain("p3")]);
    let answered = send(&harness, "transaction", entries, &json!({})).unwrap();
    assert_eq!(answered[0]["response"]["status"], "200 OK", "{answered}");
    assert_eq!(answered[0]["resource"], answered[1]["resource"]);
    for part in ["etag", "location"] {
        assert_eq!(answered[0]["response"][part], answered[1]["response"][part]);
    }
}

#[test]
fn only_a_read_may_name_a_version_and_nothing_else_may_follow_an_id() {
    let (harness, old, new) = stored_twice();
    let version_url = format!("Patient/p1/_history/{old}");
    let mut refused: Vec<Value> = ["PUT", "PATCH", "DELETE", "POST"]
        .into_iter()
        .flat_map(|method| {
            [version_url.clone(), format!("{version_url}?name=New")].map(|url| {
                let body = if method == "PATCH" {
                    json!([{"op": "replace", "path": "/active", "value": false}])
                } else {
                    patient("p1", false, "Changed")
                };
                json!({"request": {"method": method, "url": url}, "resource": body})
            })
        })
        .collect();
    refused.extend(
        [
            "Patient/p1/_history",
            "Patient/p1/_history/",
            "Patient/p1/versions/1",
            &format!("{version_url}/more"),
            "Patient/p1/_history/latest",
        ]
        .map(get),
    );
    for entry in refused {
        let answered = send(&harness, "batch", json!([entry]), &json!({})).unwrap();
        assert_eq!(
            answered[0]["response"]["status"], "400 Bad Request",
            "{entry}"
        );
        let failed = send(&harness, "transaction", json!([entry]), &json!({}));
        assert!(
            matches!(
                failed,
                Err(RunError::Fhir(
                    FhirError::Unsupported(_) | FhirError::Invalid(_)
                ))
            ),
            "{entry}: {failed:?}"
        );
    }
    let kept = apply(&harness, "Patient/read", json!({"id": "p1"}));
    assert_eq!(version(&kept), new, "{kept}");
}

/// Whoever may not read a version by itself may not read it through a Bundle, and whoever may, may.
#[test]
fn an_entry_needs_what_the_read_by_itself_needs() {
    let (harness, old, _) = stored_twice();
    apply(
        &harness,
        "Patient/create",
        json!({"resource": patient("p2", true, "Other")}),
    );
    // An Observation that was p2's and is p1's now.
    let observation = |subject: &str| {
        json!({"resourceType": "Observation", "id": "o1", "status": "final",
               "code": {"text": "pulse"}, "subject": {"reference": format!("Patient/{subject}")}})
    };
    let of_p2 = version(&apply(
        &harness,
        "Observation/create",
        json!({"resource": observation("p2")}),
    ));
    let of_p1 = version(&apply(
        &harness,
        "Observation/update",
        json!({"id": "o1", "resource": observation("p1")}),
    ));

    let scopes = |scope: &str| json!({"_readScopes": [scope]});
    let as_p1 = json!({"_readScopes": ["patient/*.rs"], "_patientCompartment": "Patient/p1"});
    for (controls, type_name, id, version, allowed) in [
        (scopes("user/Patient.r"), "Patient", "p1", &old, true),
        (scopes("user/Patient.s"), "Patient", "p1", &old, false),
        (scopes("user/Patient.cud"), "Patient", "p1", &old, false),
        (scopes("user/Observation.rs"), "Patient", "p1", &old, false),
        // A scope limited by a search reaches what it finds now.
        (
            scopes("user/Patient.rs?active=true"),
            "Patient",
            "p1",
            &old,
            true,
        ),
        (
            scopes("user/Patient.rs?active=false"),
            "Patient",
            "p1",
            &old,
            false,
        ),
        // A version is the patient's when that version was.
        (as_p1.clone(), "Observation", "o1", &of_p1, true),
        (as_p1, "Observation", "o1", &of_p2, false),
    ] {
        let case = format!("{type_name}/{id}/_history/{version} {controls}");
        let mut direct = controls.clone();
        direct["id"] = json!(id);
        direct["versionId"] = json!(version);
        let direct = run_op(&harness, &format!("{type_name}/vread"), &direct);
        assert_eq!(direct.is_ok(), allowed, "{case}: {direct:?}");

        let entries = json!([get(&format!("{type_name}/{id}/_history/{version}"))]);
        let batch = send(&harness, "batch", entries.clone(), &controls).unwrap();
        let transaction = send(&harness, "transaction", entries, &controls);
        match direct {
            Ok(direct) => {
                assert_eq!(batch[0]["resource"], direct.value, "{case}");
                assert_eq!(transaction.unwrap()[0]["resource"], direct.value, "{case}");
            }
            Err(_) => {
                assert_eq!(batch[0]["response"]["status"], "403 Forbidden", "{case}");
                assert!(batch[0].get("resource").is_none(), "{case}: {batch}");
                assert!(
                    matches!(transaction, Err(RunError::Fhir(FhirError::Forbidden(_)))),
                    "{case}: {transaction:?}"
                );
            }
        }
    }
}
