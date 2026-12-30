//! A token search that names a system and no code (`identifier=[system]|`) finds every element of
//! that system, whatever its code, and one that names a code and no system (`identifier=|[code]`)
//! finds the elements with that code that have no system, on SQLite and on Postgres. A search for a
//! phone number finds it however it is written.
//!
//! FHIR R4, search, token: "`[parameter]=[system]|`: any element where the value of `[system]`
//! matches the system property of the Identifier or Coding", "`[parameter]=|[code]`: any element
//! where the value of `[code]` matches a Coding.code or Identifier.value, and the Coding/Identifier
//! has no system property", and a token search on a ContactPoint "may use special handling, such as
//! ignoring punctuation". Each expected answer is worked out by hand from the data below.
//!
//! The Postgres test runs against the server named by `REFHIR_TEST_POSTGRES_URL`. It is skipped
//! when that is not set, and fails when `REFHIR_REQUIRE_POSTGRES` is.

use std::sync::{Arc, RwLock};

use postgres::{Client, NoTls};
use refhir_database::Database;
use refhir_fhir::{import_resource, install_package_dir, r4_dir, run, Catalog, ConformanceStore};
use refhir_postgres::test_support::with_database;
use refhir_postgres::PostgresPersistence;
use refhir_sqlite::SqlitePersistence;
use serde_json::{json, Value};

const ACT: &str = "http://terminology.hl7.org/CodeSystem/v3-ActCode";

fn task(id: &str, owner: Value) -> Value {
    json!({"resourceType": "Task", "id": id, "status": "requested", "intent": "order",
        "owner": owner})
}

fn practitioner(id: &str, identifier: Value) -> Value {
    json!({"resourceType": "Practitioner", "id": id, "identifier": identifier})
}

fn relative(id: &str, telecom: Value) -> Value {
    json!({"resourceType": "RelatedPerson", "id": id, "patient": {"reference": "Patient/p-phone"},
        "telecom": telecom})
}

fn observation(id: &str, codes: Value, value: f64) -> Value {
    json!({"resourceType": "Observation", "id": id, "status": "final", "code": {"coding": codes},
        "valueQuantity": {"value": value}})
}

fn fixture() -> Vec<Value> {
    vec![
        // Identifier. `urn:a` begins the name of `urn:a:b`, and is another system.
        practitioner("a", json!([{"system": "urn:a", "value": "1"}])),
        practitioner(
            "a-twice",
            json!([{"system": "urn:a", "value": "2"}, {"system": "urn:a", "value": "3"}]),
        ),
        practitioner("ab", json!([{"system": "urn:a:b", "value": "1"}])),
        practitioner(
            "both",
            json!([{"system": "urn:a", "value": "4"}, {"system": "urn:c", "value": "1"}]),
        ),
        // No system, one with a system and no value, and no identifier at all.
        practitioner("plain", json!([{"value": "1"}])),
        practitioner("no-value", json!([{"system": "urn:a"}])),
        json!({"resourceType": "Practitioner", "id": "none"}),
        // The value with no system in one identifier, and in a system in another.
        practitioner(
            "mixed",
            json!([{"system": "urn:x", "value": "abc"}, {"value": "abc"}]),
        ),
        practitioner("in-system", json!([{"system": "urn:x", "value": "abc"}])),
        // One identifier has no system, and the value is in the other.
        practitioner(
            "apart",
            json!([{"system": "urn:x", "value": "abc"}, {"value": "xyz"}]),
        ),
        // ContactPoint, CodeableConcept, and a chain and `_has` to the practitioners.
        json!({"resourceType": "Patient", "id": "p-phone",
            "telecom": [{"system": "phone", "value": "+2348000000000"}],
            "maritalStatus": {"coding": [{"system": "urn:marital", "code": "M"}]},
            "generalPractitioner": [{"reference": "Practitioner/a"}]}),
        json!({"resourceType": "Patient", "id": "p-email",
            "telecom": [{"system": "email", "value": "a@example.org"}],
            "generalPractitioner": [{"reference": "Practitioner/ab"}]}),
        json!({"resourceType": "Patient", "id": "p-plain", "gender": "female",
            "identifier": [{"value": "P9"}],
            "generalPractitioner": [{"reference": "Practitioner/plain"}]}),
        // One phone number written four ways, another number, and what is not a phone number.
        relative(
            "r-spaces",
            json!([{"system": "phone", "value": "0803 123 4567"}]),
        ),
        relative(
            "r-marks",
            json!([{"system": "email", "value": "a@example.org"},
                {"system": "phone", "value": "(0803) 123-4567"}]),
        ),
        relative(
            "r-plain",
            json!([{"system": "sms", "value": "08031234567"}]),
        ),
        relative(
            "r-code",
            json!([{"system": "phone", "value": "+234 803 123 4567"}]),
        ),
        relative(
            "r-other",
            json!([{"system": "phone", "value": "0803 123 4568"}]),
        ),
        relative(
            "r-words",
            json!([{"system": "phone", "value": "0803 123 4567 after 5"}]),
        ),
        relative(
            "r-url",
            json!([{"system": "url", "value": "0803-123-4567"}]),
        ),
        json!({"resourceType": "Communication", "id": "c-spaces", "status": "completed",
            "sender": {"reference": "RelatedPerson/r-spaces"}}),
        // Coding.
        json!({"resourceType": "Encounter", "id": "e-act", "status": "planned",
            "class": {"system": ACT, "code": "AMB"}}),
        json!({"resourceType": "Encounter", "id": "e-own", "status": "planned",
            "class": {"system": "urn:class", "code": "AMB"}}),
        json!({"resourceType": "Encounter", "id": "e-plain", "status": "planned",
            "class": {"code": "AMB"}}),
        // CodeableConcept: any coding counts, and one that has no code does too.
        observation(
            "o-two",
            json!([{"system": "http://loinc.org", "code": "8867-4"},
                {"system": "urn:local", "code": "HR"}]),
            6.0,
        ),
        observation(
            "o-local",
            json!([{"system": "urn:local", "code": "BP"}]),
            6.0,
        ),
        observation(
            "o-display",
            json!([{"system": "http://loinc.org", "display": "Heart rate"}]),
            4.0,
        ),
        observation(
            "o-plain",
            json!([{"system": "http://loinc.org", "code": "8480-6"}, {"code": "HR"}]),
            6.0,
        ),
        // A choice element, which is read by evaluating its expression.
        json!({"resourceType": "Observation", "id": "o-value", "status": "final",
            "code": {"text": "x"},
            "valueCodeableConcept": {"coding": [{"system": "urn:answer", "code": "yes"}]},
            "subject": {"reference": "Patient/p-phone",
                "identifier": {"system": "urn:mrn", "value": "77"}}}),
        json!({"resourceType": "Observation", "id": "o-value-plain", "status": "final",
            "code": {"text": "x"},
            "valueCodeableConcept": {"coding": [{"code": "yes"}]},
            "subject": {"reference": "Patient/p-email", "identifier": {"value": "77"}}}),
        // The identifier of a reference.
        task(
            "staff-1",
            json!({"identifier": {"system": "urn:staff", "value": "u1"}}),
        ),
        task(
            "staff-2",
            json!({"identifier": {"system": "urn:staff", "value": "u2"}}),
        ),
        task(
            "agent",
            json!({"identifier": {"system": "urn:agent", "value": "u1"}}),
        ),
        task(
            "system-only",
            json!({"identifier": {"system": "urn:staff"}}),
        ),
        task("value-only", json!({"identifier": {"value": "u1"}})),
        task("by-reference", json!({"reference": "Practitioner/a"})),
        // An identifier that is written as a reference is not one.
        task("trap", json!({"identifier": {"value": "Practitioner/a"}})),
        json!({"resourceType": "Task", "id": "open", "status": "requested", "intent": "order"}),
    ]
}

/// A type, a search of it, and the ids it must find.
type Case = (
    &'static str,
    &'static [(&'static str, &'static str)],
    &'static [&'static str],
);

const CASES: &[Case] = &[
    (
        "Practitioner",
        &[("identifier", "urn:a|")],
        &["a", "a-twice", "both", "no-value"],
    ),
    ("Practitioner", &[("identifier", "urn:a:b|")], &["ab"]),
    ("Practitioner", &[("identifier", "urn:none|")], &[]),
    ("Practitioner", &[("identifier", "urn:a")], &[]),
    ("Practitioner", &[("identifier", "|")], &[]),
    // The other forms are what they were.
    ("Practitioner", &[("identifier", "urn:a|1")], &["a"]),
    (
        "Practitioner",
        &[("identifier", "1")],
        &["a", "ab", "both", "plain"],
    ),
    // With others in a comma list, and twice for AND.
    (
        "Practitioner",
        &[("identifier", "urn:a:b|1,urn:c|")],
        &["ab", "both"],
    ),
    (
        "Practitioner",
        &[("identifier", "urn:a|,urn:c|")],
        &["a", "a-twice", "both", "no-value"],
    ),
    (
        "Practitioner",
        &[("identifier", "urn:a|\u{1f}urn:c|")],
        &["both"],
    ),
    (
        "Practitioner",
        &[("identifier:not", "urn:a|")],
        &["ab", "apart", "in-system", "mixed", "none", "plain"],
    ),
    (
        "Practitioner",
        &[("identifier:not", "urn:a|,urn:a:b|1")],
        &["apart", "in-system", "mixed", "none", "plain"],
    ),
    ("Practitioner", &[("identifier:missing", "true")], &["none"]),
    (
        "Practitioner",
        &[("identifier:missing", "false")],
        &[
            "a",
            "a-twice",
            "ab",
            "apart",
            "both",
            "in-system",
            "mixed",
            "no-value",
            "plain",
        ],
    ),
    (
        "Practitioner",
        &[("_filter", "identifier eq urn:a:b|")],
        &["ab"],
    ),
    // A code with no system: not the same code in one, nor another code beside an element with none.
    ("Practitioner", &[("identifier", "|abc")], &["mixed"]),
    ("Practitioner", &[("identifier", "|1")], &["plain"]),
    ("Practitioner", &[("identifier", "|ab")], &[]),
    (
        "Practitioner",
        &[("identifier", "abc")],
        &["apart", "in-system", "mixed"],
    ),
    (
        "Practitioner",
        &[("identifier", "urn:x|abc")],
        &["apart", "in-system", "mixed"],
    ),
    (
        "Practitioner",
        &[("identifier", "|abc,urn:a|1,urn:c|")],
        &["a", "both", "mixed"],
    ),
    // Both alternatives read the same rows.
    (
        "Practitioner",
        &[("identifier", "|1,1")],
        &["a", "ab", "both", "plain"],
    ),
    (
        "Practitioner",
        &[("identifier", "|abc\u{1f}urn:x|")],
        &["mixed"],
    ),
    (
        "Practitioner",
        &[("identifier:not", "|abc")],
        &[
            "a",
            "a-twice",
            "ab",
            "apart",
            "both",
            "in-system",
            "no-value",
            "none",
            "plain",
        ],
    ),
    (
        "Practitioner",
        &[("identifier:not", "|abc,|1,urn:a|")],
        &["ab", "apart", "in-system", "none"],
    ),
    (
        "Practitioner",
        &[("_filter", "identifier eq |abc")],
        &["mixed"],
    ),
    (
        "Practitioner",
        &[("_filter", "identifier ne |abc and identifier eq abc")],
        &["apart", "in-system"],
    ),
    ("Patient", &[("telecom", "phone|")], &["p-phone"]),
    (
        "Patient",
        &[("telecom", "phone|,email|a@example.org")],
        &["p-email", "p-phone"],
    ),
    // R4 refuses a ContactPoint that has a value and no system (`cpt-2`): `extract.rs` tests one.
    ("Patient", &[("telecom", "|a@example.org")], &[]),
    // A `code` has the system of its value set, though the resource does not write it.
    ("Patient", &[("gender", "|female")], &[]),
    // A phone number is its digits, and any other token is what is written.
    (
        "RelatedPerson",
        &[("phone", "08031234567")],
        &["r-marks", "r-spaces"],
    ),
    (
        "RelatedPerson",
        &[("telecom", "0803-123 4567")],
        &["r-marks", "r-plain", "r-spaces"],
    ),
    (
        "RelatedPerson",
        &[("telecom", "phone|08031234567")],
        &["r-marks", "r-spaces"],
    ),
    // A `+` that a query string turned into a space.
    ("RelatedPerson", &[("phone", " 2348031234567")], &["r-code"]),
    (
        "RelatedPerson",
        &[("phone", "+2348031234567,08031234568")],
        &["r-code", "r-other"],
    ),
    (
        "RelatedPerson",
        &[("phone:not", "08031234567")],
        &["r-code", "r-other", "r-plain", "r-url", "r-words"],
    ),
    (
        "RelatedPerson",
        &[("_filter", "phone ne 08031234567")],
        &["r-code", "r-other", "r-plain", "r-url", "r-words"],
    ),
    ("RelatedPerson", &[("phone", "0803123456")], &[]),
    (
        "RelatedPerson",
        &[("phone", "0803 123 4567 after 5")],
        &["r-words"],
    ),
    ("RelatedPerson", &[("telecom", "url|08031234567")], &[]),
    (
        "RelatedPerson",
        &[("telecom", "url|0803-123-4567")],
        &["r-url"],
    ),
    (
        "Communication",
        &[("sender:RelatedPerson.phone", "08031234567")],
        &["c-spaces"],
    ),
    (
        "Encounter",
        &[("class", "http://terminology.hl7.org/CodeSystem/v3-ActCode|")],
        &["e-act"],
    ),
    (
        "Encounter",
        &[("class:not", "urn:class|")],
        &["e-act", "e-plain"],
    ),
    ("Encounter", &[("class", "|AMB")], &["e-plain"]),
    ("Encounter", &[("class:not", "|AMB")], &["e-act", "e-own"]),
    (
        "Observation",
        &[("code", "http://loinc.org|")],
        &["o-display", "o-plain", "o-two"],
    ),
    ("Observation", &[("code", "|HR")], &["o-plain"]),
    ("Observation", &[("code", "|8480-6")], &[]),
    (
        "Observation",
        &[("code", "urn:local|")],
        &["o-local", "o-two"],
    ),
    (
        "Observation",
        &[("value-concept", "urn:answer|")],
        &["o-value"],
    ),
    (
        "Observation",
        &[("value-concept", "|yes")],
        &["o-value-plain"],
    ),
    // Not indexed by the system alone, and still right.
    (
        "Observation",
        &[("code-value-quantity", "http://loinc.org|$gt5")],
        &["o-plain", "o-two"],
    ),
    (
        "Observation",
        &[("code-value-quantity", "|HR$gt5")],
        &["o-plain"],
    ),
    ("Observation", &[("code-value-quantity", "|HR$gt7")], &[]),
    // Chained, and reversed.
    (
        "Patient",
        &[("general-practitioner:Practitioner.identifier", "urn:a|")],
        &["p-phone"],
    ),
    (
        "Practitioner",
        &[("_has:Patient:general-practitioner:telecom", "email|")],
        &["ab"],
    ),
    (
        "Patient",
        &[("_has:Observation:subject:value-concept", "urn:answer|")],
        &["p-phone"],
    ),
    (
        "Patient",
        &[("general-practitioner:Practitioner.identifier", "|1")],
        &["p-plain"],
    ),
    (
        "Practitioner",
        &[("_has:Patient:general-practitioner:identifier", "|P9")],
        &["plain"],
    ),
    (
        "Patient",
        &[("_has:Observation:subject:value-concept", "|yes")],
        &["p-email"],
    ),
    // The identifier of a reference.
    (
        "Task",
        &[("owner:identifier", "urn:staff|")],
        &["staff-1", "staff-2", "system-only"],
    ),
    (
        "Task",
        &[("owner:identifier", "urn:staff|u1")],
        &["staff-1"],
    ),
    (
        "Task",
        &[("owner:identifier", "u1")],
        &["agent", "staff-1", "value-only"],
    ),
    ("Task", &[("owner:identifier", "|u1")], &["value-only"]),
    ("Task", &[("owner:identifier", "|u2")], &[]),
    ("Task", &[("owner:identifier", "|")], &[]),
    (
        "Task",
        &[("owner:identifier", "|u1,urn:staff|u2")],
        &["staff-2", "value-only"],
    ),
    (
        "Task",
        &[("owner:identifier", "|Practitioner/a")],
        &["trap"],
    ),
    (
        "Task",
        &[("owner:identifier", "urn:staff|u2,urn:agent|")],
        &["agent", "staff-2"],
    ),
    (
        "Task",
        &[("owner:identifier", "urn:staff|"), ("status", "requested")],
        &["staff-1", "staff-2", "system-only"],
    ),
    ("Task", &[("owner", "Practitioner/a")], &["by-reference"]),
    ("Task", &[("owner:missing", "true")], &["open"]),
    (
        "Observation",
        &[("subject:identifier", "urn:mrn|")],
        &["o-value"],
    ),
    // Read through `subject`, since `patient` asks what the reference leads to.
    (
        "Observation",
        &[("patient:identifier", "urn:mrn|")],
        &["o-value"],
    ),
    (
        "Observation",
        &[("patient:identifier", "|77")],
        &["o-value-plain"],
    ),
    (
        "Observation",
        &[("subject:identifier", "77")],
        &["o-value", "o-value-plain"],
    ),
];

/// Runs every case with the operations of a server on `store`, the R4 package installed.
fn check<P>(store: P)
where
    P: refhir_persistence::Persistence + ConformanceStore + Clone + 'static,
{
    let db = Database::open(Arc::new(store.clone())).unwrap();
    let catalog = RwLock::new(Catalog::empty());
    install_package_dir(&store, &db, &catalog, r4_dir()).unwrap();
    let catalog = catalog.read().unwrap();
    for resource in fixture() {
        import_resource(&db, &catalog, &resource)
            .unwrap_or_else(|error| panic!("{resource}: {error:?}"));
    }
    let mut failures = Vec::new();
    for (type_name, params, expected) in CASES {
        let args: serde_json::Map<String, Value> = params
            .iter()
            .map(|(name, value)| (name.to_string(), json!(value)))
            .collect();
        let bundle = run(
            &db,
            &catalog,
            &format!("{type_name}/search"),
            &Value::Object(args),
        )
        .unwrap_or_else(|error| panic!("{type_name} {params:?}: {error:?}"))
        .value;
        let mut found: Vec<&str> = bundle["entry"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|entry| entry["resource"]["id"].as_str().unwrap())
            .collect();
        found.sort_unstable();
        if found != *expected || bundle["total"] != json!(expected.len()) {
            failures.push(format!(
                "{type_name} {params:?}: expected {expected:?}, found {found:?} (total {})",
                bundle["total"]
            ));
        }
    }
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
}

#[test]
fn a_system_alone_and_a_code_with_none_find_their_elements_on_sqlite() {
    check(SqlitePersistence::open_in_memory().unwrap());
}

#[test]
fn a_system_alone_and_a_code_with_none_find_their_elements_on_postgres() {
    let admin_url = match std::env::var("REFHIR_TEST_POSTGRES_URL") {
        Ok(url) => url,
        Err(_) if std::env::var("REFHIR_REQUIRE_POSTGRES").is_ok() => {
            panic!("REFHIR_REQUIRE_POSTGRES is set but REFHIR_TEST_POSTGRES_URL is not")
        }
        Err(_) => {
            eprintln!("REFHIR_TEST_POSTGRES_URL unset, skipping the Postgres token test");
            return;
        }
    };
    let database = format!("refhir_token_systems_{}", std::process::id());
    let mut admin = Client::connect(&admin_url, NoTls).expect("admin connection");
    admin
        .batch_execute(&format!("DROP DATABASE IF EXISTS {database}"))
        .unwrap();
    admin
        .batch_execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    check(PostgresPersistence::connect(&with_database(&admin_url, &database)).unwrap());
}
