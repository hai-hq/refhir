//! A search for a system alone reads the index rows of that system, not every row of the type, and
//! a database made before those rows were kept gets them when the new release starts.

use refhir_types::{identifier_interval, token_interval};

use super::*;
use crate::search::{search_counted, Handling, Work};

fn task(id: &str, code: (&str, &str), owner: (&str, &str)) -> Value {
    json!({"resourceType": "Task", "id": id, "status": "requested", "intent": "order",
        "code": {"coding": [{"system": code.0, "code": code.1}]},
        "owner": {"identifier": {"system": owner.0, "value": owner.1}}})
}

/// The ids a search finds, and what it read.
fn search(harness: &Harness, type_name: &str, query: &[(&str, &str)]) -> (Vec<String>, Work) {
    let catalog = harness.catalog.read().unwrap();
    let model = catalog.get(type_name).unwrap();
    let params = query
        .iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect();
    let mut tx = harness.db.begin();
    let (bundle, work) =
        search_counted(&mut tx, &catalog, model, &params, Handling::Strict).unwrap();
    (matched_ids(&bundle), work)
}

#[test]
fn a_system_alone_reads_only_the_rows_of_that_system() {
    let harness = r4();
    let catalog = harness.catalog.read().unwrap();
    let store = |resource: Value| {
        crate::run::import_resource(&harness.db, &catalog, &resource).unwrap();
    };
    for n in 0..300 {
        let value = format!("v{n}");
        store(task(
            &format!("x{n:03}"),
            ("urn:other", &value),
            ("urn:agent", &value),
        ));
        store(
            json!({"resourceType": "Patient", "id": format!("x{n:03}"), "active": n < 2,
            "identifier": [{"system": "urn:mrn", "value": value}]}),
        );
    }
    for n in 0..3 {
        store(task(
            &format!("t{n}"),
            ("urn:desk", &format!("c{n}")),
            ("urn:staff", &format!("u{n}")),
        ));
    }
    for n in 0..50 {
        store(
            json!({"resourceType": "RelatedPerson", "id": format!("r{n:02}"),
            "patient": {"reference": "Patient/x000"},
            "telecom": [{"system": "phone", "value": format!("0803 123 45{n:02}")}]}),
        );
    }
    drop(catalog);

    // A phone number written another way is a row of its own, not a read of every person.
    let (ids, work) = search(&harness, "RelatedPerson", &[("phone", "0803-123-4507")]);
    assert_eq!(ids, ["r07"]);
    assert_eq!((work.rows, work.checked), (1, 1));

    for query in [("code", "urn:desk|"), ("owner:identifier", "urn:staff|")] {
        let (ids, work) = search(&harness, "Task", &[query]);
        assert_eq!(ids, ["t0", "t1", "t2"], "{query:?}");
        // The 300 Tasks of the other system are not read.
        assert_eq!((work.rows, work.checked), (3, 3), "{query:?}");
        // Beside a status that every Task has, it is still the range that is read.
        let (ids, work) = search(&harness, "Task", &[query, ("status", "requested")]);
        assert_eq!(ids, ["t0", "t1", "t2"], "{query:?}");
        assert_eq!(work.rows, 3, "{query:?}");
    }
    // A code with no system has no rows of its own. Those of the code in any system are read, and
    // checked.
    for query in [("code", "|c1"), ("owner:identifier", "|u1")] {
        let (ids, work) = search(&harness, "Task", &[query]);
        assert_eq!(ids, [""; 0], "{query:?}");
        assert_eq!((work.rows, work.checked), (1, 1), "{query:?}");
    }
    // The value of an identifier names one patient, and its system every patient of the clinic: the
    // other parameter is read in its place.
    let (ids, work) = search(
        &harness,
        "Patient",
        &[("identifier", "urn:mrn|"), ("active", "true")],
    );
    assert_eq!(ids, ["x000", "x001"]);
    assert_eq!(work.rows, 2);
}

#[test]
fn a_database_made_before_systems_were_indexed_gets_the_rows_when_the_new_release_starts() {
    use crate::catalog::CatalogClock;

    let path = std::env::temp_dir().join(format!(
        "refhir-token-systems-{}-{:?}.sqlite",
        std::process::id(),
        std::thread::current().id()
    ));
    let remove = || {
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    };
    remove();
    let found = |harness: &Harness| {
        [("code", "urn:desk|"), ("owner:identifier", "urn:staff|")]
            .map(|query| search(harness, "Task", &[query]).0)
    };
    let expected = [vec!["t0".to_string()], vec!["t0".to_string()]];
    {
        let persistence = SqlitePersistence::open(&path).unwrap();
        let db = Database::open(Arc::new(persistence.clone())).unwrap();
        let harness = Harness {
            store: persistence,
            db,
            catalog: std::sync::RwLock::new(Catalog::empty()),
        };
        install_package_dir(&harness.store, &harness.db, &harness.catalog, r4_dir()).unwrap();
        apply(
            &harness,
            "Task/create",
            json!({"resource": task("t0", ("urn:desk", "c0"), ("urn:staff", "u0"))}),
        );
        assert_eq!(found(&harness), expected);
    }
    // What the release before left: no row for a system or an identifier, and schema version 10.
    let rows = |connection: &rusqlite::Connection| -> i64 {
        connection
            .query_row("SELECT count(*) FROM indexes", [], |row| row.get(0))
            .unwrap()
    };
    let before = {
        let connection = rusqlite::Connection::open(&path).unwrap();
        let whole = rows(&connection);
        for (index, interval) in [
            ("Task/code", token_interval("urn:desk|")),
            ("Task/owner", identifier_interval("urn:staff|")),
            ("Task/owner", identifier_interval("urn:staff|u0")),
            ("Task/owner", identifier_interval("|u0")),
        ] {
            let gone = connection
                .execute(
                    "DELETE FROM indexes WHERE index_id = ?1 AND key >= ?2 AND key < ?3",
                    rusqlite::params![index.as_bytes(), interval.start, interval.end],
                )
                .unwrap();
            assert_eq!(gone, 1, "{index} had one such row");
        }
        connection
            .execute_batch(
                "DELETE FROM schema_migrations WHERE version >= 11; \
                 DELETE FROM index_backfills; DELETE FROM backfill_parameter;",
            )
            .unwrap();
        whole
    };

    let persistence = SqlitePersistence::open(&path).unwrap();
    let db = Database::open(Arc::new(persistence.clone())).unwrap();
    let (loaded, _) = Catalog::open_consistent(&persistence, CatalogClock::Latest).unwrap();
    let harness = Harness {
        store: persistence,
        db,
        catalog: std::sync::RwLock::new(loaded),
    };
    {
        let catalog = harness.catalog.read().unwrap();
        // Refused until the rows are there, not answered without them.
        assert!(catalog.get("Task").unwrap().ready_param("code").is_none());
        // A type with no resource has nothing to wait for.
        let patient = catalog.get("Patient").unwrap();
        assert!(patient.ready_param("identifier").is_some());
    }
    run_backfills(&harness.store, &harness.db, &harness.catalog).unwrap();
    assert!(!harness.catalog.read().unwrap().has_pending_parameters());
    assert_eq!(found(&harness), expected);
    // Only what was missing is written.
    let connection = rusqlite::Connection::open(&path).unwrap();
    assert_eq!(rows(&connection), before);
    drop(harness);
    remove();
}
