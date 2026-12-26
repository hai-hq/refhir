//! `GET /$changes`, the change feed.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use refhir_database::Database;
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::tests::{memory, send};
use crate::{EventView, EventsConfig, ServerConfig};

struct Feed {
    status: StatusCode,
    lines: Vec<Value>,
    checkpoint: Option<u64>,
    link: Option<String>,
    text: String,
}

async fn feed(app: &axum::Router, uri: &str, token: Option<&str>) -> Feed {
    let mut request = Request::builder().method("GET").uri(uri);
    if let Some(token) = token {
        request = request.header("authorization", format!("Bearer {token}"));
    }
    let response = app
        .clone()
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let header = |name: &str| {
        response
            .headers()
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string)
    };
    let checkpoint = header(crate::CHECKPOINT_HEADER).map(|text| text.parse().unwrap());
    let link = header("link");
    if status == StatusCode::OK {
        assert_eq!(
            header("content-type").as_deref(),
            Some("application/x-ndjson")
        );
    }
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    let lines = if status == StatusCode::OK {
        text.lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    } else {
        Vec::new()
    };
    Feed {
        status,
        lines,
        checkpoint,
        link,
        text,
    }
}

fn on() -> EventsConfig {
    EventsConfig {
        feed_endpoint: true,
        ..EventsConfig::default()
    }
}

fn served(config: ServerConfig) -> (axum::Router, Arc<Database>) {
    let (db, catalog, store) = memory();
    (crate::app_with(db.clone(), catalog, store, config), db)
}

fn keys(feed: &Feed) -> Vec<String> {
    feed.lines
        .iter()
        .map(|line| line["key"].as_str().unwrap().to_string())
        .collect()
}

fn patient(id: &str) -> Value {
    json!({
        "resourceType": "Patient",
        "id": id,
        "name": [{"family": "Ann"}],
        "identifier": [{"system": "urn:mrn", "value": "MRN-123"}]
    })
}

fn observation(id: &str, patient: &str) -> Value {
    json!({
        "resourceType": "Observation",
        "id": id,
        "status": "final",
        "code": {"text": "weight"},
        "subject": {"reference": format!("Patient/{patient}")}
    })
}

async fn put(app: &axum::Router, resource: Value) -> u64 {
    let uri = format!(
        "/{}/{}",
        resource["resourceType"].as_str().unwrap(),
        resource["id"].as_str().unwrap()
    );
    let reply = send(app, "PUT", &uri, Some(resource), None).await;
    assert!(reply.status.is_success(), "{}", reply.body);
    reply.body["meta"]["versionId"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap()
}

async fn transaction(app: &axum::Router, resources: &[Value]) {
    let entries: Vec<Value> = resources
        .iter()
        .map(|resource| {
            json!({
                "resource": resource,
                "request": {
                    "method": "PUT",
                    "url": format!("{}/{}", resource["resourceType"].as_str().unwrap(), resource["id"].as_str().unwrap())
                }
            })
        })
        .collect();
    let reply = send(
        app,
        "POST",
        "/",
        Some(json!({"resourceType": "Bundle", "type": "transaction", "entry": entries})),
        None,
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
}

#[tokio::test]
async fn the_feed_is_off_unless_events_turns_it_on() {
    let (app, _) = served(ServerConfig::default());
    let reply = feed(&app, "/$changes", None).await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND, "{}", reply.text);
    assert!(reply.text.contains("turned off"), "{}", reply.text);
}

#[tokio::test]
async fn changes_come_in_commit_order_and_resume_from_a_checkpoint() {
    let (app, db) = served(ServerConfig {
        events: on(),
        ..Default::default()
    });
    order_and_resume(&app, &db).await;
}

/// What the feed gives over any backend.
async fn order_and_resume(app: &axum::Router, db: &Database) {
    let app = app.clone();
    let start = db.latest_ts().as_u64();
    let first = put(&app, patient("p1")).await;
    transaction(&app, &[patient("p2"), observation("o1", "p2")]).await;
    let removed = send(&app, "DELETE", "/Patient/p1", None, None).await;
    assert_eq!(removed.status, StatusCode::NO_CONTENT, "{}", removed.body);
    let last = db.latest_ts().as_u64();

    let all = feed(&app, &format!("/$changes?since={start}"), None).await;
    assert_eq!(all.status, StatusCode::OK, "{}", all.text);
    assert_eq!(
        keys(&all),
        ["Patient/p1", "Observation/o1", "Patient/p2", "Patient/p1"]
    );
    assert_eq!(all.checkpoint, Some(last));
    let stamps: Vec<u64> = all
        .lines
        .iter()
        .map(|line| line["ts"].as_u64().unwrap())
        .collect();
    assert!(
        stamps.windows(2).all(|pair| pair[0] <= pair[1]),
        "{stamps:?}"
    );
    assert_eq!(stamps[0], first);

    // The resource as stored, with its version.
    let created = &all.lines[0];
    assert_eq!(created["id"], "p1");
    assert_eq!(created["resourceType"], "Patient");
    assert_eq!(created["deleted"], false);
    assert_eq!(created["version"], first.to_string());
    assert_eq!(created["resource"]["meta"]["versionId"], first.to_string());
    assert_eq!(created["resource"]["name"][0]["family"], "Ann");
    assert_eq!(
        (created["commitSize"].as_u64(), created["position"].as_u64()),
        (Some(1), Some(0))
    );

    // A transaction is one commit: one timestamp, and each resource's place in it.
    let (o1, p2) = (&all.lines[1], &all.lines[2]);
    assert_eq!(o1["ts"], p2["ts"]);
    assert_eq!(
        (o1["commitSize"].as_u64(), o1["position"].as_u64()),
        (Some(2), Some(0))
    );
    assert_eq!(
        (p2["commitSize"].as_u64(), p2["position"].as_u64()),
        (Some(2), Some(1))
    );

    // A delete is a tombstone.
    let deleted = &all.lines[3];
    assert_eq!(deleted["deleted"], true);
    assert_eq!(deleted["resource"], Value::Null);
    assert_eq!(deleted["ts"].as_u64(), Some(last));

    // A resume from a checkpoint gives what came after it, and nothing twice.
    let resumed = feed(&app, &format!("/$changes?since={first}"), None).await;
    assert_eq!(
        keys(&resumed),
        ["Observation/o1", "Patient/p2", "Patient/p1"]
    );
    let caught_up = feed(&app, &format!("/$changes?since={last}"), None).await;
    assert!(caught_up.lines.is_empty());
    assert_eq!(caught_up.checkpoint, Some(last));

    // `_count` ends a response at a commit, and never splits one.
    let one = feed(&app, &format!("/$changes?since={start}&_count=1"), None).await;
    assert_eq!(keys(&one), ["Patient/p1"]);
    assert_eq!(one.checkpoint, Some(first));
    assert_eq!(
        one.link.as_deref(),
        Some(format!("</$changes?since={first}&_count=1>; rel=\"next\"").as_str())
    );
    let next = feed(&app, &format!("/$changes?since={first}&_count=1"), None).await;
    assert_eq!(keys(&next), ["Observation/o1", "Patient/p2"]);

    // `_type` keeps one type, and the checkpoint still moves past what it leaves out.
    let observations = feed(
        &app,
        &format!("/$changes?since={start}&_type=Observation"),
        None,
    )
    .await;
    assert_eq!(keys(&observations), ["Observation/o1"]);
    assert_eq!(observations.lines[0]["commitSize"], 1);
    assert_eq!(observations.checkpoint, Some(last));
}

#[tokio::test]
async fn what_the_feed_is_asked_is_checked() {
    let (app, _) = served(ServerConfig {
        events: on(),
        ..Default::default()
    });
    for (uri, says) in [
        ("/$changes?since=soon", "since"),
        ("/$changes?since=-1", "since"),
        ("/$changes?_count=0", "_count"),
        ("/$changes?_count=10001", "_count"),
        ("/$changes?_type=Nothing", "Nothing"),
        ("/$changes?_wait=61", "_wait"),
        ("/$changes?_since=1", "_since"),
    ] {
        let reply = feed(&app, uri, None).await;
        assert_eq!(
            reply.status,
            StatusCode::BAD_REQUEST,
            "{uri}: {}",
            reply.text
        );
        assert!(reply.text.contains(says), "{uri}: {}", reply.text);
    }
}

#[tokio::test]
async fn the_feed_needs_a_system_read_scope_for_each_type() {
    let smart = Arc::new(crate::SmartStore::with_defaults());
    smart.install_token("patients", &["system/Patient.read"], None);
    smart.install_token("everything", &["system/*.rs"], None);
    smart.install_token("user", &["user/*.read"], None);
    smart.install_token("patient", &["patient/*.read"], Some("p1"));
    smart.install_token("narrowed", &["system/Observation.rs?code=x"], None);
    let (app, db) = served(ServerConfig {
        auth: true,
        smart: Some(smart),
        events: on(),
        ..Default::default()
    });
    let start = db.latest_ts().as_u64();
    // Auth is on, so they are written past the server.
    write_directly(&db, &[("Patient", "p1"), ("Observation", "o1")]);

    let since = format!("/$changes?since={start}");
    let patients = feed(&app, &since, Some("patients")).await;
    assert_eq!(patients.status, StatusCode::OK, "{}", patients.text);
    assert_eq!(
        keys(&patients),
        ["Patient/p1"],
        "only the types the token reads"
    );
    let everything = feed(&app, &since, Some("everything")).await;
    assert_eq!(keys(&everything), ["Patient/p1", "Observation/o1"]);
    let refused = feed(
        &app,
        &format!("{since}&_type=Observation"),
        Some("patients"),
    )
    .await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.text);
    for token in ["user", "patient", "narrowed"] {
        let reply = feed(&app, &since, Some(token)).await;
        assert_eq!(
            reply.status,
            StatusCode::FORBIDDEN,
            "{token}: {}",
            reply.text
        );
    }
    let anonymous = feed(&app, &since, None).await;
    assert_eq!(anonymous.status, StatusCode::UNAUTHORIZED);
}

/// Each `(type, id)` in a commit of its own, written past the server.
fn write_directly(db: &Database, resources: &[(&str, &str)]) {
    use refhir_types::{exact_key, IndexId, TabletId};
    for (type_name, id) in resources {
        let mut tx = db.begin();
        tx.stage_put(refhir_database::Put {
            tablet: TabletId::new(*type_name),
            id: (*id).into(),
            json: json!({"resourceType": type_name, "id": id}),
            new_keys: vec![(
                IndexId::new(format!("{type_name}/feed-test")),
                exact_key(id),
            )],
            old_keys: vec![],
            prev_ts: None,
        })
        .unwrap();
        db.commit(tx).unwrap();
    }
}

#[tokio::test]
async fn the_deidentified_view_hides_what_it_hides_with_pseudonyms_that_hold() {
    let (app, db) = served(ServerConfig {
        events: EventsConfig {
            feed_endpoint: true,
            view: EventView::Deidentified,
            pseudonym_key: Some("a-key-the-operator-keeps".into()),
        },
        ..Default::default()
    });
    let start = db.latest_ts().as_u64();
    put(&app, patient("p1")).await;
    let uri = format!("/$changes?since={start}");
    let first = feed(&app, &uri, None).await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.text);
    assert!(!first.text.contains("Ann"), "{}", first.text);
    assert!(!first.text.contains("MRN-123"), "{}", first.text);
    assert_eq!(first.lines[0]["key"], "Patient/p1");
    let second = feed(&app, &uri, None).await;
    assert_eq!(first.text, second.text, "the same pseudonym each time");

    // A token held to the de-identified view gets it where the feed shows everything.
    let smart = Arc::new(crate::SmartStore::with_defaults());
    smart.install_token(
        "limited",
        &["system/*.read", refhir_fhir::DEIDENTIFIED_SCOPE],
        None,
    );
    smart.install_token("full", &["system/*.read"], None);
    let (app, db) = served(ServerConfig {
        auth: true,
        smart: Some(smart),
        events: on(),
        ..Default::default()
    });
    let start = db.latest_ts().as_u64();
    write_named_patient(&db);
    let uri = format!("/$changes?since={start}");
    let limited = feed(&app, &uri, Some("limited")).await;
    assert_eq!(limited.status, StatusCode::OK, "{}", limited.text);
    assert!(!limited.text.contains("Ann"), "{}", limited.text);
    let full = feed(&app, &uri, Some("full")).await;
    assert!(full.text.contains("Ann"), "{}", full.text);
}

fn write_named_patient(db: &Database) {
    use refhir_types::{exact_key, IndexId, TabletId};
    let mut tx = db.begin();
    tx.stage_put(refhir_database::Put {
        tablet: TabletId::new("Patient"),
        id: "p1".into(),
        json: patient("p1"),
        new_keys: vec![(IndexId::new("Patient/feed-test"), exact_key("p1"))],
        old_keys: vec![],
        prev_ts: None,
    })
    .unwrap();
    db.commit(tx).unwrap();
}

#[tokio::test]
async fn each_read_is_in_the_audit_trail() {
    let rows = Arc::new(refhir_persistence::MemoryGovernanceStore::default());
    let mut governance = crate::GovernanceConfig::observing();
    governance.flush_interval = Duration::from_secs(3_600);
    governance.audit.reads = false;
    let (db, catalog, store) = memory();
    let (app, governance) = crate::app_parts(
        db.clone(),
        catalog,
        store,
        ServerConfig {
            governance,
            governance_store: Some(crate::SharedGovernanceStore::new(rows.clone())),
            events: on(),
            ..Default::default()
        },
    );
    let start = db.latest_ts().as_u64();
    put(&app, patient("p1")).await;
    let read = feed(
        &app,
        &format!("/$changes?since={start}&_type=Patient"),
        None,
    )
    .await;
    assert_eq!(read.lines.len(), 1);
    governance.flush().await;
    let audit = refhir_persistence::GovernanceStore::audit_query(
        rows.as_ref(),
        &refhir_persistence::AuditFilter {
            limit: 100,
            ..Default::default()
        },
    )
    .unwrap();
    let row = audit
        .iter()
        .find(|row| row.subtype == "changes-read")
        .unwrap_or_else(|| panic!("{audit:#?}"));
    assert_eq!(row.action, "R");
    assert_eq!(row.resource_type.as_deref(), Some("Patient"));
    assert_eq!(
        row.detail.as_deref(),
        Some(format!("through={} resources=1", read.checkpoint.unwrap()).as_str())
    );
}

#[tokio::test]
async fn a_read_can_wait_for_the_next_commit() {
    let (app, db) = served(ServerConfig {
        events: on(),
        ..Default::default()
    });
    let start = db.latest_ts().as_u64();

    // Nothing comes: the wait ends with the same checkpoint.
    let began = Instant::now();
    let quiet = feed(&app, &format!("/$changes?since={start}&_wait=1"), None).await;
    assert!(began.elapsed() >= Duration::from_millis(900));
    assert!(quiet.lines.is_empty());
    assert_eq!(quiet.checkpoint, Some(start));

    // A commit ends the wait at once.
    let writer = app.clone();
    let write = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(200)).await;
        put(&writer, patient("p1")).await
    });
    let began = Instant::now();
    let woken = feed(&app, &format!("/$changes?since={start}&_wait=30"), None).await;
    assert!(
        began.elapsed() < Duration::from_secs(10),
        "{:?}",
        began.elapsed()
    );
    let ts = write.await.unwrap();
    assert_eq!(keys(&woken), ["Patient/p1"]);
    assert_eq!(woken.checkpoint, Some(ts));

    // A commit of a type the request leaves out does not end it.
    let writer = app.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        put(&writer, patient("p2")).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        put(&writer, observation("o1", "p2")).await;
    });
    let waited = feed(
        &app,
        &format!("/$changes?since={ts}&_wait=30&_type=Observation"),
        None,
    )
    .await;
    assert_eq!(keys(&waited), ["Observation/o1"]);
}

fn postgres_url() -> Option<String> {
    match std::env::var("REFHIR_TEST_POSTGRES_URL") {
        Ok(url) => Some(url),
        Err(_) if std::env::var("REFHIR_REQUIRE_POSTGRES").is_ok() => {
            panic!("REFHIR_REQUIRE_POSTGRES is set but REFHIR_TEST_POSTGRES_URL is not")
        }
        Err(_) => {
            eprintln!("REFHIR_TEST_POSTGRES_URL unset, skipping the Postgres change feed");
            None
        }
    }
}

/// A database of its own, dropped when the test ends.
struct FreshDatabase {
    admin: String,
    name: String,
    url: String,
}

impl FreshDatabase {
    fn new(admin: &str) -> Self {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let name = format!(
            "refhir_t_feed_http_{}_{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        );
        let create = format!("CREATE DATABASE {name} TEMPLATE template0");
        off_runtime(|| {
            postgres::Client::connect(admin, postgres::NoTls)
                .unwrap()
                .batch_execute(&create)
                .unwrap();
        });
        let url = refhir_postgres::test_support::with_database(admin, &name);
        Self {
            admin: admin.to_string(),
            name,
            url,
        }
    }
}

impl Drop for FreshDatabase {
    fn drop(&mut self) {
        let drop_it = format!("DROP DATABASE IF EXISTS {} WITH (FORCE)", self.name);
        off_runtime(|| {
            if let Ok(mut admin) = postgres::Client::connect(&self.admin, postgres::NoTls) {
                let _ = admin.batch_execute(&drop_it);
            }
        });
    }
}

/// Runs `work` on a thread of its own: the synchronous Postgres client refuses a runtime thread.
fn off_runtime(work: impl FnOnce() + Send) {
    std::thread::scope(|scope| {
        scope.spawn(work).join().unwrap();
    });
}

/// A server of one tenant of the Postgres database at `url`, with the feed on.
fn tenant_server(url: &str, tenant: &str) -> (axum::Router, Arc<Database>) {
    let persistence = match refhir_postgres::PostgresPersistence::connect_with(
        url,
        &refhir_postgres::ConnectOptions {
            pool_size: 4,
            tenant: Some(tenant.to_string()),
            ..refhir_postgres::ConnectOptions::default()
        },
    ) {
        Ok(persistence) => Arc::new(persistence),
        Err(err) => panic!("connect {tenant}: {err}"),
    };
    let db = Arc::new(Database::open(persistence.clone()).unwrap());
    let catalog = Arc::new(std::sync::RwLock::new(refhir_fhir::Catalog::empty()));
    refhir_fhir::install_package_dir(
        persistence.as_ref(),
        &db,
        &catalog,
        refhir_fhir::minir4_dir(),
    )
    .unwrap();
    catalog.write().unwrap().set_update_create(true);
    let store: Arc<dyn refhir_fhir::ConformanceStore> = persistence;
    let app = crate::app_with(
        db.clone(),
        catalog,
        store,
        ServerConfig {
            events: on(),
            tenant: Some(tenant.to_string()),
            ..Default::default()
        },
    );
    (app, db)
}

/// Over Postgres, two tenants of one database: each feed holds only its own tenant's changes.
#[tokio::test(flavor = "multi_thread")]
async fn postgres_feed_keeps_to_its_tenant() {
    let Some(admin) = postgres_url() else {
        return;
    };
    let database = FreshDatabase::new(&admin);
    let url = database.url.clone();
    let (north, south) = tokio::task::spawn_blocking(move || {
        for name in ["north", "south"] {
            refhir_postgres::create_tenant(&url, name).unwrap();
        }
        (tenant_server(&url, "north"), tenant_server(&url, "south"))
    })
    .await
    .unwrap();
    let ((north, north_db), (south, south_db)) = (north, south);
    let south_start = south_db.latest_ts().as_u64();
    put(&south, patient("south-only")).await;
    order_and_resume(&north, &north_db).await;
    let north_all = feed(&north, "/$changes", None).await;
    assert!(
        !keys(&north_all).iter().any(|key| key.contains("south")),
        "{:?}",
        keys(&north_all)
    );
    let south_feed = feed(&south, &format!("/$changes?since={south_start}"), None).await;
    assert_eq!(keys(&south_feed), ["Patient/south-only"]);
    drop((north, south, north_db, south_db));
}
