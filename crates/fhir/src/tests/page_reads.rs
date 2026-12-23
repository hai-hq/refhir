//! What a small page of a search asks of storage does not grow with the page.
//!
//! When the index range decides the whole search, the ids are listed first and then the documents
//! of the page are read by id. Each call to the store is a round trip on Postgres, and a page used
//! to make one for each document. So did a `_revinclude:iterate`, for each document it added.

use std::sync::atomic::Ordering;
use std::sync::{Arc, RwLock};

use refhir_database::Database;
use refhir_sqlite::SqlitePersistence;
use serde_json::{json, Value};

use super::bundle_reads::{bundle, Counting};
use crate::catalog::Catalog;
use crate::package::{install_package_dir, minir4_dir};
use crate::run::run;

/// Runs `test` with a way to call an operation that returns its result and how many times it read
/// storage.
fn counted(test: impl FnOnce(&dyn Fn(&str, Value) -> (Value, usize))) {
    let store = SqlitePersistence::open_in_memory().unwrap();
    let counting = Counting {
        store: store.clone(),
        reads: Arc::default(),
        writes: Arc::default(),
    };
    let db = Database::open(Arc::new(counting.clone())).unwrap();
    let catalog = RwLock::new(Catalog::empty());
    install_package_dir(&store, &db, &catalog, minir4_dir()).unwrap();
    catalog.write().unwrap().set_update_create(true);
    let catalog = catalog.read().unwrap();
    test(&|path, args| {
        let before = counting.reads.load(Ordering::SeqCst);
        let value = run(&db, &catalog, path, &args).expect(path).value;
        (value, counting.reads.load(Ordering::SeqCst) - before)
    });
}

#[test]
fn a_page_reads_storage_the_same_number_of_times_whatever_its_size() {
    counted(|call| {
        for n in 0..120 {
            let resource = json!({
                "resourceType": "Patient", "id": format!("p{n}"), "active": true
            });
            call("Patient/create", json!({ "resource": resource }));
        }

        // The ids of the range, then the documents of the page. A page with no documents reads none.
        for (controls, on_page, reads) in [
            (json!({"_count": "1"}), 1, 2),
            (json!({"_count": "10"}), 10, 2),
            (json!({"_count": "100"}), 100, 2),
            (json!({"_count": "100", "_offset": "100"}), 20, 2),
            (json!({"_count": "100", "_total": "none"}), 100, 2),
            (json!({"_count": "10", "_offset": "500"}), 0, 1),
            (json!({"_summary": "count"}), 0, 1),
        ] {
            let mut args = controls;
            args["active"] = json!("true");
            let (bundle, made) = call("Patient/search", args.clone());
            let entries = bundle["entry"].as_array().map_or(0, Vec::len);
            assert_eq!((entries, made), (on_page, reads), "{args}");
        }
    });
}

/// The rule names the type it follows from, so it asks what refers to the Patient and nothing
/// else. The rows of that range are one read and their documents another.
#[test]
fn a_reverse_iterate_rule_reads_storage_the_same_number_of_times_whatever_it_adds() {
    counted(|call| {
        let mut reads = Vec::new();
        for (tag, n) in [("small", 5), ("large", 200)] {
            let bundle = bundle(tag, n);
            call("Bundle/transaction", json!({ "resource": bundle }));
            let args = json!({
                "_id": format!("{tag}-patient"),
                "_revinclude:iterate": "Observation:subject:Patient"
            });
            let (found, made) = call("Patient/search", args);
            let entries = found["entry"].as_array().unwrap();
            assert_eq!(entries.len(), n + 1, "{tag}");
            reads.push(made);
        }
        assert_eq!(reads[0], reads[1], "reads for 5 and for 200 added");
    });
}
