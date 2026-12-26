//! The work one Synthea Bundle costs, on a small and on a larger database.
//!
//! Not a benchmark: it counts what storage and the committer did, not how long it took. Run it
//! by hand on the bench's XS data set:
//!
//! ```text
//! REFHIR_INGEST_XS=bench/data/sets/XS REFHIR_INGEST_COPIES=10 \
//!   cargo test -p refhir-fhir --release ingest_work -- --ignored --nocapture
//! ```

use std::path::{Path, PathBuf};
use std::sync::Arc;

use refhir_database::Database;
use refhir_persistence::work::{self, Work};
use refhir_sqlite::SqlitePersistence;
use serde_json::{json, Value};

use crate::catalog::Catalog;
use crate::package::{install_package_dir, r4_dir};
use crate::run::run;

fn bundles(dir: &Path) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let mut shared = Vec::new();
    let mut patients = Vec::new();
    for shard in std::fs::read_dir(dir).unwrap().flatten() {
        let fhir = shard.path().join("fhir");
        if !fhir.is_dir() {
            continue;
        }
        for file in std::fs::read_dir(fhir).unwrap().flatten() {
            let path = file.path();
            let name = path.file_name().unwrap().to_string_lossy().to_string();
            if name.starts_with("hospitalInformation")
                || name.starts_with("practitionerInformation")
            {
                shared.push(path);
            } else if name.ends_with(".json") {
                patients.push(path);
            }
        }
    }
    shared.sort();
    patients.sort();
    (shared, patients)
}

fn post(db: &Database, catalog: &Catalog, path: &Path) -> Work {
    let bundle: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let op = match bundle["type"].as_str() {
        Some("batch") => "Bundle/batch",
        _ => "Bundle/transaction",
    };
    let before = work::snapshot();
    let result = run(db, catalog, op, &json!({"resource": bundle})).expect("bundle");
    let done = work::snapshot() - before;
    for entry in result.value["entry"].as_array().into_iter().flatten() {
        let status = entry["response"]["status"].as_str().unwrap_or("");
        assert!(status.starts_with('2'), "{}: {entry}", path.display());
    }
    done
}

fn row(label: &str, entries: usize, work: &Work) {
    println!(
        "| {label} | {entries} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
        work.calls,
        work.documents_read,
        work.index_rows_read,
        work.index_rows_counted,
        work.documents_written,
        work.index_rows_written,
        work.read_intervals,
        work.keys_checked,
        work.pages_read,
        work.pages_written,
    );
}

#[test]
#[ignore = "needs the bench XS data set: REFHIR_INGEST_XS"]
fn ingest_work() {
    let Ok(xs) = std::env::var("REFHIR_INGEST_XS") else {
        return;
    };
    let copies: usize = std::env::var("REFHIR_INGEST_COPIES")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(5);
    let scratch = std::env::var("REFHIR_INGEST_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir());
    let path = scratch.join(format!("ingest-work-{}.sqlite", std::process::id()));
    let store = SqlitePersistence::open(&path).unwrap();
    let db = Database::open(Arc::new(store.clone())).unwrap();
    let catalog = std::sync::RwLock::new(Catalog::empty());
    install_package_dir(&store, &db, &catalog, r4_dir()).unwrap();
    let catalog = catalog.read().unwrap();

    let (shared, patients) = bundles(Path::new(&xs));
    for path in &shared {
        post(&db, &catalog, path);
    }
    // The probes: the smallest patient Bundles, posted again at each size.
    let mut by_size: Vec<(u64, &PathBuf)> = patients
        .iter()
        .map(|path| (std::fs::metadata(path).unwrap().len(), path))
        .collect();
    by_size.sort();
    let probes: Vec<&PathBuf> = by_size.iter().take(3).map(|(_, path)| *path).collect();
    let entries: Vec<usize> = probes
        .iter()
        .map(|path| {
            let bundle: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
            bundle["entry"].as_array().map_or(0, Vec::len)
        })
        .collect();

    println!(
        "| database | entries | calls | documents read | index rows read | index rows counted | \
         documents written | index rows written | read intervals | keys checked | pages read | \
         pages written |"
    );
    println!("|---|---|---|---|---|---|---|---|---|---|---|---|");
    for copy in 1..=copies {
        for path in &patients {
            post(&db, &catalog, path);
        }
        if copy == 1 || copy == copies {
            for (probe, entries) in probes.iter().zip(&entries) {
                let done = post(&db, &catalog, probe);
                row(&format!("{copy} x XS"), *entries, &done);
            }
        }
    }
    drop(catalog);
    drop(db);
    store.release_writer_lease();
    drop(store);
    for suffix in ["", "-wal", "-shm", ".lock"] {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        let _ = std::fs::remove_file(PathBuf::from(name));
    }
}
