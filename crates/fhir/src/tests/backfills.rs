//! Several backfill jobs for one resource type: they share one pass over it, a pass that stops is
//! taken up where it stopped, and each job makes ready the parameters on its own list alone. The
//! same on SQLite, on a Postgres database, and for a tenant of a shared one.
//!
//! The Postgres cases use databases of their own on the server named by `REFHIR_TEST_POSTGRES_URL`.
//! They are skipped when that is not set, and fail when `REFHIR_REQUIRE_POSTGRES` is.

use std::collections::BTreeMap;
use std::sync::atomic::AtomicUsize;
use std::sync::RwLock;

use postgres::{Client, NoTls};
use refhir_persistence::{
    work, ConflictStrategy, ParamStatus, Persistence, PersistenceIndexEntry, StoredBackfill,
    StoredSearchParameter, TimestampRange,
};
use refhir_postgres::test_support::with_database;
use refhir_postgres::{PostgresPersistence, SharedConnections, SharedOptions};
use refhir_types::{DocumentId, Interval, Timestamp};

use super::takeover::DiesAfter;
use super::*;
use crate::backfill::{run_backfills_within, Limits};
use crate::catalog::CatalogClock;

type Opened = (Arc<dyn ConformanceStore>, Arc<dyn Persistence>);

/// Small enough that every page, window and batch ends many times within thirty patients.
const SMALL: Limits = Limits {
    batch: 4,
    page: 3,
    key_bytes: 400,
};

const PATIENTS: usize = 30;
const INDEXES: [&str; 3] = ["Patient/born", "Patient/called", "Patient/number"];

/// One run of the server on a database.
struct Process {
    store: Arc<dyn ConformanceStore>,
    persistence: Arc<dyn Persistence>,
    db: Database,
    catalog: RwLock<Catalog>,
}

fn start((store, persistence): Opened) -> Process {
    let db = Database::open(persistence.clone()).unwrap();
    let (catalog, _) = Catalog::open_consistent(store.as_ref(), CatalogClock::Latest).unwrap();
    Process {
        store,
        persistence,
        db,
        catalog: RwLock::new(catalog),
    }
}

impl Process {
    fn install(&self, dir: &Path) {
        install_package_dir(self.store.as_ref(), &self.db, &self.catalog, dir).unwrap();
    }

    /// Stores a package whose search parameters then wait for a backfill that nothing has queued.
    fn stage(&self, dir: &Path) {
        stage_package_deferred(self.store.as_ref(), &self.db, &self.catalog, dir)
            .unwrap()
            .expect("the package has pending search parameters");
        publish(self.store.as_ref(), &self.catalog).unwrap();
    }

    fn import_patients(&self) {
        let catalog = self.catalog.read().unwrap();
        for id in ids() {
            let mut body = patient(&id, true, "Ann");
            body["birthDate"] = json!("1990-01-01");
            crate::import_resource(&self.db, &catalog, &body).unwrap();
        }
    }

    /// The live rows of the indexes that the jobs build.
    fn live(&self) -> Vec<(String, Vec<u8>, String)> {
        let mut rows = Vec::new();
        for index in INDEXES {
            let found = self
                .db
                .reader()
                .index_scan_ids(
                    &IndexId::new(index),
                    self.db.latest_ts(),
                    &Interval::all(),
                    Order::Asc,
                    None,
                )
                .unwrap();
            for row in found {
                let id = row.id.id_str().unwrap().to_string();
                rows.push((index.to_string(), row.key, id));
            }
        }
        rows
    }

    /// How many index rows, tombstones too, were written after `ts`.
    fn written_after(&self, ts: Timestamp) -> usize {
        self.persistence
            .load_index_writes(TimestampRange {
                start_inclusive: ts.succ().unwrap(),
                end_exclusive: self.db.latest_ts().succ().unwrap(),
            })
            .unwrap()
            .len()
    }

    fn statuses(&self) -> BTreeMap<String, ParamStatus> {
        let stored = self.store.load_search_parameters().unwrap();
        stored
            .into_iter()
            .filter(|param| INDEXES.contains(&format!("{}/{}", param.base, param.code).as_str()))
            .map(|param| (param.code, param.status))
            .collect()
    }

    fn jobs(&self, ids: &[i64]) -> Vec<StoredBackfill> {
        let stored = self.store.load_backfills().unwrap();
        stored
            .into_iter()
            .filter(|job| ids.contains(&job.id))
            .collect()
    }

    fn package(&self, name: &str) -> i64 {
        let stored = self.store.load_packages().unwrap();
        stored
            .into_iter()
            .find(|package| package.name == name)
            .unwrap()
            .id
    }

    /// Runs the backfills until the store has made `updates` changes to a cursor or finished
    /// `completions` jobs, where the process dies. Returns how many documents it read.
    fn run_until(&self, updates: usize, completions: usize) -> (bool, u64) {
        let store = DiesAfter {
            inner: self.store.clone(),
            updates_left: AtomicUsize::new(updates),
            completions_left: AtomicUsize::new(completions),
        };
        let before = work::snapshot();
        let ran = run_backfills_within(&store, &self.db, &self.catalog, SMALL);
        (ran.is_ok(), (work::snapshot() - before).documents_read)
    }
}

/// The ids in the order of a cursor, which is not the order of the id index: `p10` is before `p2`.
fn ids() -> Vec<String> {
    let mut ids: Vec<String> = (1..=PATIENTS).map(|n| format!("p{n}")).collect();
    ids.sort();
    ids
}

/// A package of search parameters for Patient, each a code, a type and an expression.
fn package(name: &str, parameters: &[[&str; 3]]) -> PathBuf {
    let dir = temp_dir(name);
    let manifest = json!({"name": name, "version": "1.0.0", "fhirVersion": "4.0.1"});
    std::fs::write(dir.join("package.json"), manifest.to_string()).unwrap();
    for [code, kind, expression] in parameters {
        let parameter = json!({
            "resourceType": "SearchParameter", "url": url(code), "name": code, "code": code,
            "status": "active", "base": ["Patient"], "type": kind, "expression": expression
        });
        let file = dir.join(format!("SearchParameter-{code}.json"));
        std::fs::write(file, parameter.to_string()).unwrap();
    }
    dir
}

fn url(code: &str) -> String {
    format!("http://example.org/SearchParameter/{code}")
}

/// A package with two of the parameters, and one with the third.
fn packages() -> [PathBuf; 2] {
    [
        package(
            "example.two",
            &[
                ["born", "date", "Patient.birthDate"],
                ["called", "string", "Patient.name"],
            ],
        ),
        package("example.one", &[["number", "token", "Patient.identifier"]]),
    ]
}

fn jobs_of_one_type_share_a_pass(open: &dyn Fn() -> Opened) {
    let [two, one] = packages();
    let expected = {
        let store = SqlitePersistence::open_in_memory().unwrap();
        let fresh = start((Arc::new(store.clone()), Arc::new(store)));
        for dir in [minir4_dir(), &two, &one] {
            fresh.install(dir);
        }
        fresh.import_patients();
        fresh.live()
    };
    for index in INDEXES {
        let rows = expected.iter().filter(|(of, ..)| of == index).count();
        assert!(rows >= PATIENTS, "{index}: {rows}");
    }

    // The patients are there before the parameters are. Three jobs wait for them: one for each of
    // two parameters of one package, and one for whatever waits of the other.
    let (jobs, queued_at, stale) = {
        let old = start(open());
        old.install(minir4_dir());
        old.import_patients();
        old.stage(&two);
        old.stage(&one);
        // What the definition before this one made of five of them.
        let ts = old.db.latest_ts().succ().unwrap();
        let stale: Vec<PersistenceIndexEntry> = ids()
            .iter()
            .step_by(6)
            .map(|id| PersistenceIndexEntry {
                ts,
                index_id: IndexId::new(INDEXES[0]),
                key: format!("as it was\0{id}").into_bytes(),
                value: Some(DocumentId::new(TabletId::new("Patient"), id.as_bytes())),
            })
            .collect();
        old.persistence
            .write(&[], &stale, ConflictStrategy::Error)
            .unwrap();
        let watermark = ts.to_i64().unwrap();
        let queue = |package: &str, urls: &[String]| {
            old.store
                .insert_backfill(old.package(package), watermark, "Patient", urls)
                .unwrap()
        };
        let jobs = [
            queue("example.two", &[url("born")]),
            queue("example.two", &[url("called")]),
            queue("example.one", &[]),
        ];
        (jobs, ts, stale.len())
    };
    let status = |process: &Process, code: &str| process.statuses()[code];

    // It dies in its third batch, when only the first job's cursor has moved.
    let first = start(open());
    assert_eq!(first.db.latest_ts(), queued_at);
    let (finished, _) = first.run_until(7, usize::MAX);
    assert!(!finished);
    let place = |job: &StoredBackfill| {
        let cursor = job.cursor_id.as_ref().expect("the job has begun");
        ids().iter().position(|id| id == cursor).unwrap()
    };
    let begun = first.jobs(&jobs);
    assert!(begun.iter().all(|job| !job.done));
    assert!(place(&begun[0]) > place(&begun[1]));
    assert_eq!(place(&begun[1]), place(&begun[2]));
    for index in INDEXES {
        let code = index.rsplit('/').next().unwrap();
        assert_eq!(status(&first, code), ParamStatus::Pending, "{code}");
    }
    let behind = place(&begun[1]) + 1;
    drop(first);

    // The next reads what is after the earliest cursor, once for the three jobs. It dies between
    // two of them, and only what the finished one lists is ready.
    let second = start(open());
    let (finished, read) = second.run_until(usize::MAX, 1);
    assert!(!finished);
    assert_eq!(read as usize, PATIENTS - behind);
    let done: Vec<bool> = second.jobs(&jobs).iter().map(|job| job.done).collect();
    assert_eq!(done, [true, false, false]);
    assert_eq!(status(&second, "born"), ParamStatus::Ready);
    assert_eq!(status(&second, "called"), ParamStatus::Pending);
    assert_eq!(status(&second, "number"), ParamStatus::Pending);
    drop(second);

    // Nothing is left to read for the others.
    let third = start(open());
    assert_eq!(third.run_until(usize::MAX, usize::MAX), (true, 0));
    assert!(third.jobs(&jobs).iter().all(|job| job.done));
    assert!(!third.catalog.read().unwrap().has_pending_parameters());
    assert_eq!(status(&third, "called"), ParamStatus::Ready);
    assert_eq!(status(&third, "number"), ParamStatus::Ready);

    // The rows are those of a database that always had the parameters, each written once, and what
    // the definition before made is gone.
    assert_eq!(third.live(), expected);
    assert_eq!(third.written_after(queued_at), expected.len() + stale);
    for dir in [two, one] {
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[test]
fn jobs_of_one_type_share_a_pass_on_sqlite() {
    let dir = temp_dir("one-pass");
    let path = dir.join("refhir.sqlite");
    jobs_of_one_type_share_a_pass(&|| {
        let store = SqlitePersistence::open(&path).unwrap();
        (Arc::new(store.clone()), Arc::new(store))
    });
    let _ = std::fs::remove_dir_all(dir);
}

/// A new database on the server the Postgres tests use, or `None` when there is none.
fn postgres_database(tag: &str) -> Option<String> {
    let admin_url = match std::env::var("REFHIR_TEST_POSTGRES_URL") {
        Ok(url) => url,
        Err(_) if std::env::var("REFHIR_REQUIRE_POSTGRES").is_ok() => {
            panic!("REFHIR_REQUIRE_POSTGRES is set but REFHIR_TEST_POSTGRES_URL is not")
        }
        Err(_) => {
            eprintln!("REFHIR_TEST_POSTGRES_URL unset, skipping the Postgres backfill tests");
            return None;
        }
    };
    let name = format!("refhir_backfills_{tag}_{}", std::process::id());
    let mut admin = Client::connect(&admin_url, NoTls).expect("admin connection");
    for statement in ["DROP DATABASE IF EXISTS", "CREATE DATABASE"] {
        admin.batch_execute(&format!("{statement} {name}")).unwrap();
    }
    Some(with_database(&admin_url, &name))
}

#[test]
fn jobs_of_one_type_share_a_pass_on_postgres() {
    let Some(url) = postgres_database("one") else {
        return;
    };
    jobs_of_one_type_share_a_pass(&|| {
        let store = PostgresPersistence::connect(&url).unwrap();
        (Arc::new(store.clone()), Arc::new(store))
    });
}

#[test]
fn jobs_of_one_type_share_a_pass_for_a_tenant_and_leave_the_others_alone() {
    let Some(url) = postgres_database("tenants") else {
        return;
    };
    for name in ["a", "b"] {
        refhir_postgres::create_tenant(&url, name).unwrap();
    }
    let options = SharedOptions {
        pool_size: 4,
        create_schema: false,
    };
    let shared = SharedConnections::connect(&url, &options).unwrap();
    let open = |name: &str| -> Opened {
        let store = PostgresPersistence::open_tenant(&shared, name, 2).unwrap();
        (Arc::new(store.clone()), Arc::new(store))
    };
    // The same patients, and a parameter that waits in both.
    let other = start(open("b"));
    other.install(minir4_dir());
    other.import_patients();
    let [two, one] = packages();
    other.stage(&two);
    let latest = other.db.latest_ts();

    jobs_of_one_type_share_a_pass(&|| open("a"));

    let other = start(open("b"));
    assert_eq!(other.db.latest_ts(), latest);
    assert!(other.live().is_empty());
    assert_eq!(other.statuses()["born"], ParamStatus::Pending);
    for dir in [two, one] {
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// A newer writer has claimed one of the jobs of a type. This process is the stale one: it writes
/// nothing, for the jobs that nobody claimed either.
#[test]
fn a_stale_primary_is_refused_before_it_writes_for_any_job_of_the_type() {
    let dir = temp_dir("stale");
    let path = dir.join("refhir.sqlite");
    let store = SqlitePersistence::open(&path).unwrap();
    let stale = start((Arc::new(store.clone()), Arc::new(store)));
    stale.install(minir4_dir());
    stale.import_patients();
    let [two, one] = packages();
    stale.stage(&two);
    let package = stale.package("example.two");
    let watermark = stale.db.latest_ts().to_i64().unwrap();
    let jobs = [(); 2].map(|()| {
        stale
            .store
            .insert_backfill(package, watermark, "Patient", &[])
            .unwrap()
    });
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute(
            "UPDATE index_backfills SET claimed_epoch = 9 WHERE id = ?1",
            [jobs[1]],
        )
        .unwrap();

    let latest = stale.db.latest_ts();
    let refused = run_backfills(stale.store.as_ref(), &stale.db, &stale.catalog);
    assert!(refused.is_err());
    assert_eq!(stale.db.latest_ts(), latest);
    assert!(stale.live().is_empty());
    assert!(stale.jobs(&jobs).iter().all(|job| job.cursor_id.is_none()));
    drop(stale);
    for dir in [dir, two, one] {
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// A package that means nothing without `minir4_dir`: a composite search parameter on Observation
/// whose components are parameters of that package, and two on every `DomainResource`, whose types
/// are in it. Patient has an `active` of its own there.
fn dependent_package() -> PathBuf {
    let dir = package("example.dependent", &[]);
    for code in ["label", "active"] {
        let parameter = json!({
            "resourceType": "SearchParameter", "url": url(code), "name": code, "code": code,
            "status": "active", "base": ["DomainResource"], "type": "token",
            "expression": "Patient.identifier | Observation.code"
        });
        let file = dir.join(format!("SearchParameter-{code}.json"));
        std::fs::write(file, parameter.to_string()).unwrap();
    }
    let component = |parameter: &str, expression: &str| {
        json!({
            "definition": format!("http://hl7.org/fhir/SearchParameter/{parameter}"),
            "expression": expression
        })
    };
    let parameter = json!({
        "resourceType": "SearchParameter", "url": url("code-date"), "name": "code-date",
        "code": "code-date", "status": "active", "base": ["Observation"], "type": "composite",
        "expression": "Observation", "component": [
            component("Observation-code", "code"),
            component("clinical-date", "effectiveDateTime")
        ]
    });
    let file = dir.join("SearchParameter-code-date.json");
    std::fs::write(file, parameter.to_string()).unwrap();
    dir
}

/// The search parameters of a package that depends on another are searched whichever of the two
/// comes first, and in a database that an older release left as the package alone makes it. `open`
/// gives a database of its own for each name.
fn a_package_uses_what_is_in_another(open: &dyn Fn(&str) -> Opened) -> Vec<Process> {
    let dependent = dependent_package();
    let import = |process: &Process| {
        let catalog = process.catalog.read().unwrap();
        crate::import_resource(&process.db, &catalog, &patient("p1", true, "Ann")).unwrap();
        for (id, code, date) in [
            ("o1", "a", "2020-01-01"),
            ("o2", "a", "2021-01-01"),
            ("o3", "b", "2020-01-01"),
        ] {
            let body = json!({
                "resourceType": "Observation", "id": id, "status": "final",
                "code": {"coding": [{"system": "http://example.org/codes", "code": code}]},
                "subject": {"reference": "Patient/p1"}, "effectiveDateTime": date
            });
            crate::import_resource(&process.db, &catalog, &body).unwrap();
        }
    };
    let status = |process: &Process| {
        let stored = process.store.load_search_parameters().unwrap();
        let of = |param: &&StoredSearchParameter| param.code == "code-date";
        stored.iter().find(of).unwrap().status
    };
    let assert_found = |process: &Process, case: &str| {
        let catalog = process.catalog.read().unwrap();
        assert!(!catalog.has_pending_parameters(), "{case}");
        let on_date = "http://example.org/codes|a$2020-01-01";
        for (type_name, code, value, found) in [
            ("Observation", "code-date", on_date, "o1"),
            ("Observation", "label", "http://example.org/codes|b", "o3"),
            ("Observation", "active", "http://example.org/codes|b", "o3"),
            ("Patient", "label", "http://hospital.example|mrn-p1", "p1"),
            ("Patient", "active", "true", "p1"),
        ] {
            let case = format!("{case}: {type_name}?{code}={value}");
            let path = format!("{type_name}/search");
            let bundle = run(&process.db, &catalog, &path, &json!({ code: value }))
                .unwrap_or_else(|err| panic!("{case}: {err:?}"))
                .value;
            assert_eq!(bundle["total"], 1, "{case}: {bundle}");
            assert_eq!(bundle["entry"][0]["resource"]["id"], found, "{case}");
        }
    };

    let last = start(open("last"));
    last.install(minir4_dir());
    import(&last);
    last.install(&dependent);
    assert_found(&last, "the package that depends comes last");

    let first = start(open("first"));
    first.install(&dependent);
    assert_eq!(status(&first), ParamStatus::Unsupported);
    first.install(minir4_dir());
    import(&first);
    assert_found(&first, "the package that depends comes first");

    // What a release before this one left: nothing looked at the package after it was stored.
    let old = start(open("old"));
    old.install(minir4_dir());
    import(&old);
    stage_package_dir(old.store.as_ref(), &old.db, &old.catalog, &dependent).unwrap();
    assert_eq!(status(&old), ParamStatus::Unsupported);
    drop(old);
    let upgraded = start(open("old"));
    run_backfills(upgraded.store.as_ref(), &upgraded.db, &upgraded.catalog).unwrap();
    assert_found(&upgraded, "an older release stored it");

    // The version that is replaced takes none of the index with it.
    let manifest = json!({
        "name": "example.dependent", "version": "1.1.0", "fhirVersion": "4.0.1"
    });
    std::fs::write(dependent.join("package.json"), manifest.to_string()).unwrap();
    first.install(&dependent);
    collect_superseded(first.store.as_ref(), &first.db, &first.catalog);
    assert_eq!(first.store.load_packages().unwrap().len(), 2);
    assert_found(&first, "a newer version of the package that depends");

    let _ = std::fs::remove_dir_all(dependent);
    vec![last, first, upgraded]
}

#[test]
fn a_package_uses_what_is_in_another_on_sqlite() {
    let dir = temp_dir("composite");
    a_package_uses_what_is_in_another(&|name| {
        let store = SqlitePersistence::open(&dir.join(format!("{name}.sqlite"))).unwrap();
        (Arc::new(store.clone()), Arc::new(store))
    });
    let _ = std::fs::remove_dir_all(dir);
}

/// The copy of the package that the tenants share is what the package alone makes it. Each tenant
/// has it as its own packages complete it, and two that have the same still share a catalog.
#[test]
fn a_package_uses_what_is_in_another_for_each_tenant() {
    let Some(url) = postgres_database("composite") else {
        return;
    };
    for name in ["last", "first", "old", "alone"] {
        refhir_postgres::create_tenant(&url, name).unwrap();
    }
    let options = SharedOptions {
        pool_size: 4,
        create_schema: false,
    };
    let shared = SharedConnections::connect(&url, &options).unwrap();
    let open = |name: &str| -> Opened {
        let store = PostgresPersistence::open_tenant(&shared, name, 2).unwrap();
        (Arc::new(store.clone()), Arc::new(store))
    };
    let tenants = a_package_uses_what_is_in_another(&open);

    let dependent = dependent_package();
    let alone = start(open("alone"));
    alone.install(&dependent);
    let stored = alone.store.load_search_parameters().unwrap();
    let mut stored: Vec<_> = stored
        .iter()
        .map(|param| (param.code.as_str(), param.base.as_str(), param.status))
        .collect();
    stored.sort_by_key(|(code, ..)| *code);
    assert_eq!(
        stored,
        [
            ("active", "DomainResource", ParamStatus::Ready),
            ("code-date", "Observation", ParamStatus::Unsupported),
            ("label", "DomainResource", ParamStatus::Ready),
        ]
    );

    let [last, _, upgraded] = &tenants[..] else {
        panic!("three tenants");
    };
    for tenant in [last, upgraded] {
        assert!(crate::share_catalog(tenant.store.as_ref(), &tenant.catalog).unwrap());
    }
    let (last, upgraded) = (
        last.catalog.read().unwrap(),
        upgraded.catalog.read().unwrap(),
    );
    assert!(last.shares_definitions_with(&upgraded));
    let _ = std::fs::remove_dir_all(dependent);
}
