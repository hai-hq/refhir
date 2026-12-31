//! A caller limited to one patient (`_patientCompartment`) reaches only that patient's resources
//! through a transaction, by the engine's own judgement: these tests call it with no server, and so
//! no guard, in front of it.

use serde_json::{json, Value};

use super::{apply, patient, patient_count, r4_ready, ready, run_op, Harness};
use crate::error::FhirError;
use crate::run::RunError;

fn entry(method: &str, url: &str) -> Value {
    json!({"request": {"method": method, "url": url}})
}

fn put(url: &str, resource: Value) -> Value {
    json!({"request": {"method": "PUT", "url": url}, "resource": resource})
}

fn patch(url: &str, path: &str, value: &str) -> Value {
    json!({"request": {"method": "PATCH", "url": url},
           "resource": [{"op": "replace", "path": path, "value": value}]})
}

fn post(resource: Value) -> Value {
    let url = resource["resourceType"].clone();
    json!({"request": {"method": "POST", "url": url}, "resource": resource})
}

fn post_if_none(query: &str, resource: Value) -> Value {
    let mut entry = post(resource);
    entry["request"]["ifNoneExist"] = json!(query);
    entry
}

fn observation(subject: &str, text: &str) -> Value {
    json!({"resourceType": "Observation", "status": "final", "code": {"text": text},
           "subject": {"reference": format!("Patient/{subject}")}})
}

/// `p1` with the Observation `o1`, and `p2` with `o2`.
fn two_records() -> Harness {
    let harness = ready();
    for (id, observed) in [("p1", "o1"), ("p2", "o2")] {
        apply(
            &harness,
            "Patient/create",
            json!({"resource": patient(id, true, "Ann")}),
        );
        let mut resource = observation(id, "stored");
        resource["id"] = json!(observed);
        apply(
            &harness,
            "Observation/create",
            json!({"resource": resource}),
        );
    }
    harness
}

/// Sends a transaction as a caller limited to `p1`.
fn send(harness: &Harness, entries: &[Value]) -> Result<Value, RunError> {
    let bundle = json!({"resourceType": "Bundle", "type": "transaction", "entry": entries});
    let args = json!({"resource": bundle, "_patientCompartment": "Patient/p1"});
    run_op(harness, "Bundle/transaction", &args).map(|result| result.value["entry"].clone())
}

/// Every refusal is this one, whole: were it to differ for an id that nothing has, it would say
/// which ids other patients' records have. It is what the server's own guard answers.
fn assert_refused(harness: &Harness, entries: &[Value]) {
    match send(harness, entries) {
        Err(RunError::Fhir(FhirError::Forbidden(message))) => {
            assert_eq!(
                message, "token is limited to a different patient",
                "{entries:?}"
            );
        }
        other => panic!("{entries:?}: {other:?}"),
    }
}

fn text(harness: &Harness, id: &str) -> Value {
    apply(harness, "Observation/read", json!({"id": id}))["code"]["text"].clone()
}

#[test]
fn a_read_by_id_is_held_to_the_callers_patient() {
    let harness = two_records();
    let own = [
        entry("GET", "Observation/o1"),
        entry("GET", "/Patient/p1"),
        put("Observation/o1", observation("p1", "changed")),
    ];
    let answered = send(&harness, &own).unwrap();
    assert_eq!(answered[0]["resource"]["code"]["text"], "changed");
    assert_eq!(answered[1]["resource"]["id"], "p1");

    let mut gone = observation("p2", "gone");
    gone["id"] = json!("deleted");
    apply(&harness, "Observation/create", json!({"resource": gone}));
    apply(&harness, "Observation/delete", json!({"id": "deleted"}));
    for url in [
        "Observation/o2",
        "/Observation/o2",
        "Patient/p2",
        "Observation/deleted",
        "Observation/never",
        "Patient/never",
    ] {
        assert_refused(&harness, &[own[0].clone(), entry("GET", url)]);
        assert_refused(&harness, &[own[0].clone(), entry("HEAD", url)]);
    }
}

#[test]
fn a_write_by_id_is_held_to_the_callers_patient() {
    let harness = two_records();
    let own = put("Observation/o1", observation("p1", "changed"));
    let refused = [
        // What is stored under the id is another patient's.
        put("Observation/o2", observation("p1", "taken")),
        entry("DELETE", "Observation/o2"),
        patch("Observation/o2", "/subject/reference", "Patient/p1"),
        // What would be stored is.
        put("Observation/o1", observation("p2", "given")),
        patch("Observation/o1", "/subject/reference", "Patient/p2"),
    ];
    for write in &refused[..3] {
        assert_refused(&harness, &[own.clone(), write.clone()]);
    }
    for write in [
        put("Observation/never", observation("p1", "new")),
        entry("DELETE", "Observation/never"),
        patch("Observation/never", "/code/text", "new"),
    ] {
        assert_refused(&harness, &[own.clone(), write]);
    }
    for write in &refused[3..] {
        let moved = send(&harness, std::slice::from_ref(write));
        assert!(
            matches!(moved, Err(RunError::Fhir(FhirError::Forbidden(_)))),
            "{write}: {moved:?}"
        );
    }
    for id in ["o1", "o2"] {
        assert_eq!(text(&harness, id), "stored", "{id}");
    }

    // Where a PUT may create, a free id is the caller's to take, and to read in the same
    // transaction. One that is taken is not.
    harness.catalog.write().unwrap().set_update_create(true);
    assert_refused(&harness, &refused[..1]);
    let answered = send(
        &harness,
        &[
            entry("GET", "Observation/new"),
            put("Observation/new", observation("p1", "new")),
            entry("DELETE", "Observation/o1"),
            entry("HEAD", "Observation/new"),
        ],
    )
    .unwrap();
    assert_eq!(answered[0]["resource"]["code"]["text"], "new");
    assert_eq!(answered[2]["response"]["status"], "204 No Content");
    assert_eq!(answered[3]["response"]["status"], "200 OK");
    assert_eq!(text(&harness, "o2"), "stored");
}

/// A create is judged on what it stores: the id that the body names is not the one it gets.
#[test]
fn a_create_is_held_to_the_callers_patient() {
    let harness = two_records();
    let own = put("Observation/o1", observation("p1", "changed"));
    let by_mrn = |id: &str| format!("identifier=http://hospital.example|mrn-{id}");
    for create in [
        post(patient("p1", true, "Second")),
        post(observation("p2", "given")),
        post_if_none(&by_mrn("nobody"), patient("p1", true, "Second")),
        // The search finds p2, whom the answer must not hold.
        post_if_none(&by_mrn("p2"), patient("p1", true, "Second")),
    ] {
        let answered = send(&harness, &[own.clone(), create.clone()]);
        assert!(
            matches!(answered, Err(RunError::Fhir(FhirError::Forbidden(_)))),
            "{create}: {answered:?}"
        );
    }
    assert_eq!(patient_count(&harness), 2);
    assert_eq!(text(&harness, "o1"), "stored");
}

/// Of two that refer to each other, one is stored before the other is there, and judged when both
/// are.
#[test]
fn creates_that_refer_to_each_other_are_held_to_the_callers_patient() {
    let harness = r4_ready();
    apply(
        &harness,
        "Patient/create",
        json!({"resource": patient("p1", true, "Ann")}),
    );
    apply(
        &harness,
        "Patient/create",
        json!({"resource": patient("p2", true, "Bea")}),
    );
    let urns = [
        "urn:uuid:11111111-1111-4111-8111-111111111111",
        "urn:uuid:22222222-2222-4222-8222-222222222222",
    ];
    let circle = |subjects: [&str; 2]| {
        [0, 1].map(|at| {
            let mut resource = observation(subjects[at], "panel");
            resource["hasMember"] = json!([{"reference": urns[1 - at]}]);
            let mut entry = post(resource);
            entry["fullUrl"] = json!(urns[at]);
            entry
        })
    };
    for subjects in [["p1", "p2"], ["p2", "p1"]] {
        let answered = send(&harness, &circle(subjects));
        assert!(
            matches!(answered, Err(RunError::Fhir(FhirError::Forbidden(_)))),
            "{subjects:?}: {answered:?}"
        );
    }
    let answered = send(&harness, &circle(["p1", "p1"])).unwrap();
    for at in [0, 1] {
        assert_eq!(answered[at]["response"]["status"], "201 Created");
    }
}

#[test]
fn a_create_of_the_callers_own_is_stored() {
    let harness = two_records();
    // The Observation is the patient's once what it refers to, another entry, has its address.
    let urn = "urn:uuid:5b1f6e0c-5a3c-4a57-9d5e-0d3a4b8c1f11";
    let mut subject = put("Patient/p1", patient("p1", true, "Changed"));
    subject["fullUrl"] = json!(urn);
    let mut referring = observation("p1", "referring");
    referring["subject"]["reference"] = json!(urn);
    let answered = send(&harness, &[post(referring), subject]).unwrap();
    assert_eq!(answered[0]["response"]["status"], "201 Created");
    assert_eq!(
        answered[0]["resource"]["subject"]["reference"],
        "Patient/p1"
    );

    // A conditional create finds the caller's own, and not another patient's.
    let harness = two_records();
    for (query, status, stored) in [
        ("subject=Patient/p1", "200 OK", "stored"),
        ("subject=Patient/p2", "201 Created", "mine"),
    ] {
        let create = post_if_none(query, observation("p1", "mine"));
        let answered = send(&harness, &[create]).unwrap();
        assert_eq!(answered[0]["response"]["status"], status, "{query}");
        let resource = &answered[0]["resource"];
        assert_eq!(resource["code"]["text"], stored, "{query}");
        assert_eq!(resource["subject"]["reference"], "Patient/p1", "{query}");
    }
}
