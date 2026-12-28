//! Sockets that watch the same query share one run, and each still gets its own versions.

use std::sync::{Arc, RwLock};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use refhir_database::Database;
use refhir_fhir::{Catalog, ConformanceStore};
use serde_json::{json, Value};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;

use crate::app;
use crate::sync::shared::shared_runs;
use crate::tests::sync_gaps::{add, serve, Socket};
use crate::tests::{connect, memory, next_json, send};

fn person(id: &str, family: &str, active: bool) -> Value {
    json!({"resourceType": "Patient", "id": id, "active": active, "name": [{"family": family}]})
}

fn ids(bundle: &Value) -> Vec<String> {
    bundle["entry"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["resource"]["id"].as_str().unwrap().to_string())
        .collect()
}

async fn full(
    db: &Arc<Database>,
    catalog: &Arc<RwLock<Catalog>>,
    store: &Arc<dyn ConformanceStore>,
    path: &str,
    args: &Value,
) -> Value {
    crate::http::execute(db, catalog, store, path, args.clone())
        .await
        .unwrap()
        .value
}

/// The transition after the version `at`, and the value it holds for `query_id`.
async fn transition(socket: &mut Socket, at: u64, query_id: u64) -> (u64, Value) {
    let message = next_json(socket).await;
    assert_eq!(message["type"], "Transition", "{message}");
    assert_eq!(message["startVersion"], at, "{message}");
    let end = message["endVersion"].as_u64().unwrap();
    assert!(end > at, "{message}");
    let update = message["modifications"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["queryId"] == query_id)
        .unwrap_or_else(|| panic!("no item for {query_id}: {message}"))
        .clone();
    assert_eq!(update["type"], "QueryUpdated", "{message}");
    (end, update["value"].clone())
}

/// Reads until the socket is quiet. Returns the version it is at and the last value of `query_id`.
async fn settle(socket: &mut Socket, mut at: u64, query_id: u64, mut last: Value) -> (u64, Value) {
    while let Ok(Some(Ok(Message::Text(text)))) =
        timeout(Duration::from_millis(800), socket.next()).await
    {
        let message: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(message["type"], "Transition", "{message}");
        assert_eq!(message["startVersion"], at, "{message}");
        at = message["endVersion"].as_u64().unwrap();
        if let Some(update) = message["modifications"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["queryId"] == query_id)
        {
            assert_eq!(update["type"], "QueryUpdated", "{message}");
            last = update["value"].clone();
        }
    }
    (at, last)
}

#[tokio::test]
async fn sockets_that_watch_one_query_share_one_run_and_keep_their_own_versions() {
    let (db, catalog, store) = memory();
    let app = app(db.clone(), catalog.clone(), store.clone());
    for (id, family) in [("a", "Moss"), ("b", "Hale")] {
        send(
            &app,
            "PUT",
            &format!("/Patient/{id}"),
            Some(person(id, family, true)),
            None,
        )
        .await;
    }
    let addr = serve(app.clone()).await;
    let path = "Patient/search";
    let args = json!({"active": "true", "_sort": "name"});
    let mut sockets = Vec::new();
    for index in 0..5u64 {
        let (mut socket, _) = connect(&format!("ws://{addr}/sync")).await;
        // Each socket is at another version before it adds the shared query.
        for other in 0..index {
            add(
                &mut socket,
                other,
                100 + other,
                "Patient/read",
                json!({"id": "a"}),
            )
            .await;
            next_json(&mut socket).await;
        }
        add(&mut socket, index, 7, path, args.clone()).await;
        let (at, value) = transition(&mut socket, index, 7).await;
        assert_eq!(at, index + 1);
        assert_eq!(value, full(&db, &catalog, &store, path, &args).await);
        sockets.push((socket, at));
    }
    assert!(shared_runs(&db).contains(&5), "{:?}", shared_runs(&db));

    for (round, resource) in [
        person("c", "Abara", true),
        person("a", "Zane", true),
        person("b", "Hale", false),
    ]
    .into_iter()
    .enumerate()
    {
        let reply = send(
            &app,
            "PUT",
            &format!("/Patient/{}", resource["id"].as_str().unwrap()),
            Some(resource),
            None,
        )
        .await;
        assert!(reply.status.is_success(), "{}", reply.body);
        let expected = full(&db, &catalog, &store, path, &args).await;
        for (socket, at) in &mut sockets {
            let (end, value) = settle(socket, *at, 7, Value::Null).await;
            assert_eq!(value, expected, "round {round}");
            *at = end;
        }
    }
    assert_eq!(
        ids(&full(&db, &catalog, &store, path, &args).await),
        ["c", "a"]
    );

    // The run ends with its last watcher.
    for (socket, at) in &mut sockets {
        socket
            .send(Message::Text(
                (json!({"type": "ModifyQuerySet", "baseVersion": *at, "newVersion": *at + 1,
                       "modifications": [{"type": "Remove", "queryId": 7}]})
                .to_string())
                .into(),
            ))
            .await
            .unwrap();
        let reply = next_json(socket).await;
        assert_eq!(reply["modifications"][0]["type"], "QueryRemoved", "{reply}");
    }
    // What is left is the read that sockets 1 to 4 hold 1, 2, 3, and 4 times.
    assert_eq!(shared_runs(&db), [10]);
}

#[tokio::test]
async fn a_burst_of_writes_ends_at_the_same_result_on_every_socket() {
    let (db, catalog, store) = memory();
    let app = app(db.clone(), catalog.clone(), store.clone());
    for index in 0..10 {
        let id = format!("p{index}");
        send(
            &app,
            "PUT",
            &format!("/Patient/{id}"),
            Some(person(&id, &format!("F{index}"), true)),
            None,
        )
        .await;
    }
    let addr = serve(app.clone()).await;
    let path = "Patient/search";
    let args = json!({"active": "true", "_sort": "-name", "_count": "1000"});
    let mut sockets = Vec::new();
    for _ in 0..4 {
        let (mut socket, _) = connect(&format!("ws://{addr}/sync")).await;
        add(&mut socket, 0, 1, path, args.clone()).await;
        let (at, value) = transition(&mut socket, 0, 1).await;
        sockets.push((socket, at, value));
    }
    let mut writers = Vec::new();
    for round in 0..4 {
        for index in 0..10 {
            let app = app.clone();
            writers.push(tokio::spawn(async move {
                let id = format!("p{index}");
                let reply = if (index + round) % 5 == 0 {
                    send(&app, "DELETE", &format!("/Patient/{id}"), None, None).await
                } else {
                    let family = format!("F{}", (index * 7 + round * 3) % 20);
                    send(
                        &app,
                        "PUT",
                        &format!("/Patient/{id}"),
                        Some(person(&id, &family, (index + round) % 3 != 0)),
                        None,
                    )
                    .await
                };
                assert!(reply.status.is_success(), "{}", reply.body);
            }));
        }
    }
    // A socket that joins during the burst.
    let (mut late, _) = connect(&format!("ws://{addr}/sync")).await;
    add(&mut late, 0, 1, path, args.clone()).await;
    let (late_at, late_value) = transition(&mut late, 0, 1).await;
    for writer in writers {
        writer.await.unwrap();
    }
    let expected = full(&db, &catalog, &store, path, &args).await;
    for (socket, at, value) in &mut sockets {
        let (_, last) = settle(socket, *at, 1, value.clone()).await;
        assert_eq!(last, expected);
    }
    let (_, last) = settle(&mut late, late_at, 1, late_value).await;
    assert_eq!(last, expected);
}

#[tokio::test]
async fn a_socket_that_joins_after_a_write_gets_the_write_in_its_first_answer() {
    let (db, catalog, store) = memory();
    let app = app(db.clone(), catalog.clone(), store.clone());
    send(
        &app,
        "PUT",
        "/Patient/a",
        Some(person("a", "Moss", true)),
        None,
    )
    .await;
    let addr = serve(app.clone()).await;
    let path = "Patient/search";
    let args = json!({"active": "true", "_sort": "name"});
    let (mut first, _) = connect(&format!("ws://{addr}/sync")).await;
    add(&mut first, 0, 1, path, args.clone()).await;
    transition(&mut first, 0, 1).await;
    for round in 0..10 {
        let id = format!("n{round}");
        send(
            &app,
            "PUT",
            &format!("/Patient/{id}"),
            Some(person(&id, "Nolan", true)),
            None,
        )
        .await;
        let expected = full(&db, &catalog, &store, path, &args).await;
        let (mut joining, _) = connect(&format!("ws://{addr}/sync")).await;
        add(&mut joining, 0, 1, path, args.clone()).await;
        let (_, value) = transition(&mut joining, 0, 1).await;
        assert_eq!(value, expected, "round {round}");
    }
}

fn smart_app() -> (axum::Router, Arc<Database>) {
    let (db, catalog, store) = memory();
    {
        let loaded = catalog.read().unwrap();
        for (id, subject) in [("o1", "p1"), ("o2", "p2")] {
            refhir_fhir::import_resource(&db, &loaded, &person(subject, "Moss", true)).unwrap();
            refhir_fhir::import_resource(
                &db,
                &loaded,
                &json!({"resourceType": "Observation", "id": id, "status": "final",
                        "code": {"text": "x"}, "subject": {"reference": format!("Patient/{subject}")}}),
            )
            .unwrap();
        }
    }
    let smart = Arc::new(crate::auth::SmartStore::with_defaults());
    smart.install_token("admin", &["user/*.read", "user/*.write"], None);
    smart.install_token("admin-too", &["user/*.read", "user/*.write"], None);
    smart.install_token("observations", &["user/Observation.read"], None);
    smart.install_token("p1-reader", &["patient/*.read"], Some("p1"));
    smart.install_token("p2-reader", &["patient/*.read"], Some("p2"));
    let app = crate::app_with(
        db.clone(),
        catalog,
        store,
        crate::ServerConfig {
            auth: true,
            smart: Some(smart),
            ..Default::default()
        },
    );
    (app, db)
}

#[tokio::test]
async fn callers_with_different_access_never_share_a_result() {
    let (app, db) = smart_app();
    let addr = serve(app.clone()).await;
    let path = "Observation/search";
    let args = json!({"_sort": "_id"});
    let mut seen = Vec::new();
    for token in [
        "admin",
        "admin-too",
        "observations",
        "p1-reader",
        "p2-reader",
    ] {
        let (mut socket, _) = connect(&format!("ws://{addr}/sync?access_token={token}")).await;
        add(&mut socket, 0, 1, path, args.clone()).await;
        let (at, value) = transition(&mut socket, 0, 1).await;
        seen.push((token, socket, at, value));
    }
    // The two tokens with the same scopes share. Each other caller has a run of its own.
    assert_eq!(shared_runs(&db), [1, 1, 1, 2]);
    let views: Vec<(&str, Vec<String>)> = seen
        .iter()
        .map(|(token, _, _, value)| (*token, ids(value)))
        .collect();
    assert_eq!(
        views,
        [
            ("admin", vec!["o1".to_string(), "o2".to_string()]),
            ("admin-too", vec!["o1".to_string(), "o2".to_string()]),
            ("observations", vec!["o1".to_string(), "o2".to_string()]),
            ("p1-reader", vec!["o1".to_string()]),
            ("p2-reader", vec!["o2".to_string()]),
        ]
    );

    // A write for p2 reaches p2 and the admins, and never p1.
    let (mut writer, _) = connect(&format!("ws://{addr}/sync?access_token=admin")).await;
    writer
        .send(Message::Text(
            json!({"type": "Mutation", "requestId": 1, "udfPath": "Observation/create",
                   "args": {"resource": {"resourceType": "Observation", "status": "final",
                   "code": {"text": "y"}, "subject": {"reference": "Patient/p2"}}}})
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    let reply = next_json(&mut writer).await;
    assert_eq!(reply["success"], true, "{reply}");
    for (token, socket, at, value) in &mut seen {
        let (_, last) = settle(socket, *at, 1, value.clone()).await;
        let count = ids(&last).len();
        match *token {
            "p1-reader" => assert_eq!(ids(&last), ["o1"]),
            "p2-reader" => assert_eq!(count, 2, "{token}: {last}"),
            _ => assert_eq!(count, 3, "{token}: {last}"),
        }
        assert!(
            *token != "p1-reader" || !last.to_string().contains("Patient/p2"),
            "{last}"
        );
    }
}

#[tokio::test]
async fn a_de_identified_query_is_never_shared() {
    let (db, catalog, store) = memory();
    let app = app(db.clone(), catalog.clone(), store.clone());
    send(
        &app,
        "PUT",
        "/Patient/a",
        Some(person("a", "Moss", true)),
        None,
    )
    .await;
    let addr = serve(app.clone()).await;
    let args = json!({"active": "true", "_deidentify": "true"});
    let mut open = Vec::new();
    for _ in 0..2 {
        let (mut socket, _) = connect(&format!("ws://{addr}/sync")).await;
        add(&mut socket, 0, 1, "Patient/search", args.clone()).await;
        transition(&mut socket, 0, 1).await;
        open.push(socket);
    }
    assert!(shared_runs(&db).is_empty(), "{:?}", shared_runs(&db));
}

#[tokio::test]
async fn a_tenant_that_stops_ends_the_runs_of_its_sockets() {
    let (db, catalog, store) = memory();
    let tenant = crate::tenant_app(db.clone(), catalog, store, Default::default());
    send(
        &tenant.router,
        "PUT",
        "/Patient/a",
        Some(person("a", "Moss", true)),
        None,
    )
    .await;
    let addr = serve(tenant.router.clone()).await;
    let (mut socket, _) = connect(&format!("ws://{addr}/sync")).await;
    add(
        &mut socket,
        0,
        7,
        "Patient/search",
        json!({"active": "true"}),
    )
    .await;
    next_json(&mut socket).await;
    assert_eq!(shared_runs(&db), [1]);
    tenant.shut_down().await;
    let ended = timeout(Duration::from_secs(10), async {
        while !shared_runs(&db).is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(ended.is_ok(), "{:?}", shared_runs(&db));
}
