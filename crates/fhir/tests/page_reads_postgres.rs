//! A small page of a search that its index decides, on Postgres.
//!
//! Such a search lists ids from the index and then reads the documents of the page by id. The unit
//! tests of the crate count those reads on SQLite. This holds Postgres to the same answers, and
//! times a page on both. Each test uses a database of its own on the server named by
//! `REFHIR_TEST_POSTGRES_URL`. They are skipped when that is not set, and the first fails when
//! `REFHIR_REQUIRE_POSTGRES` is. Run the timing with:
//! `cargo test --release -p refhir-fhir --test page_reads_postgres -- --ignored --nocapture`

use std::sync::{Arc, RwLock};
use std::time::Instant;

use postgres::{Client, NoTls};
use refhir_database::Database;
use refhir_fhir::{install_package_dir, r4_dir, run, Catalog, RunResult};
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
        catalog.write().unwrap().set_update_create(true);
        Self { db, catalog }
    }

    /// `patients` patients, shared evenly between `practitioners`.
    fn fill(&self, patients: usize, practitioners: usize) {
        let mut resources: Vec<Value> = (0..practitioners)
            .map(|n| json!({"resourceType": "Practitioner", "id": format!("g{n}")}))
            .collect();
        resources.extend((0..patients).map(|n| patient(n, practitioners)));
        for some in resources.chunks(1_000) {
            let entries: Vec<Value> = some
                .iter()
                .map(|resource| {
                    let kind = resource["resourceType"].as_str().unwrap();
                    let url = format!("{kind}/{}", resource["id"].as_str().unwrap());
                    json!({"resource": resource, "request": {"method": "PUT", "url": url}})
                })
                .collect();
            let bundle = json!({"resourceType": "Bundle", "type": "transaction", "entry": entries});
            self.run("Bundle/transaction", &json!({ "resource": bundle }));
        }
    }

    fn run(&self, path: &str, args: &Value) -> RunResult {
        run(&self.db, &self.catalog.read().unwrap(), path, args).expect(path)
    }
}

/// Runs `test` on a Postgres store in a database made for it and dropped after it.
fn on_postgres(name: &str, test: impl FnOnce(Server)) {
    let admin_url = match std::env::var("REFHIR_TEST_POSTGRES_URL") {
        Ok(url) => url,
        Err(_) if std::env::var("REFHIR_REQUIRE_POSTGRES").is_ok() => {
            panic!("REFHIR_REQUIRE_POSTGRES is set but REFHIR_TEST_POSTGRES_URL is not")
        }
        Err(_) => {
            eprintln!("REFHIR_TEST_POSTGRES_URL unset, skipping {name}");
            return;
        }
    };
    let database = format!("refhir_{name}_{}", std::process::id());
    let mut admin = Client::connect(&admin_url, NoTls).expect("admin connection");
    admin
        .batch_execute(&format!("DROP DATABASE IF EXISTS {database}"))
        .unwrap();
    admin
        .batch_execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    let store = PostgresPersistence::connect(&with_database(&admin_url, &database)).unwrap();
    test(Server::new(store));
    admin
        .batch_execute(&format!("DROP DATABASE {database} WITH (FORCE)"))
        .unwrap();
}

/// Patient `n` of a practice where each of `practitioners` has the same number of patients. The
/// ids are not in the order the patients are written in.
fn patient(n: usize, practitioners: usize) -> Value {
    json!({
        "resourceType": "Patient", "id": format!("p{:04}", (n * 97) % 4000), "active": true,
        "name": [{"use": "official", "family": format!("Family{n}"), "given": ["Ada", "Ngozi"]}],
        "telecom": [{"system": "phone", "value": format!("+234800{n:07}"), "use": "mobile"}],
        "gender": if n % 2 == 0 { "female" } else { "male" },
        "address": [{"line": [format!("{n} Marina Road")], "city": "Lagos", "country": "NG"}],
        "generalPractitioner": [{"reference": format!("Practitioner/g{}", n % practitioners)}]
    })
}

#[test]
fn a_page_on_postgres_is_the_page_on_sqlite() {
    on_postgres("page_reads", |postgres| {
        let sqlite = Server::new(SqlitePersistence::open_in_memory().unwrap());
        let both = [&postgres, &sqlite];
        for server in both {
            server.fill(60, 2);
            // A page shows the newest revision, and nothing of a patient who is gone.
            let mut changed = patient(4, 2);
            changed["active"] = json!(false);
            server.run(
                "Patient/update",
                &json!({"id": changed["id"], "resource": changed}),
            );
            server.run("Patient/delete", &json!({"id": patient(6, 2)["id"]}));
            // What an `:iterate` rule adds is read by id too.
            let result = server.run(
                "Practitioner/search",
                &json!({"_id": "g0", "_revinclude:iterate": "Patient:general-practitioner"}),
            );
            assert_eq!(result.value["entry"].as_array().unwrap().len(), 30);
        }
        for controls in [
            json!({"_count": "100"}),
            json!({"_count": "7"}),
            json!({"_count": "7", "_offset": "7"}),
            json!({"_count": "7", "_offset": "28"}),
            json!({"_count": "7", "_offset": "50"}),
            json!({"_count": "7", "_total": "none"}),
            json!({"_count": "0"}),
            json!({"_summary": "count"}),
        ] {
            let mut args = controls;
            args["general-practitioner"] = json!("Practitioner/g0");
            let [here, there] = both.map(|server| {
                let result = server.run("Patient/search", &args);
                let entries: Vec<Value> = result.value["entry"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|entry| {
                        // When it was written is the one thing the two do not share.
                        let mut resource = entry["resource"].clone();
                        resource.as_object_mut().unwrap().remove("meta");
                        resource
                    })
                    .collect();
                let total = result.value["total"].clone();
                (entries, total, result.reads)
            });
            assert_eq!(here, there, "{args}");
            if args["_count"] == "100" {
                assert_eq!((here.0.len(), &here.1), (29, &json!(29)));
                assert!(here.0.iter().any(|found| found["active"] == false));
            }
        }
    });
}

#[test]
#[ignore = "a benchmark: run it by name with --ignored --nocapture"]
fn page_speed() {
    on_postgres("page_speed", |postgres| {
        let sqlite = Server::new(SqlitePersistence::open_in_memory().unwrap());
        for server in [&postgres, &sqlite] {
            server.fill(4_000, 100);
        }
        for (label, args) in [
            (
                "40 matches, _count=100",
                json!({"general-practitioner": "Practitioner/g7", "_count": "100"}),
            ),
            (
                "40 matches, _count=10",
                json!({"general-practitioner": "Practitioner/g7", "_count": "10"}),
            ),
            (
                "4000 matches, _count=100",
                json!({"active": "true", "_count": "100"}),
            ),
        ] {
            for (name, server) in [("Postgres", &postgres), ("SQLite", &sqlite)] {
                server.run("Patient/search", &args);
                let mut times: Vec<f64> = (0..100)
                    .map(|_| {
                        let started = Instant::now();
                        server.run("Patient/search", &args);
                        started.elapsed().as_secs_f64() * 1e3
                    })
                    .collect();
                times.sort_by(f64::total_cmp);
                println!(
                    "{label:>25} {name:>8}: p50 {:>6.2} ms, p90 {:>6.2} ms",
                    times[50], times[90]
                );
            }
        }
    });
}
