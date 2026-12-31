//! Resources of one transaction may refer to one another in a circle (FHIR R4 http.html#trules).
//! Whichever is stored first refers to one that is not there yet, and still ends up checked and
//! indexed as if everything had been.

use serde_json::{json, Value};

use super::{apply, patient, r4_ready, run_op, Harness};
use crate::error::FhirError;
use crate::run::RunError;

const FIRST: &str = "urn:uuid:11111111-1111-4111-8111-111111111111";
const SECOND: &str = "urn:uuid:22222222-2222-4222-8222-222222222222";

/// A create of an Observation known by `mrn` that names `members`, as `full`.
fn panel(full: &str, mrn: &str, members: &[&str]) -> Value {
    let members: Vec<Value> = members.iter().map(|to| json!({"reference": to})).collect();
    json!({
        "fullUrl": full,
        "request": {"method": "POST", "url": "Observation"},
        "resource": {"resourceType": "Observation", "status": "final", "code": {"text": "panel"},
            "identifier": [{"system": "http://hospital.example", "value": mrn}],
            "subject": {"reference": "Patient?identifier=http://hospital.example|mrn-p1"},
            "hasMember": members}
    })
}

fn new_patient() -> Value {
    let mut resource = patient("p1", true, "Ann");
    resource.as_object_mut().unwrap().remove("id");
    json!({"request": {"method": "POST", "url": "Patient"}, "resource": resource})
}

fn send(harness: &Harness, entries: &[Value], scopes: &[&str]) -> Result<Vec<Value>, RunError> {
    let mut args = json!({"resource":
        {"resourceType": "Bundle", "type": "transaction", "entry": entries}});
    if !scopes.is_empty() {
        args["_readScopes"] = json!(scopes);
    }
    run_op(harness, "Bundle/transaction", &args)
        .map(|result| result.value["entry"].as_array().unwrap().clone())
}

/// Sends `entries` starting from each of them, forwards and backwards, each time to a server with
/// nothing on it, and gives `check` the answers in the order of `entries`.
fn in_every_order(
    harness: &Harness,
    entries: &[Value],
    check: impl Fn(Result<Vec<Value>, RunError>),
) {
    let count = entries.len();
    for start in 0..count {
        for step in [1, count - 1] {
            let order: Vec<usize> = (0..count).map(|at| (start + at * step) % count).collect();
            let listed: Vec<Value> = order.iter().map(|&index| entries[index].clone()).collect();
            let answered = send(harness, &listed, &[]).map(|answers| {
                let mut sorted = vec![Value::Null; count];
                for (index, answer) in order.iter().zip(answers) {
                    sorted[*index] = answer;
                }
                sorted
            });
            check(answered);
            clear(harness);
        }
    }
}

fn clear(harness: &Harness) {
    for type_name in ["Observation", "Patient", "Binary"] {
        for id in ids(harness, type_name, json!({})) {
            apply(harness, &format!("{type_name}/delete"), json!({"id": id}));
        }
    }
}

fn address(answer: &Value) -> String {
    let resource = &answer["resource"];
    let text = |name: &str| resource[name].as_str().unwrap();
    format!("{}/{}", text("resourceType"), text("id"))
}

fn ids(harness: &Harness, type_name: &str, params: Value) -> Vec<Value> {
    let bundle = apply(harness, &format!("{type_name}/search"), params);
    let entries = bundle["entry"].as_array().into_iter().flatten();
    entries
        .map(|entry| entry["resource"]["id"].clone())
        .collect()
}

fn found(harness: &Harness, type_name: &str, params: Value) -> usize {
    ids(harness, type_name, params).len()
}

#[test]
fn resources_of_a_transaction_may_refer_to_one_another() {
    let harness = r4_ready();
    all_are_stored_and_found(&harness);
    conditional_references_may_search_for_one_another(&harness);
    a_conditional_entry_in_a_circle_may_find_another(&harness);
    a_conditional_entry_finds_what_is_not_settled_yet(&harness);
    a_contained_resource_may_refer_to_what_comes_with_it(&harness);
}

fn all_are_stored_and_found(harness: &Harness) {
    let read = json!({"request": {"method": "GET", "url": "Observation?code:text=panel"}});
    let entries = [
        panel(FIRST, "o1", &[SECOND]),
        panel(SECOND, "o2", &[FIRST, SECOND]),
        new_patient(),
        read,
    ];
    in_every_order(harness, &entries, |answered| {
        let answered = answered.unwrap();
        let (first, second) = (address(&answered[0]), address(&answered[1]));
        let subject = address(&answered[2]);
        let members = |index: usize| answered[index]["resource"]["hasMember"].clone();
        assert_eq!(members(0), json!([{"reference": second}]));
        assert_eq!(
            members(1),
            json!([{"reference": first}, {"reference": second}])
        );
        for answer in &answered[..2] {
            assert_eq!(answer["resource"]["subject"]["reference"], subject);
            let id = answer["resource"]["id"].clone();
            let stored = apply(harness, "Observation/read", json!({"id": id}));
            assert_eq!(
                answer["resource"], stored,
                "what is answered is what is stored"
            );
            let read = answered[3]["resource"]["entry"].as_array().unwrap();
            assert!(read.iter().any(|entry| entry["resource"] == stored));
        }
        // `patient` asks what the subject is, which the first one stored could not know yet.
        for params in [
            json!({"patient": subject}),
            json!({"subject": subject}),
            json!({"has-member": second}),
        ] {
            assert_eq!(found(harness, "Observation", params.clone()), 2, "{params}");
        }
        let params = json!({"has-member": first});
        assert_eq!(found(harness, "Observation", params), 1);
        let params = json!({"subject:missing": "true"});
        assert_eq!(found(harness, "Observation", params), 0);
    });
}

/// A conditional reference is resolved when all are stored, so two may search for one another.
fn conditional_references_may_search_for_one_another(harness: &Harness) {
    let search = |mrn: &str| format!("Observation?identifier=http://hospital.example|{mrn}");
    let entries = [
        panel(FIRST, "o1", &[&search("o2")]),
        panel(SECOND, "o2", &[&search("o1")]),
        new_patient(),
    ];
    in_every_order(harness, &entries, |answered| {
        let answered = answered.unwrap();
        for (from, to) in [(0, 1), (1, 0)] {
            let member = &answered[from]["resource"]["hasMember"][0]["reference"];
            assert_eq!(member, &json!(address(&answered[to])));
        }
    });
}

/// A conditional create or update that finds a resource in place of its own: what was stored before
/// it, and refers to it, names the one it found.
fn a_conditional_entry_in_a_circle_may_find_another(harness: &Harness) {
    let mut before = panel(SECOND, "o2", &[]);
    before["resource"]["id"] = json!("before");
    before["resource"]
        .as_object_mut()
        .unwrap()
        .remove("subject");
    let before = json!({"resource": before["resource"]});
    let search = "identifier=http://hospital.example|o2";
    let create = json!({"method": "POST", "url": "Observation", "ifNoneExist": search});
    let update = json!({"method": "PUT", "url": format!("Observation?{search}")});
    for request in [create, update] {
        apply(harness, "Observation/create", before.clone());
        let mut second = panel(SECOND, "o2", &[FIRST]);
        second["request"] = request;
        let updates = second["request"]["method"] == "PUT";
        let entries = [panel(FIRST, "o1", &[SECOND]), second, new_patient()];
        let answered = send(harness, &entries, &[]).unwrap();
        assert_eq!(answered[1]["response"]["status"], "200 OK");
        let member = |index: usize| {
            answered[index]["resource"]["hasMember"][0]["reference"]
                .as_str()
                .map(str::to_string)
        };
        assert_eq!(member(0).as_deref(), Some("Observation/before"));
        assert_eq!(member(1), updates.then(|| address(&answered[0])));
        let params = json!({"has-member": "Observation/before"});
        assert_eq!(found(harness, "Observation", params), 1);
        clear(harness);
    }
}

/// What is stored before all that it refers to gets its search keys when that is there, or when a
/// search asks for them first: a conditional create that missed it would store it twice.
fn a_conditional_entry_finds_what_is_not_settled_yet(harness: &Harness) {
    let mut again = panel(SECOND, "o1", &[]);
    again["request"]["ifNoneExist"] = json!("identifier=http://hospital.example|o1");
    let entries = [panel(FIRST, "o1", &[]), again, new_patient()];
    in_every_order(harness, &entries, |answered| {
        let answered = answered.unwrap();
        assert_eq!(answered[1]["response"]["status"], "200 OK");
        assert_eq!(address(&answered[1]), address(&answered[0]));
        let params = json!({"patient": address(&answered[2])});
        assert_eq!(found(harness, "Observation", params), 1);
        assert_eq!(found(harness, "Observation", json!({})), 1);
    });
}

/// What is refused outside a circle is refused in one, and nothing is stored.
#[test]
fn a_resource_in_a_circle_is_held_to_what_any_other_is() {
    let harness = r4_ready();
    let missing = "Observation/missing";
    let mut invalid = panel(FIRST, "o1", &[SECOND]);
    invalid["resource"]["status"] = json!("no-such-status");
    // R4 ctm-1: only a practitioner acts on behalf of an organization, so what a member is decides
    // whether the team is valid.
    let mut team = panel(FIRST, "t1", &[]);
    team["request"]["url"] = json!("CareTeam");
    team["resource"] = json!({"resourceType": "CareTeam", "participant": [
        {"member": {"reference": SECOND}, "onBehalfOf": {"display": "A clinic"}}]});
    let refused = [
        (panel(FIRST, "o1", &[SECOND, missing]), "does not exist"),
        (panel(FIRST, "o1", &[SECOND, "Patient/x"]), "hasMember"),
        (invalid, "no-such-status"),
        (team, "ctm-1"),
    ];
    for (first, why) in refused {
        let mut second = panel(SECOND, "o2", &[FIRST]);
        if first["request"]["url"] == "CareTeam" {
            second["request"]["url"] = json!("CareTeam");
            second["resource"] = json!({"resourceType": "CareTeam",
                "participant": [{"member": {"reference": FIRST}}]});
        }
        let entries = [first, second, new_patient()];
        in_every_order(&harness, &entries, |answered| {
            let err = format!("{:?}", answered.unwrap_err());
            assert!(err.contains(why), "{why}: {err}");
            assert!(err.contains("entry "), "{err}");
            for type_name in ["Observation", "Patient", "CareTeam"] {
                assert_eq!(found(&harness, type_name, json!({})), 0, "{why}");
            }
        });
    }
}

/// The scopes that a Binary needs are those of the resource its `securityContext` names, also when
/// that resource comes with it, by a search or in a circle.
#[test]
fn a_binary_needs_the_scopes_of_a_context_that_comes_with_it() {
    let binary = |context: &str| {
        json!({"request": {"method": "POST", "url": "Binary"}, "resource":
            {"resourceType": "Binary", "contentType": "text/plain", "data": "aGk=",
             "securityContext": {"reference": context}}})
    };
    let search = "Observation?identifier=http://hospital.example|o1";
    let harness = r4_ready();
    for context in [FIRST, search] {
        let mut context_entry = panel(FIRST, "o1", &[FIRST]);
        context_entry["resource"]
            .as_object_mut()
            .unwrap()
            .remove("subject");
        let entries = [binary(context), context_entry];
        // Making an Observation is not leave to change one, which the Binary's context asks.
        let refused = send(
            &harness,
            &entries,
            &["system/Binary.cruds", "system/Observation.crs"],
        );
        assert!(
            matches!(refused, Err(RunError::Fhir(FhirError::Forbidden(_)))),
            "{context}: {refused:?}"
        );
        assert_eq!(found(&harness, "Observation", json!({})), 0, "{context}");
    }
    for context in [FIRST, search] {
        let mut context_entry = panel(FIRST, "o1", &[FIRST]);
        context_entry["resource"]
            .as_object_mut()
            .unwrap()
            .remove("subject");
        let entries = [binary(context), context_entry];
        let allowed = send(
            &harness,
            &entries,
            &["system/Binary.cruds", "system/Observation.cruds"],
        );
        let answered = allowed.unwrap();
        assert_eq!(
            answered[0]["resource"]["securityContext"]["reference"],
            address(&answered[1])
        );
        clear(&harness);
    }
}

/// A reference inside a contained resource orders the entries as any other does.
fn a_contained_resource_may_refer_to_what_comes_with_it(harness: &Harness) {
    let full = "urn:uuid:33333333-3333-4333-8333-333333333333";
    let mut named = new_patient();
    named["fullUrl"] = json!(full);
    let mut holder = panel(FIRST, "o1", &["#inner"]);
    holder["resource"]
        .as_object_mut()
        .unwrap()
        .remove("subject");
    holder["resource"]["contained"] = json!([{"resourceType": "Observation", "id": "inner",
        "status": "final", "code": {"text": "inner"}, "subject": {"reference": full}}]);
    in_every_order(harness, &[holder, named], |answered| {
        let answered = answered.unwrap();
        let inner = &answered[0]["resource"]["contained"][0]["subject"]["reference"];
        assert_eq!(inner, &json!(address(&answered[1])));
    });
}
