//! A kept live query is told, at each push, what a full run of its search gives.

use std::sync::{Arc, RwLock};
use std::time::Duration;

use futures_util::StreamExt;
use refhir_database::Database;
use refhir_fhir::{Catalog, ConformanceStore};
use serde_json::{json, Value};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;

use crate::app;
use crate::sync::incremental::APPLIED;
use crate::tests::sync_gaps::{add, serve, Socket};
use crate::tests::{connect, memory, next_json, send};

struct World {
    db: Arc<Database>,
    catalog: Arc<RwLock<Catalog>>,
    store: Arc<dyn ConformanceStore>,
    app: axum::Router,
    socket: Socket,
}

impl World {
    async fn open() -> Self {
        let (db, catalog, store) = memory();
        let app = app(db.clone(), catalog.clone(), store.clone());
        let addr = serve(app.clone()).await;
        let (socket, _) = connect(&format!("ws://{addr}/sync")).await;
        Self {
            db,
            catalog,
            store,
            app,
            socket,
        }
    }

    async fn full(&self, path: &str, args: &Value) -> Value {
        crate::http::execute(&self.db, &self.catalog, &self.store, path, args.clone())
            .await
            .unwrap()
            .value
    }

    async fn put(&self, resource: Value) {
        let uri = format!(
            "/{}/{}",
            resource["resourceType"].as_str().unwrap(),
            resource["id"].as_str().unwrap()
        );
        let reply = send(&self.app, "PUT", &uri, Some(resource), None).await;
        assert!(reply.status.is_success(), "{}", reply.body);
    }

    async fn delete(&self, uri: &str) {
        let reply = send(&self.app, "DELETE", uri, None, None).await;
        assert!(reply.status.is_success(), "{}", reply.body);
    }

    /// The value of the next push for `query_id`.
    async fn pushed(&mut self, query_id: u64) -> Value {
        let message = next_json(&mut self.socket).await;
        assert_eq!(message["type"], "Transition", "{message}");
        let update = message["modifications"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["queryId"] == query_id)
            .unwrap_or_else(|| panic!("no update for {query_id}: {message}"))
            .clone();
        assert_eq!(update["type"], "QueryUpdated", "{message}");
        update["value"].clone()
    }

    /// The value of the last push before the socket goes quiet.
    async fn settled(&mut self, query_id: u64, mut last: Value) -> Value {
        while let Ok(Some(Ok(Message::Text(text)))) =
            timeout(Duration::from_millis(800), self.socket.next()).await
        {
            let message: Value = serde_json::from_str(&text).unwrap();
            if let Some(update) = message["modifications"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|item| item["queryId"] == query_id)
            {
                assert_eq!(update["type"], "QueryUpdated", "{message}");
                last = update["value"].clone();
            }
        }
        last
    }
}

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

#[tokio::test]
async fn each_push_of_a_kept_search_is_what_a_full_run_gives() {
    let mut world = World::open().await;
    for (id, family) in [
        ("a", "Moss"),
        ("b", "Hale"),
        ("c", "Reyes"),
        ("d", "Okafor"),
    ] {
        world.put(person(id, family, true)).await;
    }
    let path = "Patient/search";
    let args = json!({"active": "true", "_sort": "name", "_count": "1000"});
    add(&mut world.socket, 0, 1, path, args.clone()).await;
    let first = world.pushed(1).await;
    assert_eq!(first, world.full(path, &args).await);
    assert_eq!(ids(&first), ["b", "a", "d", "c"]);

    let before = APPLIED.get();
    let writes: Vec<(&str, Value)> = vec![
        ("an add that sorts first", person("e", "Abara", true)),
        ("a change to the sort field", person("a", "Zane", true)),
        (
            "a change that keeps the place",
            json!({"resourceType": "Patient", "id": "b", "active": true, "name": [{"family": "Hale"}], "identifier": [{"value": "x"}]}),
        ),
        ("a removal", person("d", "Okafor", false)),
        ("a removal that comes back", person("d", "Okafor", true)),
        ("a tie on the sort key", person("g", "Hale", true)),
    ];
    let count = writes.len();
    for (what, resource) in writes {
        world.put(resource).await;
        let pushed = world.pushed(1).await;
        assert_eq!(pushed, world.full(path, &args).await, "{what}");
    }
    world.delete("/Patient/c").await;
    let pushed = world.pushed(1).await;
    assert_eq!(pushed, world.full(path, &args).await, "a delete");
    assert_eq!(ids(&pushed), ["e", "b", "g", "d", "a"]);
    assert_eq!(pushed["total"], 5);
    assert_eq!(APPLIED.get() - before, count + 1, "every push was a step");
}

#[tokio::test]
async fn a_burst_of_writes_ends_at_what_a_full_run_gives() {
    let mut world = World::open().await;
    for index in 0..20 {
        world
            .put(person(
                &format!("p{index}"),
                &format!("F{:02}", 40 - index),
                true,
            ))
            .await;
    }
    let path = "Patient/search";
    let args = json!({"active": "true", "_sort": "-name"});
    add(&mut world.socket, 0, 1, path, args.clone()).await;
    let first = world.pushed(1).await;
    assert_eq!(first, world.full(path, &args).await);

    let before = APPLIED.get();
    let mut writers = Vec::new();
    for round in 0..3 {
        for index in 0..20 {
            let app = world.app.clone();
            writers.push(tokio::spawn(async move {
                let id = format!("p{index}");
                let reply = if (index + round) % 7 == 0 {
                    send(&app, "DELETE", &format!("/Patient/{id}"), None, None).await
                } else {
                    let family = format!("F{:02}", (index * 13 + round * 5) % 50);
                    let active = (index + round) % 3 != 0;
                    send(
                        &app,
                        "PUT",
                        &format!("/Patient/{id}"),
                        Some(person(&id, &family, active)),
                        None,
                    )
                    .await
                };
                assert!(reply.status.is_success(), "{}", reply.body);
            }));
        }
        // Some writes in one commit.
        let entries: Vec<Value> = (0..5)
            .map(|index| {
                let id = format!("t{round}-{index}");
                json!({"request": {"method": "PUT", "url": format!("Patient/{id}")}, "resource": person(&id, &format!("T{index}"), index % 2 == 0)})
            })
            .collect();
        let bundle = json!({"resourceType": "Bundle", "type": "transaction", "entry": entries});
        let reply = send(&world.app, "POST", "/", Some(bundle), None).await;
        assert!(reply.status.is_success(), "{}", reply.body);
    }
    for writer in writers {
        writer.await.unwrap();
    }
    let last = world.settled(1, first).await;
    assert_eq!(last, world.full(path, &args).await);
    assert!(APPLIED.get() > before, "the burst was applied as steps");
}

#[tokio::test]
async fn a_full_page_runs_in_full_and_stays_right() {
    let mut world = World::open().await;
    for (id, family) in [("a", "A"), ("b", "B")] {
        world.put(person(id, family, true)).await;
    }
    let path = "Patient/search";
    let args = json!({"active": "true", "_sort": "name", "_count": "3"});
    add(&mut world.socket, 0, 1, path, args.clone()).await;
    world.pushed(1).await;
    // Fills the page, then removes from a full page, then adds past it.
    let before = APPLIED.get();
    for resource in [
        person("c", "C", true),
        person("d", "AA", true),
        person("a", "A", false),
        person("e", "Z", true),
    ] {
        world.put(resource).await;
        let pushed = world.pushed(1).await;
        assert_eq!(pushed, world.full(path, &args).await);
    }
    assert_eq!(APPLIED.get(), before, "a full page is never a step");
}

#[tokio::test]
async fn a_chart_of_one_patient_in_a_year_follows_moves_in_and_out_of_the_year() {
    let mut world = World::open().await;
    world.put(person("p", "Moss", true)).await;
    world.put(person("q", "Hale", true)).await;
    let observation = |id: &str, subject: &str, date: &str| {
        json!({"resourceType": "Observation", "id": id, "status": "final",
               "code": {"coding": [{"system": "http://loinc.org", "code": "8867-4"}]},
               "subject": {"reference": subject}, "effectiveDateTime": date})
    };
    for (id, date) in [
        ("o1", "2020-03-01"),
        ("o2", "2020-01-15"),
        ("o3", "2019-12-31"),
    ] {
        world.put(observation(id, "Patient/p", date)).await;
    }
    let path = "Observation/search";
    let args = json!({"subject": "Patient/p", "date": ["ge2020-01-01", "lt2021-01-01"], "_sort": "date", "_count": "1000"});
    add(&mut world.socket, 0, 1, path, args.clone()).await;
    let first = world.pushed(1).await;
    assert_eq!(ids(&first), ["o2", "o1"]);
    let before = APPLIED.get();
    for resource in [
        observation("o3", "Patient/p", "2020-06-01"),
        observation("o1", "Patient/p", "2021-02-01"),
        observation("o2", "Patient/q", "2020-01-15"),
        observation("o5", "Patient/p", "2020-01-01T00:00:00Z"),
    ] {
        world.put(resource).await;
        let pushed = world.pushed(1).await;
        assert_eq!(pushed, world.full(path, &args).await);
    }
    assert_eq!(APPLIED.get() - before, 4);
}

#[tokio::test]
async fn a_search_that_reads_another_type_runs_in_full() {
    let mut world = World::open().await;
    world.put(person("p", "Moss", true)).await;
    let path = "Observation/search";
    let args = json!({"subject:Patient.name": "Moss", "_sort": "date"});
    add(&mut world.socket, 0, 1, path, args.clone()).await;
    world.pushed(1).await;
    let before = APPLIED.get();
    world
        .put(
            json!({"resourceType": "Observation", "id": "o", "status": "final",
                    "code": {"text": "x"}, "subject": {"reference": "Patient/p"},
                    "effectiveDateTime": "2020-01-01"}),
        )
        .await;
    let pushed = world.pushed(1).await;
    assert_eq!(pushed, world.full(path, &args).await);
    world.put(person("p", "Hale", true)).await;
    let pushed = world.pushed(1).await;
    assert_eq!(pushed, world.full(path, &args).await);
    assert_eq!(ids(&pushed), Vec::<String>::new());
    assert_eq!(APPLIED.get(), before);
}
