//! A client that dials again resumes its connection, and is sent only what changed.

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use refhir_database::Database;
use refhir_fhir::{Catalog, ConformanceStore};
use serde_json::{json, Value};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;

use crate::app;
use crate::tests::sync_gaps::{serve, Socket};
use crate::tests::{connect, memory, next_json, send};

fn person(id: &str, family: &str, active: bool) -> Value {
    json!({"resourceType": "Patient", "id": id, "active": active, "name": [{"family": family}]})
}

struct World {
    db: Arc<Database>,
    catalog: Arc<RwLock<Catalog>>,
    store: Arc<dyn ConformanceStore>,
    app: axum::Router,
    url: String,
}

/// What a client holds: its version, its session, and the last value of each query.
struct Client {
    socket: Socket,
    version: u64,
    session: Option<String>,
    values: BTreeMap<u64, Value>,
}

const QUERIES: [(u64, &str); 3] = [(1, "Moss"), (2, "Hale"), (3, "Reyes")];

fn query_args(family: &str) -> Value {
    json!({"name": family, "_sort": "_id"})
}

impl World {
    async fn open() -> Self {
        let (db, catalog, store) = memory();
        let app = app(db.clone(), catalog.clone(), store.clone());
        let addr = serve(app.clone()).await;
        Self {
            db,
            catalog,
            store,
            app,
            url: format!("ws://{addr}/sync"),
        }
    }

    async fn put(&self, resource: Value) {
        let uri = format!("/Patient/{}", resource["id"].as_str().unwrap());
        let reply = send(&self.app, "PUT", &uri, Some(resource), None).await;
        assert!(reply.status.is_success(), "{}", reply.body);
    }

    async fn full(&self, family: &str) -> Value {
        crate::http::execute(
            &self.db,
            &self.catalog,
            &self.store,
            "Patient/search",
            query_args(family),
        )
        .await
        .unwrap()
        .value
    }

    /// A client that watches every query in `QUERIES`, resumable or not.
    async fn client(&self, resumable: bool) -> Client {
        let (mut socket, _) = connect(&self.url).await;
        let modifications: Vec<Value> = QUERIES
            .iter()
            .map(|(id, family)| json!({"type": "Add", "queryId": id, "udfPath": "Patient/search", "args": query_args(family)}))
            .collect();
        let mut message = json!({"type": "ModifyQuerySet", "baseVersion": 0, "newVersion": 1, "modifications": modifications});
        if resumable {
            message["resumable"] = json!(true);
        }
        socket
            .send(Message::Text(message.to_string().into()))
            .await
            .unwrap();
        let mut client = Client {
            socket,
            version: 0,
            session: None,
            values: BTreeMap::new(),
        };
        let answer = next_json(&mut client.socket).await;
        client.apply(&answer);
        assert_eq!(client.values.len(), 3, "{answer}");
        client
    }

    /// Dials again and resumes `client`, waiting for the old connection to be parked.
    async fn resume(&self, client: &mut Client) -> Value {
        let (mut socket, _) = connect(&self.url).await;
        let queries: Vec<Value> = QUERIES
            .iter()
            .map(|(id, family)| json!({"queryId": id, "udfPath": "Patient/search", "args": query_args(family)}))
            .collect();
        for _ in 0..40 {
            let message = json!({"type": "Resume", "session": client.session, "version": client.version, "queries": queries});
            socket
                .send(Message::Text(message.to_string().into()))
                .await
                .unwrap();
            let answer = next_json(&mut socket).await;
            if answer["type"] == "ResumeFailed" && answer["reason"] == "unknown" {
                tokio::time::sleep(Duration::from_millis(25)).await;
                continue;
            }
            client.socket = socket;
            if answer["type"] == "Transition" {
                assert_eq!(answer["resumed"], true, "{answer}");
                client.apply(&answer);
            }
            return answer;
        }
        panic!("the connection was never parked");
    }
}

impl Client {
    fn apply(&mut self, message: &Value) {
        assert_eq!(message["type"], "Transition", "{message}");
        assert_eq!(message["startVersion"], self.version, "{message}");
        self.version = message["endVersion"].as_u64().unwrap();
        if let Some(session) = message["session"].as_str() {
            self.session = Some(session.to_string());
        }
        for item in message["modifications"].as_array().unwrap() {
            let id = item["queryId"].as_u64().unwrap();
            match item["type"].as_str().unwrap() {
                "QueryUpdated" => {
                    self.values.insert(id, item["value"].clone());
                }
                other => panic!("{other}: {message}"),
            }
        }
    }

    /// Reads until the socket is quiet.
    async fn settle(&mut self) {
        while let Ok(Some(Ok(Message::Text(text)))) =
            timeout(Duration::from_millis(600), self.socket.next()).await
        {
            let message: Value = serde_json::from_str(&text).unwrap();
            self.apply(&message);
        }
    }

    async fn cut(&mut self) {
        let _ = self.socket.close(None).await;
    }
}

async fn assert_views(world: &World, client: &Client) {
    for (id, family) in QUERIES {
        assert_eq!(client.values[&id], world.full(family).await, "query {id}");
    }
}

#[tokio::test]
async fn a_resume_with_nothing_changed_sends_no_result() {
    let world = World::open().await;
    world.put(person("a", "Moss", true)).await;
    let mut client = world.client(true).await;
    assert!(client.session.is_some());
    let before = client.values.clone();
    client.cut().await;
    let answer = world.resume(&mut client).await;
    assert_eq!(answer["modifications"], json!([]), "{answer}");
    assert_eq!(client.values, before);
    // Pushes carry on from the resumed version.
    world.put(person("b", "Moss", true)).await;
    client.settle().await;
    assert_views(&world, &client).await;
}

#[tokio::test]
async fn a_resume_sends_only_the_queries_that_changed_while_it_was_away() {
    let world = World::open().await;
    world.put(person("a", "Moss", true)).await;
    world.put(person("b", "Hale", true)).await;
    let mut client = world.client(true).await;
    client.cut().await;
    world.put(person("c", "Moss", true)).await;
    world.put(person("a", "Reyes", true)).await;
    let answer = world.resume(&mut client).await;
    let changed: Vec<u64> = answer["modifications"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["queryId"].as_u64().unwrap())
        .collect();
    assert_eq!(changed, [1, 3], "{answer}");
    assert_views(&world, &client).await;
}

#[tokio::test]
async fn a_push_the_client_missed_before_the_cut_is_sent_again() {
    let world = World::open().await;
    world.put(person("a", "Moss", true)).await;
    let mut client = world.client(true).await;
    let seen = client.version;
    // A write is pushed, and the connection is cut before the client reads it.
    world.put(person("b", "Moss", true)).await;
    let missed = next_json(&mut client.socket).await;
    assert_eq!(missed["type"], "Transition");
    client.cut().await;
    assert_eq!(client.version, seen);
    let answer = world.resume(&mut client).await;
    assert_eq!(answer["startVersion"], seen);
    assert_eq!(
        answer["modifications"].as_array().unwrap().len(),
        1,
        "{answer}"
    );
    assert_views(&world, &client).await;
}

#[tokio::test]
async fn cuts_during_a_burst_of_writes_end_at_what_a_full_run_gives() {
    let world = World::open().await;
    let mut client = world.client(true).await;
    let app = world.app.clone();
    let writer = tokio::spawn(async move {
        for round in 0..60 {
            let id = format!("p{}", round % 9);
            let family = QUERIES[round % 3].1;
            let reply = send(
                &app,
                "PUT",
                &format!("/Patient/{id}"),
                Some(person(&id, family, true)),
                None,
            )
            .await;
            assert!(reply.status.is_success(), "{}", reply.body);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });
    for _ in 0..6 {
        tokio::time::sleep(Duration::from_millis(40)).await;
        // Applies what came, then cuts.
        while let Ok(Some(Ok(Message::Text(text)))) =
            timeout(Duration::from_millis(5), client.socket.next()).await
        {
            client.apply(&serde_json::from_str(&text).unwrap());
        }
        client.cut().await;
        let answer = world.resume(&mut client).await;
        assert_eq!(answer["type"], "Transition", "{answer}");
    }
    writer.await.unwrap();
    client.settle().await;
    assert_views(&world, &client).await;
}

#[tokio::test]
async fn a_resume_the_server_cannot_answer_says_so_and_a_full_start_follows() {
    let world = World::open().await;
    world.put(person("a", "Moss", true)).await;
    let (mut socket, _) = connect(&world.url).await;
    let message = json!({"type": "Resume", "session": "nobody", "version": 3, "queries": []});
    socket
        .send(Message::Text(message.to_string().into()))
        .await
        .unwrap();
    let answer = next_json(&mut socket).await;
    assert_eq!(answer, json!({"type": "ResumeFailed", "reason": "unknown"}));
    // The connection is open, at version 0.
    let add = json!({"type": "ModifyQuerySet", "baseVersion": 0, "newVersion": 1, "modifications": [
        {"type": "Add", "queryId": 1, "udfPath": "Patient/search", "args": query_args("Moss")}]});
    socket
        .send(Message::Text(add.to_string().into()))
        .await
        .unwrap();
    let answer = next_json(&mut socket).await;
    assert_eq!(answer["startVersion"], 0);
    assert_eq!(
        answer["modifications"][0]["value"],
        world.full("Moss").await
    );

    // A version the server never sent is not resumed either.
    let mut client = world.client(true).await;
    client.cut().await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let (mut socket, _) = connect(&world.url).await;
    let message = json!({"type": "Resume", "session": client.session, "version": client.version + 5, "queries": []});
    socket
        .send(Message::Text(message.to_string().into()))
        .await
        .unwrap();
    let answer = next_json(&mut socket).await;
    assert_eq!(answer, json!({"type": "ResumeFailed", "reason": "unknown"}));
}

#[tokio::test]
async fn a_version_older_than_the_server_remembers_is_too_old() {
    let world = World::open().await;
    world.put(person("a", "Moss", true)).await;
    let mut client = world.client(true).await;
    let seen = client.version;
    // Each push is read but not applied.
    for round in 0..40 {
        world.put(person("a", &format!("Moss{round}"), true)).await;
        let pushed = next_json(&mut client.socket).await;
        assert_eq!(pushed["type"], "Transition", "{pushed}");
    }
    client.cut().await;
    client.version = seen;
    let answer = world.resume(&mut client).await;
    assert_eq!(answer, json!({"type": "ResumeFailed", "reason": "too-old"}));
}

#[tokio::test]
async fn a_resume_must_come_first_and_old_clients_get_no_session() {
    let world = World::open().await;
    let client = world.client(false).await;
    assert!(client.session.is_none());
    let mut socket = client.socket;
    let message = json!({"type": "Resume", "session": "x", "version": 1, "queries": []});
    socket
        .send(Message::Text(message.to_string().into()))
        .await
        .unwrap();
    let answer = next_json(&mut socket).await;
    assert_eq!(answer["type"], "FatalError", "{answer}");
}

#[tokio::test]
async fn another_caller_cannot_resume_a_connection() {
    let (db, catalog, store) = memory();
    let smart = Arc::new(crate::auth::SmartStore::with_defaults());
    smart.install_token("p1-reader", &["patient/*.read"], Some("p1"));
    smart.install_token("p2-reader", &["patient/*.read"], Some("p2"));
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
    let addr = serve(app).await;
    let (mut socket, _) = connect(&format!("ws://{addr}/sync?access_token=p1-reader")).await;
    let add = json!({"type": "ModifyQuerySet", "baseVersion": 0, "newVersion": 1, "resumable": true,
        "modifications": [{"type": "Add", "queryId": 1, "udfPath": "Observation/search", "args": {}}]});
    socket
        .send(Message::Text(add.to_string().into()))
        .await
        .unwrap();
    let answer = next_json(&mut socket).await;
    let session = answer["session"].as_str().unwrap().to_string();
    let _ = socket.close(None).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let (mut other, _) = connect(&format!("ws://{addr}/sync?access_token=p2-reader")).await;
    let message = json!({"type": "Resume", "session": session, "version": 1,
        "queries": [{"queryId": 1, "udfPath": "Observation/search", "args": {}}]});
    other
        .send(Message::Text(message.to_string().into()))
        .await
        .unwrap();
    let answer = next_json(&mut other).await;
    assert_eq!(answer, json!({"type": "ResumeFailed", "reason": "unknown"}));
}
