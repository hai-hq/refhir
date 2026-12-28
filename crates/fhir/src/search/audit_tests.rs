//! The limits on what one search may ask for, the sub-searches of a limited caller, and the
//! de-identified view of the parts of a resource it once passed through.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, RwLock};

use refhir_database::Database;
use refhir_sqlite::SqlitePersistence;
use serde_json::{json, Value};

use crate::catalog::Catalog;
use crate::deidentify::{check_search, Deidentifier, ResourceDeidentifier};
use crate::package::{install_package_dir, minir4_dir, r4_dir};
use crate::run::{run, RunError};

struct Harness {
    store: SqlitePersistence,
    db: Database,
    catalog: RwLock<Catalog>,
}

fn harness(dir: &Path) -> Harness {
    let store = SqlitePersistence::open_in_memory().unwrap();
    let db = Database::open(Arc::new(store.clone())).unwrap();
    let harness = Harness {
        store,
        db,
        catalog: RwLock::new(Catalog::empty()),
    };
    install_package_dir(&harness.store, &harness.db, &harness.catalog, dir).unwrap();
    harness
}

fn seed(harness: &Harness, resource: Value) {
    let catalog = harness.catalog.read().unwrap();
    crate::run::import_resource(&harness.db, &catalog, &resource).unwrap();
}

fn op(harness: &Harness, path: &str, args: Value) -> Result<Value, RunError> {
    let catalog = harness.catalog.read().unwrap();
    run(&harness.db, &catalog, path, &args).map(|result| result.value)
}

fn refusal(harness: &Harness, path: &str, args: Value) -> String {
    match op(harness, path, args.clone()) {
        Ok(value) => panic!("{path} {args} was answered: {value}"),
        Err(err) => err.to_string(),
    }
}

fn ids(bundle: &Value) -> Vec<String> {
    bundle["entry"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.pointer("/resource/id")?.as_str())
        .map(str::to_string)
        .collect()
}

#[test]
fn a_search_that_asks_too_much_of_one_request_is_refused() {
    let harness = harness(minir4_dir());
    let long = format!("name eq {}", "a".repeat(5000));
    let deep = format!("{}name eq a{}", "(".repeat(40), ")".repeat(40));
    let deep_not = deep.replace('(', "not(");
    for (args, expected) in [
        (json!({"_filter": long}), "longer than"),
        (json!({"_filter": deep}), "deeper than"),
        (json!({"_filter": deep_not}), "deeper than"),
        (json!({"_offset": "100001"}), "past match"),
        (
            json!({"_has:Observation:subject:_has:Observation:subject:_has:Observation:subject:_has:Observation:subject:_has:Observation:subject:code": "x"}),
            "more than 4",
        ),
        (
            json!({"_has:Observation:subject:_count": "1"}),
            "cannot chain",
        ),
    ] {
        let message = refusal(&harness, "Patient/search", args.clone());
        assert!(message.contains(expected), "{args}: {message}");
    }
    let message = refusal(
        &harness,
        "Observation/search",
        json!({"subject:Patient._sort": "name"}),
    );
    assert!(message.contains("cannot chain"), "{message}");
    let nested = format!("{}name eq a{}", "(".repeat(30), ")".repeat(30));
    op(&harness, "Patient/search", json!({"_filter": nested})).unwrap();
}

#[test]
fn a_limited_caller_cannot_chain_past_its_compartment() {
    let harness = harness(r4_dir());
    seed(
        &harness,
        json!({"resourceType": "Organization", "id": "org1", "name": "Clinic"}),
    );
    for (id, family) in [("p1", "Own"), ("p2", "Other")] {
        seed(
            &harness,
            json!({"resourceType": "Patient", "id": id, "name": [{"family": family}],
                "managingOrganization": {"reference": "Organization/org1"}}),
        );
    }
    seed(
        &harness,
        json!({"resourceType": "Observation", "id": "o1", "status": "final",
            "code": {"text": "x"}, "subject": {"reference": "Patient/p1"},
            "performer": [{"reference": "Patient/p2"}]}),
    );
    // The limit holds for a chain that names its type and for one that does not.
    for name in ["performer:Patient.name", "performer.name"] {
        let chain = json!({ name: "Other" });
        let open = op(&harness, "Observation/search", chain.clone()).unwrap();
        assert_eq!(ids(&open), ["o1"], "{name}");
        let mut limited = chain;
        limited["_patientCompartment"] = json!("Patient/p1");
        let found = op(&harness, "Observation/search", limited).unwrap();
        assert!(ids(&found).is_empty(), "{name}: {found}");
    }
    let has = json!({"_has:Observation:subject:performer": "Patient/p2",
        "_patientCompartment": "Patient/p1"});
    assert_eq!(ids(&op(&harness, "Patient/search", has).unwrap()), ["p1"]);

    // An Organization is in no patient's compartment, so the limit does not hold there, and it does
    // for what the Organization leads to.
    for name in [
        "organization:Organization._has:Patient:organization:family",
        "organization._has:Patient:organization:family",
    ] {
        for (family, expected) in [("Own", &["p1"][..]), ("Other", &[])] {
            let through = json!({ name: family, "_patientCompartment": "Patient/p1" });
            let found = op(&harness, "Patient/search", through).unwrap();
            assert_eq!(ids(&found), expected, "{name}={family}");
        }
    }

    // A scope limited by a search is not applied inside a sub-search, so it is refused there.
    let scoped = json!({"performer:Patient.name": "Other",
        "_readScopes": ["system/Observation.rs", "system/Patient.rs?name=Own"]});
    let message = refusal(&harness, "Observation/search", scoped);
    assert!(message.contains("only some Patient"), "{message}");
}

#[test]
fn a_reference_to_another_server_is_not_in_a_compartment() {
    let harness = harness(r4_dir());
    harness
        .catalog
        .write()
        .unwrap()
        .set_reference_policy(crate::catalog::ReferencePolicy::Fhir);
    seed(&harness, json!({"resourceType": "Patient", "id": "p1"}));
    seed(
        &harness,
        json!({"resourceType": "Observation", "id": "own", "status": "final",
            "code": {"text": "x"}, "subject": {"reference": "Patient/p1"}}),
    );
    seed(
        &harness,
        json!({"resourceType": "Observation", "id": "far", "status": "final",
            "code": {"text": "x"},
            "subject": {"reference": "https://other.example/fhir/Patient/p1"}}),
    );
    let limited = json!({"_patientCompartment": "Patient/p1"});
    let found = op(&harness, "Observation/search", limited).unwrap();
    assert_eq!(ids(&found), ["own"]);
    let catalog = harness.catalog.read().unwrap();
    let mut tx = harness.db.begin();
    let far = json!({"resourceType": "Observation", "id": "far",
        "subject": {"reference": "https://other.example/fhir/Patient/p1"}});
    let own = json!({"resourceType": "Observation", "id": "own",
        "subject": {"reference": "Patient/p1"}});
    assert!(!super::resource_in_compartment(
        &catalog, &mut tx, &far, "Patient", "p1"
    ));
    assert!(super::resource_in_compartment(
        &catalog, &mut tx, &own, "Patient", "p1"
    ));
}

#[test]
fn the_deidentified_view_leaves_nothing_identifying_in_the_parts_it_once_passed() {
    let harness = harness(r4_dir());
    let catalog = harness.catalog.read().unwrap();
    let view = ResourceDeidentifier::new(&catalog, "key".into());

    let mut patient = json!({
        "resourceType": "Patient",
        "id": "p1",
        "_id": {"extension": [{"url": "https://example.org/note", "valueString": "Ann Smith"}]},
        "meta": {"versionId": "1", "source": "https://example.org/clinic/dr-jones",
            "extension": [{"url": "https://example.org/who", "valueString": "Ann Smith"}]},
        "gender": "female",
        "_gender": {"id": "ann-smith-gender"},
        "maritalStatus": {"id": "ann-smith", "text": "x"},
        "modifierExtension": [{"url": "https://example.org/flag",
            "valueString": "Ann Smith, 12 High Street"}]
    });
    view.apply(&mut patient);
    let text = patient.to_string();
    for hidden in ["Ann Smith", "dr-jones", "ann-smith", "High Street"] {
        assert!(!text.contains(hidden), "{hidden}: {patient}");
    }
    assert_eq!(patient["id"], "p1");
    assert_eq!(patient["meta"]["versionId"], "1");
    assert_eq!(
        patient["modifierExtension"][0]["url"],
        "https://example.org/flag"
    );
    assert_eq!(patient["gender"], "female");

    let mut device = json!({"resourceType": "Device", "id": "d1",
        "udiCarrier": [{"deviceIdentifier": "x", "carrierAIDC": "QW5uIFNtaXRo"}]});
    view.apply(&mut device);
    assert!(!device.to_string().contains("QW5uIFNtaXRo"), "{device}");

    let mut parameters = json!({"resourceType": "Parameters", "parameter": [
        {"name": "display", "valueString": "Systolic blood pressure"},
        {"name": "who", "valueHumanName": {"family": "Smith", "given": ["Ann"]}},
        {"name": "mrn", "valueIdentifier": {"system": "urn:mrn", "value": "MRN-12345"}},
        {"name": "meta", "valueMeta": {"source": "https://example.org/dr-jones"}}
    ]});
    view.apply(&mut parameters);
    let text = parameters.to_string();
    for hidden in ["Smith", "MRN-12345", "dr-jones"] {
        assert!(!text.contains(hidden), "{hidden}: {parameters}");
    }
    assert!(text.contains("Systolic blood pressure"), "{parameters}");

    let mut bundle = json!({"resourceType": "Bundle", "type": "history",
    "identifier": {"system": "urn:x", "value": "MRN-12345"},
    "signature": {"who": {"display": "Dr Jones"}, "data": "c2ln"},
    "entry": [{
        "resource": {"resourceType": "Patient", "id": "p1", "name": [{"family": "Smith"}]},
        "request": {"method": "POST", "url": "Patient?identifier=MRN-12345",
            "ifNoneExist": "name=Smith"},
        "response": {"status": "201"}
    }]});
    view.apply(&mut bundle);
    let text = bundle.to_string();
    for hidden in ["Smith", "MRN-12345", "Dr Jones", "c2ln"] {
        assert!(!text.contains(hidden), "{hidden}: {bundle}");
    }
    assert_eq!(bundle["entry"][0]["request"]["url"], "Patient");
}

#[test]
fn the_deidentified_view_refuses_searches_on_what_it_now_hides() {
    let harness = harness(r4_dir());
    let catalog = harness.catalog.read().unwrap();
    let view = Deidentifier::with_key(
        catalog.deidentify_policy(),
        catalog.path_model(),
        "k".into(),
    );
    let refused = |params: &[(&str, &str)]| {
        let params: BTreeMap<String, String> = params
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect();
        check_search(&view, &catalog, "Observation", &params).is_err()
    };
    assert!(refused(&[("_source", "https://example.org/dr-jones")]));
    let long = "subject.".repeat(6) + "gender";
    assert!(refused(&[(long.as_str(), "female")]));
    assert!(!refused(&[("code", "8480-6")]));
}

/// Which resources match says what the types behind a chain or a `_has` hold. So whatever runs the
/// search, the caller needs to search all of each of them, and the de-identified view hides there
/// what it hides elsewhere.
#[test]
fn no_search_reads_a_linked_type_that_the_caller_may_not_search() {
    let harness = harness(r4_dir());
    for resource in [
        json!({"resourceType": "Organization", "id": "org1", "name": "Secret"}),
        json!({"resourceType": "Location", "id": "ward", "name": "Ward",
            "managingOrganization": {"reference": "Organization/org1"}}),
        json!({"resourceType": "Patient", "id": "p1", "name": [{"family": "Ann"}]}),
        json!({"resourceType": "Encounter", "id": "e1", "status": "finished",
            "class": {"code": "AMB"}, "identifier": [{"value": "Secret"}],
            "subject": {"reference": "Patient/p1"},
            "serviceProvider": {"reference": "Organization/org1"}}),
        json!({"resourceType": "Observation", "id": "o1", "status": "final",
            "code": {"text": "pulse"}, "subject": {"reference": "Patient/p1"}}),
    ] {
        seed(&harness, resource);
    }
    // Everything that was answered is told at once, not only the first.
    let mut told = Vec::new();
    let mut hold = |what: String, result: Result<Value, RunError>, expected: &str| match result {
        Ok(value) => told.push(format!("{what} was answered: {value}")),
        Err(err) if err.to_string().contains(expected) => {}
        Err(err) => told.push(format!("{what} was refused for another reason: {err}")),
    };
    let run_as = |scopes: &str, path: &str, mut args: Value| {
        args["_readScopes"] = json!(scopes.split(' ').collect::<Vec<_>>());
        op(&harness, path, args)
    };

    // `identifier` is a modifier as well as a parameter, and what follows a `_has` can be a chain
    // or another `_has`.
    for (path, name, value, found, scopes, last) in [
        (
            "Observation/search",
            "subject:Patient._has:Encounter:subject:identifier",
            "Secret",
            "o1",
            "user/Observation.rs user/Patient.rs",
            "Encounter",
        ),
        (
            "Patient/search",
            "_has:Encounter:subject:service-provider:Organization.name:exact",
            "Secret",
            "p1",
            "user/Patient.rs user/Encounter.rs",
            "Organization",
        ),
        (
            "Organization/search",
            "_has:Encounter:service-provider:subject:Patient._has:Observation:subject:status",
            "final",
            "org1",
            "user/Organization.rs user/Encounter.rs user/Patient.rs",
            "Observation",
        ),
    ] {
        let args = json!({ name: value });
        let all = format!("{scopes} user/{last}.rs");
        match run_as(&all, path, args.clone()) {
            Ok(bundle) if ids(&bundle) == [found] => {}
            other => hold(format!("{name} with {all}"), other, "one match"),
        }
        let expected = format!("search of {last}");
        hold(name.into(), run_as(scopes, path, args), &expected);
    }

    // A chain with no types can lead to every type at each link, and each is followed once for a
    // link: to follow every way there would not end. A name that leads nowhere or is too long is
    // not followed.
    for (name, expected) in [
        ("a.b.c.d.e", "unsupported search parameter a on Patient"),
        ("a.b.c.d.e.f", "more than 4"),
    ] {
        let result = run_as("user/Patient.rs", "Patient/search", json!({ name: "x" }));
        hold(name.into(), result, expected);
    }
    let subscription = json!({"resourceType": "Subscription", "status": "requested", "reason": "x",
        "criteria": "Task?focus:Task.focus.focus.focus.status=requested",
        "channel": {"type": "websocket"}});
    let scopes = "user/Subscription.c user/Task.rs";
    let args = json!({ "resource": subscription });
    let result = run_as(scopes, "Subscription/create", args);
    hold("a Subscription".into(), result, "search of Account");

    // A conditional write, a conditional reference and an entry of a transaction search too, and
    // say whether they found something.
    let query = "organization:Organization.name=Secret";
    let url = format!("Location?{query}");
    let body = json!({"resourceType": "Location", "name": "New"});
    let mut inside = body.clone();
    inside["partOf"] = json!({ "reference": url });
    let entry = |entry: Value| {
        let bundle = json!({"resourceType": "Bundle", "type": "transaction", "entry": [entry]});
        ("Bundle/transaction", json!({ "resource": bundle }))
    };
    for (path, args) in [
        entry(json!({"resource": inside, "request": {"method": "POST", "url": "Location"}})),
        (
            "Location/conditional-create",
            json!({"resource": body, "ifNoneExist": query}),
        ),
        (
            "Location/conditional-update",
            json!({"resource": body, "query": query}),
        ),
        ("Location/conditional-delete", json!({ "query": query })),
        entry(json!({"request": {"method": "GET", "url": url}})),
        entry(json!({"resource": body, "request": {"method": "PUT", "url": url}})),
        entry(json!({"resource": body,
            "request": {"method": "POST", "url": "Location", "ifNoneExist": query}})),
        entry(json!({"request": {"method": "DELETE", "url": url}})),
    ] {
        // A scope with a query reaches only part of the type.
        for (scopes, expected) in [
            ("user/Location.cruds", "search of Organization"),
            (
                "user/Location.cruds user/Organization.rs?name=Other",
                "only some Organization",
            ),
        ] {
            let result = run_as(scopes, path, args.clone());
            hold(format!("{path} {args} with {scopes}"), result, expected);
        }
    }

    // The de-identified view follows a `_has` to its end.
    for (name, value) in [
        ("_has:Encounter:subject:subject.family", "Ann"),
        ("_has:Encounter:subject:subject:Patient.family", "Ann"),
        ("_has:Encounter:subject:_filter", "identifier eq \"Secret\""),
        (
            "_has:Encounter:subject:subject:Patient._has:Encounter:subject:identifier",
            "Secret",
        ),
    ] {
        let args = json!({ name: value, "_deidentify": "true" });
        hold(
            name.into(),
            op(&harness, "Patient/search", args),
            "de-identified view",
        );
    }
    assert!(told.is_empty(), "{}", told.join("\n"));

    // With the scope for both types, the same write finds its match, and the view still answers.
    let args = json!({"resource": body, "ifNoneExist": query});
    let both = "user/Location.cruds user/Organization.rs";
    let made = run_as(both, "Location/conditional-create", args).unwrap();
    assert_eq!(made["id"], "ward");
    let args = json!({"_has:Encounter:subject:status": "finished", "_deidentify": "true"});
    assert_eq!(ids(&op(&harness, "Patient/search", args).unwrap()), ["p1"]);
}

/// A form can hold queries, and filling it runs them for the caller. What such a query links to or
/// includes is held to the caller's scopes and patient, as in a search of their own. Beyond them it
/// finds nothing, as a query on a type out of reach does.
#[test]
fn a_query_in_a_form_finds_only_what_its_caller_may_search() {
    let harness = harness(r4_dir());
    seed(
        &harness,
        json!({"resourceType": "Organization", "id": "org1", "name": "Clinic"}),
    );
    for (patient, family) in [("p1", "Own"), ("p2", "Other")] {
        for resource in [
            json!({"resourceType": "Patient", "id": patient, "name": [{"family": family}]}),
            json!({"resourceType": "Encounter", "id": format!("e-{patient}"),
                "status": "finished", "class": {"code": "AMB"}, "identifier": [{"value": family}],
                "subject": {"reference": format!("Patient/{patient}")},
                "serviceProvider": {"reference": "Organization/org1"}}),
        ] {
            seed(&harness, resource);
        }
    }
    // The two ways a form names a query: a variable, and a batch that its map reads.
    let variable = |query: &str, shown: &str| {
        json!({"resourceType": "Questionnaire", "status": "active",
        "extension": [{"url": "http://hl7.org/fhir/StructureDefinition/variable",
            "valueExpression": {"name": "found", "language": "application/x-fhir-query",
                "expression": query}}],
        "item": [{"linkId": "a", "type": "string", "extension": [{
            "url": "http://hl7.org/fhir/uv/sdc/StructureDefinition/sdc-questionnaire-initialExpression",
            "valueExpression": {"language": "text/fhirpath",
                "expression": format!("%found.where(id = '{shown}').id")}}]}]})
    };
    let batch = |query: &str| {
        json!({"resourceType": "Questionnaire", "status": "active",
        "contained": [
            {"resourceType": "Bundle", "id": "queries", "type": "batch",
                "entry": [{"request": {"method": "GET", "url": query}}]},
            {"resourceType": "StructureMap", "id": "map", "status": "active", "group": [{
                "name": "main",
                "input": [{"name": "src", "mode": "source"},
                    {"name": "out", "type": "QuestionnaireResponse", "mode": "target"}],
                "rule": [{"name": "id",
                    "source": [{"context": "src", "element": "entry.resource.entry.resource.id",
                        "variable": "id"}],
                    "target": [{"context": "out", "element": "id", "transform": "copy",
                        "parameter": [{"valueId": "id"}]}]}]}]}],
        "extension": [
            {"url": "http://hl7.org/fhir/uv/sdc/StructureDefinition/sdc-questionnaire-sourceQueries",
                "valueReference": {"reference": "#queries"}},
            {"url": "http://hl7.org/fhir/uv/sdc/StructureDefinition/sdc-questionnaire-sourceStructureMap",
                "valueCanonical": "#map"}]})
    };
    let mut wrong = Vec::new();
    let mut check = |form: Value, caller: &Value, what: String, shown: Option<&str>| {
        let mut args = caller.clone();
        args["resource"] = form;
        let filled = op(&harness, "Questionnaire/$populate", args).unwrap();
        let found = filled
            .pointer("/item/0/answer/0/valueString")
            .or_else(|| filled.get("id"))
            .and_then(Value::as_str);
        if found != shown {
            wrong.push(format!("{what}: {found:?}, not {shown:?}"));
        }
    };

    let has = "Patient?_has:Encounter:subject:identifier=Own";
    let chain = "Encounter?subject:Patient.family=Own";
    for (query, scopes, shown) in [
        (has, "user/Patient.rs", None),
        (
            has,
            "user/Patient.rs user/Encounter.rs?status=finished",
            None,
        ),
        (has, "user/Patient.rs user/Encounter.rs", Some("p1")),
        (chain, "user/Encounter.rs", None),
        (chain, "user/Encounter.rs user/Patient.rs", Some("e-p1")),
    ] {
        let caller = json!({"_readScopes": scopes.split(' ').collect::<Vec<_>>()});
        let id = shown.unwrap_or(if query == has { "p1" } else { "e-p1" });
        check(
            variable(query, id),
            &caller,
            format!("variable {query} with {scopes}"),
            shown,
        );
        check(
            batch(query),
            &caller,
            format!("batch {query} with {scopes}"),
            shown,
        );
    }

    // An Organization is in no patient's compartment, and a form may read one. What links it to the
    // caller's own records is found, and what links it to another patient's is not.
    let caller = json!({"_readScopes": ["patient/*.rs"], "_patientCompartment": "Patient/p1"});
    let visits = "Organization?_has:Encounter:service-provider";
    let with_visits = "Organization?_id=org1&_revinclude=Encounter:service-provider";
    for (query, id, found) in [
        (format!("{visits}:identifier=Own"), "org1", true),
        (format!("{visits}:identifier=Other"), "org1", false),
        (
            format!("{visits}:subject:Patient.family=Other"),
            "org1",
            false,
        ),
        (with_visits.to_string(), "e-p1", true),
        (with_visits.to_string(), "e-p2", false),
    ] {
        let what = format!("{query} of p1, {id}");
        check(variable(&query, id), &caller, what, found.then_some(id));
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
