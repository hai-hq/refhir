//! A package installed for two tenants of one Postgres database is stored once: one prepared
//! ahead of time, and one installed from a directory.
//!
//! Against a database of its own on the server named by `REFHIR_TEST_POSTGRES_URL`, which is
//! skipped when that is not set (and fails when `REFHIR_REQUIRE_POSTGRES` is).

use std::path::Path;
use std::sync::{Arc, RwLock};

use postgres::{Client, NoTls};
use refhir_database::Database;
use refhir_fhir::{
    install_packages, install_prepared, minir4_dir, share_catalog, write_prepared, Catalog,
    ConformanceStore, FhirError, PackageFetcher,
};
use refhir_postgres::{ConnectOptions, PostgresPersistence, SharedConnections, SharedOptions};
use serde_json::json;

struct NoNetwork;

impl PackageFetcher for NoNetwork {
    fn fetch(&self, name: &str, version: &str, _dest: &Path) -> Result<(), FhirError> {
        panic!("{name}@{version} was fetched, and nothing here may fetch");
    }
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

use refhir_postgres::test_support::with_database as database_url;

fn count(url: &str, sql: &str) -> i64 {
    Client::connect(url, NoTls)
        .unwrap()
        .query_one(sql, &[])
        .unwrap()
        .get(0)
}

struct Started {
    store: PostgresPersistence,
    db: Arc<Database>,
    catalog: RwLock<Catalog>,
}

fn start(url: &str, tenant: &str) -> Started {
    let store = PostgresPersistence::connect_with(
        url,
        &ConnectOptions {
            pool_size: 2,
            tenant: Some(tenant.to_string()),
            ..ConnectOptions::default()
        },
    )
    .unwrap();
    let db = Arc::new(Database::open(Arc::new(store.clone())).unwrap());
    Started {
        store,
        db,
        catalog: RwLock::new(Catalog::empty()),
    }
}

fn admin_url() -> Option<String> {
    match std::env::var("REFHIR_TEST_POSTGRES_URL") {
        Ok(url) => Some(url),
        Err(_) if std::env::var("REFHIR_REQUIRE_POSTGRES").is_ok() => {
            panic!("REFHIR_REQUIRE_POSTGRES is set but REFHIR_TEST_POSTGRES_URL is not")
        }
        Err(_) => {
            eprintln!("REFHIR_TEST_POSTGRES_URL unset, skipping the shared catalog test");
            None
        }
    }
}

#[test]
fn a_second_tenant_is_given_the_packages_the_first_installed() {
    let Some(admin_url) = admin_url() else {
        return;
    };
    let scratch =
        std::env::temp_dir().join(format!("refhir-shared-catalog-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&scratch);
    // The fixture, marked as downloaded from a registry: it has a source digest.
    let package = scratch.join("package");
    copy_dir(minir4_dir(), &package);
    std::fs::write(package.join(".complete"), "ab".repeat(32)).unwrap();
    let bundle = scratch.join("packages.bundle");
    let names = write_prepared(
        &bundle,
        &[package.to_str().unwrap().to_string()],
        &NoNetwork,
        &scratch.join("cache"),
    )
    .unwrap();
    let specs: Vec<&str> = names.iter().map(String::as_str).collect();

    let database = format!("refhir_shared_catalog_{}", std::process::id());
    let mut admin = Client::connect(&admin_url, NoTls).expect("admin connection");
    admin
        .batch_execute(&format!("DROP DATABASE IF EXISTS {database}"))
        .unwrap();
    admin
        .batch_execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    let url = database_url(&admin_url, &database);
    for tenant in ["a", "b"] {
        refhir_postgres::create_tenant(&url, tenant).unwrap();
    }

    let a = start(&url, "a");
    a.catalog.write().unwrap().set_rebuild_in_place(true);
    let installed = install_prepared(&a.store, &a.db, &a.catalog, &bundle, &specs).unwrap();
    assert_eq!(installed, Some(names.len()));
    let shared_definitions = count(
        &url,
        "SELECT count(*) FROM structure_definitions WHERE instance_id = 0",
    );
    assert!(
        shared_definitions > 0,
        "the first tenant builds the shared copy"
    );
    assert_eq!(
        count(
            &url,
            "SELECT count(*) FROM structure_definitions WHERE instance_id <> 0"
        ),
        0
    );

    // The second tenant is given the packages: no definition or terminology is stored for it, and
    // what is stored is its own search parameters and expansions.
    let terminology_before = count(&url, "SELECT count(*) FROM terminology");
    let packages_before = count(&url, "SELECT count(*) FROM packages");
    let b = start(&url, "b");
    b.catalog.write().unwrap().set_rebuild_in_place(true);
    let installed = install_prepared(&b.store, &b.db, &b.catalog, &bundle, &specs).unwrap();
    assert_eq!(installed, Some(names.len()));
    assert_eq!(
        count(&url, "SELECT count(*) FROM structure_definitions"),
        shared_definitions,
        "the second tenant stored definitions of its own"
    );
    assert_eq!(
        count(&url, "SELECT count(*) FROM terminology"),
        terminology_before
    );
    assert_eq!(
        count(&url, "SELECT count(*) FROM packages"),
        packages_before,
        "the second tenant stored a package of its own"
    );
    assert_eq!(
        count(
            &url,
            "SELECT count(*) FROM tenant_packages WHERE instance_id > 0"
        ),
        2 * names.len() as i64
    );

    // Both tenants serve the same catalog, with their search indexes ready.
    for tenant in [&a, &b] {
        let packages = tenant.store.load_packages().unwrap();
        assert_eq!(packages.len(), names.len());
        let ready = tenant.store.load_search_parameters().unwrap();
        assert!(!ready.is_empty());
        assert!(
            ready
                .iter()
                .all(|row| row.status == refhir_persistence::ParamStatus::Ready),
            "a tenant's search parameters wait for an index nothing is building"
        );
        let whole = Catalog::open_whole(&tenant.store).unwrap();
        assert!(whole.get("Patient").is_ok());
    }
    let rows = |store: &PostgresPersistence| -> Vec<(String, String)> {
        store
            .load_structure_definitions()
            .unwrap()
            .into_iter()
            .map(|row| (row.url, row.json))
            .collect()
    };
    assert_eq!(rows(&a.store), rows(&b.store));

    drop((a, b));
    let _ = admin.batch_execute(&format!("DROP DATABASE IF EXISTS {database} WITH (FORCE)"));
    let _ = std::fs::remove_dir_all(scratch);
}

const TERMS: &str = "http://example.org/terms";
const TERMS_VS: &str = "http://example.org/terms/vs";

/// A package of terminology alone, as a classification such as ICD is: a code system with a
/// hierarchy, and a value set of all of it. `display` is what the child code is called.
fn terms_package(dir: &Path, display: &str) {
    std::fs::create_dir_all(dir).unwrap();
    let write = |name: &str, value: serde_json::Value| {
        std::fs::write(dir.join(name), value.to_string()).unwrap();
    };
    write(
        "package.json",
        json!({"name": "example.terms", "version": "1.0.0", "fhirVersions": ["4.0.1"]}),
    );
    write(
        "CodeSystem-terms.json",
        json!({
            "resourceType": "CodeSystem", "url": TERMS, "version": "1", "status": "active",
            "content": "complete", "hierarchyMeaning": "is-a",
            "property": [{"code": "notSelectable", "type": "boolean"}],
            "concept": [{
                "code": "A", "display": "Group A",
                "property": [{"code": "notSelectable", "valueBoolean": true}],
                "concept": [{"code": "A1", "display": display}]
            }]
        }),
    );
    write(
        "ValueSet-terms.json",
        json!({
            "resourceType": "ValueSet", "url": TERMS_VS, "status": "active",
            "compose": {"include": [{"system": TERMS}]}
        }),
    );
}

struct Shared {
    store: PostgresPersistence,
    db: Arc<Database>,
    catalog: RwLock<Catalog>,
}

fn shared_tenant(shared: &Arc<SharedConnections>, name: &str) -> Shared {
    let store = PostgresPersistence::open_tenant(shared, name, 2).unwrap();
    let db = Arc::new(Database::open(Arc::new(store.clone())).unwrap());
    Shared {
        store,
        db,
        catalog: RwLock::new(Catalog::empty()),
    }
}

/// What the terminology operations answer for the package's code system and value set.
fn answers(catalog: &Catalog) -> Vec<serde_json::Value> {
    let terms = catalog.terms();
    vec![
        terms.lookup(TERMS, None, "A1").unwrap_or_default(),
        terms.validate_code_as(None, Some(TERMS), None, "A1", None, Some(false)),
        terms.validate_code_as(None, Some(TERMS), None, "A", None, Some(false)),
        terms.validate_code_as(Some(TERMS_VS), Some(TERMS), None, "A1", None, None),
        json!(terms.subsumes(TERMS, None, "A", "A1")),
        json!(terms.subsumes(TERMS, None, "A1", "A")),
        terms.expand(TERMS_VS, None).unwrap_or_default(),
    ]
}

fn display_of(catalog: &Catalog) -> String {
    let found = catalog
        .terms()
        .lookup(TERMS, None, "A1")
        .expect("A1 is found");
    found["parameter"]
        .as_array()
        .unwrap()
        .iter()
        .find(|part| part["name"] == "display")
        .and_then(|part| part["valueString"].as_str())
        .unwrap()
        .to_string()
}

#[test]
fn a_package_from_a_directory_is_stored_once_and_its_terminology_answers_alike() {
    let Some(admin_url) = admin_url() else {
        return;
    };
    let scratch = std::env::temp_dir().join(format!("refhir-shared-dir-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&scratch);
    let terms = scratch.join("terms");
    terms_package(&terms, "First child");
    // The same name and version, with other content: a directory edited without a new version.
    let edited = scratch.join("edited");
    terms_package(&edited, "Renamed child");

    let database = format!("refhir_shared_dir_{}", std::process::id());
    let mut admin = Client::connect(&admin_url, NoTls).expect("admin connection");
    admin
        .batch_execute(&format!("DROP DATABASE IF EXISTS {database}"))
        .unwrap();
    admin
        .batch_execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    let url = database_url(&admin_url, &database);
    for name in ["a", "b", "c", "d"] {
        refhir_postgres::create_tenant(&url, name).unwrap();
    }
    let shared = SharedConnections::connect(
        &url,
        &SharedOptions {
            pool_size: 4,
            create_schema: false,
        },
    )
    .unwrap();
    let spec = |dir: &Path| dir.to_str().unwrap().to_string();
    let both = [spec(minir4_dir()), spec(&terms)];

    let a = shared_tenant(&shared, "a");
    let b = shared_tenant(&shared, "b");
    for t in [&a, &b] {
        install_packages(&t.store, &t.db, &t.catalog, &both).unwrap();
    }
    assert_eq!(
        count(
            &url,
            "SELECT count(*) FROM packages WHERE name = 'example.terms' AND instance_id = 0"
        ),
        1,
        "the first tenant builds the shared copy"
    );
    assert_eq!(
        count(
            &url,
            "SELECT count(*) FROM packages WHERE instance_id <> 0 AND name <> 'refhir.local'"
        ),
        0,
        "a tenant stored a package of its own"
    );
    assert_eq!(
        count(
            &url,
            &format!("SELECT count(*) FROM terminology WHERE url LIKE '{TERMS}%'")
        ),
        2,
        "the code system and the value set, once"
    );

    // Both tenants hold one compiled catalog, and it answers as one read whole does.
    for t in [&a, &b] {
        assert!(share_catalog(&t.store, &t.catalog).unwrap());
    }
    assert!(a
        .catalog
        .read()
        .unwrap()
        .shares_definitions_with(&b.catalog.read().unwrap()));
    let whole = answers(&Catalog::open_whole(&b.store).unwrap());
    assert_eq!(whole[0]["resourceType"], "Parameters");
    assert_eq!(whole[1]["parameter"][0]["valueBoolean"], true);
    assert_eq!(
        whole[2]["parameter"][0]["valueBoolean"], false,
        "A is abstract"
    );
    assert_eq!(whole[3]["parameter"][0]["valueBoolean"], true);
    assert_eq!(whole[4], true);
    assert_eq!(whole[5], false);
    assert!(whole[6]["expansion"]["contains"].is_array());
    for t in [&a, &b] {
        assert_eq!(answers(&t.catalog.read().unwrap()), whole);
    }

    // Other content under the same version is another shared copy, and the others do not see it.
    let c = shared_tenant(&shared, "c");
    install_packages(
        &c.store,
        &c.db,
        &c.catalog,
        &[spec(minir4_dir()), spec(&edited)],
    )
    .unwrap();
    assert!(share_catalog(&c.store, &c.catalog).unwrap());
    assert_eq!(
        count(
            &url,
            "SELECT count(*) FROM packages WHERE name = 'example.terms' AND instance_id = 0"
        ),
        2
    );
    assert!(!c
        .catalog
        .read()
        .unwrap()
        .shares_definitions_with(&a.catalog.read().unwrap()));
    assert_eq!(display_of(&c.catalog.read().unwrap()), "Renamed child");
    assert_eq!(display_of(&a.catalog.read().unwrap()), "First child");
    assert_eq!(
        display_of(&Catalog::open_whole(&a.store).unwrap()),
        "First child"
    );

    // A list of packages loads the catalog again once, as one package does.
    let d = shared_tenant(&shared, "d");
    install_packages(&d.store, &d.db, &d.catalog, &[spec(minir4_dir())]).unwrap();
    let another = |name: &str| {
        let dir = scratch.join(name);
        terms_package(&dir, "First child");
        std::fs::write(
            dir.join("package.json"),
            json!({"name": format!("example.{name}"), "version": "1.0.0", "fhirVersions": ["4.0.1"]})
                .to_string(),
        )
        .unwrap();
        spec(&dir)
    };
    let before = d.store.catalog_revision().unwrap();
    install_packages(&d.store, &d.db, &d.catalog, &[another("one")]).unwrap();
    let one = d.store.catalog_revision().unwrap() - before;
    assert!(one > 0, "installing a package loads the catalog again");
    let before = d.store.catalog_revision().unwrap();
    install_packages(
        &d.store,
        &d.db,
        &d.catalog,
        &[another("two"), another("three")],
    )
    .unwrap();
    assert_eq!(
        d.store.catalog_revision().unwrap() - before,
        one,
        "each package of the list loaded the catalog again"
    );

    drop((a, b, c, d, shared));
    let _ = admin.batch_execute(&format!("DROP DATABASE IF EXISTS {database} WITH (FORCE)"));
    let _ = std::fs::remove_dir_all(scratch);
}
