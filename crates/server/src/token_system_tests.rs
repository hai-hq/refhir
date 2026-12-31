//! A token search that names a system and no code (`identifier=[system]|`), and one that names a
//! code and no system (`identifier=|[code]`), asked in each way a client can ask them: REST, a
//! batch, GraphQL, and a live query over `/sync`.

use std::sync::{Arc, RwLock};

use axum::http::StatusCode;
use refhir_database::Database;
use refhir_fhir::{import_resource, install_package_dir, r4_dir, Catalog};
use refhir_sqlite::SqlitePersistence;
use serde_json::{json, Value};

use crate::app;
use crate::tests::sync_gaps::{add, serve};
use crate::tests::{connect, next_json, send};

const STAFF: &str = "https://example.org/fhir/NamingSystem/staff";

fn task(id: &str, system: &str, value: &str) -> Value {
    json!({"resourceType": "Task", "id": id, "status": "requested", "intent": "order",
        "identifier": [{"system": "urn:desk", "value": id}],
        "owner": {"identifier": {"system": system, "value": value}}})
}

/// A Task whose own identifier, and its owner's, have no system.
fn plain_task(id: &str, value: &str, owner: &str) -> Value {
    json!({"resourceType": "Task", "id": id, "status": "requested", "intent": "order",
        "identifier": [{"value": value}],
        "owner": {"identifier": {"value": owner}}})
}

/// A server with two Tasks that staff took, one that an agent did, and one that names no system: it
/// has the value of `t1`, and its owner the value of the owner of `t1`.
fn desk() -> axum::Router {
    let store = Arc::new(SqlitePersistence::open_in_memory().unwrap());
    let db = Arc::new(Database::open(store.clone()).unwrap());
    let catalog = Arc::new(RwLock::new(Catalog::empty()));
    install_package_dir(store.as_ref(), &db, &catalog, r4_dir()).unwrap();
    catalog.write().unwrap().set_update_create(true);
    for resource in [
        task("t1", STAFF, "ada"),
        task("t2", STAFF, "bola"),
        task("t3", "urn:agent", "ada"),
        plain_task("plain", "t1", "ada"),
    ] {
        import_resource(&db, &catalog.read().unwrap(), &resource).unwrap();
    }
    app(db, catalog, store)
}

/// The ids in a searchset, in order.
fn ids(bundle: &Value) -> Vec<&str> {
    let mut ids: Vec<&str> = bundle["entry"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|entry| entry["resource"]["id"].as_str().unwrap())
        .collect();
    ids.sort_unstable();
    ids
}

#[tokio::test]
async fn a_system_alone_is_answered_over_rest_in_a_batch_and_in_graphql() {
    let app = desk();
    let staff = format!("Task?owner:identifier={STAFF}%7C");
    let taken = send(&app, "GET", &format!("/{staff}"), None, None).await;
    assert_eq!(taken.status, StatusCode::OK, "{}", taken.body);
    assert_eq!(ids(&taken.body), ["t1", "t2"]);
    let all = send(&app, "GET", "/Task?identifier=urn:desk%7C", None, None).await;
    assert_eq!(ids(&all.body), ["t1", "t2", "t3"]);
    for (query, expected) in [
        ("identifier=%7Ct1", vec!["plain"]),
        ("identifier=t1", vec!["plain", "t1"]),
        ("owner:identifier=%7Cada", vec!["plain"]),
        ("owner:identifier=ada", vec!["plain", "t1", "t3"]),
    ] {
        let found = send(&app, "GET", &format!("/Task?{query}"), None, None).await;
        assert_eq!(ids(&found.body), expected, "{query}: {}", found.body);
    }

    let batch = json!({"resourceType": "Bundle", "type": "batch", "entry": [
        {"request": {"method": "GET", "url": staff}},
        {"request": {"method": "GET", "url": "Task?identifier=urn:other%7C,urn:desk%7Ct3"}},
        {"request": {"method": "GET", "url": "Task?owner:identifier=%7Cada"}},
        {"request": {"method": "GET", "url": "Task?identifier:not=%7Ct1"}}
    ]});
    let answer = send(&app, "POST", "/", Some(batch), None).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
    let entries = &answer.body["entry"];
    assert_eq!(ids(&entries[0]["resource"]), ["t1", "t2"]);
    assert_eq!(ids(&entries[1]["resource"]), ["t3"]);
    assert_eq!(ids(&entries[2]["resource"]), ["plain"]);
    assert_eq!(ids(&entries[3]["resource"]), ["t1", "t2", "t3"]);

    let query = json!({"query": "{ TaskList(identifier: \"urn:desk|\") { id } }"});
    let listed = send(&app, "POST", "/graphql", Some(query), None).await;
    assert_eq!(listed.status, StatusCode::OK, "{}", listed.body);
    let mut found = listed.body["data"]["TaskList"].as_array().unwrap().clone();
    found.sort_by_key(|item| item["id"].to_string());
    assert_eq!(
        found,
        [
            json!({"id": "t1"}),
            json!({"id": "t2"}),
            json!({"id": "t3"})
        ]
    );
    let query = json!({"query": "{ TaskList(identifier: \"|t1\") { id } }"});
    let listed = send(&app, "POST", "/graphql", Some(query), None).await;
    assert_eq!(listed.body["data"]["TaskList"], json!([{"id": "plain"}]));
}

#[tokio::test]
async fn a_live_query_of_a_system_follows_what_starts_and_stops_matching() {
    let app = desk();
    let addr = serve(app.clone()).await;
    let (mut socket, _) = connect(&format!("ws://{addr}/sync")).await;
    let args = json!({"owner:identifier": format!("{STAFF}|")});
    add(&mut socket, 0, 1, "Task/search", args).await;
    let first = next_json(&mut socket).await;
    assert_eq!(ids(&first["modifications"][0]["value"]), ["t1", "t2"]);

    // An agent's task that a member of staff takes, one that goes to an agent, a new one, and one
    // that is deleted.
    for (what, method, id, body, expected) in [
        (
            "taken",
            "PUT",
            "t3",
            Some(task("t3", STAFF, "chidi")),
            vec!["t1", "t2", "t3"],
        ),
        (
            "handed over",
            "PUT",
            "t1",
            Some(task("t1", "urn:agent", "x")),
            vec!["t2", "t3"],
        ),
        (
            "new",
            "PUT",
            "t4",
            Some(task("t4", STAFF, "dayo")),
            vec!["t2", "t3", "t4"],
        ),
        ("deleted", "DELETE", "t2", None, vec!["t3", "t4"]),
    ] {
        let written = send(&app, method, &format!("/Task/{id}"), body, None).await;
        assert!(written.status.is_success(), "{what}: {}", written.body);
        let pushed = next_json(&mut socket).await;
        let update = &pushed["modifications"][0];
        assert_eq!(update["type"], "QueryUpdated", "{what}: {pushed}");
        assert_eq!(ids(&update["value"]), expected, "{what}");
    }
}

#[tokio::test]
async fn a_live_query_of_a_code_with_no_system_follows_a_system_that_comes_and_goes() {
    let app = desk();
    let addr = serve(app.clone()).await;
    for (name, plain, in_system) in [
        (
            "identifier",
            plain_task("t1", "t1", "x"),
            task("plain", STAFF, "x"),
        ),
        (
            "owner:identifier",
            plain_task("t1", "x", "t1"),
            task("plain", STAFF, "t1"),
        ),
    ] {
        // The value stays the same all along, and so do the index rows that the query reads.
        let mut start = plain.clone();
        start["id"] = json!("plain");
        let put = |id: &'static str, body: Value| {
            let app = app.clone();
            async move {
                let written = send(&app, "PUT", &format!("/Task/{id}"), Some(body), None).await;
                assert!(written.status.is_success(), "{id}: {}", written.body);
            }
        };
        put("plain", start).await;
        put("t1", task("t1", STAFF, "t1")).await;
        let (mut socket, _) = connect(&format!("ws://{addr}/sync")).await;
        add(&mut socket, 0, 1, "Task/search", json!({name: "|t1"})).await;
        let first = next_json(&mut socket).await;
        assert_eq!(
            ids(&first["modifications"][0]["value"]),
            ["plain"],
            "{name}"
        );

        let mut in_system = in_system;
        in_system["identifier"][0]["value"] = json!("t1");
        for (id, body, expected) in [
            ("t1", plain, vec!["plain", "t1"]),
            ("plain", in_system, vec!["t1"]),
        ] {
            put(id, body).await;
            let pushed = next_json(&mut socket).await;
            let update = &pushed["modifications"][0];
            assert_eq!(update["type"], "QueryUpdated", "{name} {id}: {pushed}");
            assert_eq!(ids(&update["value"]), expected, "{name} {id}");
        }
    }
}
