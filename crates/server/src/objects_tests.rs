//! `[objects]` with an S3-compatible store (the fake one in `refhir_fhir::fake_s3`): `Binary`
//! content over the inline limit in the store, read back unchanged over REST, XML and `/sync`, a
//! file read that redirects to a signed URL after the usual checks, deduplication, the orphan
//! sweep, a store that is down, and `$export` files in the store.

use std::sync::{Arc, RwLock};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use base64::Engine as _;
use futures_util::{SinkExt, StreamExt};
use http_body_util::BodyExt;
use refhir_database::Database;
use refhir_fhir::fake_s3::FakeS3;
use refhir_fhir::{
    install_package_dir, r4_dir, Catalog, Objects, ObjectsOptions, OffloadBinaries,
    OBJECT_EXTENSION,
};
use refhir_persistence::{Persistence, PersistenceReader, TimestampRange};
use refhir_sqlite::SqlitePersistence;
use refhir_types::{Order, Timestamp};
use serde_json::{json, Value};
use sha2::Digest;
use tokio_tungstenite::tungstenite::Message;
use tower::ServiceExt;

use crate::ServerConfig;

/// `Binary` content over this many bytes goes to the store in these tests.
const LIMIT: usize = 64;

struct Served {
    app: axum::Router,
    db: Arc<Database>,
    catalog: Arc<RwLock<Catalog>>,
    raw: Arc<SqlitePersistence>,
    objects: Arc<Objects>,
    fake: FakeS3,
}

fn served(options: ObjectsOptions, config: ServerConfig) -> Served {
    let fake = FakeS3::start();
    let raw = Arc::new(SqlitePersistence::open_in_memory().unwrap());
    let objects = Arc::new(Objects::new(Arc::new(fake.store()), &options, "acme"));
    let db = Arc::new(Database::open(objects.wrap(raw.clone())).unwrap());
    db.set_before_commit(Arc::new(OffloadBinaries(objects.clone())));
    let catalog = Arc::new(RwLock::new(Catalog::empty()));
    install_package_dir(raw.as_ref(), &db, &catalog, r4_dir()).unwrap();
    catalog.write().unwrap().set_update_create(true);
    let app = crate::app_with(
        db.clone(),
        catalog.clone(),
        raw.clone(),
        ServerConfig {
            objects: Some(objects.clone()),
            ..config
        },
    );
    Served {
        app,
        db,
        catalog,
        raw,
        objects,
        fake,
    }
}

fn options() -> ObjectsOptions {
    ObjectsOptions {
        binary_inline_limit: LIMIT,
        ..ObjectsOptions::default()
    }
}

fn default_served() -> Served {
    served(options(), ServerConfig::default())
}

struct Answer {
    status: StatusCode,
    headers: axum::http::HeaderMap,
    bytes: Vec<u8>,
}

impl Answer {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.bytes).unwrap_or_else(|_| {
            panic!(
                "{} is not JSON: {}",
                self.status,
                String::from_utf8_lossy(&self.bytes[..self.bytes.len().min(300)])
            )
        })
    }

    fn header(&self, name: &str) -> Option<String> {
        self.headers
            .get(name)
            .map(|value| value.to_str().unwrap().to_string())
    }
}

async fn request(
    app: &axum::Router,
    method: &str,
    uri: &str,
    headers: &[(&str, &str)],
    body: Vec<u8>,
) -> Answer {
    let mut builder = Request::builder().method(method).uri(uri);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let response = app
        .clone()
        .oneshot(builder.body(Body::from(body)).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec();
    Answer {
        status,
        headers,
        bytes,
    }
}

async fn get_json(app: &axum::Router, uri: &str) -> Answer {
    request(
        app,
        "GET",
        uri,
        &[("accept", "application/fhir+json")],
        Vec::new(),
    )
    .await
}

/// Creates a `Binary` from `content` sent as the file; its id.
async fn create_file(app: &axum::Router, content: &[u8]) -> String {
    let made = request(
        app,
        "POST",
        "/Binary",
        &[
            ("content-type", "application/pdf"),
            ("accept", "application/fhir+json"),
        ],
        content.to_vec(),
    )
    .await;
    assert_eq!(
        made.status,
        StatusCode::CREATED,
        "{}",
        String::from_utf8_lossy(&made.bytes)
    );
    made.json()["id"].as_str().unwrap().to_string()
}

fn content(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|index| (index as u8).wrapping_mul(31).wrapping_add(seed))
        .collect()
}

fn base64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn sha256(bytes: &[u8]) -> String {
    sha2::Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Every stored version of `Binary/id`, as the database holds it, oldest first.
fn stored(raw: &SqlitePersistence, id: &str) -> Vec<Value> {
    raw.load_documents(
        TimestampRange {
            start_inclusive: Timestamp::ZERO,
            end_exclusive: Timestamp::from_u64(u64::MAX >> 1).unwrap(),
        },
        Order::Asc,
    )
    .unwrap()
    .into_iter()
    .filter(|entry| entry.id.tablet.as_str() == "Binary" && entry.id.id_str() == Some(id))
    .filter_map(|entry| entry.value)
    .map(|text| serde_json::from_str(&text).unwrap())
    .collect()
}

/// Runs a blocking HTTP `GET` of `url` off the runtime; the status and the body.
async fn fetch(url: String) -> (u16, Vec<u8>) {
    tokio::task::spawn_blocking(move || {
        let response = ureq::get(&url).call().unwrap();
        let status = response.status();
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut response.into_reader(), &mut bytes).unwrap();
        (status, bytes)
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn a_large_binary_goes_to_the_store_and_reads_back_unchanged() {
    let served = default_served();
    let app = &served.app;
    let file = content(1000, 1);
    let id = create_file(app, &file).await;

    let key = format!("acme/binary/{}", sha256(&file));
    assert_eq!(served.fake.keys(), std::slice::from_ref(&key));
    assert_eq!(served.fake.object(&key).as_deref(), Some(file.as_slice()));
    let versions = stored(&served.raw, &id);
    assert_eq!(versions.len(), 1);
    assert_eq!(versions[0].get("data"), None, "{}", versions[0]);
    assert!(versions[0].to_string().contains(OBJECT_EXTENSION));

    let read = get_json(app, &format!("/Binary/{id}")).await;
    assert_eq!(read.status, StatusCode::OK);
    let read = read.json();
    assert_eq!(read["data"], base64(&file));
    assert_eq!(read["contentType"], "application/pdf");
    assert_eq!(read.get("_data"), None, "{read}");

    let xml = request(
        app,
        "GET",
        &format!("/Binary/{id}?_format=xml"),
        &[],
        Vec::new(),
    )
    .await;
    assert_eq!(xml.status, StatusCode::OK);
    let xml = String::from_utf8(xml.bytes).unwrap();
    assert!(
        xml.contains(&format!("<data value=\"{}\"", base64(&file))),
        "{xml}"
    );
    assert!(!xml.contains(OBJECT_EXTENSION), "{xml}");

    let version = get_json(app, &format!("/Binary/{id}/_history/1"))
        .await
        .json();
    assert_eq!(version["data"], base64(&file));
    let search = get_json(app, &format!("/Binary?_id={id}")).await.json();
    assert_eq!(
        search["entry"][0]["resource"]["data"],
        base64(&file),
        "{search}"
    );
    let history = get_json(app, &format!("/Binary/{id}/_history"))
        .await
        .json();
    assert_eq!(history["entry"][0]["resource"]["data"], base64(&file));

    // The file itself is a redirect to a signed URL, which gives the bytes.
    let raw = request(
        app,
        "GET",
        &format!("/Binary/{id}"),
        &[("accept", "application/pdf")],
        Vec::new(),
    )
    .await;
    assert_eq!(raw.status, StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(raw.header("cache-control").as_deref(), Some("no-store"));
    let location = raw.header("location").unwrap();
    assert!(location.starts_with(&served.fake.endpoint), "{location}");
    assert!(location.contains("X-Amz-Expires=300"), "{location}");
    assert_eq!(fetch(location).await, (200, file.clone()));
    let version_file = request(
        app,
        "GET",
        &format!("/Binary/{id}/_history/1"),
        &[("accept", "application/pdf")],
        Vec::new(),
    )
    .await;
    assert_eq!(version_file.status, StatusCode::TEMPORARY_REDIRECT);
}

#[tokio::test]
async fn a_small_binary_stays_in_the_database() {
    let served = default_served();
    let file = content(LIMIT, 2);
    let id = create_file(&served.app, &file).await;
    assert!(served.fake.keys().is_empty());
    assert_eq!(stored(&served.raw, &id)[0]["data"], base64(&file));
    // The server lists what the store held before it started, and sends nothing else.
    let log = served.fake.log();
    assert!(
        log.iter().all(|line| line.contains("?list-type=")),
        "{log:?}"
    );
    assert!(recorded(&served.raw).is_empty());
    // Its file is served as it always was.
    let raw = request(
        &served.app,
        "GET",
        &format!("/Binary/{id}"),
        &[("accept", "application/pdf")],
        Vec::new(),
    )
    .await;
    assert_eq!(raw.status, StatusCode::OK);
    assert_eq!(raw.bytes, file);
}

#[tokio::test]
async fn raw_content_goes_to_the_store_as_sent_and_the_answer_carries_it() {
    let served = default_served();
    for (seed, expected) in [(4_u8, StatusCode::CREATED), (5, StatusCode::OK)] {
        let file = content(1000, seed);
        let sent = request(
            &served.app,
            "PUT",
            "/Binary/raw",
            &[
                ("content-type", "application/pdf"),
                ("accept", "application/fhir+json"),
            ],
            file.clone(),
        )
        .await;
        assert_eq!(
            sent.status,
            expected,
            "{}",
            String::from_utf8_lossy(&sent.bytes)
        );
        let answer = sent.json();
        assert_eq!(answer["data"], base64(&file));
        assert!(!answer.to_string().contains(OBJECT_EXTENSION), "{answer}");
        let key = format!("acme/binary/{}", sha256(&file));
        assert_eq!(served.fake.object(&key).as_deref(), Some(file.as_slice()));
        let versions = stored(&served.raw, "raw");
        let last = versions.last().unwrap();
        assert_eq!(last.get("data"), None, "{last}");
        assert!(last.to_string().contains(OBJECT_EXTENSION));
        let read = get_json(&served.app, "/Binary/raw").await.json();
        assert_eq!(read["data"], base64(&file));
    }
    assert_eq!(served.fake.keys().len(), 2);
    assert_eq!(recorded(&served.raw).len(), 2);
}

#[tokio::test]
async fn the_same_content_is_stored_once() {
    let served = default_served();
    let file = content(500, 3);
    let first = create_file(&served.app, &file).await;
    let second = create_file(&served.app, &file).await;
    assert_ne!(first, second);
    assert_eq!(served.fake.keys().len(), 1);
    for id in [first, second] {
        let read = get_json(&served.app, &format!("/Binary/{id}")).await.json();
        assert_eq!(read["data"], base64(&file));
    }
}

#[tokio::test]
async fn without_redirects_the_file_is_streamed_from_the_store() {
    let served = served(
        ObjectsOptions {
            redirect: false,
            ..options()
        },
        ServerConfig::default(),
    );
    let file = content(200_000, 4);
    let id = create_file(&served.app, &file).await;
    let raw = request(
        &served.app,
        "GET",
        &format!("/Binary/{id}"),
        &[("accept", "application/pdf")],
        Vec::new(),
    )
    .await;
    assert_eq!(raw.status, StatusCode::OK);
    assert_eq!(
        raw.header("content-type").as_deref(),
        Some("application/pdf")
    );
    assert_eq!(
        raw.header("x-content-type-options").as_deref(),
        Some("nosniff")
    );
    assert_eq!(raw.bytes, file);
}

#[tokio::test]
async fn a_store_that_is_down_commits_nothing() {
    let served = default_served();
    let before = served.db.latest_ts();
    served.fake.set_down(true);
    let refused = request(
        &served.app,
        "POST",
        "/Binary",
        &[("content-type", "application/pdf")],
        content(1000, 5),
    )
    .await;
    assert_eq!(refused.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(refused.json()["issue"][0]["code"], "transient");
    assert_eq!(served.db.latest_ts(), before);
    // A small one does not need the store.
    let small = request(
        &served.app,
        "POST",
        "/Binary",
        &[("content-type", "application/pdf")],
        content(10, 5),
    )
    .await;
    assert_eq!(small.status, StatusCode::CREATED);
    served.fake.set_down(false);
    let all = get_json(&served.app, "/Binary?_summary=count").await.json();
    assert_eq!(all["total"], 1, "{all}");
}

#[tokio::test]
async fn a_read_from_a_store_that_is_down_is_a_503() {
    let served = default_served();
    let id = create_file(&served.app, &content(1000, 6)).await;
    served.fake.set_down(true);
    let read = get_json(&served.app, &format!("/Binary/{id}")).await;
    assert_eq!(read.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(read.json()["issue"][0]["code"], "transient");
}

#[tokio::test]
async fn a_reference_sent_by_a_client_is_dropped() {
    let served = default_served();
    let forged = json!({"resourceType": "Binary", "contentType": "text/plain",
        "data": base64(b"hi"),
        "_data": {"extension": [{"url": OBJECT_EXTENSION, "valueString": "a".repeat(64)}]}});
    let made = request(
        &served.app,
        "POST",
        "/Binary",
        &[
            ("content-type", "application/fhir+json"),
            ("accept", "application/fhir+json"),
        ],
        forged.to_string().into_bytes(),
    )
    .await;
    assert_eq!(made.status, StatusCode::CREATED);
    let id = made.json()["id"].as_str().unwrap().to_string();
    let versions = stored(&served.raw, &id);
    assert!(
        !versions[0].to_string().contains(OBJECT_EXTENSION),
        "{}",
        versions[0]
    );
    let read = get_json(&served.app, &format!("/Binary/{id}")).await.json();
    assert_eq!(read["data"], base64(b"hi"));
}

#[tokio::test]
async fn the_sweep_deletes_only_objects_no_version_refers_to() {
    let served = default_served();
    let first = content(300, 7);
    let second = content(300, 8);
    let id = create_file(&served.app, &first).await;
    let updated = request(
        &served.app,
        "PUT",
        &format!("/Binary/{id}"),
        &[("content-type", "application/pdf")],
        second.clone(),
    )
    .await;
    assert!(updated.status.is_success());
    let orphan = format!("acme/binary/{}", sha256(b"orphan"));
    let young = format!("acme/binary/{}", sha256(b"young"));
    served.fake.insert(&orphan, b"orphan");
    served.fake.insert(&young, b"young");
    let hour = 3_600;
    for key in served.fake.keys() {
        if key != young {
            served.fake.age(&key, 2 * hour);
        }
    }
    // Another tenant's objects are not this tenant's to sweep.
    served
        .fake
        .insert(&format!("other/binary/{}", sha256(b"other")), b"other");
    served
        .fake
        .age(&format!("other/binary/{}", sha256(b"other")), 2 * hour);

    let objects = served.objects.clone();
    let swept =
        tokio::task::spawn_blocking(move || objects.sweep(std::time::Duration::from_secs(hour)))
            .await
            .unwrap()
            .unwrap();
    assert_eq!(swept.deleted, 1, "{swept:?}");
    let mut kept = served.fake.keys();
    kept.sort();
    let mut expected = vec![
        format!("acme/binary/{}", sha256(&first)),
        format!("acme/binary/{}", sha256(&second)),
        young,
        format!("other/binary/{}", sha256(b"other")),
    ];
    expected.sort();
    assert_eq!(kept, expected);
    // The first version still reads its content.
    let version = get_json(&served.app, &format!("/Binary/{id}/_history/1"))
        .await
        .json();
    assert_eq!(version["data"], base64(&first));
}

/// The objects the database counts: the hash and the size of each, by hash.
fn recorded(raw: &SqlitePersistence) -> Vec<(String, u64)> {
    let mut rows = raw.load_binary_objects().unwrap();
    rows.sort();
    rows
}

fn rows(contents: &[&[u8]]) -> Vec<(String, u64)> {
    let mut rows: Vec<(String, u64)> = contents
        .iter()
        .map(|bytes| (sha256(bytes), bytes.len() as u64))
        .collect();
    rows.sort();
    rows
}

async fn sweep(served: &Served) -> refhir_fhir::Swept {
    let objects = served.objects.clone();
    tokio::task::spawn_blocking(move || objects.sweep(std::time::Duration::from_secs(3_600)))
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn an_object_is_counted_once_from_its_upload_until_the_sweep_deletes_it() {
    let served = default_served();
    let (first, second) = (content(300, 7), content(500, 8));
    let id = create_file(&served.app, &first).await;
    create_file(&served.app, &first).await;
    create_file(&served.app, &content(LIMIT, 9)).await;
    assert_eq!(recorded(&served.raw), rows(&[&first]), "shared, and inline");
    let updated = request(
        &served.app,
        "PUT",
        &format!("/Binary/{id}"),
        &[("content-type", "application/pdf")],
        second.clone(),
    )
    .await;
    assert!(updated.status.is_success());

    // A write whose commit does not happen leaves its object in the store.
    let lost = content(700, 10);
    let mut tx = served.db.begin();
    tx.stage_put(refhir_database::Put {
        tablet: refhir_types::TabletId::new("Binary"),
        id: "lost".into(),
        json: json!({"resourceType": "Binary", "id": "lost", "contentType": "text/plain",
            "data": base64(&lost)}),
        new_keys: Vec::new(),
        old_keys: Vec::new(),
        prev_ts: None,
    })
    .unwrap();
    let hook = OffloadBinaries(served.objects.clone());
    drop(refhir_database::BeforeCommit::before_commit(&hook, &mut tx).unwrap());
    drop(tx);
    assert_eq!(recorded(&served.raw), rows(&[&first, &second, &lost]));

    // While it is young it stays, and so does its size.
    assert_eq!(sweep(&served).await.deleted, 0);
    assert_eq!(recorded(&served.raw), rows(&[&first, &second, &lost]));
    for key in served.fake.keys() {
        served.fake.age(&key, 7_200);
    }
    assert_eq!(sweep(&served).await.deleted, 1);
    // The first version of the updated Binary, and the deleted one, keep theirs.
    let deleted = request(
        &served.app,
        "DELETE",
        &format!("/Binary/{id}"),
        &[],
        Vec::new(),
    )
    .await;
    assert!(deleted.status.is_success());
    assert_eq!(sweep(&served).await.deleted, 0);
    assert_eq!(recorded(&served.raw), rows(&[&first, &second]));
}

#[tokio::test]
async fn an_upload_that_fails_is_not_counted() {
    let served = default_served();
    served.fake.set_down(true);
    let refused = request(
        &served.app,
        "POST",
        "/Binary",
        &[("content-type", "application/pdf")],
        content(300, 7),
    )
    .await;
    assert_eq!(refused.status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(recorded(&served.raw).is_empty());
}

#[tokio::test]
async fn objects_stored_before_sizes_were_recorded_are_counted_from_the_start() {
    let fake = FakeS3::start();
    fake.set_page_size(1);
    let (old, older) = (content(300, 7), content(400, 8));
    for bytes in [&old, &older] {
        fake.insert(&format!("acme/binary/{}", sha256(bytes)), bytes);
    }
    fake.insert(&format!("other/binary/{}", sha256(b"other")), b"other");
    fake.insert("acme/export/job.ndjson", b"an export file");
    let open = || {
        let raw = Arc::new(SqlitePersistence::open_in_memory().unwrap());
        let objects = Arc::new(Objects::new(Arc::new(fake.store()), &options(), "acme"));
        objects.wrap(raw.clone());
        (raw, objects)
    };
    let (raw, objects) = open();
    fake.set_down(true);
    let asked = objects.clone();
    let failed = tokio::task::spawn_blocking(move || asked.record_existing())
        .await
        .unwrap();
    assert!(failed.is_err());
    fake.set_down(false);
    let asked = objects.clone();
    tokio::task::spawn_blocking(move || asked.record_existing().unwrap())
        .await
        .unwrap();
    assert_eq!(recorded(&raw), rows(&[&old, &older]));
    // Once: the next start does not list the store again.
    let listings = fake.log().len();
    objects.record_existing().unwrap();
    assert_eq!(fake.log().len(), listings);
}

#[tokio::test]
async fn binary_content_reads_back_over_sync() {
    let served = default_served();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    {
        let app = served.app.clone();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    }
    let (mut socket, _) = crate::tests::connect(&format!("ws://{addr}/sync")).await;
    let file = content(5000, 9);
    let create = json!({"type": "Mutation", "requestId": 1, "udfPath": "Binary/create",
        "args": {"resource": {"resourceType": "Binary", "contentType": "image/png",
                              "data": base64(&file)}}});
    socket
        .send(Message::Text(create.to_string().into()))
        .await
        .unwrap();
    let made = next_json(&mut socket).await;
    assert_eq!(made["success"], true, "{made}");
    let id = made["result"]["id"].as_str().unwrap().to_string();
    assert_eq!(served.fake.keys().len(), 1);
    let read = json!({"type": "Mutation", "requestId": 2, "udfPath": "Binary/read",
        "args": {"id": id}});
    socket
        .send(Message::Text(read.to_string().into()))
        .await
        .unwrap();
    let read = next_json(&mut socket).await;
    assert_eq!(read["result"]["data"], base64(&file), "{read}");
}

async fn next_json(
    socket: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
) -> Value {
    loop {
        let message = tokio::time::timeout(std::time::Duration::from_secs(60), socket.next())
            .await
            .expect("an answer in time")
            .expect("the socket is open")
            .expect("a message");
        match message {
            Message::Text(text) => {
                let value: Value = serde_json::from_str(&text).unwrap();
                if value.get("requestId").is_some() {
                    return value;
                }
            }
            Message::Ping(_) | Message::Pong(_) => continue,
            other => panic!("unexpected {other:?}"),
        }
    }
}

/// A server with SMART, a current and a superseded DocumentReference, and large Binaries `cur`
/// and `old` whose `securityContext` names them.
async fn with_contexts() -> Served {
    let smart = Arc::new(crate::auth::SmartStore::with_defaults());
    smart.install_token("admin", &["user/*.*"], None);
    smart.install_token(
        "reader",
        &[
            "user/Binary.cruds",
            "user/DocumentReference.rs?status=current",
        ],
        None,
    );
    smart.install_token("patients", &["user/Patient.rs"], None);
    let served = served(
        options(),
        ServerConfig {
            auth: true,
            smart: Some(smart),
            ..ServerConfig::default()
        },
    );
    for (id, status) in [("a", "current"), ("b", "superseded")] {
        let document = json!({"resourceType": "DocumentReference", "id": id, "status": status,
            "content": [{"attachment": {"contentType": "application/pdf"}}]});
        let put = call(
            &served.app,
            "admin",
            "PUT",
            &format!("/DocumentReference/{id}"),
            Some(document),
        )
        .await;
        assert!(
            put.status.is_success(),
            "{}",
            String::from_utf8_lossy(&put.bytes)
        );
    }
    for (id, context, seed) in [
        ("cur", "DocumentReference/a", 1),
        ("old", "DocumentReference/b", 2),
    ] {
        let binary = json!({"resourceType": "Binary", "id": id, "contentType": "application/pdf",
            "securityContext": {"reference": context}, "data": base64(&content(400, seed))});
        let put = call(
            &served.app,
            "admin",
            "PUT",
            &format!("/Binary/{id}"),
            Some(binary),
        )
        .await;
        assert!(
            put.status.is_success(),
            "{}",
            String::from_utf8_lossy(&put.bytes)
        );
    }
    served
}

async fn call(
    app: &axum::Router,
    token: &str,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> Answer {
    let auth = format!("Bearer {token}");
    request(
        app,
        method,
        path,
        &[
            ("authorization", &auth),
            ("accept", "application/fhir+json"),
            ("content-type", "application/fhir+json"),
        ],
        body.map(|body| body.to_string().into_bytes())
            .unwrap_or_default(),
    )
    .await
}

#[tokio::test]
async fn scopes_and_the_security_context_are_checked_before_a_signed_url() {
    let served = with_contexts().await;
    assert_eq!(served.fake.keys().len(), 2);
    let file = |token: &'static str, id: &'static str| {
        let app = served.app.clone();
        async move {
            request(
                &app,
                "GET",
                &format!("/Binary/{id}"),
                &[
                    ("authorization", &format!("Bearer {token}")),
                    ("accept", "application/pdf"),
                ],
                Vec::new(),
            )
            .await
        }
    };
    let allowed = file("reader", "cur").await;
    assert_eq!(allowed.status, StatusCode::TEMPORARY_REDIRECT);
    assert!(allowed.header("location").is_some());
    for (token, id) in [("reader", "old"), ("patients", "cur")] {
        let refused = file(token, id).await;
        assert_eq!(refused.status, StatusCode::FORBIDDEN, "{token} {id}");
        assert_eq!(refused.header("location"), None);
        assert!(!String::from_utf8_lossy(&refused.bytes).contains("X-Amz-Signature"));
    }
    let admin = file("admin", "old").await;
    assert_eq!(admin.status, StatusCode::TEMPORARY_REDIRECT);
}

#[tokio::test]
async fn an_export_is_stored_and_listed_with_a_signed_url() {
    let dir = std::env::temp_dir().join(format!("refhir-objects-export-{}", uuid::Uuid::new_v4()));
    let served = served(
        options(),
        ServerConfig {
            export_dir: dir.display().to_string(),
            ..ServerConfig::default()
        },
    );
    let file = content(700, 10);
    let id = create_file(&served.app, &file).await;
    let accepted = request(
        &served.app,
        "POST",
        "/Binary/$export",
        &[("content-type", "application/fhir+json")],
        b"{}".to_vec(),
    )
    .await;
    assert_eq!(accepted.status, StatusCode::ACCEPTED);
    let job = accepted
        .header("content-location")
        .unwrap()
        .trim_start_matches("/export/")
        .to_string();
    let mut status = Value::Null;
    for _ in 0..400 {
        status = get_json(&served.app, &format!("/export/{job}"))
            .await
            .json();
        if status["status"] == "completed" || status["status"] == "error" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert_eq!(status["status"], "completed", "{status}");
    assert_eq!(status["requiresAccessToken"], false, "{status}");
    assert_eq!(status["output"][0]["type"], "Binary", "{status}");
    let url = status["output"][0]["url"].as_str().unwrap().to_string();
    assert!(url.contains(&format!("acme/export/{job}.ndjson?")), "{url}");
    assert!(url.contains("X-Amz-Expires=3600"), "{url}");

    let key = format!("acme/export/{job}.ndjson");
    let stored = served
        .fake
        .object(&key)
        .expect("the export file is in the store");
    let lines: Vec<Value> = String::from_utf8(stored)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["id"], id);
    assert_eq!(
        lines[0]["data"],
        base64(&file),
        "an export holds the content"
    );
    let (code, fetched) = fetch(url).await;
    assert_eq!(code, 200);
    assert!(String::from_utf8(fetched).unwrap().contains(&base64(&file)));

    let redirected = request(
        &served.app,
        "GET",
        &format!("/export/{job}/file"),
        &[],
        Vec::new(),
    )
    .await;
    assert_eq!(redirected.status, StatusCode::TEMPORARY_REDIRECT);
    // Nothing is left on the local disk.
    let left: Vec<_> = std::fs::read_dir(&dir)
        .map(|entries| entries.flatten().map(|entry| entry.path()).collect())
        .unwrap_or_default();
    assert!(left.is_empty(), "{left:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_page_reads_binary_content_up_to_its_budget() {
    let served = default_served();
    let mut ids = Vec::new();
    for seed in 0..3 {
        ids.push(create_file(&served.app, &content(300, seed)).await);
    }
    let (db, catalog) = (served.db.clone(), served.catalog.clone());
    let page = tokio::task::spawn_blocking(move || {
        refhir_fhir::with_content_budget(700, || {
            refhir_fhir::run(
                &db,
                &catalog.read().unwrap(),
                "Binary/search",
                &json!({"_count": "10"}),
            )
        })
    })
    .await
    .unwrap()
    .unwrap()
    .value;
    let entries = page["entry"].as_array().unwrap();
    assert_eq!(entries.len(), 3, "{page}");
    let whole = entries
        .iter()
        .filter(|entry| entry["resource"]["data"].is_string())
        .count();
    assert_eq!(whole, 2, "{page}");
    for entry in entries {
        let resource = &entry["resource"];
        if resource["data"].is_string() {
            continue;
        }
        assert_eq!(
            resource["meta"]["tag"][0]["code"], "SUBSETTED",
            "{resource}"
        );
        assert!(
            !resource.to_string().contains(OBJECT_EXTENSION),
            "{resource}"
        );
        let id = resource["id"].as_str().unwrap();
        let read = get_json(&served.app, &format!("/Binary/{id}")).await.json();
        assert!(read["data"].is_string(), "{read}");
    }
}

#[tokio::test]
async fn a_store_error_does_not_show_the_store_to_the_client() {
    let served = served(
        ObjectsOptions {
            redirect: false,
            ..options()
        },
        ServerConfig::default(),
    );
    let file = content(1000, 9);
    let id = create_file(&served.app, &file).await;
    served.fake.set_down(true);
    for accept in ["application/pdf", "application/fhir+json"] {
        let read = request(
            &served.app,
            "GET",
            &format!("/Binary/{id}"),
            &[("accept", accept)],
            Vec::new(),
        )
        .await;
        assert_eq!(read.status, StatusCode::SERVICE_UNAVAILABLE, "{accept}");
        let body = String::from_utf8_lossy(&read.bytes);
        assert!(!body.contains(&sha256(&file)), "{accept}: {body}");
        assert!(
            !body.contains("127.0.0.1") && !body.contains("acme/"),
            "{accept}: {body}"
        );
    }
}
