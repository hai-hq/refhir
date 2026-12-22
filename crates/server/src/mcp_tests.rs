//! The MCP endpoint: its tools, a read-only connection, the guarded writes and their basis, a
//! connection held to the de-identified view, sessions bound to their caller, and a subscribed
//! resource told of a change.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use futures_util::StreamExt;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::deidentify_tests::{assert_nothing_identifying, seeded};
use crate::tests::send;

/// A connection to `/mcp`, as a client holds it.
struct Client {
    app: axum::Router,
    token: Option<String>,
    session: Option<String>,
    next_id: u64,
}

struct Answer {
    status: StatusCode,
    headers: axum::http::HeaderMap,
    body: Value,
}

impl Client {
    fn new(app: &axum::Router, token: Option<&str>) -> Client {
        Client {
            app: app.clone(),
            token: token.map(str::to_string),
            session: None,
            next_id: 1,
        }
    }

    fn request(&self, method: &str, uri: &str) -> axum::http::request::Builder {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header("accept", "application/json, text/event-stream")
            .header("content-type", "application/json");
        if let Some(token) = &self.token {
            builder = builder.header("authorization", format!("Bearer {token}"));
        }
        if let Some(session) = &self.session {
            builder = builder
                .header("mcp-session-id", session)
                .header("mcp-protocol-version", "2025-11-25");
        }
        builder
    }

    async fn post(&mut self, uri: &str, method: &str, params: Value) -> Answer {
        let id = self.next_id;
        self.next_id += 1;
        let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let request = self
            .request("POST", uri)
            .body(Body::from(message.to_string()))
            .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        Answer {
            status,
            headers,
            body: serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        }
    }

    /// Open a session; `query` is what follows `/mcp` (`?_deidentify=true`).
    async fn initialize(&mut self, query: &str) -> Answer {
        let answer = self
            .post(
                &format!("/mcp{query}"),
                "initialize",
                json!({
                    "protocolVersion": "2025-11-25",
                    "capabilities": {},
                    "clientInfo": {"name": "test", "version": "1"}
                }),
            )
            .await;
        if let Some(session) = answer.headers.get("mcp-session-id") {
            self.session = Some(session.to_str().unwrap().to_string());
        }
        answer
    }

    async fn call(&mut self, method: &str, params: Value) -> Value {
        let answer = self.post("/mcp", method, params).await;
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
        answer.body
    }

    /// A tool's result (`isError` may be true), or the JSON-RPC error.
    async fn tool(&mut self, name: &str, arguments: Value) -> Value {
        let body = self
            .call("tools/call", json!({"name": name, "arguments": arguments}))
            .await;
        if body.get("error").is_some() {
            return body;
        }
        body["result"].clone()
    }

    async fn tool_names(&mut self) -> Vec<String> {
        let body = self.call("tools/list", json!({})).await;
        body["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap().to_string())
            .collect()
    }
}

fn writes_on(types: &[&str]) -> crate::ServerConfig {
    crate::ServerConfig {
        mcp: crate::McpConfig {
            writes: true,
            write_types: types.iter().map(|name| name.to_string()).collect(),
            ..Default::default()
        },
        ..Default::default()
    }
}

fn diagnostics(result: &Value) -> String {
    result["structuredContent"]["outcome"]["issue"][0]["diagnostics"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

fn new_observation() -> Value {
    json!({
        "resourceType": "Observation",
        "status": "final",
        "code": {"coding": [{"system": "http://loinc.org", "code": "8462-4"}]},
        "subject": {"reference": "Patient/p1"},
        "valueQuantity": {
            "value": 88,
            "unit": "mmHg",
            "system": "http://unitsofmeasure.org",
            "code": "mm[Hg]"
        }
    })
}

#[tokio::test]
async fn a_session_opens_and_reads_return_the_basis_they_rest_on() {
    let (app, _db) = seeded(Default::default()).await;
    let mut client = Client::new(&app, None);
    let opened = client.initialize("").await;
    assert_eq!(opened.status, StatusCode::OK, "{}", opened.body);
    assert_eq!(opened.body["result"]["protocolVersion"], "2025-11-25");
    assert!(client.session.is_some(), "the session id is in a header");

    let read = client
        .tool("fhir_read", json!({"resourceType": "Patient", "id": "p1"}))
        .await;
    assert_eq!(read["isError"], false, "{read}");
    assert_eq!(
        read["structuredContent"]["result"]["name"][0]["family"],
        "Quixote"
    );
    assert_eq!(read["structuredContent"]["basis"], json!(["Patient/p1@1"]));
    let text = read["content"][1]["text"].as_str().unwrap();
    assert_eq!(text, "basis: Patient/p1@1");

    let search = client
        .tool(
            "fhir_search",
            json!({"resourceType": "Observation", "query": "patient=p1"}),
        )
        .await;
    assert_eq!(
        search["structuredContent"]["result"]["total"], 1,
        "{search}"
    );
    let observation_basis = search["structuredContent"]["basis"].clone();
    let observation_version = search["structuredContent"]["result"]["entry"][0]["resource"]["meta"]
        ["versionId"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        observation_basis,
        json!([format!("Observation/o1@{observation_version}")])
    );

    let everything = client
        .tool(
            "fhir_everything",
            json!({"resourceType": "Patient", "id": "p1"}),
        )
        .await;
    let basis = everything["structuredContent"]["basis"].as_array().unwrap();
    assert!(basis.contains(&json!("Patient/p1@1")), "{everything}");
    assert!(basis.contains(&observation_basis[0]), "{everything}");

    let resource = client
        .call("resources/read", json!({"uri": "fhir://Patient/p1"}))
        .await;
    let contents = &resource["result"]["contents"][0];
    assert_eq!(contents["uri"], "fhir://Patient/p1", "{resource}");
    let text: Value = serde_json::from_str(contents["text"].as_str().unwrap()).unwrap();
    assert_eq!(text["id"], "p1");

    // A message without the session is refused, and so is one after it is ended.
    let mut stranger = Client::new(&app, None);
    let refused = stranger.post("/mcp", "tools/list", json!({})).await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST);
    let ended = app
        .clone()
        .oneshot(
            client
                .request("DELETE", "/mcp")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ended.status(), StatusCode::NO_CONTENT);
    let gone = client.post("/mcp", "tools/list", json!({})).await;
    assert_eq!(gone.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_read_only_connection_cannot_write() {
    let (app, _db) = seeded(Default::default()).await;
    let mut client = Client::new(&app, None);
    client.initialize("").await;
    let names = client.tool_names().await;
    assert_eq!(names, ["fhir_read", "fhir_search", "fhir_everything"]);
    let refused = client
        .tool(
            "fhir_create",
            json!({"resource": new_observation(), "basis": []}),
        )
        .await;
    assert_eq!(refused["error"]["code"], -32602, "{refused}");
    let stored = send(&app, "GET", "/Observation", None, None).await;
    assert_eq!(stored.body["total"], 1);
}

#[tokio::test]
async fn write_tools_say_they_need_approval_and_refuse_a_type_outside_the_list() {
    let (app, _db) = seeded(writes_on(&["Observation"])).await;
    let mut client = Client::new(&app, None);
    client.initialize("").await;
    let tools = client.call("tools/list", json!({})).await;
    let create = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "fhir_create")
        .cloned()
        .expect("a create tool");
    assert_eq!(create["_meta"]["io.refhir/requiresApproval"], true);
    assert_eq!(create["annotations"]["readOnlyHint"], false);
    assert!(create["description"]
        .as_str()
        .unwrap()
        .contains("Observation"));
    let required = create["inputSchema"]["required"].as_array().unwrap();
    assert!(required.contains(&json!("basis")), "{create}");

    let patient = json!({"resourceType": "Patient", "active": true});
    let refused = client
        .tool("fhir_create", json!({"resource": patient, "basis": []}))
        .await;
    assert_eq!(refused["isError"], true, "{refused}");
    assert!(
        diagnostics(&refused).contains("only Observation"),
        "{refused}"
    );
    let patients = send(&app, "GET", "/Patient", None, None).await;
    assert_eq!(patients.body["total"], 1, "no patient was added");
}

#[tokio::test]
async fn a_dry_run_validates_and_stores_nothing() {
    let (app, _db) = seeded(writes_on(&["Observation"])).await;
    let mut client = Client::new(&app, None);
    client.initialize("").await;
    let checked = client
        .tool(
            "fhir_create",
            json!({"resource": new_observation(), "dryRun": true}),
        )
        .await;
    assert_eq!(checked["isError"], false, "{checked}");
    assert_eq!(checked["structuredContent"]["stored"], false);

    let mut invalid = new_observation();
    invalid["status"] = json!("not-a-status");
    let failed = client
        .tool("fhir_create", json!({"resource": invalid, "dryRun": true}))
        .await;
    assert_eq!(failed["isError"], true, "{failed}");

    let stored = send(&app, "GET", "/Observation", None, None).await;
    assert_eq!(stored.body["total"], 1, "a dry run stores nothing");
}

#[tokio::test]
async fn an_accepted_write_is_labelled_and_has_a_provenance_naming_the_connection() {
    let (app, _db) = seeded(writes_on(&["Observation"])).await;
    let mut client = Client::new(&app, None);
    client.initialize("").await;
    let session = client.session.clone().unwrap();
    let created = client
        .tool(
            "fhir_create",
            json!({"resource": new_observation(), "basis": ["Patient/p1@1"]}),
        )
        .await;
    assert_eq!(created["isError"], false, "{created}");
    let resource = &created["structuredContent"]["result"];
    let id = resource["id"].as_str().unwrap();
    let security = resource["meta"]["security"].as_array().unwrap();
    assert!(
        security.iter().any(|coding| coding["code"] == "AIAST"),
        "{resource}"
    );

    let stored = send(&app, "GET", &format!("/Observation/{id}"), None, None).await;
    assert!(stored.body["meta"]["security"]
        .as_array()
        .unwrap()
        .iter()
        .any(|coding| coding["code"] == "AIAST"));
    let provenance = send(
        &app,
        "GET",
        &format!("/Provenance?target=Observation/{id}"),
        None,
        None,
    )
    .await;
    assert_eq!(provenance.body["total"], 1, "{}", provenance.body);
    let record = &provenance.body["entry"][0]["resource"];
    assert_eq!(
        record["agent"][0]["who"]["identifier"]["value"],
        format!("urn:uuid:{session}")
    );
    assert_eq!(
        record["activity"]["coding"][0]["code"], "CREATE",
        "{record}"
    );
}

#[tokio::test]
async fn a_write_on_a_basis_that_changed_is_refused_and_says_what_changed() {
    let (app, _db) = seeded(writes_on(&["Observation"])).await;
    let mut client = Client::new(&app, None);
    client.initialize("").await;
    let read = client
        .tool(
            "fhir_read",
            json!({"resourceType": "Observation", "id": "o1"}),
        )
        .await;
    let mut observation = read["structuredContent"]["result"].clone();
    observation["valueQuantity"]["value"] = json!(150);
    let read_observation = read["structuredContent"]["basis"][0].clone();
    let patient_read = client
        .tool("fhir_read", json!({"resourceType": "Patient", "id": "p1"}))
        .await;
    let read_patient = patient_read["structuredContent"]["basis"][0].clone();
    let basis = json!([read_patient, read_observation]);

    // Without a basis, and with one that does not name the resource changed: refused.
    let missing = client
        .tool("fhir_update", json!({"resource": observation}))
        .await;
    assert_eq!(missing["isError"], true, "{missing}");
    assert!(diagnostics(&missing).contains("basis is required"));
    let unnamed = client
        .tool(
            "fhir_update",
            json!({"resource": observation, "basis": [read_patient]}),
        )
        .await;
    assert!(
        diagnostics(&unnamed).contains("Observation/o1"),
        "{unnamed}"
    );

    // Someone changes the patient after the read: the update and a create resting on it fail.
    let mut patient = send(&app, "GET", "/Patient/p1", None, None).await.body;
    patient["active"] = json!(false);
    let changed = send(&app, "PUT", "/Patient/p1", Some(patient), None).await;
    assert!(changed.status.is_success());
    let now_patient = format!(
        "Patient/p1@{}",
        changed.body["meta"]["versionId"].as_str().unwrap()
    );
    let stale = client
        .tool(
            "fhir_update",
            json!({"resource": observation, "basis": basis}),
        )
        .await;
    assert_eq!(stale["isError"], true, "{stale}");
    let why = diagnostics(&stale);
    assert!(why.contains("Patient/p1 is at version"), "{why}");
    assert!(
        !why.contains("Observation/o1"),
        "only what changed is named: {why}"
    );
    let stale_create = client
        .tool(
            "fhir_create",
            json!({"resource": new_observation(), "basis": [read_patient]}),
        )
        .await;
    assert_eq!(stale_create["isError"], true, "{stale_create}");
    let stored = send(&app, "GET", "/Observation/o1", None, None).await;
    assert_eq!(
        stored.body["valueQuantity"]["value"], 142,
        "nothing was written"
    );
    assert_eq!(
        send(&app, "GET", "/Observation", None, None).await.body["total"],
        1
    );

    // On what is there now, it goes through.
    let current = client
        .tool(
            "fhir_update",
            json!({"resource": observation, "basis": [now_patient, read_observation]}),
        )
        .await;
    assert_eq!(current["isError"], false, "{current}");
    let updated = current["structuredContent"]["basis"][0].clone();
    assert_ne!(updated, read_observation);
    let deleted = client
        .tool(
            "fhir_delete",
            json!({"resourceType": "Observation", "id": "o1", "basis": [read_observation]}),
        )
        .await;
    assert_eq!(
        deleted["isError"], true,
        "the delete rests on a version replaced since"
    );
    let deleted = client
        .tool(
            "fhir_delete",
            json!({"resourceType": "Observation", "id": "o1", "basis": [updated]}),
        )
        .await;
    assert_eq!(deleted["isError"], false, "{deleted}");
}

#[tokio::test]
async fn a_basis_may_be_left_off_where_the_server_allows_it() {
    let mut config = writes_on(&["Observation"]);
    config.mcp.require_basis = false;
    let (app, _db) = seeded(config).await;
    let mut client = Client::new(&app, None);
    client.initialize("").await;
    let tools = client.call("tools/list", json!({})).await;
    let create = &tools["result"]["tools"][3];
    assert_eq!(create["name"], "fhir_create");
    assert!(!create["inputSchema"]["required"]
        .as_array()
        .unwrap()
        .contains(&json!("basis")));
    let created = client
        .tool("fhir_create", json!({"resource": new_observation()}))
        .await;
    assert_eq!(created["isError"], false, "{created}");
}

fn tokens() -> Arc<crate::auth::SmartStore> {
    let smart = Arc::new(crate::auth::SmartStore::with_defaults());
    smart.install_client_token("alpha", "full", &["system/*.cruds"], None, u64::MAX);
    smart.install_client_token(
        "alpha",
        "deid",
        &["system/*.cruds", refhir_fhir::DEIDENTIFIED_SCOPE],
        None,
        u64::MAX,
    );
    smart.install_client_token("beta", "other", &["system/*.cruds"], None, u64::MAX);
    smart.install_client_token("gamma", "reader", &["system/*.rs"], None, u64::MAX);
    smart
}

fn with_auth(mut config: crate::ServerConfig) -> crate::ServerConfig {
    config.auth = true;
    config.smart = Some(tokens());
    config
}

#[tokio::test]
async fn a_connection_held_to_the_view_sees_only_the_view() {
    let (app, _db) = seeded(with_auth(Default::default())).await;
    let mut client = Client::new(&app, Some("deid"));
    let opened = client.initialize("").await;
    assert!(opened.body["result"]["instructions"]
        .as_str()
        .unwrap()
        .contains("de-identified"));
    let read = client
        .tool("fhir_read", json!({"resourceType": "Patient", "id": "p1"}))
        .await;
    assert_eq!(read["isError"], false, "{read}");
    assert_nothing_identifying(&read);
    let everything = client
        .tool(
            "fhir_everything",
            json!({"resourceType": "Patient", "id": "p1"}),
        )
        .await;
    assert_eq!(everything["isError"], false, "{everything}");
    assert_nothing_identifying(&everything);
    let resource = client
        .call(
            "resources/read",
            json!({"uri": "fhir://Observation?patient=p1"}),
        )
        .await;
    assert_nothing_identifying(&resource);
    let refused = client
        .tool(
            "fhir_search",
            json!({"resourceType": "Patient", "query": "name=Quixote"}),
        )
        .await;
    assert_eq!(refused["isError"], true, "{refused}");

    // A full token may ask for the view too; it then sees nothing more.
    let mut chosen = Client::new(&app, Some("full"));
    chosen.initialize("?_deidentify=true").await;
    let read = chosen
        .tool("fhir_read", json!({"resourceType": "Patient", "id": "p1"}))
        .await;
    assert_nothing_identifying(&read);
    let mut full = Client::new(&app, Some("full"));
    full.initialize("").await;
    let read = full
        .tool("fhir_read", json!({"resourceType": "Patient", "id": "p1"}))
        .await;
    assert_eq!(
        read["structuredContent"]["result"]["name"][0]["family"],
        "Quixote"
    );
}

#[tokio::test]
async fn a_session_belongs_to_the_caller_that_opened_it() {
    let (app, _db) = seeded(with_auth(writes_on(&["Observation"]))).await;

    let mut anonymous = Client::new(&app, None);
    let refused = anonymous.initialize("").await;
    assert_eq!(refused.status, StatusCode::UNAUTHORIZED);
    let challenge = refused.headers["www-authenticate"].to_str().unwrap();
    assert!(
        challenge.contains("resource_metadata=") && challenge.contains("oauth-protected-resource"),
        "{challenge}"
    );
    let metadata = send(
        &app,
        "GET",
        "/.well-known/oauth-protected-resource",
        None,
        None,
    )
    .await;
    assert!(metadata.body["resource"]
        .as_str()
        .unwrap()
        .ends_with("/mcp"));

    let mut owner = Client::new(&app, Some("full"));
    owner.initialize("").await;
    let mut other = Client::new(&app, Some("other"));
    other.session = owner.session.clone();
    let taken = other.post("/mcp", "tools/list", json!({})).await;
    assert_eq!(taken.status, StatusCode::NOT_FOUND);

    // A token that may only read is offered no write tool, even where writes are on.
    let mut reader = Client::new(&app, Some("reader"));
    reader.initialize("").await;
    assert_eq!(
        reader.tool_names().await,
        ["fhir_read", "fhir_search", "fhir_everything"]
    );
    assert!(owner
        .tool_names()
        .await
        .contains(&"fhir_create".to_string()));
}

const DISCOVERY: [&str; 4] = [
    "/.well-known/oauth-protected-resource",
    "/.well-known/oauth-protected-resource/mcp",
    "/.well-known/oauth-authorization-server",
    "/.well-known/smart-configuration",
];

#[tokio::test]
async fn without_smart_no_authorization_server_is_named() {
    let (app, _db) = seeded(writes_on(&[])).await;
    for path in DISCOVERY {
        let found = send(&app, "GET", path, None, None).await;
        assert_eq!(
            found.status,
            StatusCode::NOT_FOUND,
            "{path}: {}",
            found.body
        );
    }
    let metadata = send(&app, "GET", "/metadata", None, None).await;
    assert!(
        metadata.body["rest"][0].get("security").is_none(),
        "{}",
        metadata.body
    );
    let mut anonymous = Client::new(&app, None);
    assert_eq!(anonymous.initialize("").await.status, StatusCode::OK);

    let (app, _db) = seeded(with_auth(writes_on(&[]))).await;
    for path in DISCOVERY {
        let found = send(&app, "GET", path, None, None).await;
        assert_eq!(found.status, StatusCode::OK, "{path}: {}", found.body);
    }
}

#[tokio::test]
async fn a_subscribed_resource_is_announced_when_it_changes() {
    let (app, _db) = seeded(Default::default()).await;
    let mut client = Client::new(&app, None);
    client.initialize("").await;
    let uri = "fhir://Observation?patient=p1";
    let subscribed = client
        .call("resources/subscribe", json!({"uri": uri}))
        .await;
    assert!(subscribed.get("error").is_none(), "{subscribed}");

    let stream = app
        .clone()
        .oneshot(client.request("GET", "/mcp").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(stream.status(), StatusCode::OK);
    let mut events = stream.into_body().into_data_stream();

    let mut observation = send(&app, "GET", "/Observation/o1", None, None).await.body;
    observation["valueQuantity"]["value"] = json!(150);
    let changed = send(&app, "PUT", "/Observation/o1", Some(observation), None).await;
    assert!(changed.status.is_success());

    let mut seen = String::new();
    let announced = tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(chunk) = events.next().await {
            seen.push_str(&String::from_utf8_lossy(&chunk.unwrap()));
            if seen.contains("notifications/resources/updated") {
                return true;
            }
        }
        false
    })
    .await;
    assert_eq!(announced, Ok(true), "{seen}");
    assert!(seen.contains(uri), "{seen}");

    // Once unsubscribed, a change is not announced.
    client
        .call("resources/unsubscribe", json!({"uri": uri}))
        .await;
}

#[tokio::test]
async fn a_session_may_watch_only_so_many_resources() {
    let mut config = crate::ServerConfig::default();
    config.mcp.max_watches = 2;
    let (app, _db) = seeded(config).await;
    let mut client = Client::new(&app, None);
    client.initialize("").await;
    for uri in ["fhir://Patient/p1", "fhir://Observation/o1"] {
        let watched = client
            .call("resources/subscribe", json!({"uri": uri}))
            .await;
        assert!(watched.get("error").is_none(), "{watched}");
    }
    let refused = client
        .call(
            "resources/subscribe",
            json!({"uri": "fhir://Observation?patient=p1"}),
        )
        .await;
    assert_eq!(refused["error"]["code"], -32000, "{refused}");
    // Watching one already watched is not another.
    let again = client
        .call("resources/subscribe", json!({"uri": "fhir://Patient/p1"}))
        .await;
    assert!(again.get("error").is_none(), "{again}");
    client
        .call("resources/unsubscribe", json!({"uri": "fhir://Patient/p1"}))
        .await;
    let room = client
        .call(
            "resources/subscribe",
            json!({"uri": "fhir://Observation?patient=p1"}),
        )
        .await;
    assert!(room.get("error").is_none(), "{room}");
}

#[tokio::test]
async fn a_caller_past_their_session_limit_loses_their_own_oldest_not_anyone_elses() {
    let mut config = with_auth(Default::default());
    config.mcp.max_sessions_per_caller = 2;
    let (app, _db) = seeded(config).await;
    let mut other = Client::new(&app, Some("other"));
    other.initialize("").await;
    let mut first = Client::new(&app, Some("full"));
    first.initialize("").await;
    let mut second = Client::new(&app, Some("full"));
    second.initialize("").await;
    let mut third = Client::new(&app, Some("full"));
    third.initialize("").await;

    let gone = first.post("/mcp", "ping", json!({})).await;
    assert_eq!(
        gone.status,
        StatusCode::NOT_FOUND,
        "the caller's oldest made room"
    );
    for client in [&mut second, &mut third, &mut other] {
        let kept = client.post("/mcp", "ping", json!({})).await;
        assert_eq!(kept.status, StatusCode::OK);
    }
}

#[tokio::test]
async fn a_change_while_no_stream_is_open_is_told_when_one_opens() {
    let (app, _db) = seeded(Default::default()).await;
    let mut client = Client::new(&app, None);
    client.initialize("").await;
    let uri = "fhir://Observation/o1";
    client
        .call("resources/subscribe", json!({"uri": uri}))
        .await;

    // Changed twice with nobody listening: the watched read is not run again for it.
    for value in [150, 151] {
        let mut observation = send(&app, "GET", "/Observation/o1", None, None).await.body;
        observation["valueQuantity"]["value"] = json!(value);
        let changed = send(&app, "PUT", "/Observation/o1", Some(observation), None).await;
        assert!(changed.status.is_success());
    }
    tokio::time::sleep(Duration::from_millis(200)).await;

    let stream = app
        .clone()
        .oneshot(client.request("GET", "/mcp").body(Body::empty()).unwrap())
        .await
        .unwrap();
    let mut events = stream.into_body().into_data_stream();
    let mut seen = String::new();
    let told = tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(chunk) = events.next().await {
            seen.push_str(&String::from_utf8_lossy(&chunk.unwrap()));
            if seen.contains(uri) {
                return true;
            }
        }
        false
    })
    .await;
    assert_eq!(told, Ok(true), "{seen}");
    assert_eq!(
        seen.matches("notifications/resources/updated").count(),
        1,
        "two changes are one thing to read again: {seen}"
    );

    // Once told, it is watched again: the next change reaches the open stream.
    let mut observation = send(&app, "GET", "/Observation/o1", None, None).await.body;
    observation["valueQuantity"]["value"] = json!(152);
    send(&app, "PUT", "/Observation/o1", Some(observation), None).await;
    let again = tokio::time::timeout(Duration::from_secs(10), async {
        let mut more = String::new();
        while let Some(chunk) = events.next().await {
            more.push_str(&String::from_utf8_lossy(&chunk.unwrap()));
            if more.contains(uri) {
                return true;
            }
        }
        false
    })
    .await;
    assert_eq!(again, Ok(true));
}
