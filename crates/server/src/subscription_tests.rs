//! Subscription delivery that is behind the writes: what is notified is decided at each commit, so
//! nothing is lost or made up because delivery got to it late.

use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use futures_util::StreamExt;
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::Message;

use crate::tests::{
    hook_receiver, probed_app, probed_subscription_app, send, subscription_app, subscription_parts,
    subscription_where,
};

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
    let (db, catalog, store) = subscription_parts();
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

fn reason(outcome: &Value) -> &str {
    outcome["issue"][0]["diagnostics"].as_str().unwrap()
}

#[tokio::test]
async fn criteria_a_search_refuses_are_refused_with_its_reason_and_nothing_is_written() {
    let app = subscription_app();
    let working = subscription("working", "Patient?active=true", 1);
    put(&app, working.clone()).await;
    let nested = format!(
        "Patient?_filter={}active%20eq%20true{}",
        "(".repeat(33),
        ")".repeat(33)
    );
    for criteria in [
        "Patient?nope=1",
        &nested,
        "Patients?active=true",
        // A `+` is a space in a URL, so this is no date. The search says to write `%2B`.
        "Observation?date=ge2026-01-01T00:00:00+01:00",
    ] {
        let search = send(&app, "GET", &format!("/{criteria}"), None, None).await;
        assert!(search.status.is_client_error(), "{criteria}");
        for id in ["new", "working"] {
            let refused = subscription(id, criteria, 1);
            let uri = format!("/Subscription/{id}");
            let reply = send(&app, "PUT", &uri, Some(refused), None).await;
            assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{criteria}");
            assert!(
                reason(&reply.body).contains(reason(&search.body)),
                "{criteria}: {}",
                reply.body
            );
        }
        let new = send(&app, "GET", "/Subscription/new", None, None).await;
        assert_eq!(new.status, StatusCode::NOT_FOUND, "{criteria}");
        let kept = send(&app, "GET", "/Subscription/working", None, None).await;
        assert_eq!(kept.body["criteria"], working["criteria"], "{criteria}");
    }
    // One that is off is told of nothing anyway. It cannot be turned on.
    let mut off = subscription("working", "Patient?nope=1", 1);
    off["status"] = json!("off");
    put(&app, off.clone()).await;
    off["status"] = json!("active");
    let on = send(&app, "PUT", "/Subscription/working", Some(off), None).await;
    assert_eq!(on.status, StatusCode::BAD_REQUEST, "{}", on.body);
}

#[tokio::test]
async fn criteria_match_what_a_get_of_the_same_url_finds() {
    let (app, delivery) = probed_subscription_app();
    let mut asked = Vec::new();
    for (index, (criteria, expected)) in [
        ("Patient?_filter=active%20eq%20true", ["yes"].as_slice()),
        ("/Patient?active=true", &["yes"]),
        ("Patient?name=van%20Dyk", &["van"]),
        ("Patient?name=van+Dyk", &["van"]),
        ("Patient?name=Zo%C3%AB", &["zoe"]),
        // Not a URL as it is, and read as the text it is.
        ("Patient?name=Zo\u{eb}", &["zoe"]),
        ("Patient?identifier=a%26b", &["and"]),
        ("Patient?identifier=a%2Bb", &["plus"]),
        ("Patient?identifier=a+b", &["space"]),
        // As a phone number starts: a space here, which no value starts with.
        ("Patient?identifier=%2B1", &["dial"]),
        ("Patient?identifier=+1", &[]),
        ("Patient?identifier=5%25", &["percent"]),
        ("Patient?identifier=5%", &["percent"]),
    ]
    .into_iter()
    .enumerate()
    {
        let (port, told) = hook_receiver("204 No Content");
        put(&app, subscription(&format!("sub{index}"), criteria, port)).await;
        asked.push((criteria, expected, told));
    }
    put(&app, person("yes", true, "Ann")).await;
    put(&app, person("van", false, "van Dyk")).await;
    put(&app, person("zoe", false, "Zo\u{eb}")).await;
    for (id, value) in [
        ("and", "a&b"),
        ("plus", "a+b"),
        ("space", "a b"),
        ("percent", "5%"),
        ("dial", "+1"),
    ] {
        let mut patient = person(id, false, "Ann");
        patient["identifier"] = json!([{"system": "http://example.org/mrn", "value": value}]);
        put(&app, patient).await;
    }
    delivery.caught_up().await;
    for (criteria, expected, told) in asked {
        let url = criteria.trim_start_matches('/').replace('\u{eb}', "%C3%AB");
        let found = send(&app, "GET", &format!("/{url}"), None, None).await;
        let found: Vec<Value> = found.body["entry"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|entry| entry["resource"].clone())
            .collect();
        assert_eq!(ids(&found), expected, "GET {criteria}");
        let mut sent = Vec::new();
        while sent.len() < expected.len() {
            match told.recv_timeout(Duration::from_secs(8)) {
                Ok(request) => sent.push(body(&request)),
                Err(_) => break,
            }
        }
        sent.extend(told.try_iter().map(|request| body(&request)));
        assert_eq!(ids(&sent), expected, "{criteria}");
    }
}

#[tokio::test]
async fn a_stored_subscription_says_that_the_server_can_no_longer_search_by_its_criteria() {
    let parts = subscription_parts();
    let catalog = parts.1.clone();
    // Stored by a release that took any criteria. Nothing is ever written of such a type.
    let (port, never) = hook_receiver("204 No Content");
    let old = subscription("old", "Patients?active=true", port);
    refhir_fhir::import_resource(&parts.0, &catalog.read().unwrap(), &old).unwrap();
    let (app, delivery) = probed_app(parts);
    let in_error = |stored: &Value| stored["status"] == "error";
    let marked = subscription_where(&app, "old", 20, in_error).await;
    let error = marked["error"].as_str().unwrap();
    assert!(error.contains("unknown resource type Patients"), "{error}");

    let (port, hook) = hook_receiver("204 No Content");
    put(&app, subscription("hook", "Patient?active=true", port)).await;
    let (port, all) = hook_receiver("204 No Content");
    put(&app, subscription("all", "Patient", port)).await;
    let mut listener = subscription("socket", "Patient?active=true", 1);
    listener["channel"] = json!({"type": "websocket"});
    put(&app, listener).await;
    let mut socket = socket(&app, "socket").await;
    delivery.hold_sending(true);
    put(&app, person("p1", true, "Ann")).await;
    delivery.matched().await;

    // A package takes the parameter away.
    let before = catalog.read().unwrap().clone();
    let without = before.compiled_parameters(&[]);
    catalog.write().unwrap().set_parameters(without);
    put(&app, person("p2", true, "Ben")).await;
    let marked = subscription_where(&app, "hook", 20, in_error).await;
    let error = marked["error"].as_str().unwrap();
    assert!(
        error.contains("unsupported search parameter active on Patient"),
        "{error}"
    );
    subscription_where(&app, "socket", 20, in_error).await;
    // What was matched before goes out, and does not say that all is well. Nor is it said twice.
    delivery.hold_sending(false);
    put(&app, person("p3", true, "Cat")).await;
    delivery.caught_up().await;
    let still = send(&app, "GET", "/Subscription/hook", None, None).await;
    assert_eq!(still.body, marked);

    // It is back, and so are they.
    *catalog.write().unwrap() = before;
    put(&app, person("p4", true, "Dan")).await;
    for id in ["hook", "socket"] {
        let well = subscription_where(&app, id, 20, |stored| stored["status"] == "active").await;
        assert!(well.get("error").is_none(), "{well}");
    }
    assert_eq!(ids(&up_to(hook, "p4").await), ["p1", "p4"]);
    assert_eq!(ids(&up_to(all, "p4").await), ["p1", "p2", "p3", "p4"]);
    assert_eq!(frame(&mut socket).await["id"], "p1");
    assert_eq!(frame(&mut socket).await["id"], "p4");
    assert!(never.try_recv().is_err());
}
