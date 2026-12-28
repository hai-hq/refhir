//! The indexing that follows an upgrade must not hold the resource type it indexes.
//!
//! A type can have millions of resources, and the server indexes them as it starts, where the memory
//! it is given is what it needs to serve. This is a binary of its own, with one test, so that the
//! allocator it counts is the only thing running.

mod common;

use std::path::Path;
use std::sync::{Arc, RwLock};

use common::{measure, Counting};
use refhir_database::Database;
use refhir_fhir::{
    import_resource, install_package_dir, minir4_dir, run_backfills_within, stage_package_dir,
    BackfillLimits, Catalog, CatalogClock,
};
use refhir_sqlite::SqlitePersistence;
use serde_json::json;

#[global_allocator]
static COUNTING: Counting = Counting;

const LIMITS: BackfillLimits = BackfillLimits {
    batch: 16,
    page: 256,
    key_bytes: 256 << 10,
};

/// A package with one search parameter, for the numbers that every patient here has forty of.
fn numbers(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(
        dir.join("package.json"),
        r#"{"name":"example.numbers","version":"1.0.0","fhirVersion":"4.0.1"}"#,
    )
    .unwrap();
    let parameter = json!({
        "resourceType": "SearchParameter", "url": "http://example.org/SearchParameter/number",
        "name": "number", "status": "active",
        "code": "number", "base": ["Patient"], "type": "token", "expression": "Patient.identifier"
    });
    std::fs::write(
        dir.join("SearchParameter-number.json"),
        parameter.to_string(),
    )
    .unwrap();
}

/// The most bytes that indexing `patients` patients holds at once: when no key of the parameter is
/// stored yet, when all are, and when all are and the keys held have no limit.
fn peaks(patients: usize, scratch: &Path) -> [usize; 3] {
    let file = scratch.join(format!("{patients}.sqlite"));
    let store = SqlitePersistence::open(&file).unwrap();
    {
        let db = Database::open(Arc::new(store.clone())).unwrap();
        let catalog = RwLock::new(Catalog::empty());
        install_package_dir(&store, &db, &catalog, minir4_dir()).unwrap();
        let catalog = catalog.read().unwrap();
        for n in 0..patients {
            let identifiers: Vec<_> = (0..40)
                .map(|m| json!({"system": "http://example.org/numbers", "value": format!("{n}-{m}")}))
                .collect();
            let body = json!({
                "resourceType": "Patient", "id": format!("p{n}"), "identifier": identifiers
            });
            import_resource(&db, &catalog, &body).unwrap();
        }
    }
    // As a server starts: nothing is in memory of what was written before, and there is no one to
    // serve.
    let start = || {
        let db = Database::open(Arc::new(store.clone())).unwrap();
        let (mut catalog, _) = Catalog::open_consistent(&store, CatalogClock::Latest).unwrap();
        catalog.set_rebuild_in_place(true);
        (db, RwLock::new(catalog))
    };
    let run = |db: &Database, catalog: &RwLock<Catalog>, limits: BackfillLimits| {
        assert!(catalog.read().unwrap().has_pending_parameters());
        let ran = measure(|| run_backfills_within(&store, db, catalog, limits).unwrap());
        assert!(!catalog.read().unwrap().has_pending_parameters());
        ran.peak
    };

    let (db, catalog) = start();
    stage_package_dir(&store, &db, &catalog, &scratch.join("numbers")).unwrap();
    let to_write = run(&db, &catalog, LIMITS);

    let [to_keep, unlimited] = [LIMITS.key_bytes, usize::MAX].map(|key_bytes| {
        // As a migration that changes the keys of an index leaves it, here with no key to change.
        // The job that is missing is queued when the backfills run.
        rusqlite::Connection::open(&file)
            .unwrap()
            .execute(
                "UPDATE search_parameters SET status = 'pending' WHERE code = 'number'",
                [],
            )
            .unwrap();
        let (db, catalog) = start();
        let written = db.latest_ts();
        let peak = run(
            &db,
            &catalog,
            BackfillLimits {
                key_bytes,
                ..LIMITS
            },
        );
        assert_eq!(db.latest_ts(), written);
        peak
    });
    [to_write, to_keep, unlimited]
}

#[test]
fn indexing_five_times_the_resources_holds_no_more_of_them() {
    let scratch =
        std::env::temp_dir().join(format!("refhir-backfill-memory-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&scratch);
    numbers(&scratch.join("numbers"));
    let few = peaks(100, &scratch);
    let many = peaks(500, &scratch);
    for (few, many) in few.into_iter().zip(many).take(2) {
        assert!(
            many < few * 5 / 4,
            "100 patients peaked at {few} bytes, and 500 at {many}"
        );
    }
    // All the keys at once are more than that, so it is the limit that keeps them out.
    let [_, limited, unlimited] = many;
    assert!(
        unlimited > limited * 4,
        "500 patients peaked at {limited} bytes, and at {unlimited} without the limit"
    );
    let _ = std::fs::remove_dir_all(&scratch);
}
