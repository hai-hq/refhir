//! The index path answers as the database path does: the same ids in the same order, and the same
//! total. Each case runs on both paths, on SQLite and, when `REFHIR_TEST_POSTGRES_URL` is set, on
//! Postgres. Other tests cover lag, failures, restart, rebuild, tenants, compartments, and deletes.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use refhir_database::Database;
use refhir_fhir::search_index::{
    with_route, IdPage, Route, RouteKind, RoutePolicy, SearchIndex, SearchIndexError, SearchPath,
    SearchPlan,
};
use refhir_fhir::{import_resource, install_package_dir, r4_dir, run, Catalog};
use refhir_persistence::{ConformanceStore, Persistence};
use refhir_search::TantivyIndex;
use refhir_sqlite::SqlitePersistence;
use refhir_types::{DocumentId, TabletId, Timestamp};
use serde_json::{json, Value};

const CAUGHT_UP: Duration = Duration::from_secs(60);

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

/// A directory of its own for each index in this run.
fn scratch() -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "refhir-search-test-{}-{}",
        std::process::id(),
        NEXT_DIR.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

struct Server {
    db: Arc<Database>,
    catalog: Arc<RwLock<Catalog>>,
}

impl Server {
    fn new(store: impl Persistence + ConformanceStore + Clone + 'static) -> Self {
        let db = Arc::new(Database::open(Arc::new(store.clone())).unwrap());
        let catalog = Arc::new(RwLock::new(Catalog::empty()));
        install_package_dir(&store, &db, &catalog, r4_dir()).unwrap();
        Self { db, catalog }
    }

    fn sqlite() -> Self {
        Self::new(SqlitePersistence::open_in_memory().unwrap())
    }

    fn import(&self, resource: &Value) {
        import_resource(&self.db, &self.catalog.read().unwrap(), resource).expect("import");
    }

    fn run(&self, path: &str, args: &Value) -> Value {
        run(&self.db, &self.catalog.read().unwrap(), path, args)
            .expect(path)
            .value
    }

    fn index(&self, dir: &std::path::Path) -> Arc<TantivyIndex> {
        TantivyIndex::start(dir, &self.db, self.catalog.clone()).unwrap()
    }

    fn route(&self, index: Arc<dyn SearchIndex>) -> Route {
        Route {
            index,
            db: self.db.clone(),
            policy: Arc::new(RoutePolicy::new(
                Duration::from_secs(2),
                Duration::from_millis(250),
                RouteKind::ALL.into_iter().collect(),
            )),
            min_ts: None,
        }
    }

    /// The search on the database path, and on the route.
    fn both(&self, route: &Route, type_name: &str, args: &Value) -> (Value, Value, SearchPath) {
        let path = format!("{type_name}/search");
        let database = self.run(&path, args);
        let (routed, answered) = with_route(route.clone(), || {
            run(&self.db, &self.catalog.read().unwrap(), &path, args)
        });
        let routed = routed.expect(&path).value;
        (database, routed, answered.expect("the route was asked"))
    }

    fn wait_for(&self, index: &TantivyIndex) {
        assert!(
            index.wait_for(self.db.latest_ts(), CAUGHT_UP),
            "the index caught up"
        );
    }
}

fn ids(bundle: &Value) -> Vec<String> {
    bundle["entry"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|entry| entry["search"]["mode"] == "match")
        .map(|entry| {
            format!(
                "{}/{}",
                entry["resource"]["resourceType"].as_str().unwrap_or(""),
                entry["resource"]["id"].as_str().unwrap_or("")
            )
        })
        .collect()
}

fn all_ids(bundle: &Value) -> Vec<String> {
    let mut found: Vec<String> = bundle["entry"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|entry| {
            format!(
                "{}/{}",
                entry["resource"]["resourceType"].as_str().unwrap_or(""),
                entry["resource"]["id"].as_str().unwrap_or("")
            )
        })
        .collect();
    found.sort();
    found
}

const FAMILIES: [&str; 5] = ["Smith", "Smart", "Okafor", "Adeyemi", "Nwosu"];

/// Patients, practitioners, organizations, encounters, observations, conditions, and medication
/// requests, with values that many share and values that few share.
fn load(server: &Server) {
    for n in 0..4 {
        server.import(&json!({"resourceType": "Organization", "id": format!("org{n}"), "name": format!("Clinic {n}")}));
    }
    for n in 0..6 {
        server.import(&json!({"resourceType": "Practitioner", "id": format!("g{n}")}));
    }
    for n in 0..60 {
        let mut patient = json!({
            "resourceType": "Patient", "id": format!("p{:03}", (n * 37) % 60),
            "active": n % 7 != 0,
            "gender": if n % 2 == 0 { "male" } else { "female" },
            "name": [{"family": FAMILIES[n % 5], "given": [format!("Given{}", n % 9)]}],
            "address": [{"city": format!("Lagos {}", n % 4)}],
            "identifier": [{"system": "urn:mrn", "value": format!("mrn-{n}")}],
            "generalPractitioner": [{"reference": format!("Practitioner/g{}", n % 6)}]
        });
        if n % 5 != 3 {
            patient["birthDate"] =
                json!(format!("19{:02}-0{}-1{}", 40 + n % 50, 1 + n % 9, n % 10));
        }
        server.import(&patient);
    }
    // Two names that one prefix matches: one resource, two keys in the range.
    server.import(&json!({
        "resourceType": "Patient", "id": "twice", "gender": "female",
        "name": [{"family": "Smith"}, {"family": "Smithers"}]
    }));
    for n in 0..120 {
        let patient = format!("Patient/p{:03}", n % 60);
        server.import(&json!({
            "resourceType": "Encounter", "id": format!("e{n:03}"), "status": "finished",
            "class": {"system": "http://terminology.hl7.org/CodeSystem/v3-ActCode", "code": "AMB"},
            "subject": {"reference": patient},
            "serviceProvider": {"reference": format!("Organization/org{}", n % 4)}
        }));
        server.import(&json!({
            "resourceType": "Observation", "id": format!("o{n:03}"),
            "status": if n % 9 == 0 { "amended" } else { "final" },
            "code": {"coding": [{"system": "http://loinc.org",
                                 "code": (["29463-7", "8867-4", "8480-6"][n % 3])}]},
            "subject": {"reference": patient},
            "encounter": {"reference": format!("Encounter/e{n:03}")},
            "effectiveDateTime": format!("2026-0{}-1{}T10:00:00Z", 1 + n % 9, n % 10),
            "valueQuantity": {"value": 50 + (n % 60), "unit": "kg",
                              "system": "http://unitsofmeasure.org", "code": "kg"}
        }));
        server.import(&json!({
            "resourceType": "Condition", "id": format!("c{n:03}"),
            "code": {"coding": [{"system": "http://snomed.info/sct",
                                 "code": (["38341003", "44054006"][n % 2])}]},
            "subject": {"reference": patient},
            "encounter": {"reference": format!("Encounter/e{n:03}")}
        }));
        server.import(&json!({
            "resourceType": "MedicationRequest", "id": format!("m{n:03}"), "status": "active",
            "intent": "order",
            "medicationCodeableConcept": {"text": "aspirin"},
            "subject": {"reference": patient},
            "encounter": {"reference": format!("Encounter/e{n:03}")}
        }));
    }
}

/// The searches the index answers: Suite A's token, string, reference, sort, total, include,
/// revinclude, and compartment cases, and more of each.
fn answered_cases() -> Vec<(&'static str, Value)> {
    vec![
        (
            "Observation",
            json!({"code": "http://loinc.org|29463-7", "_count": "20"}),
        ),
        (
            "Observation",
            json!({"code": "http://loinc.org|29463-7", "_total": "accurate", "_count": "20"}),
        ),
        ("Observation", json!({"code": "8867-4"})),
        (
            "Observation",
            json!({"code": "http://loinc.org|29463-7,http://loinc.org|8480-6", "_count": "7", "_offset": "5"}),
        ),
        ("Patient", json!({"family": "smi", "_count": "20"})),
        ("Patient", json!({"family": "Smart"})),
        (
            "Patient",
            json!({"family": "o", "gender": "male", "_count": "4"}),
        ),
        ("Patient", json!({"identifier": "urn:mrn|mrn-7"})),
        (
            "Patient",
            json!({"identifier": "urn:mrn|", "gender": "male", "_count": "20"}),
        ),
        (
            "Patient",
            json!({"active": "true", "general-practitioner": "Practitioner/g3"}),
        ),
        (
            "Patient",
            json!({"gender": "male,female", "general-practitioner": "Practitioner/g3,Practitioner/g4", "_count": "3"}),
        ),
        (
            "Patient",
            json!({"address-city": "lagos", "family": "smart"}),
        ),
        ("Patient", json!({"_id": "p001,p007,p030"})),
        ("Patient", json!({"_count": "10", "_offset": "15"})),
        (
            "Patient",
            json!({"gender": "female", "_sort": "birthdate", "_count": "20"}),
        ),
        (
            "Patient",
            json!({"gender": "male", "_sort": "-birthdate", "_count": "20"}),
        ),
        (
            "Patient",
            json!({"_sort": "family,-_id", "_count": "25", "_offset": "10"}),
        ),
        (
            "Patient",
            json!({"active": "true", "_sort": "-family,birthdate"}),
        ),
        ("Patient", json!({"gender": "male", "_summary": "count"})),
        (
            "Patient",
            json!({"gender": "male", "_total": "none", "_count": "5"}),
        ),
        (
            "Patient",
            json!({"gender": "female", "_elements": "gender", "_count": "5"}),
        ),
        (
            "Observation",
            json!({"subject": "Patient/p004", "_count": "20"}),
        ),
        (
            "Observation",
            json!({"subject": "Patient/p004", "status": "final"}),
        ),
        (
            "MedicationRequest",
            json!({"subject": "Patient/p010", "_include": "MedicationRequest:encounter", "_count": "20"}),
        ),
        (
            "Encounter",
            json!({"subject": "Patient/p010", "_revinclude": "Condition:encounter", "_count": "20"}),
        ),
        (
            "MedicationRequest",
            json!({"subject": "Patient/p010", "_include": "MedicationRequest:encounter", "_include:iterate": "Encounter:service-provider", "_count": "20"}),
        ),
        (
            "Condition",
            json!({"_compartment": "Patient/p012", "_count": "20"}),
        ),
        (
            "Observation",
            json!({"_patientCompartment": "Patient/p012", "code": "29463-7"}),
        ),
        (
            "Observation",
            json!({"_compartment": "Patient/p013", "_patientCompartment": "Patient/p013", "_sort": "-_id"}),
        ),
        ("Patient", json!({"_compartment": "Patient/p020"})),
        (
            "Observation",
            json!({"_patientCompartment": "Patient/p999"}),
        ),
    ]
}

/// Searches that use the database path: what the index does not hold exactly. A parameter that
/// reads the referenced resource (`patient` is `subject.where(resolve() is Patient)`) is one.
fn database_cases() -> Vec<(&'static str, Value)> {
    vec![
        (
            "Observation",
            json!({"patient": "Patient/p004", "status": "final"}),
        ),
        (
            "MedicationRequest",
            json!({"patient": "Patient/p010", "_include": "MedicationRequest:encounter", "_count": "20"}),
        ),
        (
            "Encounter",
            json!({"_compartment": "Patient/p013", "_sort": "-_id"}),
        ),
        (
            "Observation",
            json!({"date": "ge2026-03-01\u{1f}lt2026-05-01"}),
        ),
        (
            "Observation",
            json!({"value-quantity": "gt80|http://unitsofmeasure.org|kg"}),
        ),
        (
            "Observation",
            json!({"code-value-quantity": "29463-7$gt80"}),
        ),
        (
            "Observation",
            json!({"subject:Patient.family": "smith", "code": "29463-7"}),
        ),
        (
            "Patient",
            json!({"_has:Condition:patient:code": "38341003"}),
        ),
        // The index has the value of an identifier in any system, and does not say which have none.
        ("Patient", json!({"identifier": "|mrn-7"})),
        ("Patient", json!({"family:exact": "Smith"})),
        ("Patient", json!({"gender:not": "male"})),
        ("Patient", json!({"birthdate": "1950"})),
    ]
}

fn assert_parity(server: &Server, route: &Route, cases: &[(&str, Value)], index_answers: bool) {
    for (type_name, args) in cases {
        let (database, routed, answered) = server.both(route, type_name, args);
        assert_eq!(ids(&database), ids(&routed), "{type_name} {args}: ids");
        assert_eq!(
            all_ids(&database),
            all_ids(&routed),
            "{type_name} {args}: included"
        );
        assert_eq!(
            database["total"], routed["total"],
            "{type_name} {args}: total"
        );
        let index = matches!(answered, SearchPath::Index(_));
        assert_eq!(
            index, index_answers,
            "{type_name} {args}: answered by {answered:?}"
        );
    }
}

fn parity_on(server: Server) {
    let dir = scratch();
    let index = server.index(&dir);
    load(&server);
    server.wait_for(&index);
    let route = server.route(index.clone());
    assert_parity(&server, &route, &answered_cases(), true);
    assert_parity(&server, &route, &database_cases(), false);

    // Updates move keys and sort terms, and deletes remove the resource.
    for n in 0..10 {
        server.run(
            "Patient/update",
            &json!({"id": format!("p{n:03}"), "resource": {
                "resourceType": "Patient", "id": format!("p{n:03}"), "gender": "other",
                "name": [{"family": "Zulu"}], "birthDate": "2001-01-01"
            }}),
        );
    }
    for n in 0..30 {
        server.run(
            "Observation/delete",
            &json!({"id": format!("o{:03}", n * 3)}),
        );
    }
    server.run("Patient/delete", &json!({"id": "p020"}));
    server.wait_for(&index);
    assert_parity(&server, &route, &answered_cases(), true);
    let (_, routed, _) = server.both(&route, "Observation", &json!({"code": "29463-7"}));
    assert_eq!(routed["total"], json!(10), "deleted observations are gone");
    let (_, routed, _) = server.both(&route, "Patient", &json!({"family": "zulu"}));
    assert_eq!(routed["total"], json!(10));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn the_index_answers_as_the_database_does_on_sqlite() {
    parity_on(Server::sqlite());
}

#[test]
fn the_index_answers_as_the_database_does_on_postgres() {
    let admin_url = match std::env::var("REFHIR_TEST_POSTGRES_URL") {
        Ok(url) => url,
        Err(_) if std::env::var("REFHIR_REQUIRE_POSTGRES").is_ok() => {
            panic!("REFHIR_REQUIRE_POSTGRES is set but REFHIR_TEST_POSTGRES_URL is not")
        }
        Err(_) => {
            eprintln!("REFHIR_TEST_POSTGRES_URL unset, skipping the Postgres parity test");
            return;
        }
    };
    let database = format!("refhir_search_parity_{}", std::process::id());
    let mut admin = postgres::Client::connect(&admin_url, postgres::NoTls).expect("admin");
    admin
        .batch_execute(&format!("DROP DATABASE IF EXISTS {database}"))
        .unwrap();
    admin
        .batch_execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    let url = refhir_postgres::test_support::with_database(&admin_url, &database);
    let store = refhir_postgres::PostgresPersistence::connect(&url).unwrap();
    parity_on(Server::new(store));
    let _ = admin.batch_execute(&format!("DROP DATABASE IF EXISTS {database} WITH (FORCE)"));
}

/// An index that answers whatever it is told to, for the fallback tests.
struct Fake {
    lag: Option<Duration>,
    watermark: Timestamp,
    page: Result<IdPage, String>,
}

impl SearchIndex for Fake {
    fn watermark(&self) -> Option<Timestamp> {
        Some(self.watermark)
    }
    fn lag(&self, _snapshot: Timestamp) -> Option<Duration> {
        self.lag
    }
    fn built_in(&self) -> Option<Duration> {
        None
    }
    fn wait_for(&self, ts: Timestamp, _timeout: Duration) -> bool {
        self.watermark >= ts
    }
    fn can_answer(&self, _plan: &SearchPlan) -> bool {
        true
    }
    fn search(&self, _plan: &SearchPlan) -> Result<IdPage, SearchIndexError> {
        self.page.clone().map_err(SearchIndexError)
    }
}

fn small(server: &Server) {
    for n in 0..5 {
        server.import(&json!({"resourceType": "Patient", "id": format!("p{n}"),
                              "gender": if n % 2 == 0 { "male" } else { "female" }}));
    }
}

#[test]
fn a_lagging_index_or_an_old_page_uses_the_database() {
    let server = Server::sqlite();
    small(&server);
    let at = server.db.latest_ts();
    let page = IdPage {
        ids: Vec::new(),
        total: 0,
        at,
    };
    let behind = server.route(Arc::new(Fake {
        lag: Some(Duration::from_secs(10)),
        watermark: at,
        page: Ok(page.clone()),
    }));
    let (database, routed, answered) = server.both(&behind, "Patient", &json!({"gender": "male"}));
    assert_eq!(answered, SearchPath::Database);
    assert_eq!(database["total"], routed["total"]);
    assert_eq!(behind.policy.counters().behind.load(Ordering::Relaxed), 1);

    let never = server.route(Arc::new(Fake {
        lag: None,
        watermark: at,
        page: Ok(page.clone()),
    }));
    assert_eq!(
        server.both(&never, "Patient", &json!({})).2,
        SearchPath::Database
    );

    // A client that wrote at `at` and asks for it gets a page at least that new.
    let mut newer = server.route(Arc::new(Fake {
        lag: Some(Duration::ZERO),
        watermark: Timestamp::from_u64(at.as_u64() - 1).unwrap(),
        page: Ok(page),
    }));
    newer.min_ts = Some(at);
    assert_eq!(
        server.both(&newer, "Patient", &json!({})).2,
        SearchPath::Database
    );
}

#[test]
fn a_result_that_fails_its_check_uses_the_database_and_opens_the_breaker() {
    let server = Server::sqlite();
    small(&server);
    let at = server.db.latest_ts();
    // p1 is female: the check against the stored resource refuses it.
    let wrong = server.route(Arc::new(Fake {
        lag: Some(Duration::ZERO),
        watermark: at,
        page: Ok(IdPage {
            ids: vec![(DocumentId::new(TabletId::new("Patient"), "p1"), at)],
            total: 1,
            at,
        }),
    }));
    for _ in 0..5 {
        let (database, routed, answered) =
            server.both(&wrong, "Patient", &json!({"gender": "male"}));
        assert_eq!(answered, SearchPath::Database);
        assert_eq!(ids(&database), ids(&routed));
        assert_eq!(routed["total"], json!(3));
    }
    assert_eq!(
        wrong.policy.counters().check_failed.load(Ordering::Relaxed),
        5
    );
    assert!(!wrong.policy.closed(), "five failures open the breaker");

    // An index that fails sends the search to the database too.
    let down = server.route(Arc::new(Fake {
        lag: Some(Duration::ZERO),
        watermark: at,
        page: Err("down".into()),
    }));
    let (_, routed, answered) = server.both(&down, "Patient", &json!({"gender": "male"}));
    assert_eq!(answered, SearchPath::Database);
    assert_eq!(routed["total"], json!(3));
}

#[test]
fn a_kind_the_operator_did_not_route_uses_the_database() {
    let server = Server::sqlite();
    let dir = scratch();
    let index = server.index(&dir);
    small(&server);
    server.wait_for(&index);
    let mut route = server.route(index);
    route.policy = Arc::new(RoutePolicy::new(
        Duration::from_secs(2),
        Duration::from_millis(250),
        [RouteKind::Token].into_iter().collect(),
    ));
    assert!(matches!(
        server
            .both(
                &route,
                "Patient",
                &json!({"gender": "male", "_total": "none"})
            )
            .2,
        SearchPath::Index(_)
    ));
    // `_total` is accurate unless the search says otherwise, and `total` is not routed.
    assert_eq!(
        server.both(&route, "Patient", &json!({"gender": "male"})).2,
        SearchPath::Database
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_restart_resumes_from_the_stored_watermark_and_a_lost_copy_is_rebuilt() {
    let server = Server::sqlite();
    let dir = scratch();
    let index = server.index(&dir);
    small(&server);
    server.wait_for(&index);
    let first = index.watermark().unwrap();
    drop(index);
    // The follower ends with its index. Writes go on while there is none.
    std::thread::sleep(Duration::from_millis(400));
    for n in 5..9 {
        server.import(&json!({"resourceType": "Patient", "id": format!("p{n}"), "gender": "male"}));
    }
    let copies = |dir: &PathBuf| {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>()
    };
    let before = copies(&dir);
    let index = server.index(&dir);
    server.wait_for(&index);
    assert_eq!(copies(&dir), before, "the copy on disk is reused");
    assert!(index.watermark().unwrap() > first);
    let route = server.route(index.clone());
    let (database, routed, answered) = server.both(&route, "Patient", &json!({"gender": "male"}));
    assert!(matches!(answered, SearchPath::Index(_)));
    assert_eq!(ids(&database), ids(&routed));
    assert_eq!(routed["total"], json!(7));
    drop((route, index));
    std::thread::sleep(Duration::from_millis(400));

    std::fs::remove_dir_all(&dir).unwrap();
    let index = server.index(&dir);
    server.wait_for(&index);
    let route = server.route(index);
    let (database, routed, answered) = server.both(&route, "Patient", &json!({"gender": "male"}));
    assert!(matches!(answered, SearchPath::Index(_)));
    assert_eq!(ids(&database), ids(&routed));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn each_tenant_has_its_own_index() {
    let (one, two) = (Server::sqlite(), Server::sqlite());
    let (dir_one, dir_two) = (scratch(), scratch());
    let (index_one, index_two) = (one.index(&dir_one), two.index(&dir_two));
    one.import(&json!({"resourceType": "Patient", "id": "same", "gender": "male"}));
    two.import(&json!({"resourceType": "Patient", "id": "same", "gender": "female"}));
    two.import(&json!({"resourceType": "Patient", "id": "other", "gender": "female"}));
    one.wait_for(&index_one);
    two.wait_for(&index_two);
    let (route_one, route_two) = (one.route(index_one), two.route(index_two));
    let (_, routed, answered) = one.both(&route_one, "Patient", &json!({"gender": "female"}));
    assert!(matches!(answered, SearchPath::Index(_)));
    assert_eq!(routed["total"], json!(0));
    let (_, routed, _) = two.both(&route_two, "Patient", &json!({"gender": "female"}));
    assert_eq!(ids(&routed), ["Patient/other", "Patient/same"]);
    // An index lent to the other tenant's database finds resources its database does not hold
    // at that version, and the check sends the search to the database.
    let crossed = Route {
        db: one.db.clone(),
        ..route_two
    };
    let (_, routed, answered) = one.both(&crossed, "Patient", &json!({"gender": "female"}));
    assert_eq!(answered, SearchPath::Database);
    assert_eq!(routed["total"], json!(0));
    let _ = std::fs::remove_dir_all(dir_one);
    let _ = std::fs::remove_dir_all(dir_two);
}

/// With `Binary` content in an object store, the index keeps up while the store is down, and a
/// search the route answers gives the content back.
#[test]
fn stored_binary_content_is_not_read_to_index_it() {
    use refhir_fhir::{Objects, ObjectsOptions, OffloadBinaries};
    let fake = refhir_fhir::fake_s3::FakeS3::start();
    let options = ObjectsOptions {
        binary_inline_limit: 64,
        ..ObjectsOptions::default()
    };
    let objects = Arc::new(Objects::new(Arc::new(fake.store()), &options, "default"));
    let raw = SqlitePersistence::open_in_memory().unwrap();
    let db = Arc::new(Database::open(objects.wrap(Arc::new(raw.clone()))).unwrap());
    db.set_before_commit(Arc::new(OffloadBinaries(objects)));
    let catalog = Arc::new(RwLock::new(Catalog::empty()));
    install_package_dir(&raw, &db, &catalog, r4_dir()).unwrap();
    let server = Server { db, catalog };
    let data = "QUJD".repeat(100);
    server.import(&json!({"resourceType": "Binary", "id": "large",
                          "contentType": "text/plain", "data": data}));
    assert_eq!(fake.keys().len(), 1);

    fake.set_down(true);
    let dir = scratch();
    let index = server.index(&dir);
    server.wait_for(&index);
    fake.set_down(false);

    let route = server.route(index);
    let (database, routed, _) = server.both(&route, "Binary", &json!({"_id": "large"}));
    assert_eq!(database["entry"][0]["resource"]["data"], data);
    assert_eq!(routed["entry"][0]["resource"]["data"], data);
}
