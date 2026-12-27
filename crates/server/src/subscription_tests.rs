//! Subscription delivery that is behind the writes: what is notified is decided at each commit, so
//! nothing is lost or made up because delivery got to it late.

use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use futures_util::StreamExt;
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::Message;

use crate::tests::{hook_receiver, probed_subscription_app, send, subscription_app};

async fn put(app: &axum::Router, resource: Value) {
    let uri = format!(
        "/{}/{}",
        resource["resourceType"].as_str().unwrap(),
        resource["id"].as_str().unwrap()
    );
    let reply = send(app, "PUT", &uri, Some(resource), None).await;
    assert!(
        matches!(reply.status, StatusCode::CREATED | StatusCode::OK),
        "{}",
        reply.body
    );
}

async fn delete(app: &axum::Router, uri: &str) {
    let reply = send(app, "DELETE", uri, None, None).await;
    assert!(reply.status.is_success(), "{}", reply.body);
}

fn subscription(id: &str, criteria: &str, port: u16) -> Value {
    json!({
        "resourceType": "Subscription",
        "id": id,
        "status": "active",
        "criteria": criteria,
        "channel": {"type": "rest-hook", "payload": "application/fhir+json", "endpoint": format!("http://127.0.0.1:{port}/hook")}
    })
}

fn person(id: &str, active: bool, family: &str) -> Value {
    json!({"resourceType": "Patient", "id": id, "active": active, "name": [{"family": family}]})
}

fn observation(id: &str, subject: &str, code: &str) -> Value {
    json!({
        "resourceType": "Observation",
        "id": id,
        "status": "final",
        "subject": {"reference": subject},
        "code": {"coding": [{"system": "http://loinc.org", "code": code}]}
    })
}

/// The body of a notification.
fn body(request: &str) -> Value {
    let (_, body) = request.split_once("\r\n\r\n").expect("a request");
    serde_json::from_str(body).unwrap_or_else(|err| panic!("{err}: {request}"))
}

/// Everything a receiver is sent up to the resource with id `last`. A Subscription's notifications
/// arrive in order, so what is not among them was not sent.
async fn up_to(requests: Receiver<String>, last: &'static str) -> Vec<Value> {
    tokio::task::spawn_blocking(move || {
        let mut seen = Vec::new();
        loop {
            let request = requests
                .recv_timeout(Duration::from_secs(8))
                .unwrap_or_else(|_| panic!("{last} was not notified, only {seen:?}"));
            seen.push(body(&request));
            if seen.last().unwrap()["id"] == last {
                return seen;
            }
        }
    })
    .await
    .unwrap()
}

fn ids(resources: &[Value]) -> Vec<&str> {
    resources
        .iter()
        .map(|resource| resource["id"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn late_delivery_tells_of_every_version_that_matched_when_it_was_written() {
    let (app, delivery) = probed_subscription_app();
    let (port, requests) = hook_receiver("204 No Content");
    put(&app, subscription("sub-late", "Patient?active=true", port)).await;
    let held = delivery.hold().await;
    // Matches, stops matching, matches again.
    put(&app, person("p1", true, "First")).await;
    put(&app, person("p1", false, "Second")).await;
    put(&app, person("p1", true, "Third")).await;
    // Matches, and is gone.
    put(&app, person("p2", true, "Gone")).await;
    delete(&app, "/Patient/p2").await;
    // Never matched when it was written.
    put(&app, person("p3", false, "Never")).await;
    put(&app, person("last", true, "Last")).await;
    drop(held);

    let told = up_to(requests, "last").await;
    assert_eq!(ids(&told), ["p1", "p1", "p2", "last"], "{told:?}");
    // Each carries the version that matched, not what the resource has become.
    assert_eq!(told[0]["name"][0]["family"], "First");
    assert_eq!(told[1]["name"][0]["family"], "Third");
    assert!(told.iter().all(|resource| resource["active"] == true));
}

#[tokio::test]
async fn late_delivery_answers_a_chain_and_a_has_as_they_were_at_the_commit() {
    let (app, delivery) = probed_subscription_app();
    let (port, chained) = hook_receiver("204 No Content");
    put(
        &app,
        subscription("sub-chain", "Observation?subject:Patient.active=true", port),
    )
    .await;
    let (port, having) = hook_receiver("204 No Content");
    put(
        &app,
        subscription(
            "sub-has",
            "Patient?_has:Observation:subject:code=wanted",
            port,
        ),
    )
    .await;
    let held = delivery.hold().await;

    // The patient is active when o1 is written, and not when o2 is.
    put(&app, person("p1", true, "Ann")).await;
    put(&app, observation("o1", "Patient/p1", "wanted")).await;
    put(&app, person("p1", false, "Ann")).await;
    put(&app, observation("o2", "Patient/p1", "other")).await;
    delete(&app, "/Observation/o1").await;
    // By now nothing points at p1 with the code, so this version does not match.
    put(&app, person("p1", true, "Ann, later")).await;
    put(&app, observation("o-last", "Patient/p1", "wanted")).await;
    put(&app, person("p1", true, "Ann, at last")).await;
    drop(held);

    let told = up_to(chained, "o-last").await;
    assert_eq!(ids(&told), ["o1", "o-last"], "{told:?}");
    let told = tokio::task::spawn_blocking(move || {
        let mut seen = Vec::new();
        loop {
            let request = having
                .recv_timeout(Duration::from_secs(8))
                .unwrap_or_else(|_| panic!("the last version was not notified, only {seen:?}"));
            let family = body(&request)["name"][0]["family"].clone();
            seen.push(family.clone());
            if family == "Ann, at last" {
                return (seen, body(&request));
            }
        }
    })
    .await
    .unwrap();
    // The version with `active: false` was written while o1 stood; the one after it was not.
    assert_eq!(told.0, [json!("Ann"), json!("Ann, at last")]);
}

#[tokio::test]
async fn late_delivery_goes_by_what_the_subscription_asked_at_the_commit_and_where_it_is_now() {
    let (app, delivery) = probed_subscription_app();
    let (old_port, old) = hook_receiver("204 No Content");
    let (new_port, new) = hook_receiver("204 No Content");
    put(
        &app,
        subscription("sub-moved", "Patient?active=true", old_port),
    )
    .await;
    put(&app, subscription("sub-off", "Patient", old_port)).await;
    put(&app, subscription("sub-gone", "Patient", old_port)).await;
    let held = delivery.hold().await;

    put(&app, person("before", true, "Before")).await;
    put(&app, person("early", false, "Early")).await;
    // From here it asks for the inactive ones, somewhere else.
    put(
        &app,
        subscription("sub-moved", "Patient?active=false", new_port),
    )
    .await;
    let mut off = subscription("sub-off", "Patient", old_port);
    off["status"] = json!("off");
    put(&app, off).await;
    delete(&app, "/Subscription/sub-gone").await;
    // Made after `before` and `early` were written, so it is told of neither.
    let (made_port, made) = hook_receiver("204 No Content");
    put(&app, subscription("sub-made", "Patient", made_port)).await;
    put(&app, person("after", true, "After")).await;
    put(&app, person("last", false, "Last")).await;
    drop(held);

    // What was matched under the old criteria and endpoint is not sent to the new one.
    assert_eq!(ids(&up_to(new, "last").await), ["last"]);
    assert_eq!(ids(&up_to(made, "last").await), ["after", "last"]);
    let stray: Vec<String> = old.try_iter().collect();
    assert!(stray.is_empty(), "{stray:?}");
}

/// Serves `app` on a local port and opens the `$websocket` of the Subscription `id`.
async fn socket(
    app: &axum::Router,
    id: &str,
) -> impl StreamExt<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = app.clone();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let (socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/Subscription/{id}/$websocket"))
            .await
            .unwrap();
    // The socket is registered once the upgrade has been answered.
    tokio::time::sleep(Duration::from_millis(100)).await;
    socket
}

async fn frame(
    socket: &mut (impl StreamExt<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin),
) -> Value {
    let message = tokio::time::timeout(Duration::from_secs(20), socket.next())
        .await
        .expect("no notification")
        .expect("the socket was closed")
        .unwrap();
    serde_json::from_str(message.to_text().unwrap()).unwrap()
}

#[tokio::test]
async fn a_websocket_is_told_late_of_all_a_burst_wrote_however_much_that_is() {
    let (app, delivery) = probed_subscription_app();
    put(
        &app,
        json!({"resourceType": "Subscription", "id": "sub-ws", "status": "active",
               "criteria": "Patient?active=true", "channel": {"type": "websocket"}}),
    )
    .await;
    let mut socket = socket(&app, "sub-ws").await;
    let held = delivery.hold().await;
    put(&app, person("p1", true, "Ann")).await;
    put(&app, person("p1", false, "Ann")).await;
    // More at once than a socket's queue holds.
    let mut expected = vec!["p1".to_string()];
    for bundle in 0..5 {
        let ids: Vec<String> = (0..400).map(|n| format!("b{bundle}-{n:03}")).collect();
        let entries: Vec<Value> = ids
            .iter()
            .map(|id| {
                json!({"resource": person(id, true, "Bundle"),
                       "request": {"method": "PUT", "url": format!("Patient/{id}")}})
            })
            .collect();
        let made = send(
            &app,
            "POST",
            "/",
            Some(json!({"resourceType": "Bundle", "type": "transaction", "entry": entries})),
            None,
        )
        .await;
        assert_eq!(made.status, StatusCode::OK, "{}", made.body);
        expected.extend(ids);
    }
    drop(held);
    let mut told = Vec::new();
    for _ in 0..expected.len() {
        told.push(frame(&mut socket).await["id"].as_str().unwrap().to_string());
    }
    assert_eq!(told, expected);
}

/// How many commits a second delivery keeps up with. Not run with the rest, as it is a
/// measurement: `cargo test --release -p refhir-server -- --ignored --nocapture delivery_rate`.
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn delivery_rate() {
    const STORED: usize = 2_000;
    const COMMITS: usize = 200;
    for subscriptions in [1, 10, 50] {
        let app = subscription_app();
        for chunk in 0..STORED / 500 {
            let entries: Vec<Value> = (0..500)
                .map(|n| {
                    let id = format!("s{chunk}-{n}");
                    json!({"resource": person(&id, true, "Stored"),
                           "request": {"method": "PUT", "url": format!("Patient/{id}")}})
                })
                .collect();
            let bundle = json!({"resourceType": "Bundle", "type": "transaction", "entry": entries});
            let made = send(&app, "POST", "/", Some(bundle), None).await;
            assert_eq!(made.status, StatusCode::OK, "{}", made.body);
        }
        for n in 0..subscriptions {
            put(
                &app,
                json!({"resourceType": "Subscription", "id": format!("sub-{n}"), "status": "active",
                       "criteria": format!("Patient?active=true&name:not=Nobody{n}"),
                       "channel": {"type": "websocket"}}),
            )
            .await;
        }
        let mut socket = socket(&app, "sub-0").await;
        let started = Instant::now();
        for n in 0..COMMITS {
            put(&app, person(&format!("w{n}"), true, "Written")).await;
        }
        let written = started.elapsed();
        while frame(&mut socket).await["id"] != format!("w{}", COMMITS - 1) {}
        let told = started.elapsed();
        println!(
            "{subscriptions:>3} Subscriptions, {STORED} matching resources: {COMMITS} commits \
             written in {written:.2?} ({:.0}/s), all notified after {told:.2?} ({:.0}/s)",
            COMMITS as f64 / written.as_secs_f64(),
            COMMITS as f64 / told.as_secs_f64(),
        );
    }
}

/// A rest-hook receiver that takes every request and answers none.
fn hanging_receiver() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let mut open = Vec::new();
        while let Ok((stream, _)) = listener.accept() {
            open.push(stream);
        }
    });
    port
}

#[tokio::test]
async fn an_endpoint_that_hangs_holds_up_only_its_own_notifications() {
    let app = subscription_app();
    let hanging = hanging_receiver();
    // More of them than are sent to at once. They are known to fail, but for the first.
    for n in 0..20 {
        let mut stuck = subscription(&format!("sub-stuck-{n:02}"), "Patient?active=true", hanging);
        if n > 0 {
            stuck["status"] = json!("error");
        }
        put(&app, stuck).await;
    }
    let (port, requests) = hook_receiver("204 No Content");
    put(&app, subscription("sub-fine", "Patient?active=true", port)).await;
    let mut requests = requests;
    // Longer than a request to the others takes to be given up on, so their retries run too.
    let started = Instant::now();
    let mut n = 0;
    while started.elapsed() < Duration::from_secs(7) {
        let id = format!("p{n}");
        put(&app, person(&id, true, "Ann")).await;
        requests = tokio::task::spawn_blocking(move || {
            let request = requests
                .recv_timeout(Duration::from_secs(3))
                .unwrap_or_else(|_| panic!("{id} waited for an endpoint that hangs"));
            assert_eq!(body(&request)["id"], id);
            requests
        })
        .await
        .unwrap();
        n += 1;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test]
async fn a_receiver_that_falls_far_behind_is_told_of_everything_in_order() {
    let (app, delivery) = probed_subscription_app();
    let (port, requests) = hook_receiver("204 No Content");
    put(&app, subscription("sub-slow", "Patient?active=true", port)).await;
    put(
        &app,
        subscription("sub-other", "Patient?active=false", port),
    )
    .await;
    delivery.hold_sending(true);
    // More than is held for one Subscription, which is matched again when it gets to it.
    let mut expected = Vec::new();
    for bundle in 0..4 {
        let ids: Vec<String> = (0..350).map(|n| format!("b{bundle}-{n:03}")).collect();
        let entries: Vec<Value> = ids
            .iter()
            .map(|id| {
                json!({"resource": person(id, true, "Bundle"),
                       "request": {"method": "PUT", "url": format!("Patient/{id}")}})
            })
            .collect();
        let bundle = json!({"resourceType": "Bundle", "type": "transaction", "entry": entries});
        let made = send(&app, "POST", "/", Some(bundle), None).await;
        assert_eq!(made.status, StatusCode::OK, "{}", made.body);
        delivery.matched().await;
        expected.extend(ids);
    }
    put(&app, person("p1", true, "First")).await;
    delivery.matched().await;
    assert!(delivery.is_behind());
    // Matched again, each version is still judged as it was.
    put(&app, person("p1", false, "Second")).await;
    put(&app, person("p2", true, "Gone")).await;
    delete(&app, "/Patient/p2").await;
    put(&app, person("p3", true, "Other")).await;
    put(&app, person("last", false, "Wanted")).await;
    delivery.matched().await;
    expected.extend(["p1", "p2", "p3"].map(String::from));
    delivery.hold_sending(false);
    delivery.caught_up().await;

    let told: Vec<Value> = requests.try_iter().map(|request| body(&request)).collect();
    // What the other Subscription is sent comes to the same receiver.
    let mut other = vec!["last", "p1"];
    let mut slow = Vec::new();
    for resource in &told {
        let id = resource["id"].as_str().unwrap();
        match other.iter().position(|known| *known == id) {
            Some(at) if resource["active"] == false => {
                other.remove(at);
            }
            _ => slow.push(id),
        }
    }
    assert_eq!(slow, expected);
    assert!(other.is_empty(), "{other:?}");
}

#[tokio::test]
async fn a_subscription_that_is_turned_off_is_not_sent_what_waited_for_it() {
    let (app, delivery) = probed_subscription_app();
    let (port, requests) = hook_receiver("204 No Content");
    let on = subscription("sub-off", "Patient", port);
    put(&app, on.clone()).await;
    delivery.hold_sending(true);
    put(&app, person("p1", true, "Ann")).await;
    delivery.matched().await;
    let mut off = on.clone();
    off["status"] = json!("off");
    put(&app, off).await;
    delivery.hold_sending(false);
    delivery.caught_up().await;
    put(&app, on).await;
    put(&app, person("p2", true, "Ben")).await;
    delivery.caught_up().await;
    let told: Vec<Value> = requests.try_iter().map(|request| body(&request)).collect();
    assert_eq!(ids(&told), ["p2"], "{told:?}");
}

#[tokio::test]
async fn an_archiving_server_refuses_a_subscription_to_questionnaire_responses() {
    let (db, catalog, store) = crate::tests::subscription_parts();
    let app = crate::app_with(
        db,
        catalog,
        store,
        crate::ServerConfig {
            sdc_archiver: true,
            ..Default::default()
        },
    );
    for (criteria, expected) in [
        (
            "QuestionnaireResponse?status=completed",
            StatusCode::BAD_REQUEST,
        ),
        ("Patient", StatusCode::CREATED),
    ] {
        let subscription = json!({"resourceType": "Subscription", "status": "requested",
            "criteria": criteria, "channel": {"type": "websocket"}});
        let made = send(&app, "POST", "/Subscription", Some(subscription), None).await;
        assert_eq!(made.status, expected, "{criteria}: {}", made.body);
        if expected == StatusCode::BAD_REQUEST {
            assert!(made.body.to_string().contains("archives"), "{}", made.body);
        }
    }
}

#[tokio::test]
async fn with_no_subscription_delivery_reads_no_commit_until_one_is_written() {
    let (app, delivery) = probed_subscription_app();
    put(&app, person("first", true, "One")).await;
    delivery.matched().await;
    let reads = delivery.commit_reads();
    for index in 0..3 {
        put(&app, person(&format!("p{index}"), true, "More")).await;
        delivery.matched().await;
    }
    assert_eq!(
        delivery.commit_reads(),
        reads,
        "commits read with nothing to match"
    );

    let (port, requests) = hook_receiver("200 OK");
    put(&app, subscription("all", "Patient", port)).await;
    put(&app, person("after", true, "Last")).await;
    let seen = up_to(requests, "after").await;
    assert_eq!(ids(&seen), ["after"]);
}
