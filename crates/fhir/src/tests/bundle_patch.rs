//! `PATCH` and `HEAD` in a Bundle (FHIR R4 http.html#trules). A patch is held to what the same
//! request by itself is held to, and what it makes is held to what an update's body is.

use serde_json::{json, Value};

use super::{apply, patient, patient_count, ready, run_op, Harness};
use crate::error::FhirError;
use crate::run::RunError;

/// `p1` and `p2`, and `o1`, which is about `p1`.
fn stored() -> Harness {
    let harness = ready();
    let observation = json!({"resourceType": "Observation", "id": "o1", "status": "final",
        "code": {"text": "pulse"}, "subject": {"reference": "Patient/p1"}});
    for resource in [
        patient("p1", true, "Ann"),
        patient("p2", true, "Bea"),
        observation,
    ] {
        let path = format!("{}/create", resource["resourceType"].as_str().unwrap());
        apply(&harness, &path, json!({"resource": resource}));
    }
    harness
}

fn entry(method: &str, url: &str) -> Value {
    json!({"request": {"method": method, "url": url}})
}

/// Puts `value` at `path` of the resource at `url`, as a JSON Patch.
fn patch(url: &str, path: &str, value: Value) -> Value {
    let mut entry = entry("PATCH", url);
    entry["resource"] = json!([{"op": "replace", "path": path, "value": value}]);
    entry
}

fn send(harness: &Harness, kind: &str, entries: Value, controls: Value) -> Result<Value, RunError> {
    let mut args = controls;
    args["resource"] = json!({"resourceType": "Bundle", "type": kind, "entry": entries});
    run_op(harness, &format!("Bundle/{kind}"), &args).map(|result| result.value["entry"].clone())
}

#[test]
fn a_transaction_patches_a_resource() {
    let harness = stored();
    // R4's own form of a patch in a Bundle: a Parameters of FHIRPath operations.
    let mut renamed = entry("PATCH", "Patient/p1");
    renamed["resource"] = json!({"resourceType": "Parameters", "parameter": [
        {"name": "operation", "part": [
            {"name": "type", "valueCode": "replace"},
            {"name": "path", "valueString": "Patient.name[0].family"},
            {"name": "value", "valueString": "Cam"}]}]});
    let full = "urn:uuid:55555555-5555-4555-8555-555555555555";
    let mut created = entry("POST", "Patient");
    created["fullUrl"] = json!(full);
    created["resource"] = patient("p3", true, "Dee");
    let entries = json!([
        entry("GET", "Patient/p1"),
        entry("GET", "Patient?name=Cam"),
        patch("Observation/o1", "/subject/reference", json!(full)),
        renamed,
        created,
    ]);
    let answered = send(&harness, "transaction", entries, json!({})).unwrap();
    let patched = &answered[3];
    assert_eq!(patched["response"]["status"], "200 OK", "{answered}");
    assert_eq!(patched["resource"]["name"][0]["family"], "Cam");
    let version = patched["resource"]["meta"]["versionId"].as_str().unwrap();
    let etag = format!("W/\"{version}\"");
    for index in [0, 2, 3, 4] {
        assert_eq!(answered[index]["response"]["etag"], etag, "{answered}");
    }
    assert_eq!(answered[0]["resource"], patched["resource"]);
    assert_eq!(answered[1]["resource"]["total"], 1);
    let kept = apply(&harness, "Patient/read", json!({"id": "p1"}));
    assert_eq!(kept, patched["resource"]);

    // It is found by what it is now, and by nothing that it was.
    let id = answered[4]["resource"]["id"].as_str().unwrap();
    for (subject, count) in [(format!("Patient/{id}"), 1), ("Patient/p1".into(), 0)] {
        let found = apply(
            &harness,
            "Observation/search",
            json!({"subject": subject, "_total": "accurate"}),
        );
        assert_eq!(found["total"], count, "{subject}");
    }

    // A patch may name what it refers to by a search.
    let by_search = json!({"reference": "Patient?name=Bea"});
    let entries = json!([patch("Observation/o1", "/subject", by_search)]);
    let answered = send(&harness, "transaction", entries, json!({})).unwrap();
    let subject = &answered[0]["resource"]["subject"]["reference"];
    assert_eq!(subject, "Patient/p2", "{answered}");
}

/// What is refused of a PATCH by itself is refused of one in a transaction, whose other entries
/// are then not stored either.
#[test]
fn a_patch_that_is_refused_fails_the_transaction() {
    let harness = stored();
    harness.catalog.write().unwrap().set_update_create(true);
    let off = |url: &str| patch(url, "/active", json!(false));
    let with = |name: &str, value: &str| {
        let mut entry = off("Patient/p1");
        entry["request"][name] = json!(value);
        entry
    };
    let mut update = entry("PUT", "Patient/p1");
    update["resource"] = patient("p1", true, "Dee");
    let scoped = |scopes: &[&str]| json!({"_readScopes": scopes});
    let mut limited = scoped(&["patient/Observation.cruds", "patient/Patient.cruds"]);
    limited[crate::search::PATIENT_COMPARTMENT] = json!("Patient/p1");
    let to = |id: &str| json!(format!("Patient/{id}"));
    let subject = "/subject/reference";
    let cases = [
        (vec![with("ifMatch", "W/\"99\"")], json!({}), 412),
        (vec![with("ifNoneMatch", "*")], json!({}), 412),
        (vec![off("Patient/none")], json!({}), 404),
        (vec![off("Patient?name=Ann")], json!({}), 400),
        (vec![off("Patient/p1"), update], json!({}), 400),
        (vec![off("Patient/p1"), off("Patient/p1")], json!({}), 400),
        (
            vec![patch("Patient/p1", "/active", json!("no"))],
            json!({}),
            400,
        ),
        (
            vec![patch("Patient/p1", "/id", json!("p9"))],
            json!({}),
            400,
        ),
        (
            vec![patch("Observation/o1", subject, to("none"))],
            json!({}),
            400,
        ),
        (
            vec![off("Patient/p1")],
            scoped(&["user/Patient.crs", "user/Observation.cruds"]),
            403,
        ),
        // The patient's own, made another's; and another's.
        (
            vec![patch("Observation/o1", subject, to("p2"))],
            limited.clone(),
            403,
        ),
        (vec![off("Patient/p2")], limited, 403),
    ];
    for (mut entries, controls, status) in cases {
        let case = format!("{entries:?} {controls}");
        let mut created = entry("POST", "Observation");
        created["resource"] = json!({"resourceType": "Observation", "status": "final",
            "code": {"text": "other"}, "subject": {"reference": "Patient/p1"}});
        entries.insert(0, created);
        let refused = send(&harness, "transaction", json!(entries), controls).unwrap_err();
        let RunError::Fhir(refused) = refused else {
            panic!("{case}: {refused:?}");
        };
        let answered = match &refused {
            FhirError::Precondition(_) => 412,
            FhirError::NotFound(_) => 404,
            FhirError::Forbidden(_) => 403,
            FhirError::Invalid(_) | FhirError::Unsupported(_) | FhirError::Outcome(_) => 400,
            _ => 0,
        };
        assert_eq!(answered, status, "{case}: {refused:?}");
        assert_eq!(patient_count(&harness), 2, "{case}");
        let kept = apply(&harness, "Patient/search", json!({"active": "true"}));
        assert_eq!(kept["entry"].as_array().unwrap().len(), 2, "{case}");
        let about = json!({"subject": "Patient/p1"});
        let kept = apply(&harness, "Observation/search", about);
        assert_eq!(kept["entry"].as_array().unwrap().len(), 1, "{case}");
    }
}

#[test]
fn a_batch_refuses_a_conditional_patch() {
    let harness = stored();
    let entries = json!([patch("Patient?name=Ann", "/active", json!(false))]);
    let answered = send(&harness, "batch", entries, json!({})).unwrap();
    let status = &answered[0]["response"]["status"];
    assert_eq!(status, "400 Bad Request", "{answered}");
}

/// A HEAD reads what the GET reads, and `drop_bodies` leaves of its answer what has no body.
#[test]
fn a_head_answers_as_the_get_does_with_no_body() {
    let harness = stored();
    for kind in ["batch", "transaction"] {
        for url in ["Patient/p1", "Patient?name=Ann", "Patient/p1/_history/1"] {
            let entries = json!([entry("GET", url), entry("HEAD", url)]);
            let sent = json!({"resource": {"entry": entries}});
            let heads = crate::head_entries(&format!("Bundle/{kind}"), &sent);
            assert_eq!(heads, [1]);
            let mut bundle =
                json!({"entry": send(&harness, kind, entries.clone(), json!({})).unwrap()});
            let (get, head) = (&bundle["entry"][0], &bundle["entry"][1]);
            assert_eq!(get["response"], head["response"], "{kind} {url}");
            assert_eq!(get["response"]["status"], "200 OK", "{kind} {url}");
            crate::drop_bodies(&mut bundle, &heads);
            assert!(bundle["entry"][0].get("resource").is_some());
            assert!(bundle["entry"][1].get("resource").is_none(), "{kind} {url}");
        }
        let entries = json!([entry("HEAD", "Patient/p1")]);
        let controls = json!({"_readScopes": ["user/Observation.rs"]});
        let refused = format!("{:?}", send(&harness, kind, entries, controls));
        assert!(
            refused.contains("403") || refused.contains("Forbidden"),
            "{refused}"
        );
    }
}
