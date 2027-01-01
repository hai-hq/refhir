//! What a large transaction or batch bundle costs per entry on Postgres.
//!
//! A scheduling client writes a month of free Slots for a service in one transaction: about 1,450
//! `PUT Slot/<id>` entries, with update-as-create on, so every id is new. This writes 1,000 entries
//! three ways (a transaction of PUTs, a transaction of POSTs, a batch of PUTs) on a database of its
//! own on the server `REFHIR_TEST_POSTGRES_URL` names, and prints the milliseconds per entry and how
//! the commit's time split. A fourth run is a hospital's first setup: Schedules, Patients and
//! Slots in one transaction. A fifth is a laboratory's results: Observations, whose decimals are
//! kept as they were written. It runs the operations on a blocking thread of a Tokio runtime, as the
//! HTTP server does, from the text a client would send. Run with:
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

/// A Patient as an EHR import sends one: identifiers, a name, contacts, an address.
fn patient(id: &str, n: usize) -> Value {
    json!({
        "resourceType": "Patient", "id": id, "active": true,
        "identifier": [
            {"use": "usual", "system": "http://example.org/mrn", "value": format!("MRN-{n:06}")},
            {"system": "http://example.org/national-id", "value": format!("NID{n:09}")}
        ],
        "name": [{"use": "official", "family": format!("Family{n}"), "given": ["Ada", "Ngozi"]}],
        "telecom": [
            {"system": "phone", "value": format!("+234800{n:07}"), "use": "mobile"},
            {"system": "email", "value": format!("patient{n}@example.org")}
        ],
        "gender": if n % 2 == 0 { "female" } else { "male" },
        "birthDate": format!("19{:02}-{:02}-{:02}", 40 + n % 60, 1 + n % 12, 1 + n % 28),
        "address": [{"use": "home", "line": [format!("{n} Marina Road")], "city": "Lagos",
                     "state": "Lagos", "country": "NG"}],
        "managingOrganization": {"reference": "Organization/bench-organization"}
    })
}

/// What a hospital's first setup writes in one transaction: its Organization, a Location, ten
/// Schedules, then Patients and Slots (one Patient to two Slots) up to `ENTRIES` entries in all.
fn mixed_bundle(prefix: &str) -> Value {
    let mut entries = vec![
        json!({"resource": {"resourceType": "Organization", "id": "bench-organization",
                            "name": "Hospital"},
               "request": {"method": "PUT", "url": "Organization/bench-organization"}}),
        json!({"resource": {"resourceType": "Location", "id": "bench-location", "name": "Clinic"},
               "request": {"method": "PUT", "url": "Location/bench-location"}}),
    ];
    for n in 0..10 {
        let id = format!("{prefix}-schedule-{n}");
        entries.push(json!({
            "resource": {"resourceType": "Schedule", "id": id, "active": true,
                         "serviceType": [{"coding": [{"system": "http://example.org/service",
                                                      "code": "gp"}]}],
                         "actor": [{"reference": "Location/bench-location"}],
                         "planningHorizon": {"start": "2026-12-01T00:00:00Z",
                                             "end": "2026-12-31T23:59:59Z"}},
            "request": {"method": "PUT", "url": format!("Schedule/{id}")}
        }));
    }
    let mut n = 0;
    while entries.len() < ENTRIES {
        let (resource, url) = if n % 3 == 0 {
            let id = format!("{prefix}-patient-{n}");
            (patient(&id, n), format!("Patient/{id}"))
        } else {
            let id = format!("{prefix}-slot-{n}");
            let mut slot = slot(&id, n);
            slot["schedule"] =
                json!({"reference": format!("Schedule/{prefix}-schedule-{}", n % 10)});
            (slot, format!("Slot/{id}"))
        };
        entries.push(json!({"resource": resource, "request": {"method": "PUT", "url": url}}));
        n += 1;
    }
    json!({"resourceType": "Bundle", "type": "transaction", "entry": entries})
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

/// Laboratory results of one Patient, each with a value and a reference range in decimals.
fn results_bundle(prefix: &str) -> Value {
    let decimal = |whole: usize, hundredths: usize| -> Value {
        serde_json::from_str(&format!("{whole}.{hundredths:02}")).unwrap()
    };
    let mut entries = vec![json!({"resource": patient("bench-patient", 0),
        "request": {"method": "PUT", "url": "Patient/bench-patient"}})];
    for n in 1..ENTRIES {
        let id = format!("{prefix}-{n}");
        let quantity = |value: Value| {
            json!({"value": value, "unit": "mmol/L", "system": "http://unitsofmeasure.org",
                   "code": "mmol/L"})
        };
        entries.push(json!({
            "resource": {
                "resourceType": "Observation", "id": id, "status": "final",
                "category": [{"coding": [{
                    "system": "http://terminology.hl7.org/CodeSystem/observation-category",
                    "code": "laboratory"}]}],
                "code": {"coding": [{"system": "http://loinc.org", "code": "2339-0"}]},
                "subject": {"reference": "Patient/bench-patient"},
                "effectiveDateTime": "2026-12-01T08:00:00Z",
                "valueQuantity": quantity(decimal(n % 40, n % 100)),
                "referenceRange": [{"low": quantity(decimal(3, 90)),
                                    "high": quantity(decimal(5, 60))}]
            },
            "request": {"method": "PUT", "url": format!("Observation/{id}")}
        }));
    }
    json!({"resourceType": "Bundle", "type": "transaction", "entry": entries})
}

/// CPU time this process has used, in nanoseconds. Postgres runs in a process of its own, so this
/// is the server's work alone, and it says much less about how busy the machine is than the wall
/// clock does.
#[cfg(unix)]
fn cpu_ns() -> u64 {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
    // SAFETY: `getrusage` fills the struct it is given; `RUSAGE_SELF` is always valid.
    let usage = unsafe {
        libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr());
        usage.assume_init()
    };
    let ns = |time: libc::timeval| time.tv_sec as u64 * 1_000_000_000 + time.tv_usec as u64 * 1_000;
    ns(usage.ru_utime) + ns(usage.ru_stime)
}

#[cfg(not(unix))]
fn cpu_ns() -> u64 {
    0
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
    let mut warm = mixed_bundle("warm-up");
    warm["entry"].as_array_mut().unwrap().truncate(15);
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
        ("transaction mixed", "transaction", "mixed", "tmix"),
        ("transaction results", "transaction", "results", "tres"),
        ("batch PUT", "batch", "PUT", "bput"),
    ];
    // `REFHIR_BENCH_ROUNDS` repeats the transactions (not the batch, which is commit-bound), each
    // round with new ids, to give a profiler something to sample.
    let rounds: usize = std::env::var("REFHIR_BENCH_ROUNDS")
        .ok()
        .and_then(|text| text.parse().ok())
        .unwrap_or(1);
    let runs = (0..rounds).flat_map(|round| {
        runs.iter()
            .filter(move |run| round == 0 || run.1 == "transaction")
            .map(move |&(label, kind, method, prefix)| {
                (label, kind, method, format!("{prefix}{round}"))
            })
    });
    for (label, kind, method, prefix) in runs {
        let path = if kind == "batch" {
            "Bundle/batch"
        } else {
            "Bundle/transaction"
        };
        let body = match method {
            "mixed" => mixed_bundle(&prefix),
            "results" => results_bundle(&prefix),
            _ => bundle(kind, method, &prefix),
        };
        let sent = body.to_string();
        let before = db.stats();
        let (db2, catalog2, store2) = (db.clone(), catalog.clone(), store.clone());
        let started = Instant::now();
        let cpu_before = cpu_ns();
        let result = runtime
            .block_on(runtime.spawn_blocking(move || {
                let args = json!({ "resource": serde_json::from_str::<Value>(&sent).unwrap() });
                commit_operation(store2.as_ref(), &db2, &catalog2, path, &args)
            }))
            .unwrap();
        let elapsed = started.elapsed();
        let cpu = cpu_ns() - cpu_before;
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
            "{label:>19}: {ENTRIES} entries in {:>8.1} ms = {:.3} ms/entry, CPU {:.3} ms/entry \
             (commits {}, persist {:.1} ms, occ-validate {:.1} ms, watermark {:.1} ms)",
            elapsed.as_secs_f64() * 1e3,
            elapsed.as_secs_f64() * 1e3 / ENTRIES as f64,
            ms(cpu) / ENTRIES as f64,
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
