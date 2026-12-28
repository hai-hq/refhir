//! `X-Refhir-Access`: a gateway says what a caller may do, and the server holds the connection, or
//! the request, to it. It never lets anyone do more than they could without it.

use std::sync::Arc;

use axum::http::StatusCode;
use futures_util::SinkExt;
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::{Error, Message};

use crate::auth::{SmartStore, ACCESS_HEADER};
use crate::tests::sync_gaps::{add, serve, Socket};
use crate::tests::{connect, memory, next_json, patient, send, send_text};

/// Everything may be read, and nothing written.
const READ: &str = "system/*.rs";

/// A socket whose upgrade carries `access`, once for each, and the token.
async fn open(url: &str, access: &[&str], token: Option<&str>) -> Result<Socket, Error> {
    let mut request = url.into_client_request().unwrap();
    for value in access {
        request
            .headers_mut()
            .append(ACCESS_HEADER, value.parse().unwrap());
    }
    if let Some(token) = token {
        let value = format!("Bearer {token}").parse().unwrap();
        request.headers_mut().insert("authorization", value);
    }
    tokio_tungstenite::connect_async(request)
        .await
        .map(|(socket, _)| socket)
}

/// Sends `text` as it is and reads the answer.
async fn say(socket: &mut Socket, text: String) -> Value {
    socket.send(Message::Text(text.into())).await.unwrap();
    next_json(socket).await
}

async fn mutate(socket: &mut Socket, path: &str, args: Value) -> Value {
    let message = json!({"type": "Mutation", "requestId": 7, "udfPath": path, "args": args});
    say(socket, message.to_string()).await
}

#[track_caller]
fn assert_forbidden(reply: &Value, what: &str) {
    assert_eq!(reply["type"], "MutationResponse", "{what}: {reply}");
    assert_eq!(reply["success"], false, "{what}: {reply}");
    assert_eq!(
        reply["result"]["issue"][0]["code"], "forbidden",
        "{what}: {reply}"
    );
}

/// A server that already holds the Patient `p1` and an Observation about them.
async fn seeded(config: crate::ServerConfig) -> axum::Router {
    let (db, catalog, store) = memory();
    {
        let loaded = catalog.read().unwrap();
        for resource in [
            patient("p1"),
            json!({"resourceType": "Observation", "id": "o1", "status": "final",
                   "code": {"text": "pulse"}, "subject": {"reference": "Patient/p1"}}),
        ] {
            refhir_fhir::import_resource(&db, &loaded, &resource).unwrap();
        }
    }
    crate::app_with(db, catalog, store, config)
}

fn smart(tokens: &[(&str, &[&str], Option<&str>)]) -> crate::ServerConfig {
    let smart = SmartStore::with_defaults();
    for (token, scopes, patient) in tokens {
        smart.install_token(token, scopes, *patient);
    }
    crate::ServerConfig {
        auth: true,
        smart_demo_login: true,
        smart: Some(Arc::new(smart)),
        ..Default::default()
    }
}

/// What the server holds, whoever wrote it: every version there is.
async fn versions(app: &axum::Router) -> Value {
    let history = send(app, "GET", "/_history", None, None).await;
    assert_eq!(history.status, StatusCode::OK, "{}", history.body);
    history.body["entry"].clone()
}

#[tokio::test]
async fn a_connection_that_may_read_is_refused_every_write() {
    let app = seeded(Default::default()).await;
    let url = format!("ws://{}/sync", serve(app.clone()).await);
    let before = versions(&app).await;
    let mut socket = open(&url, &[READ], None).await.unwrap();

    // It reads, by a mutation's name or a live query's.
    let read = mutate(&mut socket, "Patient/read", json!({"id": "p1"})).await;
    assert_eq!(read["success"], true, "{read}");
    assert_eq!(read["result"]["id"], "p1");
    let batch = |entries: Value| json!({"resource": {"resourceType": "Bundle", "type": "batch", "entry": entries}});
    let get = json!({"request": {"method": "GET", "url": "Patient/p1"}});
    let post = json!({"request": {"method": "POST", "url": "Patient"}, "resource": patient("b")});
    let reads = mutate(&mut socket, "Bundle/batch", batch(json!([get]))).await;
    assert_eq!(reads["success"], true, "{reads}");
    assert_eq!(reads["result"]["entry"][0]["resource"]["id"], "p1");

    // Every way there is to write.
    let tag = json!({"resourceType": "Parameters", "parameter": [
        {"name": "meta", "valueMeta": {"tag": [{"system": "urn:t", "code": "x"}]}}]});
    let active = json!([{"op": "replace", "path": "/active", "value": false}]);
    let lowercase = json!({"request": {"method": "post", "url": "Patient"},
                           "resource": patient("b")});
    let unnamed = json!({"resource": patient("b")});
    let transaction = json!({"resource": {"resourceType": "Bundle", "type": "transaction",
                                          "entry": [post]}});
    let writes = [
        ("Patient/create", json!({"resource": patient("n1")})),
        (
            "Patient/update",
            json!({"id": "p1", "resource": patient("p1")}),
        ),
        (
            "Patient/update",
            json!({"id": "n2", "resource": patient("n2")}),
        ),
        ("Patient/patch", json!({"id": "p1", "patch": active})),
        ("Patient/delete", json!({"id": "p1"})),
        (
            "Patient/conditional-create",
            json!({"resource": patient("n3"), "ifNoneExist": "family=Nobody"}),
        ),
        (
            "Patient/conditional-update",
            json!({"resource": patient("n4"), "query": "family=Nobody"}),
        ),
        ("Patient/conditional-delete", json!({"query": "family=Ann"})),
        ("Patient/$meta-add", json!({"id": "p1", "resource": tag})),
        ("Patient/$meta-delete", json!({"id": "p1", "resource": tag})),
        ("Bundle/transaction", transaction.clone()),
        // The Bundle itself as the arguments.
        ("Bundle/transaction", transaction["resource"].clone()),
        ("Bundle/batch", batch(json!([post]))),
        // One write among reads, and a write that is not spelled as one.
        ("Bundle/batch", batch(json!([get, post, get]))),
        ("Bundle/batch", batch(json!([lowercase]))),
        ("Bundle/batch", batch(json!([unnamed]))),
        ("ImplementationGuide/$install", json!({"name": "x"})),
        // Names the table of operations does not know, whatever they would do.
        (
            "Claim/$submit",
            json!({"resource": {"resourceType": "Claim"}}),
        ),
        ("Patient/frobnicate", json!({"id": "p1"})),
        ("Patient/Create", json!({"resource": patient("n5")})),
        ("Patient", json!({"resource": patient("n6")})),
        // What a client says of its own scopes is not the server's word.
        (
            "Patient/create",
            json!({"resource": patient("n7"), "_readScopes": ["system/*.cruds"]}),
        ),
    ];
    for (path, args) in writes {
        let reply = mutate(&mut socket, path, args).await;
        assert_forbidden(&reply, path);
    }

    // A live query is still told of what others write, and a write is not one.
    add(
        &mut socket,
        0,
        1,
        "Patient/search",
        json!({"active": "true"}),
    )
    .await;
    let first = next_json(&mut socket).await;
    assert_eq!(first["modifications"][0]["value"]["total"], 1, "{first}");
    add(
        &mut socket,
        1,
        2,
        "Patient/create",
        json!({"resource": patient("n8")}),
    )
    .await;
    let refused = next_json(&mut socket).await;
    assert_eq!(
        refused["modifications"][0]["type"], "QueryFailed",
        "{refused}"
    );
    assert_eq!(versions(&app).await, before, "a refused write was stored");

    // Without the header a connection does what it did before there was one.
    let (mut open, _) = connect(&url).await;
    let written = mutate(
        &mut open,
        "Patient/create",
        json!({"resource": patient("w")}),
    )
    .await;
    assert_eq!(written["success"], true, "{written}");
    let pushed = next_json(&mut socket).await;
    assert_eq!(pushed["modifications"][0]["value"]["total"], 2, "{pushed}");
}

#[tokio::test]
async fn a_message_that_can_be_read_two_ways_does_not_write() {
    // A gateway that takes the first of two keys and a server that takes the last do not agree on
    // what the message asks. Here nobody has to agree: what the server runs is what it checked.
    let app = seeded(Default::default()).await;
    let url = format!("ws://{}/sync", serve(app.clone()).await);
    let before = versions(&app).await;
    let resource = patient("d1");
    let args = json!({"resource": resource, "id": "p1"});
    let entry = |method: &str| {
        format!(r#"{{"request": {{{method}, "url": "Patient/p1"}}, "resource": {resource}}}"#)
    };
    let (delete, get) = (r#""method": "DELETE""#, r#""method": "GET""#);
    let batch = |entry: String| {
        format!(
            r#"{{"type": "Mutation", "requestId": 7, "udfPath": "Bundle/batch", "args":
                {{"resource": {{"resourceType": "Bundle", "type": "batch", "entry": [{entry}]}}}}}}"#
        )
    };
    let read = r#""udfPath": "Patient/read""#;
    let create = r#""udfPath": "Patient/create""#;
    for text in [
        format!(r#"{{"type": "Mutation", "requestId": 7, {read}, {create}, "args": {args}}}"#),
        format!(r#"{{"type": "Mutation", "requestId": 7, {create}, {read}, "args": {args}}}"#),
        format!(
            r#"{{"type": "ModifyQuerySet", "type": "Mutation", "requestId": 7, {create},
                "baseVersion": 0, "newVersion": 1, "modifications": [], "args": {args}}}"#
        ),
        format!(
            r#"{{"type": "Mutation", "type": "ModifyQuerySet", "requestId": 7, {create},
                "baseVersion": 0, "newVersion": 1, "modifications": [], "args": {args}}}"#
        ),
        batch(entry(&format!("{delete}, {get}"))),
        batch(entry(&format!("{get}, {delete}"))),
    ] {
        let mut socket = open(&url, &[READ], None).await.unwrap();
        // Refused, fatal, or answered as the read that one of the two keys names.
        say(&mut socket, text.clone()).await;
        assert_eq!(versions(&app).await, before, "it wrote: {text}");
    }
}

#[tokio::test]
async fn an_access_that_is_not_understood_is_refused_and_not_ignored() {
    let app = seeded(Default::default()).await;
    let url = format!("ws://{}/sync", serve(app.clone()).await);
    for access in [
        &["read"][..],
        &[""],
        &["system/*.rs everything"],
        &["patient/*.rs"],
        // A client's own beside the gateway's.
        &[READ, "system/*.cruds"],
        &["system/*.cruds", READ],
    ] {
        match open(&url, access, None).await {
            Err(Error::Http(response)) => assert_eq!(response.status(), 400, "{access:?}"),
            Err(other) => panic!("{access:?}: {other}"),
            Ok(_) => panic!("{access:?} opened a socket"),
        }
    }
    let refused = send_text(&app, "GET", "/Patient/p1", "", &[(ACCESS_HEADER, "read")]).await;
    assert_eq!(refused.0, StatusCode::BAD_REQUEST, "{}", refused.1);
    assert!(refused.1.contains("X-Refhir-Access"), "{}", refused.1);
}

#[tokio::test]
async fn an_access_names_the_types_a_connection_reaches() {
    let app = seeded(Default::default()).await;
    let url = format!("ws://{}/sync", serve(app.clone()).await);
    let access = "system/Patient.cruds system/Practitioner.rs";
    let mut socket = open(&url, &[access], None).await.unwrap();
    let created = mutate(
        &mut socket,
        "Patient/create",
        json!({"resource": patient("a")}),
    )
    .await;
    assert_eq!(created["success"], true, "{created}");
    for (path, args) in [
        ("Observation/read", json!({"id": "o1"})),
        ("Observation/search", json!({})),
        ("system/history", json!({})),
        // Searching by what an Observation says would tell of it.
        (
            "Patient/search",
            json!({"_has:Observation:subject:code": "pulse"}),
        ),
        (
            "Practitioner/create",
            json!({"resource": {"resourceType": "Practitioner"}}),
        ),
    ] {
        assert_forbidden(&mutate(&mut socket, path, args).await, path);
    }
    // What is included beside a match is left out, as it is for a token.
    let args = json!({"_id": "p1", "_revinclude": "Observation:subject"});
    let found = mutate(&mut socket, "Patient/search", args).await;
    let entries = found["result"]["entry"].as_array().unwrap();
    assert_eq!(entries.len(), 1, "{found}");
    assert_eq!(entries[0]["resource"]["id"], "p1", "{found}");

    // All of the scopes there are do not make a caller someone who signed in.
    let mut all = open(&url, &["system/*.cruds"], None).await.unwrap();
    let install = mutate(
        &mut all,
        "ImplementationGuide/$install",
        json!({"name": "x"}),
    )
    .await;
    assert_forbidden(&install, "$install");
}

#[tokio::test]
async fn with_smart_on_an_access_takes_away_from_the_token_and_adds_nothing() {
    let app = seeded(smart(&[
        ("writer", &["user/*.cruds"], None),
        ("reader", &["user/Patient.rs"], None),
        // Its patient scope only writes, so holding it to reads leaves the user scope alone.
        (
            "p2",
            &["patient/Patient.cud", "user/Patient.rs"],
            Some("p2"),
        ),
        // One for a patient that it does not name is refused everything, with the header too.
        ("nobody", &["patient/Patient.cud", "user/Patient.rs"], None),
    ]))
    .await;
    let url = format!("ws://{}/sync", serve(app.clone()).await);
    let create = json!({"resource": patient("n1")});
    let update = json!({"id": "p1", "resource": patient("p1")});

    let mut held = open(&url, &[READ], Some("writer")).await.unwrap();
    let read = mutate(&mut held, "Observation/read", json!({"id": "o1"})).await;
    assert_eq!(read["success"], true, "{read}");
    assert_forbidden(
        &mutate(&mut held, "Patient/create", create.clone()).await,
        "a writer held to reads",
    );

    // The header is not a token, and does not add to one.
    match open(&url, &["system/*.cruds"], None).await {
        Err(Error::Http(response)) => assert_eq!(response.status(), 401),
        other => panic!("opened without a token: {:?}", other.map(|_| ())),
    }
    let mut widened = open(&url, &["system/*.cruds"], Some("reader"))
        .await
        .unwrap();
    for (path, args) in [
        ("Patient/create", create.clone()),
        ("Patient/update", update),
        ("Observation/read", json!({"id": "o1"})),
    ] {
        assert_forbidden(&mutate(&mut widened, path, args).await, path);
    }

    // A token bound to one patient stays bound, whichever of its scopes are left.
    let mut bound = open(&url, &[READ], Some("p2")).await.unwrap();
    let other = mutate(&mut bound, "Patient/read", json!({"id": "p1"})).await;
    assert_forbidden(&other, "another patient");
    let found = mutate(&mut bound, "Patient/search", json!({})).await;
    assert_eq!(found["result"]["total"], 0, "{found}");
    let over_rest = send_text(
        &app,
        "GET",
        "/Patient/p1",
        "",
        &[(ACCESS_HEADER, READ), ("authorization", "Bearer p2")],
    )
    .await;
    assert_eq!(over_rest.0, StatusCode::FORBIDDEN, "{}", over_rest.1);

    for access in [&[][..], &[READ]] {
        let mut unbound = open(&url, access, Some("nobody")).await.unwrap();
        let read = mutate(&mut unbound, "Patient/read", json!({"id": "p1"})).await;
        assert_forbidden(&read, "a patient scope with no patient");
        let mut headers = vec![("authorization", "Bearer nobody")];
        headers.extend(access.iter().map(|access| (ACCESS_HEADER, *access)));
        let over_rest = send_text(&app, "GET", "/Patient/p1", "", &headers).await;
        assert_eq!(over_rest.0, StatusCode::FORBIDDEN, "{}", over_rest.1);
    }

    // Nothing left is a refusal of each operation, and not of the token.
    let mut nothing = open(&url, &["system/Observation.rs"], Some("reader"))
        .await
        .unwrap();
    assert_forbidden(
        &mutate(&mut nothing, "Patient/read", json!({"id": "p1"})).await,
        "nothing left",
    );
}

#[tokio::test]
async fn a_request_is_held_to_its_access_as_a_connection_is() {
    let app = seeded(crate::ServerConfig {
        export_dir: std::env::temp_dir()
            .join(format!("refhir-access-{}", std::process::id()))
            .display()
            .to_string(),
        mcp: crate::McpConfig {
            writes: true,
            write_types: vec!["Patient".into()],
            ..Default::default()
        },
        ..Default::default()
    })
    .await;
    let before = versions(&app).await;
    let json_type = ("content-type", "application/fhir+json");
    let call = |access: &'static str, method: &'static str, uri: String, body: String| {
        let app = app.clone();
        async move {
            let headers = [(ACCESS_HEADER, access), json_type];
            send_text(&app, method, &uri, &body, &headers).await
        }
    };
    for uri in ["/Patient/p1", "/Patient?active=true", "/_history"] {
        let read = call(READ, "GET", uri.into(), String::new()).await;
        assert_eq!(read.0, StatusCode::OK, "{uri}: {}", read.1);
    }
    let resource = patient("p1").to_string();
    let bundle = |kind: &str| {
        json!({"resourceType": "Bundle", "type": kind, "entry": [
            {"request": {"method": "POST", "url": "Patient"}, "resource": patient("b")}]})
        .to_string()
    };
    let mutation = json!({"query": "mutation { PatientDelete(id: \"p1\") { id } }"}).to_string();
    for (method, uri, body) in [
        ("POST", "/Patient", resource.clone()),
        ("PUT", "/Patient/p1", resource.clone()),
        ("PATCH", "/Patient/p1", "[]".into()),
        ("DELETE", "/Patient/p1", String::new()),
        ("DELETE", "/Patient?family=Ann", String::new()),
        ("POST", "/Patient/p1/$meta", resource.clone()),
        (
            "POST",
            "/Claim/$submit",
            json!({"resourceType": "Claim"}).to_string(),
        ),
        ("POST", "/", bundle("transaction")),
        ("POST", "/", bundle("batch")),
        ("POST", "/graphql", mutation),
    ] {
        let refused = call(READ, method, uri.into(), body).await;
        assert_eq!(
            refused.0,
            StatusCode::FORBIDDEN,
            "{method} {uri}: {}",
            refused.1
        );
    }
    assert_eq!(versions(&app).await, before, "a refused write was stored");

    // The types hold too, through whatever reaches another.
    let patients = "system/Patient.rs";
    for uri in [
        "/Observation/o1",
        "/_history",
        "/Patient?_has:Observation:subject:code=pulse",
    ] {
        let refused = call(patients, "GET", uri.into(), String::new()).await;
        assert_eq!(refused.0, StatusCode::FORBIDDEN, "{uri}: {}", refused.1);
    }
    let included = "/Patient?_id=p1&_revinclude=Observation:subject";
    let found = call(patients, "GET", included.into(), String::new()).await;
    assert_eq!(found.0, StatusCode::OK, "{}", found.1);
    assert!(!found.1.to_string().contains("pulse"), "{}", found.1);

    // An export holds what its caller may read, and one that holds more is not given to them.
    let started = crate::tests::send(&app, "POST", "/$export", None, None).await;
    assert_eq!(started.status, StatusCode::ACCEPTED, "{}", started.body);
    let whole = started.location.expect("where the export is polled");
    let whole = whole[whole.find("/export/").unwrap()..].to_string();
    let theirs = call(patients, "GET", whole.clone(), String::new()).await;
    assert_eq!(theirs.0, StatusCode::NOT_FOUND, "{}", theirs.1);
    assert_eq!(
        send(&app, "GET", &whole, None, None).await.status,
        StatusCode::OK
    );

    // MCP offers a caller the tools they may use.
    let tools = |access: Option<&'static str>| {
        let app = app.clone();
        async move {
            let mut headers = vec![
                ("accept", "application/json, text/event-stream"),
                ("content-type", "application/json"),
            ];
            headers.extend(access.map(|access| (ACCESS_HEADER, access)));
            let open = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
                "protocolVersion": "2025-11-25", "capabilities": {},
                "clientInfo": {"name": "test", "version": "1"}}});
            let mut request = axum::http::Request::builder().method("POST").uri("/mcp");
            for (name, value) in &headers {
                request = request.header(*name, *value);
            }
            let opened = tower::ServiceExt::oneshot(
                app.clone(),
                request
                    .body(axum::body::Body::from(open.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
            let session = opened.headers()["mcp-session-id"]
                .to_str()
                .unwrap()
                .to_string();
            headers.push(("mcp-session-id", &session));
            headers.push(("mcp-protocol-version", "2025-11-25"));
            let list = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}});
            send_text(&app, "POST", "/mcp", &list.to_string(), &headers)
                .await
                .1
        }
    };
    assert!(tools(None).await.contains("fhir_create"));
    let held = tools(Some(READ)).await;
    assert!(held.contains("fhir_read"), "{held}");
    assert!(!held.contains("fhir_create"), "{held}");
}

/// What a caller is held to is put on the arguments of an operation, so arguments with no place
/// for it are refused: `Observation/history` would otherwise answer with every Observation.
#[tokio::test]
async fn arguments_that_cannot_carry_the_limits_are_refused() {
    let part: &[&str] = &["user/Observation.rs?status=amended"];
    let app = seeded(smart(&[("part", part, None)])).await;
    let url = format!("ws://{}/sync", serve(app).await);
    let mut socket = open(&url, &[], Some("part")).await.unwrap();
    for args in [json!({}), json!([]), json!("x"), Value::Null, json!(1)] {
        let reply = mutate(&mut socket, "Observation/history", args.clone()).await;
        assert_forbidden(&reply, &format!("history with {args}"));
        assert!(!reply.to_string().contains("pulse"), "{reply}");
    }
}
