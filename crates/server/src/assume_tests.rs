//! Commit-time revalidation over REST and `/sync`: a write that carries assumptions (queries and
//! the fingerprints of the results it relied on) is refused with a `412` when one has changed, and
//! commits when none has.

use std::sync::{Arc, RwLock};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use futures_util::SinkExt;
use http_body_util::BodyExt;
use refhir_database::Database;
use refhir_fhir::{fingerprint, import_resource, install_package_dir, r4_dir, Catalog};
use refhir_sqlite::SqlitePersistence;
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;
use tower::ServiceExt;

use crate::tests::{connect, memory, next_json, patient};
use crate::ASSUMPTIONS_HEADER;

async fn call(
    app: &axum::Router,
    method: &str,
    uri: &str,
    body: Option<&Value>,
    headers: &[(&str, String)],
) -> (StatusCode, Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    if body.is_some() {
        builder = builder.header("content-type", "application/fhir+json");
    }
    for (name, value) in headers {
        builder = builder.header(*name, value);
    }
    let payload = body.map(Value::to_string).unwrap_or_default();
    let response = app
        .clone()
        .oneshot(builder.body(Body::from(payload)).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

/// The assumption a client sends for a search it ran and the result it was given.
fn assumption(resource_type: &str, args: Value, result: &Value) -> Value {
    json!({
        "udfPath": format!("{resource_type}/search"),
        "args": args,
        "fingerprint": fingerprint(Some(result))
    })
}

fn header(assumptions: &Value) -> (&'static str, String) {
    (ASSUMPTIONS_HEADER, assumptions.to_string())
}

fn diagnostics(outcome: &Value) -> &str {
    outcome["issue"][0]["diagnostics"].as_str().unwrap_or("")
}

fn total(bundle: &Value) -> u64 {
    bundle["total"].as_u64().unwrap()
}

fn observation(id: &str, subject: &str, code: &str) -> Value {
    json!({
        "resourceType": "Observation",
        "id": id,
        "status": "final",
        "subject": {"reference": format!("Patient/{subject}")},
        "code": {"coding": [{"system": "http://loinc.org", "code": code}]}
    })
}

/// A server over the minimal package with patients `p1` and `p2` and one reading each, `o1` for
/// `p1` and `o2` for `p2`.
fn seeded(config: crate::ServerConfig) -> axum::Router {
    let (db, catalog, store) = memory();
    {
        let loaded = catalog.read().expect("catalog");
        for resource in [
            patient("p1"),
            patient("p2"),
            observation("o1", "p1", "8480-6"),
            observation("o2", "p2", "8480-6"),
        ] {
            import_resource(&db, &loaded, &resource).unwrap();
        }
    }
    crate::app_with(db, catalog, store, config)
}

fn readings_of(patient: &str) -> Value {
    json!({"subject": format!("Patient/{patient}")})
}

/// The example the feature is for. An agent decides to prescribe because the patient has no
/// recorded allergies; while it decides, a nurse records one. The prescription is refused, the
/// refusal names the query whose result changed, and nothing is stored.
#[tokio::test]
async fn a_create_is_refused_when_a_resource_newly_matches_what_it_assumed() {
    let store = Arc::new(SqlitePersistence::open_in_memory().unwrap());
    let db = Arc::new(Database::open(store.clone()).unwrap());
    let catalog = Arc::new(RwLock::new(Catalog::empty()));
    install_package_dir(store.as_ref(), &db, &catalog, r4_dir()).unwrap();
    {
        let loaded = catalog.read().expect("catalog");
        import_resource(
            &db,
            &loaded,
            &json!({"resourceType": "Patient", "id": "p123"}),
        )
        .unwrap();
    }
    let app = crate::app(db, catalog, store);

    let allergies = json!({"patient": "Patient/p123"});
    let (status, read) = call(
        &app,
        "GET",
        "/AllergyIntolerance?patient=Patient/p123",
        None,
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&read), 0);
    let assumptions = json!([assumption("AllergyIntolerance", allergies, &read)]);

    // The nurse records an allergy while the agent reasons.
    let allergy = json!({
        "resourceType": "AllergyIntolerance",
        "clinicalStatus": {"coding": [{
            "system": "http://terminology.hl7.org/CodeSystem/allergyintolerance-clinical",
            "code": "active"
        }]},
        "patient": {"reference": "Patient/p123"},
        "code": {"text": "penicillin"}
    });
    let (status, recorded) = call(&app, "POST", "/AllergyIntolerance", Some(&allergy), &[]).await;
    assert_eq!(status, StatusCode::CREATED, "{recorded}");

    let prescription = json!({
        "resourceType": "MedicationRequest",
        "status": "active",
        "intent": "order",
        "medicationCodeableConcept": {"text": "amoxicillin"},
        "subject": {"reference": "Patient/p123"}
    });
    let (status, outcome) = call(
        &app,
        "POST",
        "/MedicationRequest",
        Some(&prescription),
        &[header(&assumptions)],
    )
    .await;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED, "{outcome}");
    assert_eq!(outcome["issue"][0]["code"], "conflict");
    assert!(
        diagnostics(&outcome).contains("AllergyIntolerance?patient=Patient/p123"),
        "{outcome}"
    );
    let (_, stored) = call(
        &app,
        "GET",
        "/MedicationRequest?subject=Patient/p123",
        None,
        &[],
    )
    .await;
    assert_eq!(total(&stored), 0, "nothing was stored");

    // With the allergy in what it relied on, the same write commits.
    let (_, now) = call(
        &app,
        "GET",
        "/AllergyIntolerance?patient=Patient/p123",
        None,
        &[],
    )
    .await;
    let current = json!([assumption(
        "AllergyIntolerance",
        json!({"patient": "Patient/p123"}),
        &now
    )]);
    let (status, created) = call(
        &app,
        "POST",
        "/MedicationRequest",
        Some(&prescription),
        &[header(&current)],
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
}

#[tokio::test]
async fn a_write_is_refused_when_a_resource_in_the_result_was_updated_or_deleted() {
    let app = seeded(crate::ServerConfig::default());
    let (_, read) = call(&app, "GET", "/Observation?subject=Patient/p1", None, &[]).await;
    let assumptions = json!([assumption("Observation", readings_of("p1"), &read)]);

    // An update moves the reading to a new version.
    let mut changed = observation("o1", "p1", "8480-6");
    changed["status"] = json!("amended");
    let (status, _) = call(&app, "PUT", "/Observation/o1", Some(&changed), &[]).await;
    assert_eq!(status, StatusCode::OK);
    let (status, outcome) = call(
        &app,
        "PUT",
        "/Patient/p1",
        Some(&patient("p1")),
        &[header(&assumptions)],
    )
    .await;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED, "{outcome}");

    // A delete takes it out of the result.
    let (_, read) = call(&app, "GET", "/Observation?subject=Patient/p1", None, &[]).await;
    let assumptions = json!([assumption("Observation", readings_of("p1"), &read)]);
    let (status, _) = call(&app, "DELETE", "/Observation/o1", None, &[]).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, outcome) =
        call(&app, "DELETE", "/Patient/p1", None, &[header(&assumptions)]).await;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED, "{outcome}");
    let (status, _) = call(&app, "GET", "/Patient/p1", None, &[]).await;
    assert_eq!(status, StatusCode::OK, "the refused delete deleted nothing");
}

#[tokio::test]
async fn a_write_commits_when_every_result_is_unchanged() {
    let app = seeded(crate::ServerConfig::default());
    let (_, readings) = call(&app, "GET", "/Observation?subject=Patient/p1", None, &[]).await;
    let (_, person) = call(&app, "GET", "/Patient/p1", None, &[]).await;
    let assumptions = json!([
        assumption("Observation", readings_of("p1"), &readings),
        {"udfPath": "Patient/read", "args": {"id": "p1"}, "fingerprint": fingerprint(Some(&person))}
    ]);
    // Another patient's reading changes; this patient's do not.
    let mut other = observation("o2", "p2", "8480-6");
    other["status"] = json!("amended");
    call(&app, "PUT", "/Observation/o2", Some(&other), &[]).await;

    let mut active = patient("p1");
    active["active"] = json!(false);
    let (status, updated) = call(
        &app,
        "PUT",
        "/Patient/p1",
        Some(&active),
        &[header(&assumptions)],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["active"], false);

    // A patch rests on the same things, and the patient it rests on has moved on: refused.
    let patch = json!([{"op": "replace", "path": "/active", "value": true}]);
    let (status, _) = call(
        &app,
        "PATCH",
        "/Patient/p1",
        Some(&patch),
        &[
            header(&assumptions),
            ("content-type", "application/json-patch+json".into()),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED);
}

#[tokio::test]
async fn a_transaction_with_assumptions_is_refused_or_committed_as_a_whole() {
    let app = seeded(crate::ServerConfig::default());
    let (_, read) = call(&app, "GET", "/Observation?subject=Patient/p1", None, &[]).await;
    let assumptions = json!([assumption("Observation", readings_of("p1"), &read)]);
    let bundle = |id: &str| {
        json!({
            "resourceType": "Bundle",
            "type": "transaction",
            "entry": [
                {"resource": patient(id), "request": {"method": "PUT", "url": format!("Patient/{id}")}},
                {"resource": observation(&format!("{id}-o"), id, "8462-4"),
                 "request": {"method": "PUT", "url": format!("Observation/{id}-o")}}
            ]
        })
    };
    let (status, response) = call(
        &app,
        "POST",
        "/",
        Some(&bundle("p3")),
        &[header(&assumptions)],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(response["entry"].as_array().unwrap().len(), 2);

    // A new reading for p1 changes the result, and neither entry is written.
    call(
        &app,
        "PUT",
        "/Observation/o5",
        Some(&observation("o5", "p1", "8480-6")),
        &[],
    )
    .await;
    let (status, outcome) = call(
        &app,
        "POST",
        "/",
        Some(&bundle("p4")),
        &[header(&assumptions)],
    )
    .await;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED, "{outcome}");
    let (status, _) = call(&app, "GET", "/Patient/p4", None, &[]).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = call(&app, "GET", "/Observation/p4-o", None, &[]).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // A batch has no one commit to guard.
    let mut batch = bundle("p5");
    batch["type"] = json!("batch");
    let (status, outcome) = call(&app, "POST", "/", Some(&batch), &[header(&assumptions)]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{outcome}");
}

/// An assumption is a search the caller runs: with the caller's scopes and compartment. A query
/// of a type the token may not search is refused before anything is compared, and a query that
/// points outside a patient's compartment sees nothing there, so an assumption cannot be used to
/// learn what the caller may not read.
#[tokio::test]
async fn an_assumption_runs_with_the_callers_scopes() {
    let smart = Arc::new(crate::auth::SmartStore::with_defaults());
    smart.install_token(
        "p1-writer",
        &["patient/*.read", "patient/*.write"],
        Some("p1"),
    );
    smart.install_token(
        "patients-only",
        &["user/Patient.read", "user/Patient.write"],
        None,
    );
    let app = seeded(crate::ServerConfig {
        auth: true,
        smart: Some(smart),
        ..Default::default()
    });
    let bearer = |token: &str| ("authorization", format!("Bearer {token}"));

    // `o2` is p2's, outside p1's compartment. To p1's token the search for it finds nothing, so
    // an assumption that it is there fails and one that it is not holds, whatever p2 has.
    let empty = json!({"resourceType": "Bundle", "entry": []});
    let theirs = json!({"resourceType": "Bundle", "entry": [{"resource": observation("o2", "p2", "8480-6")}]});
    let there = assumption("Observation", readings_of("p2"), &theirs);
    let (status, _) = call(
        &app,
        "PUT",
        "/Patient/p1",
        Some(&patient("p1")),
        &[bearer("p1-writer"), header(&json!([there]))],
    )
    .await;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED);
    let (status, body) = call(
        &app,
        "PUT",
        "/Patient/p1",
        Some(&patient("p1")),
        &[
            bearer("p1-writer"),
            header(&json!([assumption(
                "Observation",
                readings_of("p2"),
                &empty
            )])),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // A token that may not search Observations is refused, whatever the fingerprint.
    let (status, outcome) = call(
        &app,
        "PUT",
        "/Patient/p1",
        Some(&patient("p1")),
        &[
            bearer("patients-only"),
            header(&json!([assumption(
                "Observation",
                readings_of("p1"),
                &empty
            )])),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{outcome}");
    assert!(
        diagnostics(&outcome).starts_with("assumption 1"),
        "{outcome}"
    );
}

#[tokio::test]
async fn a_write_with_more_assumptions_than_the_limit_is_refused() {
    let app = seeded(crate::ServerConfig {
        max_assumptions: 2,
        ..Default::default()
    });
    let (_, read) = call(&app, "GET", "/Observation?subject=Patient/p1", None, &[]).await;
    let one = assumption("Observation", readings_of("p1"), &read);
    let (status, outcome) = call(
        &app,
        "PUT",
        "/Patient/p9",
        Some(&patient("p9")),
        &[header(&json!([one, one, one]))],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{outcome}");
    assert!(diagnostics(&outcome).contains("at most 2"), "{outcome}");
    let (status, _) = call(&app, "GET", "/Patient/p9", None, &[]).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = call(
        &app,
        "PUT",
        "/Patient/p9",
        Some(&patient("p9")),
        &[header(&json!([one, one]))],
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    // A header that is not a JSON array is refused, not ignored.
    let (status, _) = call(
        &app,
        "PUT",
        "/Patient/p9",
        Some(&patient("p9")),
        &[(ASSUMPTIONS_HEADER, "Observation?subject=Patient/p1".into())],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_sync_mutation_carries_assumptions_and_cannot_put_them_where_the_server_does() {
    let (db, catalog, store) = memory();
    {
        let loaded = catalog.read().expect("catalog");
        import_resource(&db, &loaded, &patient("p1")).unwrap();
        import_resource(&db, &loaded, &observation("o1", "p1", "8480-6")).unwrap();
    }
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = crate::app_with(
        db,
        catalog,
        store,
        crate::ServerConfig {
            max_assumptions: 1,
            ..Default::default()
        },
    );
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let (mut socket, _) = connect(&format!("ws://{addr}/sync")).await;

    // The live query the client relies on.
    socket
        .send(Message::Text(
            json!({"type": "ModifyQuerySet", "baseVersion": 0, "newVersion": 1, "modifications": [
                {"type": "Add", "queryId": 1, "udfPath": "Observation/search", "args": readings_of("p1")}
            ]})
            .to_string().into(),
        ))
        .await
        .unwrap();
    let first = next_json(&mut socket).await;
    let latest = first["modifications"][0]["value"].clone();
    let relied_on = json!([assumption("Observation", readings_of("p1"), &latest)]);
    let mut request = 0;
    let mut mutate = |args: Value, assumptions: Option<Value>| {
        request += 1;
        let mut message = json!({"type": "Mutation", "requestId": request, "udfPath": "Patient/update", "args": args});
        if let Some(assumptions) = assumptions {
            message["assumptions"] = assumptions;
        }
        Message::Text(message.to_string().into())
    };
    let update = json!({"id": "p1", "resource": patient("p1")});

    socket
        .send(mutate(update.clone(), Some(relied_on.clone())))
        .await
        .unwrap();
    let answer = next_json(&mut socket).await;
    assert_eq!(answer["type"], "MutationResponse");
    assert_eq!(answer["success"], true, "{answer}");

    // Another reading joins the result; the same mutation is refused.
    socket
        .send(Message::Text(
            json!({"type": "Mutation", "requestId": 99, "udfPath": "Observation/update",
                   "args": {"id": "o2", "resource": observation("o2", "p1", "8480-6")}})
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    loop {
        let message = next_json(&mut socket).await;
        if message["type"] == "MutationResponse" {
            assert_eq!(message["success"], true, "{message}");
            break;
        }
    }
    socket
        .send(mutate(update.clone(), Some(relied_on.clone())))
        .await
        .unwrap();
    let refused = loop {
        let message = next_json(&mut socket).await;
        if message["type"] == "MutationResponse" {
            break message;
        }
    };
    assert_eq!(refused["success"], false, "{refused}");
    assert_eq!(refused["result"]["issue"][0]["code"], "conflict");
    assert!(diagnostics(&refused["result"]).contains("Observation?subject=Patient/p1"));

    // More than the limit is refused.
    let two = json!([relied_on[0], relied_on[0]]);
    socket
        .send(mutate(update.clone(), Some(two)))
        .await
        .unwrap();
    let over = mutation_response(&mut socket).await;
    assert_eq!(over["success"], false, "{over}");
    assert!(diagnostics(&over["result"]).contains("at most 1"), "{over}");

    // What a client puts under the name the server uses is dropped: it is neither checked nor a
    // way around the limit.
    let mut smuggled = update.clone();
    smuggled[refhir_fhir::ASSUMPTIONS] = json!([relied_on[0], relied_on[0]]);
    socket.send(mutate(smuggled, None)).await.unwrap();
    let dropped = mutation_response(&mut socket).await;
    assert_eq!(dropped["success"], true, "{dropped}");
}

/// The next `MutationResponse`. A push for an earlier write may come first.
async fn mutation_response(
    socket: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
) -> Value {
    loop {
        let message = next_json(socket).await;
        if message["type"] == "MutationResponse" {
            return message;
        }
    }
}

/// A replica does not check assumptions against its own snapshot, which can be behind the result
/// the client relied on: it hands the write to the primary, which checks them as it commits.
#[tokio::test]
async fn a_replica_leaves_assumptions_to_the_primary() {
    let path = std::env::temp_dir().join(format!(
        "refhir-assume-replica-{}.sqlite",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    let primary = Arc::new(SqlitePersistence::open(&path).unwrap());
    let _writer = Database::open(primary.clone()).unwrap();
    let replica_store = Arc::new(SqlitePersistence::open(&path).unwrap());
    let replica = Arc::new(Database::open_read_only(replica_store.clone()).unwrap());
    let catalog = Arc::new(RwLock::new(Catalog::empty()));
    let store: Arc<dyn refhir_fhir::ConformanceStore> = replica_store;
    // A fingerprint no result has: checked here, it would be refused.
    let stale = json!([{
        "udfPath": "Patient/search",
        "args": {},
        "fingerprint": "0".repeat(64)
    }]);
    let outcome = crate::http::execute_assuming(
        &replica,
        &catalog,
        &store,
        "Patient/create",
        json!({"resource": patient("p1")}),
        Some(stale),
        4,
    )
    .await;
    assert!(
        matches!(
            outcome,
            Err(refhir_fhir::RunError::Commit(
                refhir_database::CommitError::ReadOnly
            ))
        ),
        "{outcome:?}"
    );
    let _ = std::fs::remove_file(&path);
}

/// A header that is not ASCII could not be handed on by a replica, and would reach the primary
/// without its assumptions; it is refused wherever it lands. The same text written as JSON escapes
/// is taken.
#[tokio::test]
async fn an_assumptions_header_that_is_not_ascii_is_refused() {
    let app = seeded(crate::ServerConfig::default());
    // Nobody is named José, and the client relies on that.
    let nobody = json!([{
        "udfPath": "Patient/search",
        "args": {"name": "José"},
        "fingerprint": fingerprint(None)
    }])
    .to_string();
    assert!(!nobody.is_ascii());
    let (status, outcome) = call(
        &app,
        "PUT",
        "/Patient/p1",
        Some(&patient("p1")),
        &[(ASSUMPTIONS_HEADER, nobody.clone())],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{outcome}");
    assert!(diagnostics(&outcome).contains("ASCII"), "{outcome}");

    let escaped = nobody.replace('é', "\\u00e9");
    assert!(escaped.is_ascii());
    let (status, body) = call(
        &app,
        "PUT",
        "/Patient/p1",
        Some(&patient("p1")),
        &[(ASSUMPTIONS_HEADER, escaped)],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// Writes outside create, update, patch and delete check assumptions too, and a request that would
/// not check them is refused instead of run as if it carried none.
#[tokio::test]
async fn every_rest_request_with_assumptions_checks_them_or_is_refused() {
    let app = seeded(crate::ServerConfig::default());
    let (_, read) = call(&app, "GET", "/Observation?subject=Patient/p1", None, &[]).await;
    let assumptions = json!([assumption("Observation", readings_of("p1"), &read)]);
    call(
        &app,
        "PUT",
        "/Observation/o5",
        Some(&observation("o5", "p1", "8480-6")),
        &[],
    )
    .await;

    // `$meta-add` writes, so it checks them: the result changed, and no tag is added.
    let tag = json!({"resourceType": "Parameters", "parameter": [{"name": "meta", "valueMeta": {
        "tag": [{"system": "http://example.org/tags", "code": "reviewed"}]}}]});
    let (status, outcome) = call(
        &app,
        "POST",
        "/Patient/p1/$meta",
        Some(&tag),
        &[header(&assumptions)],
    )
    .await;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED, "{outcome}");
    let (_, person) = call(&app, "GET", "/Patient/p1", None, &[]).await;
    assert!(person["meta"].get("tag").is_none(), "{person}");

    // A search does not check them, so it is refused rather than answered as if it had none.
    let (status, outcome) = call(
        &app,
        "GET",
        "/Patient?active=true",
        None,
        &[header(&assumptions)],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{outcome}");
    assert!(
        diagnostics(&outcome).contains("does not take X-Refhir-Assumptions"),
        "{outcome}"
    );
}
