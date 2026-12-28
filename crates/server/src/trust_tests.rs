//! Access tokens from a trusted authorization server: verified with its published keys, refused
//! when any check fails, and then held to their scopes and patient as the server's own tokens are,
//! over REST, `/sync` and MCP. The server here has SMART off, as a tenant behind a gateway does.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, RwLock};

use axum::http::StatusCode;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use futures_util::SinkExt;
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;

use crate::auth::SmartTrust;
use crate::tests::sync_gaps::{add, serve};
use crate::tests::{connect, memory, next_json, patient, send, send_text};

const ISSUER: &str = "https://auth.example.com/api/auth";
const AUDIENCE: &str = "https://gw.example.com/fhir/fs_abc";
const KID: &str = "as-1";

struct Keys {
    encoding: jsonwebtoken::EncodingKey,
    jwk: Value,
    public_pem: String,
}

/// An RSA key, made once: a key takes a while to make.
fn keys(which: usize) -> &'static Keys {
    static KEYS: OnceLock<Vec<Keys>> = OnceLock::new();
    &KEYS.get_or_init(|| (0..2).map(|_| make_keys()).collect())[which]
}

fn make_keys() -> Keys {
    use rsa::pkcs8::{EncodePrivateKey, EncodePublicKey, LineEnding};
    use rsa::traits::PublicKeyParts;
    let key = rsa::PrivateKey::new(&mut getrandom::SysRng, 2048).unwrap();
    let pem = key.to_pkcs8_pem(LineEnding::LF).unwrap();
    let public = rsa::PublicKey::from(&key);
    Keys {
        encoding: jsonwebtoken::EncodingKey::from_rsa_pem(pem.as_bytes()).unwrap(),
        jwk: json!({
            "kty": "RSA",
            "alg": "RS256",
            "use": "sig",
            "kid": KID,
            "n": URL_SAFE_NO_PAD.encode(public.n().as_ref().to_be_bytes_trimmed_vartime()),
            "e": URL_SAFE_NO_PAD.encode(public.e().to_be_bytes_trimmed_vartime())
        }),
        public_pem: public.to_public_key_pem(LineEnding::LF).unwrap(),
    }
}

/// The authorization server's key set, served from this machine, counting its fetches.
struct KeySet {
    url: String,
    keys: Arc<RwLock<Value>>,
    fetches: Arc<AtomicUsize>,
}

async fn key_set(keys: Value) -> KeySet {
    let shared = Arc::new(RwLock::new(keys));
    let fetches = Arc::new(AtomicUsize::new(0));
    let (served, counted) = (shared.clone(), fetches.clone());
    let router = axum::Router::new().route(
        "/jwks",
        axum::routing::get(move || {
            let (served, counted) = (served.clone(), counted.clone());
            async move {
                counted.fetch_add(1, Ordering::SeqCst);
                axum::Json(served.read().unwrap().clone())
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    KeySet {
        url: format!("http://{addr}/jwks"),
        keys: shared,
        fetches,
    }
}

fn trust(jwks_uri: &str) -> SmartTrust {
    SmartTrust {
        issuer: ISSUER.into(),
        jwks_uri: jwks_uri.into(),
        audience: None,
        authorization_endpoint: format!("{ISSUER}/oauth2/authorize"),
        token_endpoint: format!("{ISSUER}/oauth2/token"),
        revocation_endpoint: Some(format!("{ISSUER}/oauth2/revoke")),
        scopes_supported: vec!["openid".into(), "fhirUser".into(), "patient/*.rs".into()],
        capabilities: vec![
            "launch-standalone".into(),
            "client-public".into(),
            "context-standalone-patient".into(),
            "permission-v2".into(),
        ],
    }
}

/// Two patients, each with an Observation, on a server with SMART off that trusts `trust`.
fn seeded_config(config: crate::ServerConfig) -> axum::Router {
    let (db, catalog, store) = memory();
    {
        let loaded = catalog.read().unwrap();
        for (observation, subject) in [("obs-a", "pat-a"), ("obs-b", "pat-b")] {
            refhir_fhir::import_resource(&db, &loaded, &patient(subject)).unwrap();
            refhir_fhir::import_resource(
                &db,
                &loaded,
                &json!({
                    "resourceType": "Observation",
                    "id": observation,
                    "status": "final",
                    "code": {"text": "visit"},
                    "subject": {"reference": format!("Patient/{subject}")}
                }),
            )
            .unwrap();
        }
    }
    crate::app_with(db, catalog, store, config)
}

fn trusting(trust: SmartTrust) -> axum::Router {
    seeded_config(config(trust))
}

fn config(trust: SmartTrust) -> crate::ServerConfig {
    crate::ServerConfig {
        auth: false,
        public_url: Some(AUDIENCE.into()),
        smart_trust: Some(trust),
        mcp: crate::McpConfig {
            enabled: true,
            ..Default::default()
        },
        ..Default::default()
    }
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// The claims of a token Boolbyte Auth would issue for `scope`.
fn claims(scope: &str, patient: Option<&str>) -> Value {
    let mut claims = json!({
        "iss": ISSUER,
        "aud": AUDIENCE,
        "sub": "user_123",
        "client_id": "app_9",
        "scope": scope,
        "exp": now() + 300,
        "iat": now(),
    });
    if let Some(patient) = patient {
        claims["patient"] = json!(patient);
        claims["fhirUser"] = json!(format!("Patient/{patient}"));
    }
    claims
}

fn sign_with(keys: &Keys, kid: &str, claims: &Value) -> String {
    let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
    header.kid = Some(kid.into());
    jsonwebtoken::encode(&header, claims, &keys.encoding).unwrap()
}

fn sign(claims: &Value) -> String {
    sign_with(keys(0), KID, claims)
}

fn patient_a_token(scope: &str) -> String {
    sign(&claims(scope, Some("pat-a")))
}

async fn get(app: &axum::Router, token: &str, uri: &str) -> (StatusCode, String) {
    send_text(
        app,
        "GET",
        uri,
        "",
        &[("authorization", &format!("Bearer {token}"))],
    )
    .await
}

async fn post(app: &axum::Router, token: &str, uri: &str, body: &Value) -> (StatusCode, String) {
    send_text(
        app,
        "POST",
        uri,
        &body.to_string(),
        &[
            ("authorization", &format!("Bearer {token}")),
            ("content-type", "application/fhir+json"),
        ],
    )
    .await
}

/// How many Patients there are, asked with no token.
async fn patients(app: &axum::Router) -> u64 {
    let found = send(app, "GET", "/Patient", None, None).await;
    assert_eq!(found.status, StatusCode::OK, "{}", found.body);
    found.body["total"].as_u64().unwrap()
}

/// Whether an answer holds patient B or B's Observation. A search's links may name B, as the
/// query did.
fn holds_patient_b(text: &str) -> bool {
    text.contains("\"id\":\"pat-b\"") || text.contains("\"id\":\"obs-b\"")
}

#[tokio::test]
async fn a_trusted_token_reads_what_its_scopes_allow() {
    let jwks = key_set(json!({"keys": [keys(0).jwk.clone()]})).await;
    let app = trusting(trust(&jwks.url));

    let reader = sign(&claims("openid fhirUser user/Patient.rs", None));
    let (status, body) = get(&app, &reader, "/Patient").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(serde_json::from_str::<Value>(&body).unwrap()["total"], 2);
    let (status, body) = get(&app, &reader, "/Patient/pat-b").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = get(&app, &reader, "/Observation").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    // An array audience that names the server is accepted.
    let mut listed = claims("user/Patient.rs", None);
    listed["aud"] = json!(["https://other.example.com", AUDIENCE]);
    let (status, body) = get(&app, &sign(&listed), "/Patient/pat-a").await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // The key set is fetched once and kept.
    assert_eq!(jwks.fetches.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_token_that_fails_any_check_is_refused_and_writes_nothing() {
    let jwks = key_set(json!({"keys": [keys(0).jwk.clone()]})).await;
    let app = trusting(trust(&jwks.url));
    let scope = "user/Patient.cruds";
    let good = claims(scope, None);

    let with = |change: &dyn Fn(&mut Value)| {
        let mut claims = good.clone();
        change(&mut claims);
        sign(&claims)
    };
    let header = |header: Value| URL_SAFE_NO_PAD.encode(header.to_string());
    let body = URL_SAFE_NO_PAD.encode(good.to_string());
    let hmac = |secret: &[u8]| {
        let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::HS256);
        header.kid = Some(KID.into());
        jsonwebtoken::encode(
            &header,
            &good,
            &jsonwebtoken::EncodingKey::from_secret(secret).unwrap(),
        )
        .unwrap()
    };
    let refused: Vec<(&str, String)> = vec![
        ("wrong signature", sign_with(keys(1), KID, &good)),
        (
            "another issuer",
            with(&|claims| claims["iss"] = json!("https://evil.example.com")),
        ),
        (
            "another tenant's audience",
            with(&|claims| claims["aud"] = json!("https://gw.example.com/fhir/fs_other")),
        ),
        (
            "expired",
            with(&|claims| claims["exp"] = json!(now() - 120)),
        ),
        (
            "not yet valid",
            with(&|claims| claims["nbf"] = json!(now() + 600)),
        ),
        (
            "alg none",
            format!(
                "{}.{body}.",
                header(json!({"alg": "none", "typ": "JWT", "kid": KID}))
            ),
        ),
        (
            "HS256 with the public key",
            hmac(keys(0).public_pem.as_bytes()),
        ),
        (
            "HS256 with the key set",
            hmac(keys(0).jwk.to_string().as_bytes()),
        ),
        ("mistyped aud", with(&|claims| claims["aud"] = json!(12345))),
        (
            "mistyped aud in a list",
            with(&|claims| claims["aud"] = json!([12345])),
        ),
        (
            "mistyped exp",
            with(&|claims| claims["exp"] = json!((now() + 300).to_string())),
        ),
        (
            "a system scope",
            with(&|claims| claims["scope"] = json!("system/*.cruds")),
        ),
        (
            "a patient scope with no patient",
            with(&|claims| claims["scope"] = json!("patient/*.cruds")),
        ),
        (
            "an unknown key id",
            sign_with(keys(0), "someone-else", &good),
        ),
        ("not a JWT", "tok-0123456789".into()),
    ];
    for (why, token) in &refused {
        let response = tower::ServiceExt::oneshot(
            app.clone(),
            axum::http::Request::builder()
                .uri("/Patient")
                .header("authorization", format!("Bearer {token}"))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{why}");
        let challenge = response
            .headers()
            .get("www-authenticate")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("");
        assert!(
            challenge.contains("error=\"invalid_token\""),
            "{why}: {challenge}"
        );
        // Discovery needs no token, whatever one comes with it.
        let (status, _) = get(&app, token, "/metadata").await;
        assert_eq!(status, StatusCode::OK, "{why}: metadata");
        let (status, body) = post(&app, token, "/Patient", &patient("pat-new")).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{why}: {body}");
    }
    // A credential that is not a bearer token is not passed over as none.
    let (status, _) = send_text(
        &app,
        "GET",
        "/Patient",
        "",
        &[("authorization", "Basic dXNlcjpwYXNz")],
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(patients(&app).await, 2, "a refused token wrote");
}

#[tokio::test]
async fn a_request_with_no_token_is_served_as_before_and_one_with_a_bad_token_is_not() {
    let jwks = key_set(json!({"keys": [keys(0).jwk.clone()]})).await;
    let app = trusting(trust(&jwks.url));
    // No token: SMART is off, so the request is served with full access, as it was.
    let created = send(&app, "POST", "/Patient", Some(patient("pat-c")), None).await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.body);
    assert_eq!(patients(&app).await, 3);
    // A bad token is refused, not served as a request with none.
    for uri in ["/Patient", "/Patient?access_token=nonsense"] {
        let (status, body) = get(&app, "nonsense", uri).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri}: {body}");
    }
    let (status, body) = send_text(&app, "GET", "/Patient?access_token=nonsense", "", &[]).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");

    // Nor on `/sync`.
    let addr = serve(app.clone()).await;
    let refused =
        tokio_tungstenite::connect_async(format!("ws://{addr}/sync?access_token=nonsense"))
            .await
            .expect_err("the socket opened with a bad token");
    match refused {
        tokio_tungstenite::tungstenite::Error::Http(response) => {
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED)
        }
        other => panic!("{other:?}"),
    }
    // Nor on MCP.
    let mcp = send_text(
        &app,
        "POST",
        "/mcp",
        &json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-11-25", "capabilities": {},
            "clientInfo": {"name": "test", "version": "1"}
        }})
        .to_string(),
        &[
            ("authorization", "Bearer nonsense"),
            ("content-type", "application/json"),
            ("accept", "application/json, text/event-stream"),
        ],
    )
    .await;
    assert_eq!(mcp.0, StatusCode::UNAUTHORIZED, "{}", mcp.1);
}

#[tokio::test]
async fn a_patient_token_sees_only_its_patient() {
    let jwks = key_set(json!({"keys": [keys(0).jwk.clone()]})).await;
    let app = trusting(trust(&jwks.url));
    let token = patient_a_token("openid fhirUser patient/*.rs");

    let (status, body) = get(&app, &token, "/Patient/pat-a").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = get(&app, &token, "/Observation").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("obs-a") && !holds_patient_b(&body), "{body}");

    for uri in [
        "/Patient/pat-b",
        "/Observation/obs-b",
        "/Patient/pat-b/_history/1",
        "/Observation/obs-b/_history/1",
        "/Patient/pat-b/_history",
        "/Patient/pat-b/$everything",
    ] {
        let (status, body) = get(&app, &token, uri).await;
        assert!(
            status.is_client_error() && !holds_patient_b(&body),
            "{uri}: {status} {body}"
        );
    }
    for uri in [
        "/Patient",
        "/Observation?subject=Patient/pat-b",
        "/Observation?_include=Observation:subject",
        "/Patient?_revinclude=Observation:subject",
        "/Patient/pat-a/$everything",
    ] {
        let (status, body) = get(&app, &token, uri).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
        assert!(!holds_patient_b(&body), "{uri}: {body}");
    }
    let (_, everything) = get(&app, &token, "/Patient/pat-a/$everything").await;
    assert!(everything.contains("obs-a"), "{everything}");

    // A live query on `/sync`, opened with the token in the query string.
    let addr = serve(app.clone()).await;
    let (mut socket, _) = connect(&format!("ws://{addr}/sync?access_token={token}")).await;
    add(&mut socket, 0, 1, "Observation/search", json!({})).await;
    let update = next_json(&mut socket).await.to_string();
    assert!(
        update.contains("obs-a") && !holds_patient_b(&update),
        "{update}"
    );
    add(&mut socket, 1, 2, "Patient/read", json!({"id": "pat-b"})).await;
    let update = next_json(&mut socket).await.to_string();
    assert!(!update.contains("\"resourceType\":\"Patient\""), "{update}");
}

#[tokio::test]
async fn a_token_without_write_scope_writes_nothing() {
    let jwks = key_set(json!({"keys": [keys(0).jwk.clone()]})).await;
    let app = trusting(trust(&jwks.url));
    let token = patient_a_token("patient/Appointment.rs");

    let (status, body) = post(&app, &token, "/Patient", &patient("pat-new")).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let transaction = json!({
        "resourceType": "Bundle",
        "type": "transaction",
        "entry": [{
            "resource": patient("pat-new"),
            "request": {"method": "POST", "url": "Patient"}
        }]
    });
    let (status, body) = post(&app, &token, "/", &transaction).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    // The token in the header this time.
    let addr = serve(app.clone()).await;
    let mut request =
        tokio_tungstenite::tungstenite::client::IntoClientRequest::into_client_request(format!(
            "ws://{addr}/sync"
        ))
        .unwrap();
    request
        .headers_mut()
        .insert("authorization", format!("Bearer {token}").parse().unwrap());
    let (mut socket, _) = tokio_tungstenite::connect_async(request).await.unwrap();
    socket
        .send(Message::Text(
            json!({"type": "Mutation", "requestId": 1, "udfPath": "Patient/create",
                   "args": {"resource": patient("pat-new")}})
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    let reply = next_json(&mut socket).await;
    assert_eq!(reply["success"], false, "{reply}");
    assert_eq!(patients(&app).await, 2, "a token without write scope wrote");
}

#[tokio::test]
async fn mcp_holds_a_trusted_token_to_its_patient() {
    let jwks = key_set(json!({"keys": [keys(0).jwk.clone()]})).await;
    let app = trusting(trust(&jwks.url));
    let token = patient_a_token("patient/*.rs");
    let headers = [
        ("authorization", format!("Bearer {token}")),
        ("content-type", "application/json".into()),
        ("accept", "application/json, text/event-stream".into()),
    ];
    let headers: Vec<(&str, &str)> = headers
        .iter()
        .map(|(name, value)| (*name, value.as_str()))
        .collect();
    let opened = tower::ServiceExt::oneshot(
        app.clone(),
        headers
            .iter()
            .fold(
                axum::http::Request::builder().method("POST").uri("/mcp"),
                |builder, (name, value)| builder.header(*name, *value),
            )
            .body(axum::body::Body::from(
                json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
                    "protocolVersion": "2025-11-25", "capabilities": {},
                    "clientInfo": {"name": "test", "version": "1"}
                }})
                .to_string(),
            ))
            .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(opened.status(), StatusCode::OK);
    let session = opened.headers()["mcp-session-id"]
        .to_str()
        .unwrap()
        .to_string();
    let mut with_session = headers.clone();
    with_session.push(("mcp-session-id", &session));
    with_session.push(("mcp-protocol-version", "2025-11-25"));
    for (id, resource) in [("pat-a", true), ("pat-b", false)] {
        let (status, body) = send_text(
            &app,
            "POST",
            "/mcp",
            &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {
                "name": "fhir_read",
                "arguments": {"resourceType": "Patient", "id": id}
            }})
            .to_string(),
            &with_session,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let answer: Value = serde_json::from_str(&body).unwrap();
        let failed = answer.get("error").is_some() || answer["result"]["isError"] == true;
        assert_eq!(!failed, resource, "{id}: {answer}");
    }
}

#[tokio::test]
async fn discovery_names_the_trusted_server_and_needs_no_token() {
    let jwks = key_set(json!({"keys": [keys(0).jwk.clone()]})).await;
    let app = trusting(trust(&jwks.url));

    let found = send(&app, "GET", "/.well-known/smart-configuration", None, None).await;
    assert_eq!(found.status, StatusCode::OK);
    let document = found.body;
    assert_eq!(document["issuer"], ISSUER);
    assert_eq!(document["jwks_uri"], jwks.url.as_str());
    assert_eq!(
        document["authorization_endpoint"],
        format!("{ISSUER}/oauth2/authorize")
    );
    assert_eq!(document["token_endpoint"], format!("{ISSUER}/oauth2/token"));
    assert_eq!(
        document["revocation_endpoint"],
        format!("{ISSUER}/oauth2/revoke")
    );
    assert_eq!(
        document["scopes_supported"],
        json!(trust(&jwks.url).scopes_supported)
    );
    assert_eq!(
        document["capabilities"],
        json!(trust(&jwks.url).capabilities)
    );
    assert!(
        !document.to_string().contains("/oauth/"),
        "the server's own endpoints are offered: {document}"
    );

    let metadata = send(&app, "GET", "/metadata", None, None).await;
    assert_eq!(metadata.status, StatusCode::OK);
    let security = &metadata.body["rest"][0]["security"];
    assert_eq!(security["service"][0]["coding"][0]["code"], "SMART-on-FHIR");
    let uris: Vec<(String, String)> = security["extension"][0]["extension"]
        .as_array()
        .unwrap()
        .iter()
        .map(|uri| {
            (
                uri["url"].as_str().unwrap().to_string(),
                uri["valueUri"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    assert_eq!(
        uris,
        [
            ("authorize".into(), format!("{ISSUER}/oauth2/authorize")),
            ("token".into(), format!("{ISSUER}/oauth2/token")),
            ("revoke".into(), format!("{ISSUER}/oauth2/revoke")),
        ]
    );
    // This server is not the authorization server, so it has no RFC 8414 metadata of its own.
    let metadata = send(
        &app,
        "GET",
        "/.well-known/oauth-authorization-server",
        None,
        None,
    )
    .await;
    assert_eq!(metadata.status, StatusCode::NOT_FOUND);
    let resource = send(
        &app,
        "GET",
        "/.well-known/oauth-protected-resource",
        None,
        None,
    )
    .await;
    assert_eq!(resource.body["authorization_servers"], json!([ISSUER]));
}

#[tokio::test]
async fn an_unknown_key_id_fetches_the_key_set_again() {
    let jwks = key_set(json!({"keys": [keys(0).jwk.clone()]})).await;
    let app = trusting(trust(&jwks.url));
    let scope = claims("user/Patient.rs", None);
    let (status, _) = get(&app, &sign(&scope), "/Patient").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(jwks.fetches.load(Ordering::SeqCst), 1);

    // The authorization server rotates to a new key, which this server has not seen.
    let mut rotated = keys(1).jwk.clone();
    rotated["kid"] = json!("as-2");
    *jwks.keys.write().unwrap() = json!({"keys": [keys(0).jwk.clone(), rotated]});
    // Within the first seconds a fetch is not repeated, so wait that out.
    tokio::time::sleep(std::time::Duration::from_secs(11)).await;
    let (status, body) = get(&app, &sign_with(keys(1), "as-2", &scope), "/Patient").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(jwks.fetches.load(Ordering::SeqCst), 2);
    // A made-up key id right after does not fetch again.
    let (status, _) = get(&app, &sign_with(keys(1), "as-3", &scope), "/Patient").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(jwks.fetches.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn the_audit_trail_names_the_trusted_tokens_client_and_user() {
    let jwks = key_set(json!({"keys": [keys(0).jwk.clone()]})).await;
    let rows = Arc::new(refhir_persistence::MemoryGovernanceStore::default());
    let mut governance = crate::GovernanceConfig::observing();
    governance.flush_interval = std::time::Duration::from_secs(3_600);
    let (db, catalog, store) = memory();
    let (app, governance) = crate::app_parts(
        db,
        catalog,
        store,
        crate::ServerConfig {
            governance,
            governance_store: Some(crate::SharedGovernanceStore::new(rows.clone())),
            ..config(trust(&jwks.url))
        },
    );
    let token = sign(&claims("user/Patient.cruds", None));
    let (status, body) = post(&app, &token, "/Patient", &patient("pat-new")).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    governance.flush().await;
    let audit = refhir_persistence::GovernanceStore::audit_query(
        rows.as_ref(),
        &refhir_persistence::AuditFilter {
            limit: 100,
            ..Default::default()
        },
    )
    .unwrap();
    let created = audit
        .iter()
        .find(|row| row.subtype == "create")
        .unwrap_or_else(|| panic!("{audit:#?}"));
    assert_eq!(created.client_id.as_deref(), Some("app_9"));
    assert_eq!(created.user.as_deref(), Some("user_123"));
}

#[tokio::test]
async fn trust_set_while_served_holds_from_the_next_request() {
    let jwks = key_set(json!({"keys": [keys(0).jwk.clone()]})).await;
    let (db, catalog, store) = memory();
    let served = crate::tenant_app(
        db,
        catalog,
        store,
        crate::ServerConfig {
            public_url: Some(AUDIENCE.into()),
            ..Default::default()
        },
    );
    let app = served.router.clone();
    // Without trust, SMART off ignores a token, as it always has.
    let (status, _) = get(&app, "nonsense", "/Patient").await;
    assert_eq!(status, StatusCode::OK);

    served.set_smart_trust(Some(trust(&jwks.url)));
    let (status, _) = get(&app, "nonsense", "/Patient").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, body) = get(&app, &sign(&claims("user/Patient.rs", None)), "/Patient").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let found = send(&app, "GET", "/.well-known/smart-configuration", None, None).await;
    assert_eq!(found.body["issuer"], ISSUER);

    served.set_smart_trust(None);
    let (status, _) = get(&app, "nonsense", "/Patient").await;
    assert_eq!(status, StatusCode::OK);
}
