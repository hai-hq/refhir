//! What a small page of a search asks of storage does not grow with the page.
//!
//! When the index range decides the whole search, the ids are listed first and then the documents
//! of the page are read by id. Each call to the store is a round trip on Postgres, and a page used
//! to make one for each document.

use std::sync::atomic::Ordering;
use std::sync::{Arc, RwLock};

use refhir_database::Database;
use refhir_sqlite::SqlitePersistence;
use serde_json::{json, Value};

use super::bundle_reads::Counting;
use crate::catalog::Catalog;
use crate::package::{install_package_dir, minir4_dir};
use crate::run::run;

#[test]
fn a_page_reads_storage_the_same_number_of_times_whatever_its_size() {
    let store = SqlitePersistence::open_in_memory().unwrap();
    let counting = Counting {
        store: store.clone(),
        reads: Arc::default(),
        writes: Arc::default(),
    };
    let db = Database::open(Arc::new(counting.clone())).unwrap();
    let catalog = RwLock::new(Catalog::empty());
    install_package_dir(&store, &db, &catalog, minir4_dir()).unwrap();
    let catalog = catalog.read().unwrap();
    let call = |path: &str, args: Value| run(&db, &catalog, path, &args).expect(path).value;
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
        let before = counting.reads.load(Ordering::SeqCst);
        let bundle = call("Patient/search", args.clone());
        let made = counting.reads.load(Ordering::SeqCst) - before;
        let entries = bundle["entry"].as_array().map_or(0, Vec::len);
        assert_eq!((entries, made), (on_page, reads), "{args}");
    }
}
