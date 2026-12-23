//! Subscription delivery that is behind the writes: what is notified is decided at each commit, so
//! nothing is lost or made up because delivery got to it late.

use std::sync::mpsc::{Receiver, Sender};
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use futures_util::StreamExt;
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::Message;

use crate::tests::{hook_receiver, read_http_request, send, subscription_app};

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
        "channel": {"type": "rest-hook", "endpoint": format!("http://127.0.0.1:{port}/hook")}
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

/// Holds delivery back. Its receiver does not answer the notification of the patient `gate` until
/// it is told to, and delivery goes no further than the commits it has taken up until then.
struct Gate {
    asked: Receiver<()>,
    closed: Sender<()>,
}

impl Gate {
    async fn close(app: &axum::Router) -> Gate {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (ask, asked) = std::sync::mpsc::channel();
        let (closed, opened) = std::sync::mpsc::channel::<()>();
        std::thread::spawn(move || {
            while let Ok((mut stream, _)) = listener.accept() {
                read_http_request(&mut stream);
                let _ = ask.send(());
                // Until the sender is dropped. If that takes so long that the server gives up on
                // the request and sends it again, the next one waits here too.
                let _ = opened.recv_timeout(Duration::from_secs(30));
                let _ = std::io::Write::write_all(
                    &mut stream,
                    b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        });
        put(app, subscription("sub-gate", "Patient?_id=gate", port)).await;
        put(app, person("gate", false, "Gate")).await;
        let gate = Gate { asked, closed };
        tokio::task::spawn_blocking(move || {
            gate.asked
                .recv_timeout(Duration::from_secs(8))
                .expect("delivery got to the gate");
            gate
        })
        .await
        .unwrap()
    }

    fn open(self) {
        drop(self.closed);
    }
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
    let app = subscription_app();
    let (port, requests) = hook_receiver("204 No Content");
    put(&app, subscription("sub-late", "Patient?active=true", port)).await;
    let gate = Gate::close(&app).await;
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
    gate.open();

    let told = up_to(requests, "last").await;
    assert_eq!(ids(&told), ["p1", "p1", "p2", "last"], "{told:?}");
    // Each carries the version that matched, not what the resource has become.
    assert_eq!(told[0]["name"][0]["family"], "First");
    assert_eq!(told[1]["name"][0]["family"], "Third");
    assert!(told.iter().all(|resource| resource["active"] == true));
}

#[tokio::test]
async fn late_delivery_answers_a_chain_and_a_has_as_they_were_at_the_commit() {
    let app = subscription_app();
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
    let gate = Gate::close(&app).await;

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
    gate.open();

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
    let app = subscription_app();
    let (old_port, old) = hook_receiver("204 No Content");
    let (new_port, new) = hook_receiver("204 No Content");
    put(
        &app,
        subscription("sub-moved", "Patient?active=true", old_port),
    )
    .await;
    put(&app, subscription("sub-off", "Patient", old_port)).await;
    put(&app, subscription("sub-gone", "Patient", old_port)).await;
    let gate = Gate::close(&app).await;
    // The gate's own notification can be on its way to the two that ask for every patient.
    let _ = old.recv_timeout(Duration::from_secs(2));
    let _ = old.recv_timeout(Duration::from_secs(2));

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
    gate.open();

    assert_eq!(ids(&up_to(new, "last").await), ["before", "last"]);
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
    let app = subscription_app();
    put(
        &app,
        json!({"resourceType": "Subscription", "id": "sub-ws", "status": "active",
               "criteria": "Patient?active=true", "channel": {"type": "websocket"}}),
    )
    .await;
    let mut socket = socket(&app, "sub-ws").await;
    let gate = Gate::close(&app).await;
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
    gate.open();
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
