//! The de-identified view over REST and `/sync`: what it hides, what it keeps, the pseudonyms it
//! gives, the searches it refuses, and a token that is held to it.

use std::sync::{Arc, RwLock};

use axum::http::StatusCode;
use futures_util::SinkExt;
use refhir_database::Database;
use refhir_fhir::{install_package_dir, r4_dir, Catalog, ConformanceStore};
use refhir_sqlite::SqlitePersistence;
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;

use crate::tests::{connect, next_json, send, send_text};

/// A server over the whole R4 package (the de-identified view is driven by data types the
/// minimal one does not define), where a PUT may create.
pub(crate) fn r4() -> (
    Arc<Database>,
    Arc<RwLock<Catalog>>,
    Arc<dyn ConformanceStore>,
) {
    let store = Arc::new(SqlitePersistence::open_in_memory().unwrap());
    let db = Arc::new(Database::open(store.clone()).unwrap());
    let catalog = Arc::new(RwLock::new(Catalog::empty()));
    install_package_dir(store.as_ref(), &db, &catalog, r4_dir()).unwrap();
    catalog.write().unwrap().set_update_create(true);
    (db, catalog, store)
}

/// Every value here identifies the patient, and none may be in a de-identified answer.
pub(crate) const IDENTIFYING: [&str; 12] = [
    "Josephine",
    "Quixote",
    "555-0142",
    "jq@example.org",
    "12 Windmill Lane",
    "La Mancha",
    "02139",
    "MRN-77001",
    "Dulcinea",
    "1951-06-15",
    "Secret middle name",
    "seen by her son",
];

pub(crate) fn full_patient() -> Value {
    json!({
        "resourceType": "Patient",
        "id": "p1",
        "text": {
            "status": "generated",
            "div": "<div xmlns=\"http://www.w3.org/1999/xhtml\">Josephine Quixote</div>"
        },
        "extension": [{
            "url": "http://example.org/StructureDefinition/middle-name",
            "valueString": "Secret middle name"
        }],
        "identifier": [{
            "system": "http://hospital.example/mrn",
            "value": "MRN-77001"
        }],
        "active": true,
        "name": [{"family": "Quixote", "given": ["Josephine"]}],
        "telecom": [
            {"system": "phone", "value": "555-0142"},
            {"system": "email", "value": "jq@example.org"}
        ],
        "gender": "female",
        "birthDate": "1951-06-15",
        "address": [{
            "line": ["12 Windmill Lane"],
            "city": "La Mancha",
            "state": "MA",
            "postalCode": "02139",
            "country": "US"
        }],
        "contact": [{
            "name": {"family": "Dulcinea"},
            "telecom": [{"system": "phone", "value": "555-0142"}]
        }]
    })
}

pub(crate) fn observation() -> Value {
    json!({
        "resourceType": "Observation",
        "id": "o1",
        "status": "final",
        "code": {
            "coding": [{
                "system": "http://loinc.org",
                "code": "8480-6",
                "display": "Systolic blood pressure"
            }],
            "text": "BP taken while seen by her son"
        },
        "subject": {
            "reference": "Patient/p1",
            "display": "Josephine Quixote",
            "identifier": {"system": "http://hospital.example/mrn", "value": "MRN-77001"}
        },
        "effectiveDateTime": "2024-03-01T10:00:00Z",
        "valueQuantity": {
            "value": 142,
            "unit": "mmHg",
            "system": "http://unitsofmeasure.org",
            "code": "mm[Hg]"
        },
        "note": [{"text": "seen by her son"}]
    })
}

/// A server with the patient and her observation stored.
pub(crate) async fn seeded(config: crate::ServerConfig) -> (axum::Router, Arc<Database>) {
    let (db, catalog, store) = r4();
    {
        let loaded = catalog.read().unwrap();
        refhir_fhir::import_resource(&db, &loaded, &full_patient()).unwrap();
        refhir_fhir::import_resource(&db, &loaded, &observation()).unwrap();
    }
    let app = crate::app_with(db.clone(), catalog, store, config);
    (app, db)
}

pub(crate) fn assert_nothing_identifying(answer: &Value) {
    let text = answer.to_string();
    for value in IDENTIFYING {
        assert!(!text.contains(value), "{value} is in {text}");
    }
}

fn labels(resource: &Value, list: &str) -> Vec<String> {
    resource["meta"][list]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|coding| coding["code"].as_str().map(str::to_string))
        .collect()
}

#[tokio::test]
async fn a_deidentified_read_hides_who_and_keeps_what_happened() {
    let (app, _) = seeded(crate::ServerConfig::default()).await;

    let full = send(&app, "GET", "/Patient/p1", None, None).await;
    assert_eq!(full.body["name"][0]["family"], "Quixote");

    let patient = send(&app, "GET", "/Patient/p1?_deidentify=true", None, None).await;
    assert_eq!(patient.status, StatusCode::OK, "{}", patient.body);
    let body = &patient.body;
    assert_nothing_identifying(body);
    // What is about her care, and what she is, stays.
    assert_eq!(body["id"], "p1");
    assert_eq!(body["gender"], "female");
    assert_eq!(body["active"], true);
    // A birth date is given as its year.
    assert_eq!(body["birthDate"], "1951");
    assert_eq!(body["address"][0]["state"], "MA");
    assert_eq!(body["address"][0]["country"], "US");
    assert!(body.get("name").is_none() && body.get("telecom").is_none());
    assert!(body.get("contact").is_none() && body.get("text").is_none());
    assert!(body.get("extension").is_none());
    let pseudonym = body["identifier"][0]["value"].as_str().unwrap();
    assert!(pseudonym.starts_with("pseudonym-"), "{pseudonym}");
    assert_eq!(
        body["identifier"][0]["system"],
        "http://hospital.example/mrn"
    );
    // It says what was done to it.
    assert!(labels(body, "security").contains(&"REDACTED".to_string()));
    assert!(labels(body, "security").contains(&"PSEUDED".to_string()));
    assert_eq!(labels(body, "tag"), ["SUBSETTED"]);

    let observation = send(&app, "GET", "/Observation/o1?_deidentify=true", None, None).await;
    let body = &observation.body;
    assert_nothing_identifying(body);
    assert_eq!(body["code"]["coding"][0]["code"], "8480-6");
    assert_eq!(
        body["code"]["coding"][0]["display"],
        "Systolic blood pressure"
    );
    assert_eq!(body["valueQuantity"]["value"], 142);
    assert_eq!(body["valueQuantity"]["unit"], "mmHg");
    assert_eq!(body["effectiveDateTime"], "2024-03-01T10:00:00Z");
    assert_eq!(body["subject"]["reference"], "Patient/p1");
    assert!(body.get("note").is_none());
}

#[tokio::test]
async fn a_value_has_one_pseudonym_in_a_request_and_another_in_the_next() {
    let (app, _) = seeded(crate::ServerConfig::default()).await;
    let uri = "/Observation?subject=Patient/p1&_include=Observation:subject&_deidentify=true";
    let first = send(&app, "GET", uri, None, None).await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.body);
    assert_nothing_identifying(&first.body);
    let entries = first.body["entry"].as_array().unwrap();
    assert_eq!(entries.len(), 2, "{}", first.body);
    let resource = |type_name: &str| {
        entries
            .iter()
            .map(|entry| &entry["resource"])
            .find(|resource| resource["resourceType"] == type_name)
            .unwrap()
            .clone()
    };
    let in_patient = resource("Patient")["identifier"][0]["value"].clone();
    let in_observation = resource("Observation")["subject"]["identifier"]["value"].clone();
    assert!(in_patient.as_str().unwrap().starts_with("pseudonym-"));
    assert_eq!(in_patient, in_observation);
    // The next page is asked for in the same view.
    let self_link = first.body["link"][0]["url"].as_str().unwrap_or("");
    assert!(self_link.contains("_deidentify"), "{self_link}");

    let second = send(&app, "GET", uri, None, None).await;
    let again = second.body["entry"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["resource"]["resourceType"] == "Patient")
        .unwrap()["resource"]["identifier"][0]["value"]
        .clone();
    assert_ne!(in_patient, again);
}

#[tokio::test]
async fn a_search_by_what_the_view_hides_is_refused() {
    let (app, _) = seeded(crate::ServerConfig::default()).await;
    for uri in [
        "/Patient?name=Quixote&_deidentify=true",
        "/Patient?family=Quixote&_deidentify=true",
        "/Patient?birthdate=1951&_deidentify=true",
        "/Patient?identifier=MRN-77001&_deidentify=true",
        "/Patient?address-city=La%20Mancha&_deidentify=true",
        "/Patient?phone=555-0142&_deidentify=true",
        "/Patient?_sort=family&_deidentify=true",
        "/Observation?subject.name=Quixote&_deidentify=true",
        "/Observation?subject:Patient.family=Quixote&_deidentify=true",
        "/Observation?code:text=son&_deidentify=true",
        "/Patient?_has:Observation:subject:code:text=son&_deidentify=true",
        "/Patient?_content=Quixote&_deidentify=true",
        "/Patient?_filter=not(name%20co%20Quixote)&_deidentify=true",
    ] {
        let refused = send(&app, "GET", uri, None, None).await;
        assert_eq!(
            refused.status,
            StatusCode::FORBIDDEN,
            "{uri}: {}",
            refused.body
        );
        assert_nothing_identifying(&refused.body);
    }
    for uri in [
        "/Patient?gender=female&_deidentify=true",
        "/Observation?code=http://loinc.org|8480-6&_deidentify=true",
        "/Observation?subject=Patient/p1&date=2024&_deidentify=true",
        "/Observation?value-quantity=gt100&_deidentify=true",
    ] {
        let answered = send(&app, "GET", uri, None, None).await;
        assert_eq!(answered.status, StatusCode::OK, "{uri}: {}", answered.body);
        assert_eq!(answered.body["total"], 1, "{uri}: {}", answered.body);
        assert_nothing_identifying(&answered.body);
    }
}

#[tokio::test]
async fn everything_and_history_are_deidentified_and_a_match_is_refused() {
    let (app, _) = seeded(crate::ServerConfig::default()).await;
    let everything = send(
        &app,
        "GET",
        "/Patient/p1/$everything?_deidentify=true",
        None,
        None,
    )
    .await;
    assert_eq!(everything.status, StatusCode::OK, "{}", everything.body);
    assert!(everything.body["entry"].as_array().unwrap().len() >= 2);
    assert_nothing_identifying(&everything.body);

    let history = send(
        &app,
        "GET",
        "/Patient/p1/_history?_deidentify=true",
        None,
        None,
    )
    .await;
    assert_eq!(history.status, StatusCode::OK, "{}", history.body);
    assert_nothing_identifying(&history.body);

    let matched = send(
        &app,
        "POST",
        "/Patient/$match?_deidentify=true",
        Some(json!({"resourceType": "Parameters", "parameter": [
            {"name": "resource", "resource": {"resourceType": "Patient", "name": [{"family": "Quixote"}]}}
        ]})),
        None,
    )
    .await;
    assert_eq!(matched.status, StatusCode::FORBIDDEN, "{}", matched.body);
}

#[tokio::test]
async fn a_change_from_the_view_cannot_overwrite_what_it_hides() {
    let (app, _) = seeded(crate::ServerConfig::default()).await;
    let seen = send(&app, "GET", "/Patient/p1?_deidentify=true", None, None).await;
    let mut changed = seen.body.clone();
    changed["active"] = json!(false);
    let refused = send(
        &app,
        "PUT",
        "/Patient/p1?_deidentify=true",
        Some(changed),
        None,
    )
    .await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.body);
    let stored = send(&app, "GET", "/Patient/p1", None, None).await;
    assert_eq!(stored.body["name"][0]["family"], "Quixote");
}

#[tokio::test]
async fn a_policy_from_configuration_changes_what_is_hidden() {
    let change: refhir_fhir::PolicyOverride = serde_json::from_value(json!({
        "types": {"Patient": {"elements": {"gender": "remove", "identifier": "remove"}}},
        "dataTypes": {"Address": "remove"}
    }))
    .unwrap();
    let policy = refhir_fhir::DeidentifyPolicy::builtin()
        .with_override(change)
        .unwrap();
    let (app, _) = seeded(crate::ServerConfig {
        deidentify: Some(Arc::new(policy)),
        ..Default::default()
    })
    .await;
    let patient = send(&app, "GET", "/Patient/p1?_deidentify=true", None, None).await;
    assert!(patient.body.get("gender").is_none(), "{}", patient.body);
    assert!(patient.body.get("identifier").is_none(), "{}", patient.body);
    assert!(patient.body.get("address").is_none(), "{}", patient.body);
    assert_eq!(patient.body["active"], true);
}

async fn get(app: &axum::Router, uri: &str, token: &str) -> (StatusCode, Value) {
    let (status, text) = send_text(
        app,
        "GET",
        uri,
        "",
        &[("authorization", &format!("Bearer {token}"))],
    )
    .await;
    (status, serde_json::from_str(&text).unwrap_or(Value::Null))
}

#[tokio::test]
async fn a_token_held_to_the_view_is_refused_the_full_record() {
    let (db, catalog, store) = r4();
    {
        let loaded = catalog.read().unwrap();
        refhir_fhir::import_resource(&db, &loaded, &full_patient()).unwrap();
        refhir_fhir::import_resource(&db, &loaded, &observation()).unwrap();
    }
    let smart = Arc::new(crate::auth::SmartStore::with_defaults());
    smart.install_token("full", &["system/*.cruds"], None);
    smart.install_token("deid", &["system/*.cruds", "deidentified"], None);
    let app = crate::app_with(
        db.clone(),
        catalog.clone(),
        store.clone(),
        crate::ServerConfig {
            auth: true,
            smart: Some(smart),
            ..Default::default()
        },
    );

    let (status, full) = get(&app, "/Patient/p1", "full").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(full["name"][0]["family"], "Quixote");

    // Asked for or not, and asked not to, the answer is de-identified.
    for uri in [
        "/Patient/p1",
        "/Patient/p1?_deidentify=false",
        "/Patient?_id=p1",
        "/Observation?_include=Observation:subject",
        "/Patient/p1/$everything",
    ] {
        let (status, body) = get(&app, uri, "deid").await;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
        assert_nothing_identifying(&body);
    }
    // A batch is answered entry by entry, each in the view.
    let (status, text) = send_text(
        &app,
        "POST",
        "/",
        &json!({"resourceType": "Bundle", "type": "batch", "entry": [
            {"request": {"method": "GET", "url": "Patient/p1"}}
        ]})
        .to_string(),
        &[
            ("authorization", "Bearer deid"),
            ("content-type", "application/fhir+json"),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_nothing_identifying(&serde_json::from_str(&text).unwrap());
    // GraphQL reads through the engine, so its fields are de-identified too.
    let (status, text) = send_text(
        &app,
        "POST",
        "/graphql",
        &json!({"query": "{ Patient(id: \"p1\") { id name { family } gender } }"}).to_string(),
        &[
            ("authorization", "Bearer deid"),
            ("content-type", "application/json"),
        ],
    )
    .await;
    assert!(!text.contains("Quixote"), "{status}: {text}");

    // What the engine does not answer is refused.
    for (method, uri) in [
        ("POST", "/$export"),
        ("POST", "/Patient/$export"),
        ("GET", "/_audit"),
    ] {
        let (status, text) =
            send_text(&app, method, uri, "", &[("authorization", "Bearer deid")]).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}: {text}");
    }

    // And over /sync, a live query is de-identified whatever its arguments say.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let (mut socket, _) = connect(&format!("ws://{addr}/sync?access_token=deid")).await;
    socket
        .send(Message::Text(
            json!({
                "type": "ModifyQuerySet",
                "baseVersion": 0,
                "newVersion": 1,
                "modifications": [{
                    "type": "Add",
                    "queryId": 1,
                    "udfPath": "Patient/read",
                    "args": {"id": "p1", "_deidentify": "false"}
                }]
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    let first = next_json(&mut socket).await;
    assert_eq!(first["modifications"][0]["type"], "QueryUpdated", "{first}");
    assert_nothing_identifying(&first["modifications"][0]["value"]);
}

#[tokio::test]
async fn a_watched_query_is_deidentified_on_every_push_with_the_same_pseudonyms() {
    let (db, catalog, store) = r4();
    {
        let loaded = catalog.read().unwrap();
        refhir_fhir::import_resource(&db, &loaded, &full_patient()).unwrap();
    }
    let app = crate::app(db, catalog, store);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let url = format!("ws://{addr}/sync");
    let (mut watcher, _) = connect(&url).await;
    watcher
        .send(Message::Text(
            json!({
                "type": "ModifyQuerySet",
                "baseVersion": 0,
                "newVersion": 1,
                "modifications": [{
                    "type": "Add",
                    "queryId": 1,
                    "udfPath": "Patient/search",
                    "args": {"_id": "p1", "_deidentify": "true"}
                }]
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    let first = next_json(&mut watcher).await;
    let value = &first["modifications"][0]["value"];
    assert_nothing_identifying(value);
    let pseudonym = value["entry"][0]["resource"]["identifier"][0]["value"].clone();
    assert!(
        pseudonym.as_str().unwrap().starts_with("pseudonym-"),
        "{value}"
    );

    // Another connection changes her record; the push is de-identified with the same pseudonym.
    let (mut writer, _) = connect(&url).await;
    let mut changed = full_patient();
    changed["active"] = json!(false);
    writer
        .send(Message::Text(
            json!({
                "type": "Mutation",
                "requestId": 1,
                "udfPath": "Patient/update",
                "args": {"id": "p1", "resource": changed}
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    let written = next_json(&mut writer).await;
    assert_eq!(written["success"], true, "{written}");
    let push = next_json(&mut watcher).await;
    assert_eq!(push["type"], "Transition", "{push}");
    let value = &push["modifications"][0]["value"];
    assert_nothing_identifying(value);
    assert_eq!(value["entry"][0]["resource"]["active"], false);
    assert_eq!(
        value["entry"][0]["resource"]["identifier"][0]["value"],
        pseudonym
    );
}
