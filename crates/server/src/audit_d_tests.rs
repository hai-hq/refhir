//! Governance, audit, and limits through the real router.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use futures_util::SinkExt;
use http_body_util::BodyExt;
use refhir_persistence::{
    AuditFilter, AuditRow, GovernanceStore, MemoryGovernanceStore, RequestLogFilter,
};
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;
use tower::ServiceExt;

use crate::auth::{SmartStore, Token};
use crate::governance::{Governance, GovernanceConfig, QuotaLimits, RateLimitConfig};
use crate::tests::{connect, memory, next_json, patient};
use crate::{QuotaConfig, ServerConfig, SharedGovernanceStore};

struct Rig {
    app: axum::Router,
    governance: Arc<Governance>,
    store: Arc<MemoryGovernanceStore>,
    smart: Arc<SmartStore>,
}

fn observing() -> GovernanceConfig {
    let mut config = GovernanceConfig::observing();
    config.flush_interval = Duration::from_secs(3_600);
    config
}

fn rig(config: GovernanceConfig) -> Rig {
    rig_exporting(config, "export".into())
}

fn rig_exporting(config: GovernanceConfig, export_dir: String) -> Rig {
    let (db, catalog, store) = memory();
    let rows = Arc::new(MemoryGovernanceStore::default());
    let smart = Arc::new(SmartStore::with_defaults());
    let (app, governance) = crate::app_parts(
        db,
        catalog,
        store,
        ServerConfig {
            auth: true,
            smart_demo_login: true,
            smart: Some(smart.clone()),
            governance: config,
            governance_store: Some(SharedGovernanceStore::new(rows.clone())),
            export_dir,
            ..Default::default()
        },
    );
    Rig {
        app,
        governance,
        store: rows,
        smart,
    }
}

impl Rig {
    fn token(&self, client: &str) -> String {
        self.token_with(client, &["user/*.*"])
    }

    fn token_with(&self, client: &str, scopes: &[&str]) -> String {
        let token = format!("tok-{}", uuid::Uuid::new_v4());
        self.smart
            .put_token(
                token.clone(),
                Token {
                    scopes: scopes.iter().map(|scope| scope.to_string()).collect(),
                    patient: None,
                    encounter: None,
                    fhir_user: Some("Practitioner/dr".into()),
                    client_id: client.into(),
                    exp: crate::governance::now_ms() / 1_000 + 3_600,
                    sub: Some("u-1".into()),
                    iss: None,
                    need_patient_banner: None,
                    smart_style_url: None,
                },
            )
            .unwrap();
        token
    }

    async fn call(
        &self,
        method: &str,
        uri: &str,
        body: Option<Value>,
        token: &str,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header("authorization", format!("Bearer {token}"));
        if body.is_some() {
            builder = builder.header("content-type", "application/fhir+json");
        }
        let payload = body.map(|value| value.to_string()).unwrap_or_default();
        let response = self
            .app
            .clone()
            .oneshot(builder.body(Body::from(payload)).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn audit(&self) -> Vec<AuditRow> {
        self.governance.flush().await;
        let mut rows = self
            .store
            .audit_query(&AuditFilter {
                limit: 1_000,
                ..Default::default()
            })
            .unwrap();
        rows.reverse();
        rows
    }

    async fn serve(&self) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = self.app.clone();
        tokio::spawn(async move {
            axum::serve(
                listener,
                router.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });
        addr
    }
}

fn batch(entries: &[(&str, &str)]) -> Value {
    let entry: Vec<Value> = entries
        .iter()
        .map(|(method, url)| json!({"request": {"method": method, "url": url}}))
        .collect();
    json!({"resourceType": "Bundle", "type": "batch", "entry": entry})
}

fn add(query_id: u64, base: u64, id: &str) -> Message {
    Message::Text(
        (json!({"type": "ModifyQuerySet", "baseVersion": base, "newVersion": base + 1,
               "modifications": [{"type": "Add", "queryId": query_id, "udfPath": "Patient/read",
                                  "args": {"id": id}}]})
        .to_string())
        .into(),
    )
}

#[tokio::test]
async fn each_read_in_a_batch_leaves_an_audit_row() {
    let rig = rig(observing());
    let token = rig.token("acme");
    let (status, stored) = rig
        .call("PUT", "/Patient/p1", Some(patient("p1")), &token)
        .await;
    assert!(status.is_success());
    let version = stored["meta"]["versionId"].as_str().unwrap();
    let (status, body) = rig
        .call(
            "POST",
            "/",
            Some(batch(&[
                ("GET", "Patient/p1"),
                ("GET", "Patient?name=Ann"),
                ("GET", &format!("Patient/p1/_history/{version}")),
                ("HEAD", "Patient/p1"),
            ])),
            &token,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // A HEAD is answered without the resource, and says whose it was here all the same.
    assert_eq!(body["entry"][0]["resource"]["id"], "p1", "{body}");
    assert_eq!(body["entry"][3]["response"], body["entry"][0]["response"]);
    assert!(body["entry"][3].get("resource").is_none(), "{body}");
    let rows = rig.audit().await;
    let entries: Vec<_> = rows
        .iter()
        .filter(|row| {
            row.detail
                .as_deref()
                .is_some_and(|detail| detail.starts_with("bundle entry"))
        })
        .collect();
    assert_eq!(entries.len(), 4, "{rows:?}");
    for (subtype, count) in [("read", 2), ("vread", 1)] {
        let reads: Vec<_> = entries
            .iter()
            .filter(|row| row.subtype == subtype)
            .collect();
        assert_eq!(reads.len(), count, "{rows:?}");
        for read in reads {
            assert_eq!(read.resource_id.as_deref(), Some("p1"));
            assert_eq!(read.patient.as_deref(), Some("p1"));
        }
    }
    assert!(entries.iter().any(|row| row.subtype == "search-type"));
}

#[tokio::test]
async fn a_bundle_over_the_entry_cap_is_refused() {
    let mut config = observing();
    config.max_bundle_entries = 2;
    let rig = rig(config);
    let token = rig.token("acme");
    let (status, body) = rig
        .call(
            "POST",
            "/",
            Some(batch(&[
                ("GET", "Patient/a"),
                ("GET", "Patient/b"),
                ("GET", "Patient/c"),
            ])),
            &token,
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["issue"][0]["code"], "too-costly");
    // The fields of a GraphQL request are held to the same cap.
    let fields =
        json!({"query": "{ a: PatientList { id } b: PatientList { id } c: PatientList { id } }"});
    let (status, body) = rig.call("POST", "/graphql", Some(fields), &token).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.to_string().contains("at most 2 fields"), "{body}");
}

#[tokio::test]
async fn each_bundle_entry_counts_against_the_request_quota() {
    let rig = rig(GovernanceConfig {
        quota: QuotaConfig {
            enabled: true,
            limits: QuotaLimits {
                requests_per_day: Some(3),
                ..QuotaLimits::default()
            },
            ..QuotaConfig::default()
        },
        ..observing()
    });
    let token = rig.token("acme");
    let entries = [("GET", "Patient/a"); 5];
    let (status, body) = rig.call("POST", "/", Some(batch(&entries)), &token).await;
    assert_ne!(status, StatusCode::OK, "{body}");
    assert_eq!(body["issue"][0]["code"], "throttled", "{body}");
    // So does each field of a GraphQL request, and one that is over the quota runs none of them.
    let fields = json!({"query": "{ a: PatientList { id } b: PatientList { id } c: PatientList { id }
        d: PatientList { id } }"});
    let (status, body) = rig.call("POST", "/graphql", Some(fields), &token).await;
    assert_ne!(status, StatusCode::OK, "{body}");
    assert!(body.get("data").is_none(), "{body}");
    assert!(body.to_string().contains("quota"), "{body}");
}

#[tokio::test]
async fn graphql_writes_count_against_the_write_quota() {
    let rig = rig(GovernanceConfig {
        quota: QuotaConfig {
            enabled: true,
            limits: QuotaLimits {
                writes_per_day: Some(1),
                ..QuotaLimits::default()
            },
            ..QuotaConfig::default()
        },
        ..observing()
    });
    let token = rig.token("acme");
    let create = json!({"query": "mutation { PatientCreate(resource: '{\"resourceType\":\"Patient\",\"active\":true}') { id } }"});
    let (first, body) = rig
        .call("POST", "/graphql", Some(create.clone()), &token)
        .await;
    assert_eq!(first, StatusCode::OK, "{body}");
    assert!(body.get("errors").is_none(), "{body}");
    let (_, body) = rig.call("POST", "/graphql", Some(create), &token).await;
    assert!(
        body.to_string().contains("throttled") || body.to_string().contains("quota"),
        "{body}"
    );
}

#[tokio::test]
async fn the_request_log_keeps_parameter_names_only() {
    let rig = rig(observing());
    let token = rig.token("acme");
    rig.call("GET", "/Patient?name=Secret&birthdate=1970", None, &token)
        .await;
    rig.governance.flush().await;
    let rows = rig
        .store
        .request_log_query(&RequestLogFilter {
            limit: 100,
            ..Default::default()
        })
        .unwrap();
    let row = rows
        .iter()
        .find(|row| row.path == "/Patient")
        .expect("logged");
    assert!(!row.params.contains("Secret"), "{}", row.params);
    assert!(!row.params.contains("1970"), "{}", row.params);
    assert!(row.params.contains("name"), "{}", row.params);
}

#[tokio::test]
async fn live_queries_are_capped_with_the_rate_limit_off() {
    let rig = rig(GovernanceConfig {
        rate_limit: RateLimitConfig {
            enabled: false,
            max_live_queries: 1,
            ..RateLimitConfig::default()
        },
        ..observing()
    });
    let token = rig.token("acme");
    rig.call("PUT", "/Patient/p", Some(patient("p")), &token)
        .await;
    let addr = rig.serve().await;
    let (mut socket, _) = connect(&format!("ws://{addr}/sync?access_token={token}")).await;
    socket.send(add(1, 0, "p")).await.unwrap();
    let first = next_json(&mut socket).await;
    assert_eq!(first["modifications"][0]["type"], "QueryUpdated", "{first}");
    socket.send(add(2, 1, "p")).await.unwrap();
    let second = next_json(&mut socket).await;
    assert_eq!(
        second["modifications"][0]["type"], "QueryFailed",
        "{second}"
    );
}

#[tokio::test]
async fn a_live_query_that_joins_a_shared_run_is_audited() {
    let rig = rig(observing());
    let first = rig.token("acme");
    let second = rig.token("other");
    rig.call("PUT", "/Patient/p", Some(patient("p")), &first)
        .await;
    let addr = rig.serve().await;
    let (mut one, _) = connect(&format!("ws://{addr}/sync?access_token={first}")).await;
    one.send(add(1, 0, "p")).await.unwrap();
    assert_eq!(
        next_json(&mut one).await["modifications"][0]["type"],
        "QueryUpdated"
    );
    let (mut two, _) = connect(&format!("ws://{addr}/sync?access_token={second}")).await;
    two.send(add(1, 0, "p")).await.unwrap();
    assert_eq!(
        next_json(&mut two).await["modifications"][0]["type"],
        "QueryUpdated"
    );
    let rows = rig.audit().await;
    let reads: Vec<_> = rows
        .iter()
        .filter(|row| row.source == "sync" && row.subtype == "read")
        .collect();
    assert!(
        reads
            .iter()
            .any(|row| row.client_id.as_deref() == Some("other")),
        "{rows:?}"
    );
}

#[tokio::test]
async fn an_export_is_not_given_to_a_token_with_fewer_scopes() {
    let dir = std::env::temp_dir().join(format!("refhir-audit-d-export-{}", uuid::Uuid::new_v4()));
    let rig = rig_exporting(observing(), dir.display().to_string());
    let wide = rig.token_with("acme", &["user/*.*", "system/*.read"]);
    let narrow = rig.token_with("acme", &["user/*.*"]);
    let response = rig
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/Patient/$export")
                .header("authorization", format!("Bearer {wide}"))
                .header("content-type", "application/fhir+json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let location = response.headers()["content-location"]
        .to_str()
        .unwrap()
        .to_string();
    let path = location[location.find("/export/").unwrap()..].to_string();
    let (status, _) = rig.call("GET", &path, None, &wide).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = rig.call("GET", &path, None, &narrow).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn meta_on_a_full_tenant_is_refused_like_any_write() {
    use crate::tenancy::{HostConfig, Routing, TenantHost, TenantLimits, TenantState};
    let host = TenantHost::new(HostConfig {
        routing: Routing {
            path_prefix: Some("/t".into()),
            ..Routing::default()
        },
        role: "primary".into(),
        ..HostConfig::default()
    });
    let (db, catalog, store) = crate::deidentify_tests::r4();
    let tenant = crate::tenant_app(db, catalog, store, ServerConfig::default());
    let limits = TenantLimits {
        storage_bytes: Some(10),
        ..TenantLimits::default()
    };
    host.set("a", TenantState::Ready(Arc::new(tenant)), limits);
    host.set_ready();
    let app = host.router();
    let made = crate::tests::send(&app, "PUT", "/t/a/Patient/p1", Some(patient("p1")), None).await;
    assert_eq!(made.status, StatusCode::CREATED, "{}", made.body);
    host.set_storage("a", 11);
    let tag = json!({"resourceType": "Parameters", "parameter": [{"name": "meta", "valueMeta": {
        "tag": [{"system": "http://example.org/tags", "code": "late"}]}}]});
    let refused =
        crate::tests::send(&app, "POST", "/t/a/Patient/p1/$meta-add", Some(tag), None).await;
    assert_eq!(
        refused.status,
        StatusCode::INSUFFICIENT_STORAGE,
        "{}",
        refused.body
    );
}

#[tokio::test]
async fn callers_without_a_credential_do_not_spend_the_tenants_rate() {
    use crate::tenancy::{HostConfig, Routing, TenantHost, TenantLimits, TenantState};
    let host = TenantHost::new(HostConfig {
        routing: Routing {
            path_prefix: Some("/t".into()),
            ..Routing::default()
        },
        role: "primary".into(),
        ..HostConfig::default()
    });
    let (db, catalog, store) = crate::deidentify_tests::r4();
    let smart = Arc::new(SmartStore::with_defaults());
    smart.install_token("reader", &["user/*.read"], None);
    let tenant = crate::tenant_app(
        db,
        catalog,
        store,
        ServerConfig {
            auth: true,
            smart: Some(smart),
            ..Default::default()
        },
    );
    let limits = TenantLimits {
        requests_per_second: Some(0.01),
        burst: Some(3),
        ..TenantLimits::default()
    };
    host.set("a", TenantState::Ready(Arc::new(tenant)), limits);
    host.set_ready();
    let app = host.router();
    let from = |address: &str, token: Option<&str>| {
        let mut request = Request::builder().method("GET").uri("/t/a/Patient");
        if let Some(token) = token {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        let mut request = request.body(Body::empty()).unwrap();
        let peer: SocketAddr = format!("{address}:4000").parse().unwrap();
        request
            .extensions_mut()
            .insert(axum::extract::ConnectInfo(peer));
        app.clone().oneshot(request)
    };
    let mut throttled = false;
    for _ in 0..10 {
        let anonymous = from("203.0.113.7", None).await.unwrap();
        throttled |= anonymous.status() == StatusCode::TOO_MANY_REQUESTS;
    }
    assert!(
        throttled,
        "anonymous callers are held to a rate of their own"
    );
    let reader = from("198.51.100.2", Some("reader")).await.unwrap();
    assert_eq!(reader.status(), StatusCode::OK);
}
