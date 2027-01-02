//! A quantity index holds each UCUM value in the canonical unit of its dimension. A database made
//! before that holds each value in its own unit, and the migration rebuilds the index. A composite
//! index of a code and a quantity is rebuilt the same way for its keys by unit.

use super::*;

const WEIGHTS: [(&str, f64, &str); 3] = [
    ("obs-kg", 81.0, "kg"),
    ("obs-g", 85000.0, "g"),
    ("obs-lb", 150.0, "[lb_av]"),
];

fn weight(id: &str, value: f64, code: &str) -> Value {
    json!({"resourceType": "Observation", "id": id, "status": "final",
        "code": {"coding": [{"system": "http://loinc.org", "code": "29463-7"}]},
        "valueQuantity": {"value": value, "system": "http://unitsofmeasure.org", "code": code}})
}

/// The live keys of the quantity index: the newest row of each key, when it is not a tombstone.
fn live_keys(connection: &rusqlite::Connection) -> i64 {
    connection
        .query_row(
            "SELECT count(*) FROM indexes i WHERE index_id = ?1 AND deleted = 0 \
             AND ts = (SELECT max(ts) FROM indexes j WHERE j.index_id = i.index_id AND j.key = i.key)",
            [b"Observation/value-quantity".as_slice()],
            |row| row.get(0),
        )
        .unwrap()
}

#[test]
fn a_database_made_before_canonical_units_has_its_quantity_index_rebuilt_when_the_new_release_starts(
) {
    use crate::catalog::CatalogClock;

    let path = std::env::temp_dir().join(format!(
        "refhir-quantity-units-{}-{:?}.sqlite",
        std::process::id(),
        std::thread::current().id()
    ));
    let remove = || {
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    };
    remove();
    let search = |harness: &Harness| {
        let bundle = apply(
            harness,
            "Observation/search",
            json!({"value-quantity": "gt80|http://unitsofmeasure.org|kg"}),
        );
        let mut ids = matched_ids(&bundle);
        ids.sort();
        ids
    };
    {
        let persistence = SqlitePersistence::open(&path).unwrap();
        let db = Database::open(Arc::new(persistence.clone())).unwrap();
        let harness = Harness {
            store: persistence,
            db,
            catalog: std::sync::RwLock::new(Catalog::empty()),
        };
        install_package_dir(&harness.store, &harness.db, &harness.catalog, r4_dir()).unwrap();
        for (id, value, code) in WEIGHTS {
            apply(
                &harness,
                "Observation/create",
                json!({"resource": weight(id, value, code)}),
            );
        }
        assert_eq!(search(&harness), ["obs-g", "obs-kg"]);
    }
    // What the release before left: each value in its own unit, schema version 5, nothing owed.
    {
        let connection = rusqlite::Connection::open(&path).unwrap();
        for (id, value, code) in WEIGHTS {
            let updated = connection
                .execute(
                    "UPDATE indexes SET key = ?1 WHERE index_id = ?2 AND document_id = ?3",
                    rusqlite::params![
                        refhir_types::quantity_key(code, value, id),
                        b"Observation/value-quantity".as_slice(),
                        id.as_bytes(),
                    ],
                )
                .unwrap();
            assert_eq!(updated, 1, "{id} had one quantity key");
        }
        connection
            .execute_batch(
                "DELETE FROM schema_migrations WHERE version >= 6; \
                 DELETE FROM index_backfills; DELETE FROM backfill_parameter; \
                 DROP TABLE feed_checkpoints; DROP TABLE binary_objects;",
            )
            .unwrap();
    }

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
        let model = catalog.get("Observation").unwrap();
        assert!(model.ready_param("value-quantity").is_none());
        assert!(model
            .pending_params()
            .any(|param| param.name == "value-quantity"));
    }
    run_backfills(&harness.store, &harness.db, &harness.catalog).unwrap();
    assert!(!harness.catalog.read().unwrap().has_pending_parameters());
    assert_eq!(search(&harness), ["obs-g", "obs-kg"]);
    let connection = rusqlite::Connection::open(&path).unwrap();
    assert_eq!(live_keys(&connection), 3, "an old key was left");
    drop(harness);
    remove();
}

/// The key of each quantity, as `(document id, key)`.
fn quantity_keys(connection: &rusqlite::Connection) -> Vec<(String, Vec<u8>)> {
    let mut statement = connection
        .prepare(
            "SELECT document_id, key FROM indexes i WHERE index_id = ?1 AND deleted = 0 \
             AND ts = (SELECT max(ts) FROM indexes j WHERE j.index_id = i.index_id AND j.key = i.key) \
             ORDER BY document_id",
        )
        .unwrap();
    statement
        .query_map([b"Observation/value-quantity".as_slice()], |row| {
            let id: Vec<u8> = row.get(0)?;
            Ok((String::from_utf8(id).unwrap(), row.get(1)?))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

#[test]
fn a_database_made_before_ucum_keys_has_its_quantity_index_rebuilt_when_the_new_release_starts() {
    use crate::catalog::CatalogClock;

    let path = std::env::temp_dir().join(format!(
        "refhir-quantity-systems-{}-{:?}.sqlite",
        std::process::id(),
        std::thread::current().id()
    ));
    let remove = || {
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    };
    remove();
    let amounts = [
        (
            "obs-ucum",
            json!({"value": 81, "system": "http://unitsofmeasure.org", "code": "kg"}),
        ),
        ("obs-text", json!({"value": 85, "unit": "kg"})),
        (
            "obs-score",
            json!({"value": 7, "system": "http://unitsofmeasure.org", "code": "{score}"}),
        ),
    ];
    let search = |harness: &Harness, query: &str| {
        let bundle = apply(
            harness,
            "Observation/search",
            json!({"value-quantity": query}),
        );
        let mut ids = matched_ids(&bundle);
        ids.sort();
        ids
    };
    let check = |harness: &Harness| {
        let ucum = "|http://unitsofmeasure.org|";
        assert_eq!(search(harness, &format!("gt80{ucum}kg")), ["obs-ucum"]);
        assert_eq!(search(harness, "gt80||kg"), ["obs-text", "obs-ucum"]);
        assert_eq!(
            search(harness, &format!("gt5{ucum}{{score}}")),
            ["obs-score"]
        );
    };
    let new_keys;
    {
        let persistence = SqlitePersistence::open(&path).unwrap();
        let db = Database::open(Arc::new(persistence.clone())).unwrap();
        let harness = Harness {
            store: persistence,
            db,
            catalog: std::sync::RwLock::new(Catalog::empty()),
        };
        install_package_dir(&harness.store, &harness.db, &harness.catalog, r4_dir()).unwrap();
        for (id, amount) in &amounts {
            let resource = json!({"resourceType": "Observation", "id": id, "status": "final",
                "code": {"coding": [{"system": "http://loinc.org", "code": "29463-7"}]},
                "valueQuantity": amount});
            apply(
                &harness,
                "Observation/create",
                json!({"resource": resource}),
            );
        }
        check(&harness);
        new_keys = quantity_keys(&rusqlite::Connection::open(&path).unwrap());
    }
    // What the release before left: the value with no system in grams, the score under its code,
    // schema version 11, and nothing owed.
    {
        let connection = rusqlite::Connection::open(&path).unwrap();
        for (id, code, value) in [
            ("obs-text", "\u{1}g", 85000.0),
            ("obs-score", "{score}", 7.0),
        ] {
            let updated = connection
                .execute(
                    "UPDATE indexes SET key = ?1 WHERE index_id = ?2 AND document_id = ?3",
                    rusqlite::params![
                        refhir_types::quantity_key(code, value, id),
                        b"Observation/value-quantity".as_slice(),
                        id.as_bytes(),
                    ],
                )
                .unwrap();
            assert_eq!(updated, 1, "{id} had one quantity key");
        }
        assert_ne!(quantity_keys(&connection), new_keys);
        connection
            .execute_batch(
                "DELETE FROM schema_migrations WHERE version >= 12; \
                 DELETE FROM index_backfills; DELETE FROM backfill_parameter;",
            )
            .unwrap();
    }

    let persistence = SqlitePersistence::open(&path).unwrap();
    let db = Database::open(Arc::new(persistence.clone())).unwrap();
    let (loaded, _) = Catalog::open_consistent(&persistence, CatalogClock::Latest).unwrap();
    let harness = Harness {
        store: persistence,
        db,
        catalog: std::sync::RwLock::new(loaded),
    };
    assert!(harness
        .catalog
        .read()
        .unwrap()
        .get("Observation")
        .unwrap()
        .ready_param("value-quantity")
        .is_none());
    run_backfills(&harness.store, &harness.db, &harness.catalog).unwrap();
    assert!(!harness.catalog.read().unwrap().has_pending_parameters());
    check(&harness);
    let connection = rusqlite::Connection::open(&path).unwrap();
    assert_eq!(quantity_keys(&connection), new_keys, "an old key was left");
    drop(harness);
    remove();
}

/// The live keys of the composite index of a code and a value, as `(document id, key)`.
fn composite_keys(connection: &rusqlite::Connection) -> Vec<(String, Vec<u8>)> {
    let mut statement = connection
        .prepare(
            "SELECT document_id, key FROM indexes i WHERE index_id = ?1 AND deleted = 0 \
             AND ts = (SELECT max(ts) FROM indexes j WHERE j.index_id = i.index_id AND j.key = i.key) \
             ORDER BY document_id, key",
        )
        .unwrap();
    statement
        .query_map([b"Observation/code-value-quantity".as_slice()], |row| {
            let id: Vec<u8> = row.get(0)?;
            Ok((String::from_utf8(id).unwrap(), row.get(1)?))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

#[test]
fn a_database_made_before_unit_pair_keys_has_its_composite_index_rebuilt_when_the_new_release_starts(
) {
    use crate::catalog::CatalogClock;

    let path = std::env::temp_dir().join(format!(
        "refhir-composite-units-{}-{:?}.sqlite",
        std::process::id(),
        std::thread::current().id()
    ));
    let remove = || {
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    };
    remove();
    const UCUM: &str = "http://unitsofmeasure.org";
    let amounts = [
        ("obs-ucum", 81.0, Some(UCUM)),
        ("obs-example", 83.0, Some("http://example.org")),
        ("obs-text", 85.0, None),
    ];
    let search = |harness: &Harness, query: &str| {
        let bundle = apply(
            harness,
            "Observation/search",
            json!({"code-value-quantity": query}),
        );
        let mut ids = matched_ids(&bundle);
        ids.sort();
        ids
    };
    let check = |harness: &Harness| {
        let weight = "http://loinc.org|29463-7";
        assert_eq!(
            search(harness, &format!("{weight}$gt80|{UCUM}|kg")),
            ["obs-ucum"]
        );
        assert_eq!(
            search(harness, &format!("{weight}$gt80|http://example.org|kg")),
            ["obs-example"]
        );
        assert_eq!(
            search(harness, &format!("{weight}$gt80")),
            ["obs-example", "obs-text", "obs-ucum"]
        );
    };
    let new_keys;
    {
        let persistence = SqlitePersistence::open(&path).unwrap();
        let db = Database::open(Arc::new(persistence.clone())).unwrap();
        let harness = Harness {
            store: persistence,
            db,
            catalog: std::sync::RwLock::new(Catalog::empty()),
        };
        install_package_dir(&harness.store, &harness.db, &harness.catalog, r4_dir()).unwrap();
        for (id, value, system) in &amounts {
            let amount = match system {
                Some(system) => json!({"value": value, "system": system, "code": "kg"}),
                None => json!({"value": value, "unit": "kg"}),
            };
            let resource = json!({"resourceType": "Observation", "id": id, "status": "final",
                "code": {"coding": [{"system": "http://loinc.org", "code": "29463-7"}]},
                "valueQuantity": amount});
            apply(
                &harness,
                "Observation/create",
                json!({"resource": resource}),
            );
        }
        check(&harness);
        new_keys = composite_keys(&rusqlite::Connection::open(&path).unwrap());
    }
    // What the release before left: no key under a token and a unit, schema version 12, and
    // nothing owed.
    {
        let connection = rusqlite::Connection::open(&path).unwrap();
        for (id, value, system) in &amounts {
            let Some(system) = system else {
                continue;
            };
            let unit = format!("http://loinc.org|29463-7\u{1}{system}\u{1}kg");
            let key = refhir_types::pair_key(&unit, &refhir_types::number_key(*value, id));
            let deleted = connection
                .execute(
                    "DELETE FROM indexes WHERE index_id = ?1 AND key = ?2",
                    rusqlite::params![b"Observation/code-value-quantity".as_slice(), key],
                )
                .unwrap();
            assert_eq!(deleted, 1, "{id} had a key under {unit}");
        }
        assert_ne!(composite_keys(&connection), new_keys);
        connection
            .execute_batch(
                "DELETE FROM schema_migrations WHERE version >= 13; \
                 DELETE FROM index_backfills; DELETE FROM backfill_parameter;",
            )
            .unwrap();
    }

    let persistence = SqlitePersistence::open(&path).unwrap();
    let db = Database::open(Arc::new(persistence.clone())).unwrap();
    let (loaded, _) = Catalog::open_consistent(&persistence, CatalogClock::Latest).unwrap();
    let harness = Harness {
        store: persistence,
        db,
        catalog: std::sync::RwLock::new(loaded),
    };
    assert!(harness
        .catalog
        .read()
        .unwrap()
        .get("Observation")
        .unwrap()
        .ready_param("code-value-quantity")
        .is_none());
    run_backfills(&harness.store, &harness.db, &harness.catalog).unwrap();
    assert!(!harness.catalog.read().unwrap().has_pending_parameters());
    check(&harness);
    let connection = rusqlite::Connection::open(&path).unwrap();
    assert_eq!(composite_keys(&connection), new_keys, "a key is missing");
    drop(harness);
    remove();
}
