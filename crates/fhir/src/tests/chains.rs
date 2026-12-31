//! A chained parameter that names no type (`Patient?general-practitioner.identifier=`) is searched
//! on every type its reference parameter can refer to. The definition of the parameter says which
//! those are, whatever the element it reads is called.

use std::collections::BTreeMap;

use refhir_persistence::ParamStatus;
use serde_json::{json, Value};

use super::{apply, matched_ids, r4, run_op, Harness};
use crate::catalog::SearchParam;
use crate::error::FhirError;
use crate::extract::compile_parameter;
use crate::run::RunError;
use crate::search::{search, Criteria};

/// Two patients whose practitioner and practice have the same identifier, a visit, a panel of one
/// result, results about four types of subject, a prescription and a task.
fn seed(harness: &Harness) {
    let identifier = json!([{"system": "urn:x", "value": "abc"}]);
    let coded = |code: &str| json!({"coding": [{"system": "urn:c", "code": code}]});
    let observation = |id: &str, code: &str, subject: &str| {
        json!({"resourceType": "Observation", "id": id, "status": "final", "code": coded(code),
            "subject": {"reference": subject}})
    };
    let mut panel = observation("panel", "panel", "Group/g1");
    panel["hasMember"] = json!([{"reference": "Observation/of-patient"}]);
    for resource in [
        json!({"resourceType": "Practitioner", "id": "dr1", "identifier": identifier,
            "name": [{"family": "House"}]}),
        json!({"resourceType": "Practitioner", "id": "dr2", "name": [{"family": "Grey"}]}),
        json!({"resourceType": "Organization", "id": "org1", "identifier": identifier,
            "name": "House Practice"}),
        json!({"resourceType": "Patient", "id": "p1", "name": [{"family": "Ann"}],
            "generalPractitioner": [{"reference": "Practitioner/dr1"}]}),
        json!({"resourceType": "Patient", "id": "p2", "name": [{"family": "Bee"}],
            "generalPractitioner": [{"reference": "Organization/org1"}]}),
        json!({"resourceType": "Patient", "id": "p3", "name": [{"family": "Cal"}],
            "generalPractitioner": [{"reference": "Practitioner/dr2"}]}),
        json!({"resourceType": "Group", "id": "g1", "type": "person", "actual": true}),
        json!({"resourceType": "Device", "id": "d1"}),
        json!({"resourceType": "Location", "id": "l1", "name": "Annex"}),
        json!({"resourceType": "Encounter", "id": "e1", "status": "finished",
            "class": {"code": "AMB"}, "serviceProvider": {"reference": "Organization/org1"}}),
        observation("of-patient", "8480-6", "Patient/p1"),
        observation("of-device", "8480-6", "Device/d1"),
        observation("of-place", "8480-6", "Location/l1"),
        panel,
        json!({"resourceType": "Medication", "id": "m1", "code": coded("amoxicillin")}),
        json!({"resourceType": "MedicationRequest", "id": "rx1", "status": "active",
            "intent": "order", "medicationReference": {"reference": "Medication/m1"},
            "subject": {"reference": "Patient/p1"}}),
        json!({"resourceType": "Task", "id": "t1", "status": "requested", "intent": "order",
            "for": {"reference": "Patient/p1"}, "focus": {"reference": "MedicationRequest/rx1"}}),
    ] {
        let path = format!("{}/create", resource["resourceType"].as_str().unwrap());
        apply(harness, &path, json!({"resource": resource}));
    }
}

/// `definition`, a parameter of Patient that is ready to be searched by. It is attached before
/// anything is written, so every Patient has its rows.
fn attach(harness: &Harness, definition: Value) {
    let mut catalog = harness.catalog.write().unwrap();
    let extractor = compile_parameter(&definition, &BTreeMap::new()).unwrap();
    let name = definition["code"].as_str().unwrap().to_string();
    let patient = catalog.get("Patient").unwrap();
    let mut params = patient.params.clone();
    params.push(SearchParam {
        index: patient.search_index(&name),
        name,
        kind: extractor.kind(),
        status: ParamStatus::Ready,
        extractor,
    });
    catalog.set_parameters(BTreeMap::from([("Patient".to_string(), params)]));
}

/// The ids `query` finds, which its criteria, asked of each resource of the type, must find too.
fn found(harness: &Harness, query: &str) -> Vec<String> {
    let (type_name, _) = query.split_once('?').unwrap();
    let catalog = harness.catalog.read().unwrap();
    let model = catalog.get(type_name).unwrap();
    let params = params(query);
    let mut tx = harness.db.begin();
    let bundle = search(&mut tx, &catalog, model, &params).unwrap_or_else(|err| {
        panic!("{query}: {err}");
    });
    let all = search(&mut tx, &catalog, model, &BTreeMap::new()).unwrap();
    let criteria = Criteria::parse(&catalog, type_name, &params).unwrap();
    let mut matched = Vec::new();
    for entry in all["entry"].as_array().unwrap() {
        let resource = &entry["resource"];
        if criteria
            .matches(&mut tx, &catalog, type_name, resource)
            .unwrap()
        {
            matched.push(resource["id"].as_str().unwrap().to_string());
        }
    }
    matched.sort();
    let ids = matched_ids(&bundle);
    assert_eq!(matched, ids, "the criteria of {query}");
    ids
}

/// Why `query` is refused, as a search and as the criteria of a Subscription.
fn refused(harness: &Harness, query: &str) -> String {
    let (type_name, _) = query.split_once('?').unwrap();
    let catalog = harness.catalog.read().unwrap();
    let model = catalog.get(type_name).unwrap();
    let params = params(query);
    let error = search(&mut harness.db.begin(), &catalog, model, &params).unwrap_err();
    assert!(matches!(error, FhirError::Invalid(_)), "{query}: {error}");
    let criteria = Criteria::parse(&catalog, type_name, &params).err().unwrap();
    assert_eq!(criteria.to_string(), error.to_string(), "{query}");
    error.to_string()
}

fn params(query: &str) -> BTreeMap<String, String> {
    let (_, query) = query.split_once('?').unwrap();
    crate::patch::parse_query(query)
}

#[test]
fn a_chain_with_no_type_follows_what_its_parameter_refers_to() {
    let harness = r4();
    // A definition may leave `target` out: then the element says what it can refer to.
    attach(
        &harness,
        json!({"resourceType": "SearchParameter", "code": "gp", "type": "reference",
            "base": ["Patient"], "expression": "Patient.generalPractitioner"}),
    );
    seed(&harness);

    for (query, ids) in [
        // The element is `generalPractitioner`, and two of its three types match.
        (
            "Patient?general-practitioner.identifier=urn:x|abc",
            &["p1", "p2"][..],
        ),
        ("Patient?gp.identifier=urn:x|abc", &["p1", "p2"]),
        (
            "Patient?general-practitioner:Practitioner.identifier=urn:x|abc",
            &["p1"],
        ),
        // A PractitionerRole has no name, and only a Practitioner has a family.
        ("Patient?general-practitioner.name=House", &["p1", "p2"]),
        ("Patient?general-practitioner.name:exact=Grey", &["p3"]),
        ("Patient?general-practitioner.family=House", &["p1"]),
        ("Patient?general-practitioner._id=dr2", &["p3"]),
        ("Patient?general-practitioner.name=Nobody", &[]),
        ("Encounter?service-provider.name=House", &["e1"]),
        ("Observation?has-member.code=8480-6", &["panel"]),
        // A Group and a Device have no name.
        ("Observation?subject.name=Ann", &["of-patient", "of-place"]),
        (
            "Observation?subject.name=Ann&code=8480-6&subject:Patient.name=Ann",
            &["of-patient"],
        ),
        // Two steps that name no type.
        (
            "Observation?subject.general-practitioner.name=House",
            &["of-patient"],
        ),
        (
            "Patient?_has:Observation:subject:has-member.code=8480-6",
            &[],
        ),
        // The element is `medication[x]`, `for`, and one that can refer to any type.
        ("MedicationRequest?medication.code=amoxicillin", &["rx1"]),
        ("Task?subject.name=Ann", &["t1"]),
        ("Task?focus.medication.code=amoxicillin", &["t1"]),
    ] {
        assert_eq!(found(&harness, query), ids, "{query}");
    }

    let too_many = "Task?focus.focus.focus.focus.status=requested";
    for (query, said) in [
        (
            "Patient?general-practitioner.bogus=1",
            "unsupported search parameter bogus on Organization, Practitioner or \
             PractitionerRole, which general-practitioner of Patient can refer to",
        ),
        (
            "Encounter?service-provider.family=House",
            "unsupported search parameter family on Organization, which service-provider of \
             Encounter can refer to",
        ),
        (
            "Task?focus.bogus=1",
            "unsupported search parameter bogus on any of the 145 resource types that focus of \
             Task can refer to",
        ),
        (
            "Patient?general-practitioner:Practitioner.bogus=1",
            "unsupported search parameter bogus on Practitioner",
        ),
        (
            "Patient?name.family=Ann",
            "unsupported search parameter name.family on Patient: name is a string parameter, \
             and only a reference can be followed",
        ),
        (
            too_many,
            "search parameter focus.focus.focus.focus.status on Task leads to too many \
             resource types: name the type of each step, as in subject:Patient.name",
        ),
    ] {
        assert_eq!(refused(&harness, query), said);
    }

    // The scopes a search needs are for the types it reads: a Group has no name to search by.
    let search_as = |scopes: &str| {
        let scopes: Vec<&str> = scopes.split(' ').collect();
        let args = json!({"subject.name": "Ann", "_readScopes": scopes});
        run_op(&harness, "Observation/search", &args)
    };
    let read = search_as("user/Observation.rs user/Patient.rs user/Location.rs").unwrap();
    assert_eq!(matched_ids(&read.value), ["of-patient", "of-place"]);
    let error = search_as("user/Observation.rs user/Patient.rs").unwrap_err();
    assert!(
        matches!(&error, RunError::Fhir(FhirError::Forbidden(_))),
        "{error}"
    );

    // What the de-identified view hides cannot be searched by, whichever way a chain gets there.
    for name in ["general-practitioner.name", "gp.name"] {
        let args = json!({name: "House", "_deidentify": "true"});
        let error = run_op(&harness, "Patient/search", &args).unwrap_err();
        assert!(
            matches!(&error, RunError::Fhir(FhirError::Forbidden(_))),
            "{name}: {error}"
        );
    }

    // While the index of a type's parameter is being built, the type is not left out: the answer
    // would look complete and miss what refers to it.
    {
        let mut catalog = harness.catalog.write().unwrap();
        let mut params = catalog.get("Location").unwrap().params.clone();
        let name = params.iter_mut().find(|param| param.name == "name");
        name.unwrap().status = ParamStatus::Pending;
        catalog.set_parameters(BTreeMap::from([("Location".to_string(), params)]));
    }
    assert_eq!(
        refused(&harness, "Observation?subject.name=Ann"),
        "unsupported search parameter name on Location"
    );
}

/// A Subscription is asked for as long as it stands, and a package installed later can give a type
/// the parameter it lacks now, so its writer needs the scope for every type a chain can refer to.
#[test]
fn a_subscription_needs_the_scope_for_every_type_its_chain_can_refer_to() {
    let harness = r4();
    let write = |status: &str, criteria: &str, scopes: &str| {
        let scopes: Vec<&str> = scopes.split(' ').collect();
        let args = json!({"_readScopes": scopes, "resource": {
            "resourceType": "Subscription", "status": status, "reason": "x",
            "criteria": criteria,
            "channel": {"type": "websocket"}
        }});
        run_op(&harness, "Subscription/create", &args)
    };
    let write_as = |scopes: &str| write("requested", "Encounter?subject.name=Ann", scopes);
    let error = write_as("user/Subscription.c user/Encounter.rs user/Patient.rs").unwrap_err();
    assert!(error.to_string().contains("search of Group"), "{error}");
    write_as("user/Subscription.c user/Encounter.rs user/Patient.rs user/Group.rs").unwrap();

    // One whose chain is longer than this release takes can still be turned off, and not on.
    let long = "Encounter?part-of.part-of.part-of.part-of.part-of.status=planned";
    let error = write("active", long, "user/*.cruds").unwrap_err();
    assert!(error.to_string().contains("chain or _has links"), "{error}");
    write("off", long, "user/*.cruds").unwrap();
    // What can be read is still held to the scopes.
    let error = write("off", "Encounter?subject.name=Ann", "user/Subscription.c").unwrap_err();
    assert!(
        matches!(error, RunError::Fhir(FhirError::Forbidden(_))),
        "{error}"
    );
}
