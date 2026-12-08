//! What a large transaction or batch bundle costs per entry on Postgres.
//!
//! A scheduling client writes a month of free Slots for a service in one transaction: about 1,450
//! `PUT Slot/<id>` entries, with update-as-create on, so every id is new. This writes 1,000 entries
//! three ways (a transaction of PUTs, a transaction of POSTs, a batch of PUTs) on a database of its
//! own on the server `REFHIR_TEST_POSTGRES_URL` names, and prints the milliseconds per entry and how
//! the commit's time split. It runs the operations on a blocking thread of a Tokio runtime, as the
//! HTTP server does. Run with:
//! `cargo test --release -p refhir-fhir --test bundle_speed_postgres -- --ignored --nocapture`

use std::sync::{Arc, RwLock};
use std::time::Instant;

use postgres::{Client, NoTls};
use refhir_database::Database;
use refhir_fhir::{commit_operation, install_package_dir, r4_dir, Catalog};
use refhir_postgres::test_support::with_database;
use refhir_postgres::PostgresPersistence;
use serde_json::{json, Value};

const ENTRIES: usize = 1_000;

fn slot(id: &str, minute: usize) -> Value {
    let start = format!(
        "2026-12-{:02}T{:02}:{:02}:00Z",
        1 + minute / 1440 % 28,
        minute / 60 % 24,
        minute % 60
    );
    let end = format!(
        "2026-12-{:02}T{:02}:{:02}:59Z",
        1 + minute / 1440 % 28,
        minute / 60 % 24,
        minute % 60
    );
    json!({
        "resourceType": "Slot", "id": id, "status": "free",
        "schedule": {"reference": "Schedule/bench-schedule"},
        "serviceType": [{"coding": [{"system": "http://example.org/service", "code": "gp"}]}],
        "start": start, "end": end
    })
}

/// A Location and a Schedule, then Slots up to `ENTRIES` entries in all.
fn bundle(kind: &str, method: &str, prefix: &str) -> Value {
    let mut entries = vec![
        json!({"resource": {"resourceType": "Location", "id": "bench-location", "name": "Clinic"},
               "request": {"method": "PUT", "url": "Location/bench-location"}}),
        json!({"resource": {"resourceType": "Schedule", "id": "bench-schedule", "active": true,
                            "actor": [{"reference": "Location/bench-location"}]},
               "request": {"method": "PUT", "url": "Schedule/bench-schedule"}}),
    ];
    for n in 0..ENTRIES - 2 {
        let id = format!("{prefix}-{n}");
        let url = if method == "PUT" {
            format!("Slot/{id}")
        } else {
            "Slot".to_string()
        };
        let mut entry =
            json!({"resource": slot(&id, n), "request": {"method": method, "url": url}});
        if method == "POST" {
            entry["fullUrl"] = json!(format!("urn:uuid:{}", uuid_like(n)));
        }
        entries.push(entry);
    }
    json!({"resourceType": "Bundle", "type": kind, "entry": entries})
}

fn uuid_like(n: usize) -> String {
    format!("00000000-0000-4000-8000-{n:012}")
}

#[test]
#[ignore = "a benchmark: run it by name with --ignored --nocapture"]
fn bundle_speed_on_postgres() {
    let Ok(admin_url) = std::env::var("REFHIR_TEST_POSTGRES_URL") else {
        eprintln!("REFHIR_TEST_POSTGRES_URL unset, skipping the bundle speed benchmark");
        return;
    };
    let database = format!("refhir_bundle_speed_{}", std::process::id());
    let mut admin = Client::connect(&admin_url, NoTls).expect("admin connection");
    admin
        .batch_execute(&format!("DROP DATABASE IF EXISTS {database}"))
        .unwrap();
    admin
        .batch_execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    let store = PostgresPersistence::connect(&with_database(&admin_url, &database)).unwrap();
    let db = Arc::new(Database::open(Arc::new(store.clone())).unwrap());
    let catalog = RwLock::new(Catalog::empty());
    install_package_dir(&store, &db, &catalog, r4_dir()).unwrap();
    catalog.write().unwrap().set_update_create(true);
    let catalog = Arc::new(catalog);
    let store = Arc::new(store);

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    // The catalog reads a type's definitions and search parameters when first used; a small
    // bundle first keeps that out of the first measurement.
    let mut warm = bundle("transaction", "PUT", "warm-up");
    warm["entry"].as_array_mut().unwrap().truncate(3);
    let warm = json!({ "resource": warm });
    let (db2, catalog2, store2) = (db.clone(), catalog.clone(), store.clone());
    runtime
        .block_on(runtime.spawn_blocking(move || {
            commit_operation(
                store2.as_ref(),
                &db2,
                &catalog2,
                "Bundle/transaction",
                &warm,
            )
        }))
        .unwrap()
        .expect("warm-up");
    let runs = [
        ("transaction PUT", "transaction", "PUT", "tput"),
        ("transaction POST", "transaction", "POST", "tpost"),
        ("batch PUT", "batch", "PUT", "bput"),
    ];
    for (label, kind, method, prefix) in runs {
        let path = if kind == "batch" {
            "Bundle/batch"
        } else {
            "Bundle/transaction"
        };
        let args = json!({"resource": bundle(kind, method, prefix)});
        let before = db.stats();
        let (db2, catalog2, store2) = (db.clone(), catalog.clone(), store.clone());
        let started = Instant::now();
        let result = runtime
            .block_on(runtime.spawn_blocking(move || {
                commit_operation(store2.as_ref(), &db2, &catalog2, path, &args)
            }))
            .unwrap();
        let elapsed = started.elapsed();
        let value = result
            .unwrap_or_else(|err| panic!("{label}: {err:?}"))
            .value;
        let entries = value["entry"].as_array().unwrap();
        assert_eq!(entries.len(), ENTRIES, "{label}");
        for entry in entries {
            let status = entry["response"]["status"].as_str().unwrap_or("");
            assert!(status.starts_with("20"), "{label}: {entry}");
        }
        let after = db.stats();
        let ms = |ns: u64| ns as f64 / 1e6;
        println!(
            "{label:>17}: {ENTRIES} entries in {:>8.1} ms = {:.3} ms/entry \
             (commits {}, persist {:.1} ms, occ-validate {:.1} ms, watermark {:.1} ms)",
            elapsed.as_secs_f64() * 1e3,
            elapsed.as_secs_f64() * 1e3 / ENTRIES as f64,
            after.commits - before.commits,
            ms(after.persist_ns - before.persist_ns),
            ms(after.validate_ns - before.validate_ns),
            ms(after.watermark_ns - before.watermark_ns),
        );
    }
    drop(runtime);
    drop(db);
    drop(store);
    let _ = admin.batch_execute(&format!(
        "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = '{database}'; \
         DROP DATABASE IF EXISTS {database}"
    ));
}
