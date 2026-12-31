//! `pr` in a `_filter` finds the resources that have a value (`pr true`) or have none (`pr false`),
//! on SQLite and on Postgres, alone and inside `and`, `or` and `not`. `:missing` asks the opposite
//! question with the same two words, so each is held to its own answer here. So is the order in
//! which `and` and `or` are read.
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

/// Two people with a phone and two without: `email` has a `telecom` that is not a phone, so
/// `phone` has no value there though the element does. One is active, one is not, and the other two
/// do not say.
fn people() -> Vec<Value> {
    let person = |id: &str, gender: &str, telecom: Value| {
        let mut person = json!({
            "resourceType": "RelatedPerson", "id": id, "gender": gender,
            "patient": {"reference": "Patient/p1"}
        });
        if !telecom.is_null() {
            person["telecom"] = telecom;
        }
        person
    };
    let mut born = person(
        "phone-f",
        "female",
        json!([{"system": "phone", "value": "+2348030000001"}]),
    );
    born["birthDate"] = json!("1990-04-02");
    born["active"] = json!(true);
    let mut inactive = person(
        "phone-m",
        "male",
        json!([{"system": "phone", "value": "+2348030000002"}]),
    );
    inactive["active"] = json!(false);
    vec![
        json!({"resourceType": "Patient", "id": "p1"}),
        born,
        inactive,
        person(
            "email-f",
            "female",
            json!([{"system": "email", "value": "a@example.org"}]),
        ),
        person("none-m", "male", Value::Null),
    ]
}

/// A parameter, its value, and the ids the search must find, in order of id.
const CASES: &[(&str, &str, &[&str])] = &[
    ("_filter", "phone pr true", &["phone-f", "phone-m"]),
    ("_filter", "phone pr false", &["email-f", "none-m"]),
    // A value in a filter is not case sensitive (R4).
    ("_filter", "phone pr TRUE", &["phone-f", "phone-m"]),
    // A date, which is read another way than a token.
    ("_filter", "birthdate pr true", &["phone-f"]),
    (
        "_filter",
        "gender eq female and phone pr true",
        &["phone-f"],
    ),
    (
        "_filter",
        "gender eq female and phone pr false",
        &["email-f"],
    ),
    (
        "_filter",
        "gender eq female or phone pr true",
        &["email-f", "phone-f", "phone-m"],
    ),
    (
        "_filter",
        "gender eq female or phone pr false",
        &["email-f", "none-m", "phone-f"],
    ),
    ("_filter", "not(phone pr true)", &["email-f", "none-m"]),
    ("_filter", "not (phone pr false)", &["phone-f", "phone-m"]),
    (
        "_filter",
        "not(gender eq female and phone pr true)",
        &["email-f", "none-m", "phone-m"],
    ),
    (
        "_filter",
        "gender eq male and not(phone pr true)",
        &["none-m"],
    ),
    // `and` and `or` are read left to right, neither before the other (R4): this is
    // `(true or false) and no value`, which nobody is.
    (
        "_filter",
        "active eq true or active eq false and active pr false",
        &[],
    ),
    (
        "_filter",
        "active eq true or (active eq false and active pr false)",
        &["phone-f"],
    ),
    // Left to right, not right to left, which would find `phone-f` alone.
    (
        "_filter",
        "active eq true and phone pr true or gender eq male",
        &["none-m", "phone-f", "phone-m"],
    ),
    ("phone:missing", "true", &["email-f", "none-m"]),
    ("phone:missing", "false", &["phone-f", "phone-m"]),
];

fn check<P>(store: P)
where
    P: refhir_persistence::Persistence + ConformanceStore + Clone + 'static,
{
    let db = Database::open(Arc::new(store.clone())).unwrap();
    let catalog = RwLock::new(Catalog::empty());
    install_package_dir(&store, &db, &catalog, r4_dir()).unwrap();
    let catalog = catalog.read().unwrap();
    for person in people() {
        import_resource(&db, &catalog, &person).expect("import");
    }
    let mut failures = Vec::new();
    for (name, value, expected) in CASES {
        let mut args = json!({"_sort": "_id"});
        args[*name] = json!(value);
        let found = match run(&db, &catalog, "RelatedPerson/search", &args) {
            Ok(found) => found.value,
            Err(error) => {
                failures.push(format!("{name}={value}: {error:?}"));
                continue;
            }
        };
        let ids: Vec<&str> = found["entry"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|entry| entry["resource"]["id"].as_str().unwrap())
            .collect();
        if ids != *expected {
            failures.push(format!(
                "{name}={value}: expected {expected:?}, found {ids:?}"
            ));
        }
    }
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
}

#[test]
fn present_and_missing_on_sqlite() {
    check(SqlitePersistence::open_in_memory().unwrap());
}

#[test]
fn present_and_missing_on_postgres() {
    let admin_url = match std::env::var("REFHIR_TEST_POSTGRES_URL") {
        Ok(url) => url,
        Err(_) if std::env::var("REFHIR_REQUIRE_POSTGRES").is_ok() => {
            panic!("REFHIR_REQUIRE_POSTGRES is set but REFHIR_TEST_POSTGRES_URL is not")
        }
        Err(_) => {
            eprintln!("REFHIR_TEST_POSTGRES_URL unset, skipping the Postgres _filter test");
            return;
        }
    };
    let database = format!("refhir_filter_present_{}", std::process::id());
    let mut admin = Client::connect(&admin_url, NoTls).expect("admin connection");
    admin
        .batch_execute(&format!("DROP DATABASE IF EXISTS {database}"))
        .unwrap();
    admin
        .batch_execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    check(PostgresPersistence::connect(&with_database(&admin_url, &database)).unwrap());
}
