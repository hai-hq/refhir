//! `Binary` as FHIR R4 has it (http.html#binary): created and updated with the raw content as the
//! body, its `Content-Type` the Binary's `contentType` and `X-Security-Context` its
//! `securityContext`; read back as that content when the `Accept` names no FHIR format and no
//! `_format` asks for one. And a file of 10 MB, as JSON, through a tenant host over REST and
//! `/sync`, with the request limit just above where it is refused.

use std::sync::{Arc, RwLock};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use base64::Engine as _;
use futures_util::{SinkExt, StreamExt};
use http_body_util::BodyExt;
use refhir_database::Database;
use refhir_fhir::{install_package_dir, r4_dir, Catalog, ConformanceStore};
use refhir_sqlite::SqlitePersistence;
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;
use tower::ServiceExt;

use crate::tenancy::{HostConfig, Routing, TenantHost, TenantLimits, TenantState};
use crate::{tenant_app, ServerConfig, DEFAULT_MAX_REQUEST_BYTES};

type Parts = (
    Arc<Database>,
    Arc<RwLock<Catalog>>,
    Arc<dyn ConformanceStore>,
);

/// A server on the R4 package, with Patient `p1` for a Binary's `securityContext` to point at.
fn r4() -> Parts {
    let store = Arc::new(SqlitePersistence::open_in_memory().unwrap());
    let db = Arc::new(Database::open(store.clone()).unwrap());
    let catalog = Arc::new(RwLock::new(Catalog::empty()));
    install_package_dir(store.as_ref(), &db, &catalog, r4_dir()).unwrap();
    catalog.write().unwrap().set_update_create(true);
    let loaded = catalog.read().unwrap();
    refhir_fhir::run(
        &db,
        &loaded,
        "Patient/update",
        &json!({"id": "p1", "resource": {"resourceType": "Patient", "id": "p1"}}),
    )
    .unwrap();
    drop(loaded);
    (db, catalog, store)
}

fn server() -> axum::Router {
    let (db, catalog, store) = r4();
    crate::app(db, catalog, store)
}

/// A host serving tenant `a` at `/t/a`, with the limit every server has unless it is set.
fn host() -> axum::Router {
    let host = TenantHost::new(HostConfig {
        routing: Routing {
            path_prefix: Some("/t".into()),
            ..Routing::default()
        },
        role: "primary".into(),
        ..HostConfig::default()
    });
    let (db, catalog, store) = r4();
    let config = ServerConfig {
        tenant: Some("a".into()),
        ..ServerConfig::default()
    };
    host.set(
        "a",
        TenantState::Ready(Arc::new(tenant_app(db, catalog, store, config))),
        TenantLimits::default(),
    );
    host.set_ready();
    host.router()
}

struct Answer {
    status: StatusCode,
    content_type: String,
    security_context: Option<String>,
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
}

async fn request(
    router: &axum::Router,
    method: &str,
    uri: &str,
    headers: &[(&str, &str)],
    body: Vec<u8>,
) -> Answer {
    let mut builder = Request::builder().method(method).uri(uri);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let response = router
        .clone()
        .oneshot(builder.body(Body::from(body)).unwrap())
        .await
        .unwrap();
    let header = |name: &str| {
        response
            .headers()
            .get(name)
            .map(|value| value.to_str().unwrap().to_string())
    };
    let (status, content_type, security_context) = (
        response.status(),
        header("content-type").unwrap_or_default(),
        header("x-security-context"),
    );
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    Answer {
        status,
        content_type,
        security_context,
        bytes: bytes.to_vec(),
    }
}

/// Every byte value, so nothing survives that a text round trip would change.
fn pdf_like(len: usize) -> Vec<u8> {
    let mut bytes = b"%PDF-1.7\n".to_vec();
    bytes.extend((0..len).map(|n| (n * 7 % 256) as u8));
    bytes
}

fn decoded(binary: &Value) -> Vec<u8> {
    base64::engine::general_purpose::STANDARD
        .decode(binary["data"].as_str().expect("data"))
        .unwrap()
}

#[tokio::test]
async fn raw_content_is_stored_as_sent_with_its_type_and_security_context() {
    let app = server();
    let content = pdf_like(4096);
    let made = request(
        &app,
        "POST",
        "/Binary",
        &[
            ("content-type", "application/pdf"),
            ("x-security-context", "Patient/p1"),
        ],
        content.clone(),
    )
    .await;
    assert_eq!(made.status, StatusCode::CREATED, "{}", made.json());
    let id = made.json()["id"].as_str().unwrap().to_string();

    let stored = request(
        &app,
        "GET",
        &format!("/Binary/{id}"),
        &[("accept", "application/fhir+json")],
        Vec::new(),
    )
    .await
    .json();
    assert_eq!(stored["contentType"], "application/pdf");
    assert_eq!(stored["securityContext"]["reference"], "Patient/p1");
    assert_eq!(decoded(&stored), content);

    // An update by content replaces it, and with no `X-Security-Context` there is none.
    let replaced = pdf_like(10);
    let updated = request(
        &app,
        "PUT",
        &format!("/Binary/{id}"),
        &[("content-type", "image/png")],
        replaced.clone(),
    )
    .await;
    assert_eq!(updated.status, StatusCode::OK, "{}", updated.json());
    let stored = request(&app, "GET", &format!("/Binary/{id}"), &[], Vec::new())
        .await
        .json();
    assert_eq!(stored["contentType"], "image/png");
    assert!(stored.get("securityContext").is_none(), "{stored}");
    assert_eq!(decoded(&stored), replaced);

    // A conditional update takes content too.
    let conditional = request(
        &app,
        "PUT",
        &format!("/Binary?_id={id}"),
        &[("content-type", "text/plain")],
        b"conditional".to_vec(),
    )
    .await;
    assert_eq!(conditional.status, StatusCode::OK, "{}", conditional.json());
    let stored = request(&app, "GET", &format!("/Binary/{id}"), &[], Vec::new())
        .await
        .json();
    assert_eq!(stored["contentType"], "text/plain");
    assert_eq!(decoded(&stored), b"conditional");

    // A body sent as FHIR JSON is still the resource, not content.
    let resource = json!({"resourceType": "Binary", "contentType": "text/plain", "data": "aGk="});
    let made = request(
        &app,
        "POST",
        "/Binary",
        &[("content-type", "application/fhir+json")],
        resource.to_string().into_bytes(),
    )
    .await;
    assert_eq!(made.status, StatusCode::CREATED, "{}", made.json());
    assert_eq!(made.json()["data"], "aGk=");
}

#[tokio::test]
async fn a_read_returns_the_content_unless_a_fhir_format_is_asked_for() {
    let app = server();
    let content = pdf_like(2048);
    let made = request(
        &app,
        "POST",
        "/Binary",
        &[
            ("content-type", "application/pdf"),
            ("x-security-context", "Patient/p1"),
        ],
        content.clone(),
    )
    .await;
    let id = made.json()["id"].as_str().unwrap().to_string();
    let uri = format!("/Binary/{id}");

    let raw = request(
        &app,
        "GET",
        &uri,
        &[("accept", "application/pdf")],
        Vec::new(),
    )
    .await;
    assert_eq!(raw.status, StatusCode::OK);
    assert_eq!(raw.content_type, "application/pdf");
    assert_eq!(raw.security_context.as_deref(), Some("Patient/p1"));
    assert_eq!(raw.bytes, content);

    let resource = request(
        &app,
        "GET",
        &uri,
        &[("accept", "application/fhir+json")],
        Vec::new(),
    )
    .await;
    assert_eq!(resource.content_type, "application/fhir+json");
    assert_eq!(resource.json()["resourceType"], "Binary");
    assert_eq!(decoded(&resource.json()), content);

    // `_format` wins over the `Accept`.
    let formatted = request(
        &app,
        "GET",
        &format!("{uri}?_format=json"),
        &[("accept", "application/pdf")],
        Vec::new(),
    )
    .await;
    assert_eq!(formatted.content_type, "application/fhir+json");
    assert_eq!(formatted.json()["id"], id.as_str());

    // Data the validator takes, unpadded and with a line break, is still returned as content.
    let unpadded = request(
        &app,
        "POST",
        "/Binary",
        &[("content-type", "application/fhir+json")],
        json!({"resourceType": "Binary", "contentType": "text/plain", "data": "QUJD\nRA"})
            .to_string()
            .into_bytes(),
    )
    .await;
    assert_eq!(unpadded.status, StatusCode::CREATED, "{}", unpadded.json());
    let unpadded_id = unpadded.json()["id"].as_str().unwrap().to_string();
    let content_of = request(
        &app,
        "GET",
        &format!("/Binary/{unpadded_id}"),
        &[("accept", "text/plain")],
        Vec::new(),
    )
    .await;
    assert_eq!(content_of.status, StatusCode::OK);
    assert_eq!(content_of.bytes, b"ABCD");

    // No `Accept` at all is the resource, as for every other type.
    let plain = request(&app, "GET", &uri, &[], Vec::new()).await;
    assert_eq!(plain.content_type, "application/fhir+json");

    // A version is read the same way.
    let version = resource.json()["meta"]["versionId"]
        .as_str()
        .unwrap()
        .to_string();
    let old = request(
        &app,
        "GET",
        &format!("{uri}/_history/{version}"),
        &[("accept", "application/pdf")],
        Vec::new(),
    )
    .await;
    assert_eq!(old.bytes, content);
}

/// How many Binaries tenant `a` holds.
async fn binaries(router: &axum::Router) -> u64 {
    let found = request(
        router,
        "GET",
        "/t/a/Binary?_summary=count",
        &[("accept", "application/fhir+json")],
        Vec::new(),
    )
    .await
    .json();
    found["total"].as_u64().expect("total")
}

/// A Binary of `len` bytes as FHIR JSON.
fn binary_json(content: &[u8]) -> Value {
    json!({
        "resourceType": "Binary",
        "contentType": "application/pdf",
        "data": base64::engine::general_purpose::STANDARD.encode(content)
    })
}

/// A Binary whose JSON is `size` bytes long.
fn binary_json_of_size(size: usize) -> String {
    let empty =
        json!({"resourceType": "Binary", "contentType": "application/pdf", "data": ""}).to_string();
    let data = "A".repeat(size - empty.len());
    json!({"resourceType": "Binary", "contentType": "application/pdf", "data": data}).to_string()
}

const TEN_MB: usize = 10 * 1000 * 1000;

#[tokio::test]
async fn a_ten_megabyte_file_goes_through_a_tenant_host_over_rest() {
    let router = host();
    let content = pdf_like(TEN_MB);
    let body = binary_json(&content).to_string();
    assert!(body.len() > 13_000_000, "about 13.4 MB as JSON");
    let made = request(
        &router,
        "POST",
        "/t/a/Binary",
        &[("content-type", "application/fhir+json")],
        body.into_bytes(),
    )
    .await;
    assert_eq!(made.status, StatusCode::CREATED);
    let id = made.json()["id"].as_str().unwrap().to_string();
    let read = request(
        &router,
        "GET",
        &format!("/t/a/Binary/{id}"),
        &[("accept", "application/pdf")],
        Vec::new(),
    )
    .await;
    assert_eq!(read.status, StatusCode::OK);
    assert!(read.bytes == content, "the content came back changed");

    // At the limit it is taken; a byte over, it is refused and nothing is written.
    let before = binaries(&router).await;
    let over = binary_json_of_size(DEFAULT_MAX_REQUEST_BYTES + 1);
    let refused = request(
        &router,
        "POST",
        "/t/a/Binary",
        &[("content-type", "application/fhir+json")],
        over.into_bytes(),
    )
    .await;
    assert_eq!(refused.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(refused.json()["issue"][0]["code"], "too-costly");
    // Said in `Content-Length`, it is refused before it is read.
    let declared = request(
        &router,
        "POST",
        "/t/a/Binary",
        &[
            ("content-type", "application/pdf"),
            (
                "content-length",
                &(DEFAULT_MAX_REQUEST_BYTES + 1).to_string(),
            ),
        ],
        Vec::new(),
    )
    .await;
    assert_eq!(declared.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(declared.json()["issue"][0]["code"], "too-costly");
    // Content that fits the limit raw but not as base64 JSON is refused: it could not be sent
    // back as the resource.
    let raw = request(
        &router,
        "POST",
        "/t/a/Binary",
        &[("content-type", "application/pdf")],
        vec![7u8; DEFAULT_MAX_REQUEST_BYTES / 4 * 3],
    )
    .await;
    assert_eq!(raw.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(raw.json()["issue"][0]["code"], "too-costly");
    assert_eq!(binaries(&router).await, before);
    // A GET that a route reads a body for is held to the limit too.
    let summary = request(
        &router,
        "GET",
        "/t/a/Patient/p1/$summary",
        &[],
        vec![b' '; DEFAULT_MAX_REQUEST_BYTES + 1],
    )
    .await;
    assert_eq!(summary.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(summary.json()["issue"][0]["code"], "too-costly");

    let at = binary_json_of_size(DEFAULT_MAX_REQUEST_BYTES);
    let taken = request(
        &router,
        "POST",
        "/t/a/Binary",
        &[("content-type", "application/fhir+json")],
        at.into_bytes(),
    )
    .await;
    assert_eq!(taken.status, StatusCode::CREATED);
    assert_eq!(binaries(&router).await, before + 1);
}

#[tokio::test]
async fn a_ten_megabyte_file_goes_through_a_tenant_host_over_sync() {
    let router = host();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    {
        let router = router.clone();
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    }
    let (mut socket, _) = crate::tests::connect(&format!("ws://{addr}/t/a/sync")).await;

    let content = pdf_like(TEN_MB);
    let create = json!({"type": "Mutation", "requestId": 1, "udfPath": "Binary/create",
        "args": {"resource": binary_json(&content)}});
    socket
        .send(Message::Text(create.to_string().into()))
        .await
        .unwrap();
    let made = next_json(&mut socket).await;
    assert_eq!(made["success"], true, "{}", made["result"]);
    let id = made["result"]["id"].as_str().unwrap().to_string();

    let read = json!({"type": "Mutation", "requestId": 2, "udfPath": "Binary/read",
        "args": {"id": id}});
    socket
        .send(Message::Text(read.to_string().into()))
        .await
        .unwrap();
    let read = next_json(&mut socket).await;
    assert_eq!(read["success"], true, "{}", read["result"]);
    assert!(
        decoded(&read["result"]) == content,
        "the content came back changed"
    );

    // A message over the limit is answered as REST answers it, and nothing is written.
    let before = binaries(&router).await;
    let over = format!(
        r#"{{"type":"Mutation","requestId":3,"udfPath":"Binary/create","args":{{"resource":{}}}}}"#,
        binary_json_of_size(DEFAULT_MAX_REQUEST_BYTES)
    );
    assert!(over.len() > DEFAULT_MAX_REQUEST_BYTES);
    socket.send(Message::Text(over.into())).await.unwrap();
    let refused = next_json(&mut socket).await;
    assert_eq!(refused["requestId"], 3);
    assert_eq!(refused["success"], false);
    assert_eq!(refused["result"]["issue"][0]["code"], "too-costly");
    assert_eq!(binaries(&router).await, before);

    // The socket goes on.
    let again = json!({"type": "Mutation", "requestId": 4, "udfPath": "Binary/read",
        "args": {"id": id}});
    socket
        .send(Message::Text(again.to_string().into()))
        .await
        .unwrap();
    assert_eq!(next_json(&mut socket).await["success"], true);
}

async fn next_json(
    socket: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
) -> Value {
    loop {
        let message = tokio::time::timeout(std::time::Duration::from_secs(120), socket.next())
            .await
            .expect("an answer in time")
            .expect("the socket is open")
            .expect("a message");
        match message {
            Message::Text(text) => return serde_json::from_str(&text).unwrap(),
            Message::Ping(_) | Message::Pong(_) => continue,
            other => panic!("unexpected {other:?}"),
        }
    }
}

/// The server the `securityContext` tests run on (R4 binary.html#security, issue 90), with
/// DocumentReference `a` (current) and `b` (superseded), and four Binaries: `x` whose context is
/// `a`, `y` whose context is `b`, `z` whose context was deleted, and `w` with none. The tokens:
///
/// - `admin` may do anything;
/// - `reader` may do anything to a Binary, but reads only the DocumentReferences that are current
///   and changes none;
/// - `writer` may do anything to a Binary, and reads and changes the current DocumentReferences;
/// - `documents` reads every Binary and every DocumentReference;
/// - `p1` reads what is patient `p1`'s.
async fn with_contexts(config: ServerConfig) -> axum::Router {
    let (db, catalog, store) = r4();
    let smart = Arc::new(crate::auth::SmartStore::with_defaults());
    smart.install_token("admin", &["user/*.*"], None);
    smart.install_token(
        "reader",
        &[
            "user/Binary.cruds",
            "user/DocumentReference.rs?status=current",
            "user/Composition.rs",
        ],
        None,
    );
    smart.install_token(
        "writer",
        &[
            "user/Binary.cruds",
            "user/DocumentReference.rus?status=current",
        ],
        None,
    );
    smart.install_token(
        "documents",
        &["user/Binary.rs", "user/DocumentReference.rs"],
        None,
    );
    smart.install_token("p1", &["patient/*.rs"], Some("p1"));
    let app = crate::app_with(
        db,
        catalog,
        store,
        ServerConfig {
            auth: true,
            smart: Some(smart),
            ..config
        },
    );
    let put = |path: &str, body: Value| {
        let app = app.clone();
        let path = path.to_string();
        async move {
            let answer = call(&app, "admin", "PUT", &path, Some(body)).await;
            assert!(
                answer.status.is_success(),
                "{path}: {}",
                String::from_utf8_lossy(&answer.bytes)
            );
        }
    };
    put("/DocumentReference/a", document("a", "current")).await;
    put("/DocumentReference/b", document("b", "superseded")).await;
    put("/Binary/x", binary("x", Some("DocumentReference/a"))).await;
    put("/Binary/y", binary("y", Some("DocumentReference/b"))).await;
    // A context that is gone (made, pointed at, then deleted).
    put("/DocumentReference/gone", document("gone", "current")).await;
    put("/Binary/z", binary("z", Some("DocumentReference/gone"))).await;
    let removed = call(&app, "admin", "DELETE", "/DocumentReference/gone", None).await;
    assert!(
        removed.status.is_success(),
        "{}",
        String::from_utf8_lossy(&removed.bytes)
    );
    put("/Binary/w", binary("w", None)).await;
    app
}

fn document(id: &str, status: &str) -> Value {
    json!({"resourceType": "DocumentReference", "id": id, "status": status,
           "subject": {"reference": "Patient/p1"},
           "content": [{"attachment": {"contentType": "text/plain"}}]})
}

fn binary(id: &str, context: Option<&str>) -> Value {
    let mut value = json!({"resourceType": "Binary", "id": id, "contentType": "text/html",
                           "data": base64::engine::general_purpose::STANDARD.encode("<script>alert(1)</script>")});
    if let Some(context) = context {
        value["securityContext"] = json!({"reference": context});
    }
    value
}

/// `method` on `path` with `token`, the body (if any) sent and the answer asked for as FHIR JSON.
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

/// The ids of the resources of `type_name` in a Bundle, sorted.
fn ids_of(bundle: &Value, type_name: &str) -> Vec<String> {
    let mut ids: Vec<String> = bundle["entry"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.get("resource"))
        .filter(|resource| resource["resourceType"] == type_name)
        .filter_map(|resource| resource["id"].as_str().map(str::to_string))
        .collect();
    ids.sort_unstable();
    ids
}

/// A Binary with a `securityContext` is reached as the resource it names is (R4
/// binary.html#security, issue 90): read by those who may read it, changed by those who may
/// change it, left out of a search for the rest; a patient's when that resource is theirs.
#[tokio::test]
async fn a_binary_is_reached_as_its_security_context_is() {
    let app = with_contexts(ServerConfig::default()).await;
    let get = |token: &str, path: &str, accept: &str| {
        let app = app.clone();
        let auth = format!("Bearer {token}");
        let path = path.to_string();
        let accept = accept.to_string();
        async move {
            request(
                &app,
                "GET",
                &path,
                &[("authorization", &auth), ("accept", &accept)],
                Vec::new(),
            )
            .await
        }
    };
    let json_type = "application/fhir+json";
    for (path, expected) in [
        ("/Binary/x", StatusCode::OK),
        ("/Binary/y", StatusCode::FORBIDDEN),
        ("/Binary/z", StatusCode::FORBIDDEN),
        ("/Binary/w", StatusCode::OK),
    ] {
        assert_eq!(
            get("reader", path, json_type).await.status,
            expected,
            "{path} as JSON"
        );
        assert_eq!(
            get("reader", path, "text/html").await.status,
            expected,
            "{path} raw"
        );
    }
    let search = get("reader", "/Binary", json_type).await.json();
    assert_eq!(ids_of(&search, "Binary"), ["w", "x"], "{search}");

    // Changing the Binary needs leave to change what it names: the reader may only read it.
    let changed = call(
        &app,
        "reader",
        "PUT",
        "/Binary/x",
        Some(binary("x", Some("DocumentReference/a"))),
    )
    .await;
    assert_eq!(changed.status, StatusCode::FORBIDDEN);
    let deleted = call(&app, "reader", "DELETE", "/Binary/x", None).await;
    assert_eq!(deleted.status, StatusCode::FORBIDDEN);
    // Nor does a new Binary get a context the caller may not change.
    let created = call(
        &app,
        "reader",
        "POST",
        "/Binary",
        Some(binary("new", Some("DocumentReference/a"))),
    )
    .await;
    assert_eq!(created.status, StatusCode::FORBIDDEN);

    // A patient token reads the Binary whose context is in their compartment, and not one
    // without a context.
    assert_eq!(
        get("p1", "/Binary/x", json_type).await.status,
        StatusCode::OK
    );
    assert_ne!(
        get("p1", "/Binary/w", json_type).await.status,
        StatusCode::OK
    );

    // Content a browser would run is sent so that it does not run.
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/Binary/x")
                .header("authorization", "Bearer admin")
                .header("accept", "text/html")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let headers = response.headers();
    assert_eq!(headers["x-content-type-options"], "nosniff");
    assert!(headers["content-security-policy"]
        .to_str()
        .unwrap()
        .starts_with("sandbox"));
    assert_eq!(headers["content-disposition"], "attachment");
}

/// Versions and history of a Binary are read as the Binary is, and a type's history leaves out
/// the Binaries the caller may not read.
#[tokio::test]
async fn a_binarys_versions_and_history_follow_its_security_context() {
    let app = with_contexts(ServerConfig::default()).await;
    for (id, expected) in [("x", StatusCode::OK), ("y", StatusCode::FORBIDDEN)] {
        let version = call(&app, "admin", "GET", &format!("/Binary/{id}"), None)
            .await
            .json()["meta"]["versionId"]
            .as_str()
            .unwrap()
            .to_string();
        let vread = call(
            &app,
            "reader",
            "GET",
            &format!("/Binary/{id}/_history/{version}"),
            None,
        )
        .await;
        assert_eq!(vread.status, expected, "vread {id}");
        let history = call(
            &app,
            "reader",
            "GET",
            &format!("/Binary/{id}/_history"),
            None,
        )
        .await;
        assert_eq!(history.status, expected, "history of {id}");
    }
    let history = call(&app, "reader", "GET", "/Binary/_history", None).await;
    assert_eq!(history.status, StatusCode::OK);
    let history = history.json();
    assert_eq!(ids_of(&history, "Binary"), ["w", "x"], "{history}");
    assert!(history.get("total").is_none(), "{history}");
    // Whoever may read every DocumentReference reads the whole history.
    let history = call(&app, "documents", "GET", "/Binary/_history", None)
        .await
        .json();
    assert_eq!(
        ids_of(&history, "Binary"),
        ["w", "x", "y", "z"],
        "{history}"
    );
}

/// A context that names a resource that is not there refuses everyone but a caller that may
/// read every resource of its type.
#[tokio::test]
async fn a_binary_whose_context_is_gone_is_read_only_by_who_reads_every_one_of_its_type() {
    let app = with_contexts(ServerConfig::default()).await;
    assert_eq!(
        call(&app, "reader", "GET", "/Binary/z", None).await.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call(&app, "documents", "GET", "/Binary/z", None)
            .await
            .status,
        StatusCode::OK
    );
}

/// Update and delete follow leave to change the resource a Binary names: the one it names now,
/// and the one a new version would name, however the change is sent.
#[tokio::test]
async fn changing_a_binary_follows_leave_to_change_its_security_context() {
    let app = with_contexts(ServerConfig::default()).await;
    let status = |token: &'static str, method: &'static str, path: &'static str, body| {
        let app = app.clone();
        async move { call(&app, token, method, path, body).await.status }
    };
    // The writer changes what `a` guards, and not what `b` guards.
    assert_eq!(
        status(
            "writer",
            "PUT",
            "/Binary/x",
            Some(binary("x", Some("DocumentReference/a")))
        )
        .await,
        StatusCode::OK
    );
    assert_eq!(
        status(
            "writer",
            "PUT",
            "/Binary/y",
            Some(binary("y", Some("DocumentReference/a")))
        )
        .await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        status("writer", "DELETE", "/Binary/y", None).await,
        StatusCode::FORBIDDEN
    );
    // Nor may it move a Binary under a context it may not change.
    assert_eq!(
        status(
            "writer",
            "PUT",
            "/Binary/x",
            Some(binary("x", Some("DocumentReference/b")))
        )
        .await,
        StatusCode::FORBIDDEN
    );
    // A patch is judged by what it would store.
    let patch = |context: &str| {
        Some(json!([{"op": "add", "path": "/securityContext",
                     "value": {"reference": context}}]))
    };
    assert_eq!(
        status("writer", "PATCH", "/Binary/w", patch("DocumentReference/b")).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        status("writer", "PATCH", "/Binary/y", patch("DocumentReference/a")).await,
        StatusCode::FORBIDDEN
    );
    // Adding a tag is changing it too.
    let tag = Some(json!({"resourceType": "Parameters", "parameter": [
        {"name": "meta", "valueMeta": {"tag": [{"system": "urn:t", "code": "t"}]}}]}));
    assert_eq!(
        status("writer", "POST", "/Binary/y/$meta", tag.clone()).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        status("writer", "POST", "/Binary/x/$meta", tag).await,
        StatusCode::OK
    );
    assert_eq!(
        status("reader", "GET", "/Binary/y/$meta", None).await,
        StatusCode::FORBIDDEN
    );

    // A conditional change of `y` is refused as a direct one is, and a conditional create does
    // not hand back the `y` it matched.
    assert_eq!(
        status("writer", "DELETE", "/Binary?_id=y", None).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        status(
            "writer",
            "PUT",
            "/Binary?_id=y",
            Some(binary("y", Some("DocumentReference/a")))
        )
        .await,
        StatusCode::FORBIDDEN
    );
    let auth = "Bearer reader";
    let created = request(
        &app,
        "POST",
        "/Binary",
        &[
            ("authorization", auth),
            ("content-type", "application/fhir+json"),
            ("if-none-exist", "_id=y"),
        ],
        binary("y2", None).to_string().into_bytes(),
    )
    .await;
    assert_eq!(
        created.status,
        StatusCode::FORBIDDEN,
        "{}",
        String::from_utf8_lossy(&created.bytes)
    );
    // `y` is as it was, and `w` has no context still.
    let y = call(&app, "admin", "GET", "/Binary/y", None).await.json();
    assert_eq!(y["securityContext"]["reference"], "DocumentReference/b");
    assert!(y["meta"].get("tag").is_none(), "{y}");
    let w = call(&app, "admin", "GET", "/Binary/w", None).await.json();
    assert!(w.get("securityContext").is_none(), "{w}");

    // The writer deletes what `a` guards.
    assert_eq!(
        status("writer", "DELETE", "/Binary/x", None).await,
        StatusCode::NO_CONTENT
    );
}

/// The entries of a transaction or batch reach a Binary as the interactions they stand for do.
/// Sent over `/sync`, where a Bundle meets only the checks on its entries.
#[tokio::test]
async fn bundle_entries_follow_a_binarys_security_context() {
    let app = with_contexts(ServerConfig::default()).await;
    let mut socket = sync_as(app.clone(), "reader").await;
    let bundle = |id: u64, kind: &str, entries: Value| {
        json!({"type": "Mutation", "requestId": id, "udfPath": format!("Bundle/{kind}"),
               "args": {"resource": {"resourceType": "Bundle", "type": kind, "entry": entries}}})
    };
    let get = |url: &str| json!({"request": {"method": "GET", "url": url}});

    let read = exchange(
        &mut socket,
        bundle(1, "transaction", json!([get("Binary/x")])),
    )
    .await;
    assert_eq!(read["success"], true, "{read}");
    assert_eq!(read["result"]["entry"][0]["resource"]["id"], "x", "{read}");
    for (n, entry) in [
        get("Binary/y"),
        json!({"request": {"method": "HEAD", "url": "Binary/y"}}),
        json!({"request": {"method": "DELETE", "url": "Binary/y"}}),
        json!({"request": {"method": "DELETE", "url": "Binary?_id=y"}}),
        json!({"request": {"method": "PUT", "url": "Binary?_id=y"},
               "resource": binary("y", None)}),
        json!({"request": {"method": "POST", "url": "Binary", "ifNoneExist": "_id=y"},
               "resource": binary("y2", None)}),
    ]
    .into_iter()
    .enumerate()
    {
        let refused = exchange(
            &mut socket,
            bundle(10 + n as u64, "transaction", json!([entry.clone()])),
        )
        .await;
        assert_eq!(refused["success"], false, "{entry}: {refused}");
        assert_eq!(
            refused["result"]["issue"][0]["code"], "forbidden",
            "{entry}: {refused}"
        );
    }
    // A search in a transaction leaves out what a search on its own would.
    let found = exchange(
        &mut socket,
        bundle(20, "transaction", json!([get("Binary?_id=x,y,z,w")])),
    )
    .await;
    assert_eq!(found["success"], true, "{found}");
    assert_eq!(
        ids_of(&found["result"]["entry"][0]["resource"], "Binary"),
        ["w", "x"],
        "{found}"
    );
    // A batch answers each entry on its own.
    let batch = exchange(
        &mut socket,
        bundle(21, "batch", json!([get("Binary/x"), get("Binary/y")])),
    )
    .await;
    assert_eq!(batch["success"], true, "{batch}");
    let entries = &batch["result"]["entry"];
    assert_eq!(entries[0]["response"]["status"], "200 OK", "{batch}");
    assert!(
        entries[1]["response"]["status"]
            .as_str()
            .is_some_and(|status| status.starts_with("403")),
        "{batch}"
    );

    // A patch is judged by what it would store: the writer changes what `a` guards, and not `b`.
    let mut writer = sync_as(app, "writer").await;
    // It is sent as FHIR R4 has a patch in a Bundle, a Parameters.
    for (id, kind, context, allowed) in [
        (30, "transaction", "b", false),
        (31, "transaction", "a", true),
        (32, "batch", "a", true),
    ] {
        let to = json!({"reference": format!("DocumentReference/{context}")});
        let entry = json!({"request": {"method": "PATCH", "url": "Binary/w"}, "resource":
            {"resourceType": "Parameters", "parameter": [{"name": "operation", "part": [
                {"name": "type", "valueCode": "add"},
                {"name": "path", "valueString": "Binary"},
                {"name": "name", "valueString": "securityContext"},
                {"name": "value", "valueReference": to}]}]}});
        let patched = exchange(&mut writer, bundle(id, kind, json!([entry]))).await;
        assert_eq!(patched["success"], allowed, "{context}: {patched}");
        if !allowed {
            assert_eq!(patched["result"]["issue"][0]["code"], "forbidden");
        }
    }
}

/// A `/sync` socket on `app` with `token`.
async fn sync_as(
    app: axum::Router,
    token: &str,
) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>> {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    crate::tests::connect(&format!("ws://{addr}/sync?access_token={token}"))
        .await
        .0
}

/// Over `/sync`, read, update, delete and search of a Binary are judged as over REST.
#[tokio::test]
async fn sync_follows_a_binarys_security_context() {
    let mut socket = sync_as(with_contexts(ServerConfig::default()).await, "reader").await;
    let mut next_id = 0;
    let mut ask = |path: &str, args: Value| {
        next_id += 1;
        json!({"type": "Mutation", "requestId": next_id, "udfPath": path, "args": args})
    };
    let read = exchange(&mut socket, ask("Binary/read", json!({"id": "x"}))).await;
    assert_eq!(read["success"], true, "{read}");
    for (path, args) in [
        ("Binary/read", json!({"id": "y"})),
        (
            "Binary/update",
            json!({"id": "y", "resource": binary("y", None)}),
        ),
        ("Binary/delete", json!({"id": "y"})),
    ] {
        let refused = exchange(&mut socket, ask(path, args)).await;
        assert_eq!(refused["success"], false, "{path}: {refused}");
    }
    let found = exchange(&mut socket, ask("Binary/search", json!({}))).await;
    assert_eq!(found["success"], true, "{found}");
    assert_eq!(ids_of(&found["result"], "Binary"), ["w", "x"], "{found}");
}

async fn exchange(
    socket: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    message: Value,
) -> Value {
    socket
        .send(Message::Text(message.to_string().into()))
        .await
        .unwrap();
    next_json(socket).await
}

/// A document carries the Binaries its Composition points at only where the caller may read
/// them, and an export holds only the Binaries its caller may read.
#[tokio::test]
async fn documents_and_exports_hold_only_the_binaries_their_caller_may_read() {
    let export_dir = std::env::temp_dir().join(format!(
        "refhir-binary-context-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let app = with_contexts(ServerConfig {
        export_dir: export_dir.display().to_string(),
        ..ServerConfig::default()
    })
    .await;
    let composition = json!({"resourceType": "Composition", "id": "c", "status": "final",
        "type": {"text": "SOP"}, "date": "2026-12-19", "title": "SOPs",
        "author": [{"display": "Ops"}],
        "section": [{"title": "Files",
                     "entry": [{"reference": "Binary/x"}, {"reference": "Binary/y"}]}]});
    let put = call(&app, "admin", "PUT", "/Composition/c", Some(composition)).await;
    assert!(
        put.status.is_success(),
        "{}",
        String::from_utf8_lossy(&put.bytes)
    );
    let document = call(&app, "reader", "GET", "/Composition/c/$document", None).await;
    assert_eq!(
        document.status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&document.bytes)
    );
    let document = document.json();
    assert_eq!(ids_of(&document, "Binary"), ["x"], "{document}");

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/$export")
                .header("authorization", "Bearer reader")
                .header("content-type", "application/fhir+json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let job = response.headers()["content-location"]
        .to_str()
        .unwrap()
        .trim_start_matches("/export/")
        .to_string();
    let mut finished = false;
    for _ in 0..400 {
        let status = call(&app, "reader", "GET", &format!("/export/{job}"), None).await;
        if String::from_utf8_lossy(&status.bytes).contains("\"completed\"") {
            finished = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert!(finished, "the export never finished");
    let file = call(&app, "reader", "GET", &format!("/export/{job}/file"), None).await;
    assert_eq!(file.status, StatusCode::OK);
    let mut exported: Vec<String> = String::from_utf8_lossy(&file.bytes)
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|resource| resource["resourceType"] == "Binary")
        .filter_map(|resource| resource["id"].as_str().map(str::to_string))
        .collect();
    exported.sort_unstable();
    assert_eq!(exported, ["w", "x"]);
    let _ = std::fs::remove_dir_all(&export_dir);
}
