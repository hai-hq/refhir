//! What a transaction does and answers does not depend on the order its entries are listed in: it
//! processes DELETE, POST, PUT and PATCH, then GET, then conditional references (FHIR R4
//! http.html#trules). The entries of the response are in the order of the request.

use serde_json::{json, Value};

use super::{apply, patient, patient_count, r4_ready, ready, run_op, Harness};
use crate::error::FhirError;
use crate::run::RunError;

/// The search that finds what `patient(id, ..)` makes.
fn by_mrn(id: &str) -> String {
    format!("Patient?identifier=http://hospital.example|mrn-{id}")
}

fn get(url: &str) -> Value {
    json!({"request": {"method": "GET", "url": url}})
}

fn delete(url: &str) -> Value {
    json!({"request": {"method": "DELETE", "url": url}})
}

fn post(resource: Value) -> Value {
    let url = resource["resourceType"].clone();
    json!({"request": {"method": "POST", "url": url}, "resource": resource})
}

fn put(url: &str, resource: Value) -> Value {
    json!({"request": {"method": "PUT", "url": url}, "resource": resource})
}

/// `patient`, with no id: what a create or a conditional update sends.
fn unnamed(id: &str, family: &str) -> Value {
    let mut resource = patient(id, true, family);
    resource.as_object_mut().unwrap().remove("id");
    resource
}

fn observation(subject: &str) -> Value {
    json!({"resourceType": "Observation", "status": "final", "code": {"text": "pulse"},
           "subject": {"reference": subject}})
}

/// `p1` (Ann) and `p2` (Bea).
fn two_patients() -> Harness {
    let harness = ready();
    for (id, family) in [("p1", "Ann"), ("p2", "Bea")] {
        apply(
            &harness,
            "Patient/create",
            json!({"resource": patient(id, true, family)}),
        );
    }
    harness
}

fn send(harness: &Harness, entries: &[Value]) -> Result<Value, RunError> {
    let bundle = json!({"resourceType": "Bundle", "type": "transaction", "entry": entries});
    run_op(harness, "Bundle/transaction", &json!({"resource": bundle}))
        .map(|result| result.value["entry"].clone())
}

/// Sends the entries as listed and in reverse, each time to two patients as they were, and gives
/// `check` the answers in the order of `entries`.
fn in_both_orders(entries: &[Value], check: impl Fn(&Harness, Result<Value, RunError>)) {
    let harness = two_patients();
    let answered = send(&harness, entries);
    check(&harness, answered);

    let harness = two_patients();
    let reversed: Vec<Value> = entries.iter().rev().cloned().collect();
    let answered = send(&harness, &reversed)
        .map(|answered| Value::Array(answered.as_array().unwrap().iter().rev().cloned().collect()));
    check(&harness, answered);
}

#[test]
fn a_read_has_what_the_transaction_writes_wherever_it_is_listed() {
    let entries = [
        get("Patient?name=Later"),
        get("Patient/p1"),
        post(unnamed("p3", "Later")),
        put(&by_mrn("p1"), unnamed("p1", "Changed")),
        get("Patient?name=Ann"),
    ];
    in_both_orders(&entries, |harness, answered| {
        let answered = answered.unwrap();
        let created = &answered[2]["resource"];
        let version = &created["meta"]["versionId"];
        let etag = format!("W/\"{}\"", version.as_str().unwrap());
        assert_eq!(answered[2]["response"]["status"], "201 Created");

        assert_eq!(answered[0]["resource"]["type"], "searchset", "{answered}");
        assert_eq!(answered[0]["resource"]["total"], 1, "{answered}");
        assert_eq!(&answered[0]["resource"]["entry"][0]["resource"], created);

        let read = &answered[1]["resource"];
        assert_eq!(read["id"], "p1");
        assert_eq!(read["name"][0]["family"], "Changed", "{answered}");
        assert_eq!(&read["meta"]["versionId"], version);
        assert_eq!(answered[1]["response"]["etag"], etag);
        assert_eq!(read, &apply(harness, "Patient/read", json!({"id": "p1"})));

        // `patient` gives everyone the given name Ann, so the search finds all three.
        assert_eq!(answered[4]["resource"]["total"], 3, "{answered}");
    });
}

/// What a transaction deletes is not there for its reads. A read of it is a 404, which fails the
/// transaction as any entry that fails does; a search leaves it out.
#[test]
fn a_read_does_not_answer_what_the_transaction_deletes() {
    for target in ["Patient/p1".to_string(), by_mrn("p1")] {
        in_both_orders(
            &[get("Patient/p1"), delete(&target)],
            |harness, answered| {
                assert!(
                    matches!(answered, Err(RunError::Fhir(FhirError::NotFound(_)))),
                    "{target}: {answered:?}"
                );
                assert_eq!(patient_count(harness), 2, "nothing was deleted");
            },
        );
        in_both_orders(
            &[get("Patient?_id=p1"), delete(&target)],
            |harness, answered| {
                let answered = answered.unwrap();
                assert_eq!(answered[0]["resource"]["total"], 0, "{answered}");
                assert_eq!(answered[1]["response"]["status"], "204 No Content");
                assert_eq!(patient_count(harness), 1);
            },
        );
    }
}

#[test]
fn a_write_sees_the_writes_of_the_methods_before_its_own() {
    // The delete is first, so there is none and the create makes one.
    let mut create = post(unnamed("p1", "Again"));
    create["request"]["ifNoneExist"] = json!("identifier=http://hospital.example|mrn-p1");
    in_both_orders(&[create, delete("Patient/p1")], |harness, answered| {
        let answered = answered.unwrap();
        assert_eq!(answered[0]["response"]["status"], "201 Created");
        assert_ne!(answered[0]["resource"]["id"], "p1");
        assert_eq!(patient_count(harness), 2);
    });

    // Nor may a create refer to what is deleted.
    in_both_orders(
        &[post(observation("Patient/p1")), delete("Patient/p1")],
        |harness, answered| {
            assert!(
                matches!(answered, Err(RunError::Fhir(FhirError::Invalid(_)))),
                "{answered:?}"
            );
            assert_eq!(patient_count(harness), 2);
        },
    );

    // A resource is still written before what refers to it, whatever their methods: the create of
    // the Observation waits for the update that makes its Patient.
    let mut update = put(&by_mrn("p3"), unnamed("p3", "Cam"));
    let full = "urn:uuid:33333333-3333-4333-8333-333333333333";
    update["fullUrl"] = json!(full);
    in_both_orders(&[post(observation(full)), update], |_, answered| {
        let answered = answered.unwrap();
        let id = answered[1]["resource"]["id"].as_str().unwrap();
        assert_eq!(
            answered[0]["resource"]["subject"]["reference"],
            format!("Patient/{id}")
        );
    });
}

/// R4: when the resources of the writes overlap, those that a conditional update or delete finds
/// included, the transaction fails.
#[test]
fn a_transaction_writes_a_resource_once() {
    let changed = || patient("p1", true, "Changed");
    let found = || put(&by_mrn("p1"), unnamed("p1", "Found"));
    let new = || put(&by_mrn("new"), unnamed("new", "New"));
    for entries in [
        [delete("Patient/p1"), put("Patient/p1", changed())],
        [delete(&by_mrn("p1")), put("Patient/p1", changed())],
        [delete("Patient/p1"), delete("Patient/p1")],
        [put("Patient/p1", changed()), put("Patient/p1", changed())],
        [put("Patient/p1", changed()), found()],
        [found(), found()],
        [new(), new()],
        [post(unnamed("new", "New")), new()],
    ] {
        let harness = two_patients();
        harness.catalog.write().unwrap().set_update_create(true);
        for entries in [entries.clone(), [entries[1].clone(), entries[0].clone()]] {
            let failed = send(&harness, &entries);
            assert!(
                matches!(&failed, Err(RunError::Fhir(FhirError::Invalid(message)))
                    if message.starts_with("entry 1: Patient/") && message.contains("entry 0")),
                "{entries:?}: {failed:?}"
            );
            assert_eq!(patient_count(&harness), 2, "{entries:?}");
            let kept = apply(&harness, "Patient/read", json!({"id": "p1"}));
            assert_eq!(kept["name"][0]["family"], "Ann", "{entries:?}");
        }
    }

    // A conditional create that finds a resource writes nothing, so another entry may.
    let mut create = post(unnamed("p1", "Again"));
    create["request"]["ifNoneExist"] = json!("identifier=http://hospital.example|mrn-p1");
    in_both_orders(&[create, put("Patient/p1", changed())], |_, answered| {
        let answered = answered.unwrap();
        assert_eq!(answered[0]["response"]["status"], "200 OK");
        assert_eq!(answered[1]["resource"]["name"][0]["family"], "Changed");
    });
}

/// R4 resolves conditional references last, so they find what the transaction leaves: what it
/// created or changed, and not what it deleted.
#[test]
fn a_conditional_reference_finds_what_the_transaction_leaves() {
    let refers = |to: &str| post(observation(to));
    let subject = |answered: Result<Value, RunError>| {
        answered.unwrap()[0]["resource"]["subject"]["reference"].clone()
    };
    in_both_orders(
        &[refers(&by_mrn("p3")), post(unnamed("p3", "Cam"))],
        |harness, answered| {
            let found = apply(harness, "Patient/search", json!({"name": "Cam"}));
            let id = found["entry"][0]["resource"]["id"].as_str().unwrap();
            assert_eq!(subject(answered), format!("Patient/{id}"));
        },
    );
    in_both_orders(
        &[
            refers("Patient?name=Changed"),
            put(&by_mrn("p1"), unnamed("p1", "Changed")),
        ],
        |_, answered| assert_eq!(subject(answered), "Patient/p1"),
    );
    // Deleted, or no longer the only one: the transaction fails and writes nothing.
    for (reference, other, matched) in [
        (by_mrn("p1"), delete("Patient/p1"), 0),
        (by_mrn("p1"), delete(&by_mrn("p1")), 0),
        (by_mrn("p1"), post(unnamed("p1", "Twin")), 2),
    ] {
        in_both_orders(&[refers(&reference), other.clone()], |harness, answered| {
            let Err(RunError::Fhir(FhirError::Precondition(message))) = answered else {
                panic!("{other}: {answered:?}");
            };
            let said = format!("matched {matched} resources");
            assert!(message.contains(&said), "{other}: {message}");
            assert_eq!(patient_count(harness), 2, "{other}");
        });
    }
}

/// An entry waits for whatever its conditional reference reads, and what refers to that entry waits
/// with it.
#[test]
fn a_conditional_reference_waits_for_every_type_that_its_search_reads() {
    let harness = r4_ready();
    let full = "urn:uuid:44444444-4444-4444-8444-444444444444";
    let mut stored = observation("Patient/p1");
    stored["id"] = json!("o1");
    for resource in [patient("p1", true, "Ann"), stored] {
        let path = format!("{}/create", resource["resourceType"].as_str().unwrap());
        apply(&harness, &path, json!({"resource": resource}));
    }

    for (reversed, new) in [(false, "p3"), (true, "p4")] {
        // The report names an Observation, which names a Patient by a search. Its other result is
        // found through the Patient that this transaction changes, though no entry writes `o1`.
        let mut changed = patient("p1", true, "Ann");
        changed["identifier"][0]["value"] = json!(format!("mrn-of-{new}"));
        let mut found = post(observation(&by_mrn(new)));
        found["fullUrl"] = json!(full);
        let through =
            format!("Observation?subject:Patient.identifier=http://hospital.example|mrn-of-{new}");
        let report = json!({"resourceType": "DiagnosticReport", "status": "final",
            "code": {"text": "pulse"}, "result": [{"reference": full}]});
        let other = json!({"resourceType": "DiagnosticReport", "status": "final",
            "code": {"text": "pulse"}, "result": [{"reference": through}]});
        let mut entries = vec![
            post(report),
            post(other),
            found,
            put("Patient/p1", changed),
            post(unnamed(new, "Cam")),
        ];
        if reversed {
            entries.reverse();
        }
        let answered = send(&harness, &entries).unwrap();
        let mut answered = answered.as_array().unwrap().clone();
        if reversed {
            answered.reverse();
        }
        let id = |entry: &Value| entry["resource"]["id"].as_str().unwrap().to_string();
        assert_eq!(
            answered[2]["resource"]["subject"]["reference"],
            format!("Patient/{}", id(&answered[4]))
        );
        let result = |entry: &Value| entry["resource"]["result"][0]["reference"].clone();
        assert_eq!(
            result(&answered[0]),
            format!("Observation/{}", id(&answered[2]))
        );
        assert_eq!(result(&answered[1]), "Observation/o1");
    }
}
