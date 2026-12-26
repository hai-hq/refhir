//! A search with several parameters reads the index that holds the least on Postgres too, and answers
//! as it does on SQLite: the same matches in the same order, the same total, the same reads.
//!
//! How much an index holds is counted by the store, so the choice is made by other code on each. The
//! unit tests of the crate hold SQLite to what the search answered before it chose. This one uses
//! a database of its own on the server named by `REFHIR_TEST_POSTGRES_URL`. It is skipped when that
//! is not set, and fails when `REFHIR_REQUIRE_POSTGRES` is.

use std::sync::{Arc, RwLock};

use postgres::{Client, NoTls};
use refhir_database::{Database, ReadSet};
use refhir_fhir::{import_resource, install_package_dir, r4_dir, run, Catalog};
use refhir_persistence::{ConformanceStore, Persistence};
use refhir_postgres::test_support::with_database;
use refhir_postgres::PostgresPersistence;
use refhir_sqlite::SqlitePersistence;
use serde_json::{json, Value};

struct Server {
    db: Database,
    catalog: RwLock<Catalog>,
}

impl Server {
    fn new(store: impl Persistence + ConformanceStore + Clone + 'static) -> Self {
        let db = Database::open(Arc::new(store.clone())).unwrap();
        let catalog = RwLock::new(Catalog::empty());
        install_package_dir(&store, &db, &catalog, r4_dir()).unwrap();
        Self { db, catalog }
    }

    fn import(&self, resource: &Value) {
        import_resource(&self.db, &self.catalog.read().unwrap(), resource).expect("import");
    }

    fn run(&self, path: &str, args: &Value) -> refhir_fhir::RunResult {
        run(&self.db, &self.catalog.read().unwrap(), path, args).expect(path)
    }

    /// The ids in the order they are returned, the total, and what the search read.
    fn search(&self, type_name: &str, args: &Value) -> (Vec<String>, Value, ReadSet) {
        let result = self.run(&format!("{type_name}/search"), args);
        let ids = result.value["entry"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|entry| entry["resource"]["id"].as_str().unwrap().to_string())
            .collect();
        (ids, result.value["total"].clone(), result.reads)
    }
}

fn patient(n: usize) -> Value {
    json!({
        "resourceType": "Patient", "id": format!("p{:03}", (n * 97) % 240),
        "active": n % 8 != 0,
        "gender": if n % 2 == 0 { "male" } else { "female" },
        "name": [{"family": if n % 10 == 0 { "Smart" } else { "Smith" }}],
        "address": [{"city": format!("Lagos {}", n % 7)}],
        "generalPractitioner": [{"reference": format!("Practitioner/g{}", n % 30)}]
    })
}

#[test]
fn postgres_reads_the_narrowest_index_and_answers_as_sqlite_does() {
    let admin_url = match std::env::var("REFHIR_TEST_POSTGRES_URL") {
        Ok(url) => url,
        Err(_) if std::env::var("REFHIR_REQUIRE_POSTGRES").is_ok() => {
            panic!("REFHIR_REQUIRE_POSTGRES is set but REFHIR_TEST_POSTGRES_URL is not")
        }
        Err(_) => {
            eprintln!("REFHIR_TEST_POSTGRES_URL unset, skipping the Postgres index choice test");
            return;
        }
    };
    let database = format!("refhir_driving_index_{}", std::process::id());
    let mut admin = Client::connect(&admin_url, NoTls).expect("admin connection");
    admin
        .batch_execute(&format!("DROP DATABASE IF EXISTS {database}"))
        .unwrap();
    admin
        .batch_execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    let store = PostgresPersistence::connect(&with_database(&admin_url, &database)).unwrap();
    let postgres = Server::new(store);
    let sqlite = Server::new(SqlitePersistence::open_in_memory().unwrap());
    let both = [&postgres, &sqlite];

    for server in both {
        for n in 0..30 {
            server.import(&json!({"resourceType": "Practitioner", "id": format!("g{n}")}));
        }
        for n in 0..240 {
            server.import(&patient(n));
        }
        for n in 0..100 {
            server.import(&json!({
                "resourceType": "Observation", "id": format!("o{n:03}"), "status": "final",
                "code": {"coding": [{"system": "http://loinc.org", "code": "8867-4"}]},
                "subject": {"reference": if n % 25 == 0 { "Patient/p001" } else { "Patient/p002" }},
                "valueQuantity": {"value": f64::from(n % 50) / 5.0, "unit": "{score}",
                    "system": "http://unitsofmeasure.org", "code": "{score}"}
            }));
        }
    }

    // The order comes from another index than the one read: one token, several tokens, a string.
    let queries = [
        (
            "Patient",
            json!({"active": "true", "general-practitioner": "Practitioner/g3"}),
            "Patient/general-practitioner",
        ),
        (
            "Patient",
            json!({"gender": "male,female",
                   "general-practitioner": "Practitioner/g3,Practitioner/g4"}),
            "Patient/general-practitioner",
        ),
        (
            "Patient",
            json!({"address-city": "lagos", "family": "smart"}),
            "Patient/family",
        ),
        (
            "Observation",
            json!({"code": "http://loinc.org|8867-4", "patient": "Patient/p001"}),
            "Observation/subject",
        ),
        // The values of one code above a bound: a range of the composite index, in value order.
        (
            "Observation",
            json!({"code-value-quantity": "http://loinc.org|8867-4$gt8.5"}),
            "Observation/code-value-quantity",
        ),
    ];
    for (type_name, query, index) in &queries {
        for page in [
            json!({}),
            json!({"_count": "3"}),
            json!({"_count": "3", "_offset": "2"}),
        ] {
            let mut args = query.clone();
            for (name, value) in page.as_object().unwrap() {
                args[name] = value.clone();
            }
            let [here, there] = both.map(|server| server.search(type_name, &args));
            assert_eq!(here, there, "{type_name} {args}");
            assert!(!here.0.is_empty(), "{type_name} {args}");
            assert!(
                format!("{:?}", here.2).contains(index),
                "{type_name} {args} reads {:?}",
                here.2
            );
        }
    }

    // A live query of a worklist hears of a patient who leaves it and of no other.
    let worklist = &queries[0].1;
    for server in both {
        let result = server.run("Patient/search", worklist);
        let (sender, mut woken) = tokio::sync::mpsc::unbounded_channel();
        server
            .db
            .subscribe(result.reads, result.ts, 1, sender)
            .unwrap();
        let change = |n: usize, active: bool| {
            let mut resource = patient(n);
            resource["active"] = json!(active);
            let args = json!({"id": resource["id"], "resource": resource});
            server.run("Patient/update", &args);
        };
        change(4, false);
        assert!(woken.try_recv().is_err(), "a patient of another list");
        change(3, false);
        assert!(woken.try_recv().is_ok(), "a patient of this one");
    }

    drop(postgres);
    admin
        .batch_execute(&format!("DROP DATABASE {database} WITH (FORCE)"))
        .unwrap();
}
