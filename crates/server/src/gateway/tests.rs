//! That nothing on the FHIR listener is answered without a gateway token but the probes, and that
//! the refusal says the same whatever was asked for.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::routing::get;
use axum::Router;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Error;
use tower::ServiceExt;

use super::*;
use crate::tenancy::{HostConfig, Routing, TenantHost, TenantLimits, TenantState};
use crate::tests::subscription_parts;
use crate::{app_with, tenant_app, ServerConfig};

const OLD: &str = "gateway-token-that-is-old";
const NEW: &str = "gateway-token-that-is-new";
const ADMIN: &str = "admin-token-of-the-host";
/// Not sent, one that is not a token, a token cut short, and both tokens in one value.
const WRONG: [Option<&str>; 4] = [
    None,
    Some("gateway-token-that-is-wrong"),
    Some("gateway-token-that-is-ol"),
    Some("gateway-token-that-is-old,gateway-token-that-is-new"),
];

fn tokens() -> Option<GatewayTokens> {
    Some(GatewayTokens::new(&[OLD, NEW]).unwrap())
}

async fn ask(
    router: &Router,
    method: &str,
    uri: &str,
    token: Option<&str>,
    headers: &[(&str, &str)],
    body: Value,
) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/fhir+json");
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    if let Some(token) = token {
        request = request.header(GATEWAY_HEADER, token);
    }
    let body = match body {
        Value::Null => Body::empty(),
        body => Body::from(body.to_string()),
    };
    let response = router
        .clone()
        .oneshot(request.body(body).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// The status a WebSocket upgrade is refused with; `None` when the socket opens.
async fn upgrade(addr: std::net::SocketAddr, path: &str, token: Option<&str>) -> Option<u16> {
    let mut request = format!("ws://{addr}{path}").into_client_request().unwrap();
    if let Some(token) = token {
        request
            .headers_mut()
            .insert(GATEWAY_HEADER, token.parse().unwrap());
    }
    match tokio_tungstenite::connect_async(request).await {
        Ok(_) => None,
        Err(Error::Http(response)) => Some(response.status().as_u16()),
        Err(err) => panic!("{path}: {err}"),
    }
}

async fn serve(router: Router) -> std::net::SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    addr
}

fn assert_refused(what: &str, (status, body): (StatusCode, Value)) {
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{what}: {body}");
    // Word for word the same, so it says nothing of what is behind it.
    let expected = json!({
        "resourceType": "OperationOutcome",
        "issue": [{
            "severity": "error",
            "code": "login",
            "diagnostics": "this server answers only its gateway: the request has no right \
                            X-Refhir-Gateway-Token"
        }]
    });
    assert_eq!(body, expected, "{what}");
}

#[test]
fn a_token_that_is_short_or_no_header_value_is_refused_without_repeating_it() {
    let refused = |tokens: &[&str]| GatewayTokens::new(tokens).unwrap_err();
    let short = refused(&[OLD, "fifteen-chars-x"]);
    assert!(short.contains("token 2 is shorter than 16"), "{short}");
    assert!(!short.contains("fifteen"), "{short}");
    assert!(refused(&[""]).contains("token 1 is shorter than 16"));
    for unsafe_token in [
        "a token with spaces in it",
        "one-token,and-another",
        "tökèn-of-sixteen-x",
    ] {
        let err = refused(&[unsafe_token]);
        assert!(err.contains("token 1 has a space"), "{err}");
        assert!(!err.contains(unsafe_token), "{err}");
    }
    assert!(!refused(&[]).is_empty());

    let kept = GatewayTokens::new(&[OLD, NEW]).unwrap();
    let config = ServerConfig {
        gateway_tokens: Some(kept),
        ..ServerConfig::default()
    };
    let printed = format!("{config:?}");
    assert!(printed.contains("GatewayTokens(2)"), "{printed}");
    assert!(!printed.contains("gateway-token-that"), "{printed}");
}

#[tokio::test]
async fn a_server_answers_only_requests_that_carry_a_gateway_token() {
    let (db, catalog, store) = subscription_parts();
    let router = app_with(
        db.clone(),
        catalog,
        store,
        ServerConfig {
            gateway_tokens: tokens(),
            ..ServerConfig::default()
        },
    );
    let patient = json!({"resourceType": "Patient", "id": "p1", "active": true});
    let bundle = json!({"resourceType": "Bundle", "type": "transaction", "entry": [
        {"resource": {"resourceType": "Patient"}, "request": {"method": "POST", "url": "Patient"}}
    ]});
    let graphql = json!({"query": "{ PatientList { id } }"});
    let mcp = json!({"jsonrpc": "2.0", "id": 1, "method": "ping"});
    let requests = [
        ("PUT", "/Patient/p1", patient),
        ("GET", "/Patient/p1", Value::Null),
        ("GET", "/Patient?active=true", Value::Null),
        ("POST", "/", bundle),
        ("POST", "/graphql", graphql),
        ("POST", "/mcp", mcp),
        ("GET", "/metadata", Value::Null),
        ("GET", "/.well-known/smart-configuration", Value::Null),
        ("OPTIONS", "/Patient", Value::Null),
        // Neither a path nor a method that is not there is told from one that is.
        ("GET", "/no/such/path/at/all/here", Value::Null),
        ("DELETE", "/graphql", Value::Null),
        // The probes are open by their exact path.
        ("GET", "/healthz/", Value::Null),
        ("GET", "//healthz", Value::Null),
    ];
    let before = db.latest_ts();
    for (method, uri, body) in &requests {
        for token in WRONG {
            let what = format!("{method} {uri} with {token:?}");
            assert_refused(
                &what,
                ask(&router, method, uri, token, &[], body.clone()).await,
            );
        }
    }
    assert_eq!(db.latest_ts(), before, "a refused request wrote something");
    for token in [OLD, NEW] {
        for (method, uri, body) in &requests {
            let (status, answer) = ask(&router, method, uri, Some(token), &[], body.clone()).await;
            assert_ne!(status, StatusCode::UNAUTHORIZED, "{method} {uri}: {answer}");
        }
    }
    let read = ask(&router, "GET", "/Patient/p1", Some(NEW), &[], Value::Null).await;
    assert_eq!(read.0, StatusCode::OK, "{}", read.1);
    // It is not a bearer token, and a bearer token is not it.
    let bearer = [("authorization", "Bearer gateway-token-that-is-new")];
    assert_refused(
        "the token as a bearer token",
        ask(&router, "GET", "/Patient/p1", None, &bearer, Value::Null).await,
    );
    for probe in ["/livez", "/readyz", "/healthz"] {
        let open = ask(&router, "GET", probe, None, &[], Value::Null).await;
        assert_eq!(open.0, StatusCode::OK, "{probe}: {}", open.1);
    }
}

#[tokio::test]
async fn a_socket_opens_only_with_a_gateway_token() {
    let (db, catalog, store) = subscription_parts();
    let router = app_with(
        db,
        catalog,
        store,
        ServerConfig {
            gateway_tokens: tokens(),
            ..ServerConfig::default()
        },
    );
    let subscription = json!({"resourceType": "Subscription", "id": "s1", "status": "active",
        "criteria": "Patient?active=true", "channel": {"type": "websocket"}});
    let made = ask(
        &router,
        "PUT",
        "/Subscription/s1",
        Some(OLD),
        &[],
        subscription,
    )
    .await;
    assert_eq!(made.0, StatusCode::CREATED, "{}", made.1);
    let addr = serve(router).await;
    for path in ["/sync", "/Subscription/s1/$websocket"] {
        for token in [WRONG[0], WRONG[1]] {
            let refused = upgrade(addr, path, token).await;
            assert_eq!(refused, Some(401), "{path} with {token:?}");
        }
        for token in [OLD, NEW] {
            assert_eq!(upgrade(addr, path, Some(token)).await, None, "{path}");
        }
    }
}

#[tokio::test]
async fn a_host_does_not_say_which_tenants_it_has_without_a_gateway_token() {
    let host = TenantHost::new(HostConfig {
        routing: Routing {
            path_prefix: Some("/t".into()),
            domain: Some("fhir.example.com".into()),
            public_url: Some("https://fhir.example.com".into()),
        },
        admin_token: Some(ADMIN.into()),
        role: "primary".into(),
        gateway_tokens: tokens(),
        ..HostConfig::default()
    });
    let (db, catalog, store) = subscription_parts();
    let tenant = tenant_app(
        db,
        catalog,
        store,
        ServerConfig {
            tenant: Some("a".into()),
            gateway_tokens: tokens(),
            ..ServerConfig::default()
        },
    );
    host.set(
        "a",
        TenantState::Ready(Arc::new(tenant)),
        TenantLimits::default(),
    );
    host.set("gone", TenantState::Deleted, TenantLimits::default());
    host.set_ready();
    let router = host.router_with(Router::new().route("/cluster/commits", get(|| async { "in" })));

    let by_name = [("host", "a.fhir.example.com")];
    let forwarded = [("x-refhir-forwarded", "1"), ("x-refhir-tenant", "a")];
    let admin = format!("Bearer {ADMIN}");
    let admin = [("authorization", admin.as_str())];
    type Headers<'a> = &'a [(&'a str, &'a str)];
    let requests: [(&str, Headers, StatusCode); 13] = [
        ("/t/a/metadata", &[], StatusCode::OK),
        ("/t/a/Patient", &[], StatusCode::OK),
        ("/t/nobody/Patient", &[], StatusCode::NOT_FOUND),
        ("/t/gone/Patient", &[], StatusCode::GONE),
        ("/Patient", &by_name, StatusCode::OK),
        ("/Patient", &forwarded, StatusCode::OK),
        // A tenant's own probes say whether there is such a tenant.
        ("/t/a/healthz", &[], StatusCode::OK),
        ("/t/a/readyz", &[], StatusCode::OK),
        ("/healthz", &by_name, StatusCode::OK),
        ("/livez", &forwarded, StatusCode::OK),
        // The admin token and the cluster secret do not stand in for it.
        ("/admin/metrics", &admin, StatusCode::OK),
        ("/cluster/commits", &[], StatusCode::OK),
        ("/nothing/here", &[], StatusCode::NOT_FOUND),
    ];
    for (uri, headers, answered) in requests {
        for token in WRONG {
            let what = format!("{uri} with {headers:?} and {token:?}");
            assert_refused(
                &what,
                ask(&router, "GET", uri, token, headers, Value::Null).await,
            );
        }
        for token in [OLD, NEW] {
            let answer = ask(&router, "GET", uri, Some(token), headers, Value::Null).await;
            assert_eq!(answer.0, answered, "{uri} with {headers:?}: {}", answer.1);
        }
    }
    for probe in ["/livez", "/readyz", "/healthz"] {
        let (status, body) = ask(&router, "GET", probe, None, &[], Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{probe}: {body}");
        assert!(body.get("tenants").is_none(), "{probe}: {body}");
    }

    let addr = serve(router).await;
    for path in ["/t/a/sync", "/t/nobody/sync"] {
        assert_eq!(upgrade(addr, path, None).await, Some(401), "{path}");
    }
    assert_eq!(upgrade(addr, "/t/a/sync", Some(NEW)).await, None);
}
