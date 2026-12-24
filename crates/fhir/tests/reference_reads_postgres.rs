//! A compartment search, a `_has`, and a chain read the resources they name on Postgres too, and
//! answer as they do on SQLite: the same matches in the same order, and the same total.
//!
//! The rows that name a patient are read and counted by the store, so each backend does it with
//! its own code. The unit tests of the crate hold SQLite to the search that reads the whole type.
//! This one uses a database of its own on the server named by `REFHIR_TEST_POSTGRES_URL`. It is
//! skipped when that is not set, and fails when `REFHIR_REQUIRE_POSTGRES` is.

use std::sync::{Arc, RwLock};

use postgres::{Client, NoTls};
use refhir_database::{Database, ReadSet};
use refhir_fhir::{import_resource, install_package_dir, r4_dir, run, Catalog};
use refhir_persistence::{ConformanceStore, Persistence};
use refhir_postgres::test_support::with_database;
use refhir_postgres::PostgresPersistence;
use refhir_sqlite::SqlitePersistence;
use refhir_types::exact_key;
use serde_json::{json, Value};

const COMMON: &str = "http://snomed.info/sct|444814009";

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

    /// Whether `reads` holds the document `id` of `type_name`, read by its id.
    fn read_by_id(&self, reads: &ReadSet, type_name: &str, id: &str) -> bool {
        let catalog = self.catalog.read().unwrap();
        reads.overlaps(&catalog.get(type_name).unwrap().by_id(), &exact_key(id))
    }
}

fn condition(id: &str, patient: &str, code: &str) -> Value {
    let (system, code) = code.split_once('|').unwrap();
    json!({"resourceType": "Condition", "id": id,
        "code": {"coding": [{"system": system, "code": code}]},
        "subject": {"reference": format!("Patient/{patient}")}})
}

#[test]
fn postgres_reads_the_resources_a_search_names_and_answers_as_sqlite_does() {
    let admin_url = match std::env::var("REFHIR_TEST_POSTGRES_URL") {
        Ok(url) => url,
        Err(_) if std::env::var("REFHIR_REQUIRE_POSTGRES").is_ok() => {
            panic!("REFHIR_REQUIRE_POSTGRES is set but REFHIR_TEST_POSTGRES_URL is not")
        }
        Err(_) => {
            eprintln!("REFHIR_TEST_POSTGRES_URL unset, skipping the Postgres reference read test");
            return;
        }
    };
    let database = format!("refhir_reference_reads_{}", std::process::id());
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
        for n in 0..120 {
            let id = format!("p{n:03}");
            server.import(&json!({"resourceType": "Patient", "id": id,
                "name": [{"family": format!("Family {id}")}]}));
            server.import(&condition(&format!("{id}-a"), &id, COMMON));
            server.import(&condition(&format!("{id}-b"), &id, COMMON));
            let own = format!("http://example.org/code|c{n:03}");
            server.import(&condition(&format!("{id}-c"), &id, &own));
        }
    }

    // Each reads the resources of p007, and not those of p008.
    let queries = [
        (
            "Condition",
            json!({"_compartment": "Patient/p007"}),
            "p008-a",
        ),
        (
            "Condition",
            json!({"_compartment": "Patient/p007", "code": COMMON}),
            "p008-a",
        ),
        (
            "Patient",
            json!({"_has:Condition:patient:code": "http://example.org/code|c007"}),
            "p008",
        ),
        (
            "Condition",
            json!({"subject:Patient.family": "Family p007", "code": COMMON}),
            "p008-a",
        ),
    ];
    for (type_name, query, other) in &queries {
        for page in [
            json!({}),
            json!({"_count": "1"}),
            json!({"_count": "1", "_offset": "1"}),
        ] {
            let mut args = query.clone();
            for (name, value) in page.as_object().unwrap() {
                args[name] = value.clone();
            }
            let [here, there] = both.map(|server| server.search(type_name, &args));
            assert_eq!(
                (&here.0, &here.1),
                (&there.0, &there.1),
                "{type_name} {args}"
            );
            assert!(here.1.as_u64().unwrap() > 0, "{type_name} {args}");
            for (server, (_, _, reads)) in both.iter().zip([&here, &there]) {
                assert!(
                    !server.read_by_id(reads, type_name, other),
                    "{type_name} {args} read {other}"
                );
            }
        }
    }

    // A live query of a compartment hears of its own patient and of no other.
    for server in both {
        let result = server.run("Condition/search", &json!({"_compartment": "Patient/p007"}));
        let (sender, mut woken) = tokio::sync::mpsc::unbounded_channel();
        server
            .db
            .subscribe(result.reads, result.ts, 1, sender)
            .unwrap();
        let write = |resource: Value| {
            let args = json!({"id": resource["id"], "resource": resource});
            server.run("Condition/update", &args);
        };
        server.import(&condition("p008-d", "p008", COMMON));
        assert!(woken.try_recv().is_err(), "a Condition of another patient");
        write(condition("p008-a", "p007", COMMON));
        assert!(
            woken.try_recv().is_ok(),
            "a Condition that moves to this one"
        );
    }

    drop(postgres);
    admin
        .batch_execute(&format!("DROP DATABASE {database} WITH (FORCE)"))
        .unwrap();
}
