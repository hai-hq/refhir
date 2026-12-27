//! Authorization, patient compartment, and OAuth checks.

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{json, Value};

use crate::auth::{SmartStore, Token};
use crate::tests::{memory, patient, send_text};

fn observation(id: &str, subject: &str) -> Value {
    json!({
        "resourceType": "Observation",
        "id": id,
        "status": "final",
        "subject": {"reference": format!("Patient/{subject}")},
        "code": {"coding": [{"code": "8480-6"}]}
    })
}

/// Patients `p1` and `p2` with Observations `o1` and `o2`, and tokens for `p1` and for staff.
fn app_with(config: impl FnOnce(&mut crate::ServerConfig)) -> (axum::Router, Arc<SmartStore>) {
    let (db, catalog, store) = memory();
    {
        let loaded = catalog.read().expect("catalog");
        for (id, subject) in [("o1", "p1"), ("o2", "p2")] {
            refhir_fhir::import_resource(&db, &loaded, &patient(subject)).unwrap();
            refhir_fhir::import_resource(&db, &loaded, &observation(id, subject)).unwrap();
        }
    }
    let smart = Arc::new(SmartStore::with_defaults());
    smart.install_token("p1-reader", &["patient/*.read"], Some("p1"));
    smart.install_token(
        "p1-writer",
        &["patient/*.read", "patient/*.write"],
        Some("p1"),
    );
    smart.install_token("staff", &["user/*.read", "user/*.write"], None);
    smart.install_token("female-only", &["user/Patient.rs?gender=female"], None);
    smart.install_token(
        "deidentified",
        &["user/*.cruds", refhir_fhir::DEIDENTIFIED_SCOPE],
        None,
    );
    let mut server = crate::ServerConfig {
        auth: true,
        smart_demo_login: true,
        export_dir: "export".into(),
        smart: Some(smart.clone()),
        ..Default::default()
    };
    config(&mut server);
    (crate::app_with(db, catalog, store, server), smart)
}

fn app() -> axum::Router {
    app_with(|_| {}).0
}

async fn call(
    app: &axum::Router,
    method: &str,
    uri: &str,
    token: &str,
    body: Option<&Value>,
    extra: &[(&str, &str)],
) -> (StatusCode, String) {
    let bearer = format!("Bearer {token}");
    let mut headers = vec![("authorization", bearer.as_str())];
    if body.is_some() {
        headers.push(("content-type", "application/fhir+json"));
    }
    headers.extend_from_slice(extra);
    let text = body.map(Value::to_string).unwrap_or_default();
    send_text(app, method, uri, &text, &headers).await
}

#[tokio::test]
async fn a_percent_encoded_id_does_not_pass_the_patient_guard() {
    let app = app();
    for uri in [
        "/Observation/o%32",
        "/Patient/p%32",
        "/Observation/o%32/_history",
    ] {
        let answer = call(&app, "GET", uri, "p1-reader", None, &[]).await;
        assert_eq!(answer.0, StatusCode::BAD_REQUEST, "{uri}: {}", answer.1);
    }
}

#[tokio::test]
async fn a_patient_token_cannot_reach_another_patient_through_the_engine() {
    let app = app();
    for uri in [
        "/Observation/o2",
        "/Observation/o2/_history",
        "/Observation/o2/$meta",
    ] {
        let answer = call(&app, "GET", uri, "p1-reader", None, &[]).await;
        assert_eq!(answer.0, StatusCode::FORBIDDEN, "{uri}: {}", answer.1);
    }
    let own = call(
        &app,
        "GET",
        "/Observation/o1/_history",
        "p1-reader",
        None,
        &[],
    )
    .await;
    assert_eq!(own.0, StatusCode::OK, "{}", own.1);
}

#[tokio::test]
async fn a_conditional_create_does_not_hand_a_patient_another_patients_match() {
    let app = app();
    let answer = call(
        &app,
        "POST",
        "/Observation",
        "p1-writer",
        Some(&observation("new", "p1")),
        &[("if-none-exist", "subject=Patient/p2")],
    )
    .await;
    assert_eq!(answer.0, StatusCode::FORBIDDEN, "{}", answer.1);
    assert!(!answer.1.contains("o2"), "{}", answer.1);
}

#[tokio::test]
async fn match_is_refused_to_a_scope_that_reaches_part_of_a_type() {
    let app = app();
    let parameters = json!({
        "resourceType": "Parameters",
        "parameter": [{"name": "resource", "resource": patient("x")}]
    });
    let answer = call(
        &app,
        "POST",
        "/Patient/$match",
        "female-only",
        Some(&parameters),
        &[],
    )
    .await;
    assert_eq!(answer.0, StatusCode::FORBIDDEN, "{}", answer.1);
}

#[tokio::test]
async fn what_a_patient_writes_is_tagged_and_the_tag_stays() {
    let app = app();
    let mut written = observation("unused", "p1");
    written.as_object_mut().unwrap().remove("id");
    let created = call(
        &app,
        "POST",
        "/Observation",
        "p1-writer",
        Some(&written),
        &[("prefer", "return=representation")],
    )
    .await;
    assert_eq!(created.0, StatusCode::CREATED, "{}", created.1);
    let location = created.1.trim_start_matches('/');
    let id = location.split('/').nth(1).unwrap();
    let read = call(
        &app,
        "GET",
        &format!("/Observation/{id}"),
        "staff",
        None,
        &[],
    )
    .await;
    let stored: Value = serde_json::from_str(&read.1).unwrap();
    assert!(
        stored["meta"]["tag"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tag| tag["code"] == "patient-written"),
        "{stored}"
    );
    let delete = json!({
        "resourceType": "Parameters",
        "parameter": [{"name": "meta", "valueMeta": {"tag": stored["meta"]["tag"]}}]
    });
    let removed = call(
        &app,
        "POST",
        &format!("/Observation/{id}/$meta?_delete=true"),
        "p1-writer",
        Some(&delete),
        &[],
    )
    .await;
    assert_ne!(removed.0, StatusCode::OK, "{}", removed.1);
}

#[tokio::test]
async fn an_mcp_request_from_another_site_is_refused() {
    let (app, _) = app_with(|config| config.mcp.enabled = true);
    let message = json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}).to_string();
    let post = |extra: (&'static str, &'static str)| {
        let app = app.clone();
        let message = message.clone();
        async move {
            send_text(
                &app,
                "POST",
                "/mcp",
                &message,
                &[
                    ("authorization", "Bearer staff"),
                    ("content-type", "application/json"),
                    ("accept", "application/json, text/event-stream"),
                    extra,
                ],
            )
            .await
        }
    };
    let foreign_origin = post(("origin", "https://evil.example")).await;
    assert_eq!(
        foreign_origin.0,
        StatusCode::FORBIDDEN,
        "{}",
        foreign_origin.1
    );
    let rebound = send_text(
        &app,
        "POST",
        "/mcp",
        &message,
        &[
            ("authorization", "Bearer staff"),
            ("content-type", "application/json"),
            ("accept", "application/json, text/event-stream"),
            ("host", "evil.example:8080"),
            ("origin", "http://evil.example:8080"),
        ],
    )
    .await;
    assert_eq!(rebound.0, StatusCode::FORBIDDEN, "{}", rebound.1);
    let own = post(("origin", "http://127.0.0.1:3000")).await;
    assert_ne!(own.0, StatusCode::FORBIDDEN, "{}", own.1);
}

#[tokio::test]
async fn the_deidentified_view_cannot_write_a_subscription() {
    let app = app();
    let subscription = json!({
        "resourceType": "Subscription",
        "status": "requested",
        "reason": "watch",
        "criteria": "Observation?code=8480-6",
        "channel": {"type": "rest-hook", "endpoint": "https://example.org/hook"}
    });
    let answer = call(
        &app,
        "POST",
        "/Subscription",
        "deidentified",
        Some(&subscription),
        &[],
    )
    .await;
    assert_eq!(answer.0, StatusCode::FORBIDDEN, "{}", answer.1);
}

#[tokio::test]
async fn a_write_sent_as_plain_text_is_refused() {
    let app = app();
    let answer = send_text(
        &app,
        "POST",
        "/Patient",
        &patient("p9").to_string(),
        &[
            ("authorization", "Bearer staff"),
            ("content-type", "text/plain"),
        ],
    )
    .await;
    assert_eq!(answer.0, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{}", answer.1);
}

#[tokio::test]
async fn a_token_can_ride_in_the_websocket_subprotocol() {
    let app = app();
    let answer = send_text(
        &app,
        "GET",
        "/Patient/p1",
        "",
        &[(
            "sec-websocket-protocol",
            "refhir.sync, refhir.bearer.p1-reader",
        )],
    )
    .await;
    assert_eq!(answer.0, StatusCode::OK, "{}", answer.1);
}

#[tokio::test]
async fn the_public_client_can_be_turned_off() {
    let (app, _) = app_with(|config| config.smart_public_client_scopes = Some(Vec::new()));
    let answer = send_text(
        &app,
        "GET",
        "/oauth/authorize?response_type=code&client_id=public&redirect_uri=http://127.0.0.1/cb&scope=patient/*.read&aud=http://127.0.0.1&code_challenge=x&code_challenge_method=S256",
        "",
        &[],
    )
    .await;
    assert_eq!(answer.0, StatusCode::BAD_REQUEST, "{}", answer.1);
    assert!(answer.1.contains("unknown client_id"), "{}", answer.1);
}

fn refresh_record(scopes: &[&str]) -> Token {
    Token {
        scopes: scopes.iter().map(|scope| scope.to_string()).collect(),
        patient: Some("p1".into()),
        encounter: None,
        fhir_user: None,
        client_id: "public".into(),
        exp: 4_000_000_000,
        sub: Some("someone".into()),
        iss: None,
        need_patient_banner: None,
        smart_style_url: None,
    }
}

async fn refresh(app: &axum::Router, token: &str, scope: Option<&str>) -> (StatusCode, Value) {
    let mut form = format!("grant_type=refresh_token&refresh_token={token}&client_id=public");
    if let Some(scope) = scope {
        form.push_str(&format!("&scope={}", scope.replace(' ', "%20")));
    }
    let (status, body) = send_text(
        app,
        "POST",
        "/oauth/token",
        &form,
        &[("content-type", "application/x-www-form-urlencoded")],
    )
    .await;
    (status, serde_json::from_str(&body).unwrap_or(Value::Null))
}

#[tokio::test]
async fn a_refresh_keeps_the_deidentified_view() {
    let (app, smart) = app_with(|_| {});
    smart
        .put_refresh(
            "rt-deid".into(),
            refresh_record(&[
                "patient/*.read",
                "offline_access",
                refhir_fhir::DEIDENTIFIED_SCOPE,
            ]),
            None,
        )
        .unwrap();
    let (status, body) = refresh(&app, "rt-deid", Some("patient/*.read offline_access")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body["scope"]
            .as_str()
            .unwrap()
            .contains(refhir_fhir::DEIDENTIFIED_SCOPE),
        "{body}"
    );
}

#[tokio::test]
async fn a_refresh_token_used_twice_revokes_its_grant() {
    let (app, smart) = app_with(|_| {});
    smart
        .put_refresh(
            "rt-once".into(),
            refresh_record(&["patient/*.read", "offline_access"]),
            None,
        )
        .unwrap();
    let (status, first) = refresh(&app, "rt-once", None).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let access = first["access_token"].as_str().unwrap().to_string();
    let next = first["refresh_token"].as_str().unwrap().to_string();
    let works = call(&app, "GET", "/Patient/p1", &access, None, &[]).await;
    assert_eq!(works.0, StatusCode::OK, "{}", works.1);

    let (again, _) = refresh(&app, "rt-once", None).await;
    assert_eq!(again, StatusCode::BAD_REQUEST);
    let revoked = call(&app, "GET", "/Patient/p1", &access, None, &[]).await;
    assert_eq!(revoked.0, StatusCode::UNAUTHORIZED, "{}", revoked.1);
    let (rotated, _) = refresh(&app, &next, None).await;
    assert_eq!(rotated, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_refused_refresh_leaves_the_token_usable() {
    let (app, smart) = app_with(|_| {});
    smart
        .put_refresh(
            "rt-keep".into(),
            refresh_record(&["patient/*.read", "offline_access"]),
            None,
        )
        .unwrap();
    let (status, _) = refresh(&app, "rt-keep", Some("user/*.read")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, body) = refresh(&app, "rt-keep", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[test]
fn logged_queries_keep_no_secrets_or_search_values() {
    let logged = crate::http::log_query(Some(
        "name=Quixote&_count=5&code=abc&client_secret=s&state=t",
    ))
    .unwrap();
    assert_eq!(
        logged,
        "name&_count=5&code=REDACTED&client_secret=REDACTED&state=REDACTED"
    );
    let audited = crate::http::redact_query(Some("name=Quixote&session=x")).unwrap();
    assert_eq!(audited, "name=Quixote&session=REDACTED");
}

#[test]
fn a_storage_error_does_not_reach_the_client() {
    let outcome = crate::http::outcome_value(&refhir_fhir::RunError::Fhir(
        refhir_fhir::FhirError::Storage("disk /var/lib/secret failed".into()),
    ));
    let text = outcome.to_string();
    assert!(!text.contains("/var/lib/secret"), "{text}");
    assert!(text.contains("internal server error"), "{text}");
}

#[test]
fn a_live_bundle_is_checked_entry_by_entry() {
    let (db, catalog, _) = memory();
    let loaded = catalog.read().expect("catalog");
    for (id, subject) in [("o1", "p1"), ("o2", "p2")] {
        refhir_fhir::import_resource(&db, &loaded, &patient(subject)).unwrap();
        refhir_fhir::import_resource(&db, &loaded, &observation(id, subject)).unwrap();
    }
    let bundle = |subject: &str| {
        json!({
            "resourceType": "Bundle",
            "type": "collection",
            "entry": [{"resource": observation("x", subject)}]
        })
    };
    assert!(crate::auth::delivered_in_patient(&db, &loaded, "Patient/p1", &bundle("p1")).unwrap());
    assert!(!crate::auth::delivered_in_patient(&db, &loaded, "Patient/p1", &bundle("p2")).unwrap());
}

#[tokio::test]
async fn a_patient_token_reads_no_other_patient_through_a_form() {
    let (db, catalog, store) = memory();
    refhir_fhir::install_package_dir(store.as_ref(), &db, &catalog, refhir_fhir::sdc_dir())
        .unwrap();
    {
        let loaded = catalog.read().expect("catalog");
        for subject in ["p1", "p2"] {
            refhir_fhir::import_resource(&db, &loaded, &patient(subject)).unwrap();
        }
        let weight = json!({
            "resourceType": "Observation", "id": "w2", "status": "final",
            "code": {"coding": [{"system": "http://loinc.org", "code": "29463-7"}]},
            "subject": {"reference": "Patient/p2"},
            "effectiveDateTime": "2099-01-01T00:00:00Z",
            "valueString": "secret-weight"
        });
        refhir_fhir::import_resource(&db, &loaded, &weight).unwrap();
    }
    let smart = Arc::new(SmartStore::with_defaults());
    smart.install_token("p1-reader", &["patient/*.read"], Some("p1"));
    let app = crate::app_with(
        db,
        catalog,
        store,
        crate::ServerConfig {
            auth: true,
            smart: Some(smart),
            ..Default::default()
        },
    );
    let linked = json!({
        "resourceType": "Questionnaire", "status": "active",
        "item": [{
            "linkId": "weight", "type": "string",
            "code": [{"system": "http://loinc.org", "code": "29463-7"}],
            "extension": [{
                "url": "http://hl7.org/fhir/uv/sdc/StructureDefinition/sdc-questionnaire-observationLinkPeriod",
                "valueDuration": {"value": 1, "code": "a"}
            }]
        }]
    });
    let queried = json!({
        "resourceType": "Questionnaire", "status": "active",
        "item": [{
            "linkId": "found", "type": "string",
            "extension": [{
                "url": "http://hl7.org/fhir/uv/sdc/StructureDefinition/sdc-questionnaire-initialExpression",
                "valueExpression": {
                    "language": "application/x-fhir-query",
                    "expression": "Observation?subject=Patient/p2"
                }
            }]
        }]
    });
    for (form, subject) in [(&linked, "Patient/p2"), (&queried, "Patient/p1")] {
        let body = json!({"resourceType": "Parameters", "parameter": [
            {"name": "questionnaire", "resource": form},
            {"name": "subject", "valueString": subject}
        ]});
        for uri in ["/Questionnaire/$populate", "/Questionnaire/nope/$populate"] {
            let (status, text) =
                call(&app, "POST", uri, "p1-reader", Some(&body), &[]).await;
            assert!(
                !text.contains("secret-weight") && !text.contains("Observation/w2"),
                "{uri} {subject}: {status} {text}"
            );
        }
    }
}

#[tokio::test]
async fn a_token_that_expires_while_its_body_arrives_keeps_its_compartment() {
    use axum::body::{Body, Bytes};
    use futures_util::StreamExt;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    let (app, smart) = app_with(|_| {});
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    smart.install_token_exp("p1-brief", &["patient/*.read"], Some("p1"), now + 2);
    let batch = json!({"resourceType": "Bundle", "type": "batch", "entry": [
        {"request": {"method": "GET", "url": "Observation"}}
    ]})
    .to_string();
    let (head, tail) = batch.split_at(batch.len() / 2);
    let (head, tail) = (head.to_string(), tail.to_string());
    let chunks = futures_util::stream::iter([Ok::<_, std::io::Error>(Bytes::from(head))]).chain(
        futures_util::stream::once(async move {
            tokio::time::sleep(std::time::Duration::from_secs(4)).await;
            Ok(Bytes::from(tail))
        }),
    );
    let request = axum::http::Request::builder()
        .method("POST")
        .uri("/")
        .header("authorization", "Bearer p1-brief")
        .header("content-type", "application/fhir+json")
        .body(Body::from_stream(chunks))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let text = String::from_utf8_lossy(&bytes);
    assert!(!text.contains("\"o2\""), "{status}: {text}");
}
