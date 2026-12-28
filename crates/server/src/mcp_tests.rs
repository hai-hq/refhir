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

use crate::deidentify_tests::{assert_nothing_identifying, r4, seeded};
use crate::tests::send;

/// A connection to `/mcp`, as a client holds it.
pub(crate) struct Client {
    app: axum::Router,
    token: Option<String>,
    session: Option<String>,
    next_id: u64,
}

pub(crate) struct Answer {
    status: StatusCode,
    headers: axum::http::HeaderMap,
    body: Value,
}

impl Client {
    pub(crate) fn new(app: &axum::Router, token: Option<&str>) -> Client {
        Client {
            app: app.clone(),
            token: token.map(str::to_string),
            session: None,
            next_id: 1,
        }
    }

    pub(crate) fn request(&self, method: &str, uri: &str) -> axum::http::request::Builder {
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
    pub(crate) async fn initialize(&mut self, query: &str) -> Answer {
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

    pub(crate) async fn call(&mut self, method: &str, params: Value) -> Value {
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

/// A 2026-07-28 client: no session, its version and capabilities on every request.
pub(crate) struct Modern {
    app: axum::Router,
    token: Option<String>,
    next_id: u64,
}

impl Modern {
    pub(crate) fn new(app: &axum::Router, token: Option<&str>) -> Modern {
        Modern {
            app: app.clone(),
            token: token.map(str::to_string),
            next_id: 1,
        }
    }

    fn message(&mut self, method: &str, mut params: Value) -> (u64, Value) {
        let id = self.next_id;
        self.next_id += 1;
        params["_meta"] = json!({
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientInfo": {"name": "test", "version": "1"},
            "io.modelcontextprotocol/clientCapabilities": {}
        });
        (
            id,
            json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
        )
    }

    /// A POST with the headers a 2026-07-28 client sends for `message`.
    fn request(&self, message: &Value) -> axum::http::request::Builder {
        let method = message["method"].as_str().unwrap();
        let mut builder = Request::builder()
            .method("POST")
            .uri("/mcp")
            .header("accept", "application/json, text/event-stream")
            .header("content-type", "application/json")
            .header("mcp-protocol-version", "2026-07-28")
            .header("mcp-method", method);
        let name = match method {
            "resources/read" => message["params"]["uri"].as_str(),
            _ => message["params"]["name"].as_str(),
        };
        if let Some(name) = name {
            builder = builder.header("mcp-name", name);
        }
        if let Some(token) = &self.token {
            builder = builder.header("authorization", format!("Bearer {token}"));
        }
        builder
    }

    async fn send(&self, request: axum::http::request::Builder, message: &Value) -> Answer {
        let response = self
            .app
            .clone()
            .oneshot(request.body(Body::from(message.to_string())).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        Answer {
            status,
            headers,
            body: serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        }
    }

    async fn post(&mut self, method: &str, params: Value) -> Answer {
        let (_, message) = self.message(method, params);
        let request = self.request(&message);
        self.send(request, &message).await
    }

    async fn result(&mut self, method: &str, params: Value) -> Value {
        let answer = self.post(method, params).await;
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
        assert!(answer.headers.get("mcp-session-id").is_none());
        assert_eq!(
            answer.body["result"]["resultType"], "complete",
            "{}",
            answer.body
        );
        answer.body["result"].clone()
    }

    /// A long-lived request: its id, and its event stream (or the JSON error it was refused with).
    pub(crate) async fn open(
        &mut self,
        method: &str,
        params: Value,
    ) -> (u64, Result<Events, Value>) {
        let (id, message) = self.message(method, params);
        let request = self
            .request(&message)
            .body(Body::from(message.to_string()))
            .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let sse = response
            .headers()
            .get("content-type")
            .is_some_and(|value| value.to_str().unwrap().starts_with("text/event-stream"));
        if !sse {
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            return (id, Err(serde_json::from_slice(&bytes).unwrap()));
        }
        let stream = response.into_body().into_data_stream();
        (
            id,
            Ok(Events {
                stream: Box::pin(stream),
                buffer: String::new(),
            }),
        )
    }
}

/// The messages of an SSE stream, one at a time.
pub(crate) struct Events {
    stream: std::pin::Pin<
        Box<dyn futures_util::Stream<Item = Result<axum::body::Bytes, axum::Error>> + Send>,
    >,
    buffer: String,
}

impl Events {
    pub(crate) async fn next(&mut self) -> Value {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(end) = self.buffer.find("\n\n") {
                    let frame: String = self.buffer.drain(..end + 2).collect();
                    let data: String = frame
                        .lines()
                        .filter_map(|line| line.strip_prefix("data:"))
                        .map(str::trim_start)
                        .collect();
                    if !data.is_empty() {
                        return serde_json::from_str(&data).unwrap();
                    }
                    continue;
                }
                let chunk = self.stream.next().await.expect("stream ended").unwrap();
                self.buffer.push_str(&String::from_utf8_lossy(&chunk));
            }
        })
        .await
        .unwrap_or_else(|_| panic!("no message; seen {}", self.buffer))
    }

    /// The next message that is not a heartbeat.
    pub(crate) async fn next_told(&mut self) -> Value {
        loop {
            let message = self.next().await;
            if message["method"] != "notifications/events/heartbeat" {
                return message;
            }
        }
    }
}

async fn change_observation(app: &axum::Router, value: u64) {
    let mut observation = send(app, "GET", "/Observation/o1", None, None).await.body;
    observation["valueQuantity"]["value"] = json!(value);
    let changed = send(app, "PUT", "/Observation/o1", Some(observation), None).await;
    assert!(changed.status.is_success());
}

#[tokio::test]
async fn a_modern_client_discovers_the_server_and_calls_it_without_a_session() {
    let (app, _db) = seeded(Default::default()).await;
    let mut client = Modern::new(&app, None);
    let discovered = client.result("server/discover", json!({})).await;
    assert_eq!(discovered["supportedVersions"], json!(["2026-07-28"]));
    assert_eq!(discovered["capabilities"]["resources"]["subscribe"], true);
    assert!(discovered["capabilities"]["extensions"]
        .get("io.modelcontextprotocol/events")
        .is_some());
    assert_eq!(
        discovered["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
        "refhir"
    );
    assert!(discovered["ttlMs"].is_u64() && discovered["cacheScope"] == "private");
    assert!(discovered["instructions"]
        .as_str()
        .unwrap()
        .contains("basis"));

    let tools = client.result("tools/list", json!({})).await;
    assert_eq!(tools["tools"][0]["name"], "fhir_read");
    assert!(tools["ttlMs"].is_u64());
    let read = client
        .result(
            "tools/call",
            json!({"name": "fhir_read", "arguments": {"resourceType": "Patient", "id": "p1"}}),
        )
        .await;
    assert_eq!(read["structuredContent"]["basis"], json!(["Patient/p1@1"]));
    let resource = client
        .result("resources/read", json!({"uri": "fhir://Observation/o1"}))
        .await;
    assert_eq!(resource["ttlMs"], 0);
    assert_eq!(resource["contents"][0]["uri"], "fhir://Observation/o1");
    let missing = client
        .post("resources/read", json!({"uri": "fhir://Observation/none"}))
        .await;
    assert_eq!(missing.body["error"]["code"], -32602, "{}", missing.body);

    // Methods of the 2025 versions only are not found here.
    for method in ["ping", "resources/subscribe"] {
        let gone = client
            .post(method, json!({"uri": "fhir://Patient/p1"}))
            .await;
        assert_eq!(gone.status, StatusCode::NOT_FOUND);
        assert_eq!(gone.body["error"]["code"], -32601);
    }
}

#[tokio::test]
async fn the_version_is_negotiated_per_request_and_2025_sessions_still_work() {
    let (app, _db) = seeded(Default::default()).await;
    let mut client = Modern::new(&app, None);

    let (_, message) = client.message("tools/list", json!({}));
    let mut request = client.request(&message);
    request
        .headers_mut()
        .unwrap()
        .insert("mcp-protocol-version", "2099-01-01".parse().unwrap());
    let mut wrong = message.clone();
    wrong["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"] = json!("2099-01-01");
    let unsupported = client.send(request, &wrong).await;
    assert_eq!(unsupported.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        unsupported.body["error"]["code"], -32022,
        "{}",
        unsupported.body
    );
    let supported = &unsupported.body["error"]["data"]["supported"];
    assert!(supported.as_array().unwrap().contains(&json!("2026-07-28")));
    assert!(supported.as_array().unwrap().contains(&json!("2025-11-25")));

    // The header and the body must say the same.
    let mut request = client.request(&message);
    request
        .headers_mut()
        .unwrap()
        .insert("mcp-method", "tools/call".parse().unwrap());
    let mismatch = client.send(request, &message).await;
    assert_eq!(mismatch.status, StatusCode::BAD_REQUEST);
    assert_eq!(mismatch.body["error"]["code"], -32020);

    let mut bare = message.clone();
    bare["params"]["_meta"]
        .as_object_mut()
        .unwrap()
        .remove("io.modelcontextprotocol/clientCapabilities");
    let incomplete = client.send(client.request(&bare), &bare).await;
    assert_eq!(incomplete.status, StatusCode::BAD_REQUEST);
    assert_eq!(incomplete.body["error"]["code"], -32602);

    // A 2025 client opens a session as before, and is answered in its own version.
    let mut legacy = Client::new(&app, None);
    let opened = legacy.initialize("").await;
    assert_eq!(opened.body["result"]["protocolVersion"], "2025-11-25");
    assert!(opened.body["result"]["capabilities"]
        .get("extensions")
        .is_none());
    assert!(legacy.session.is_some());
    let tools = legacy.call("tools/list", json!({})).await;
    assert!(tools["result"].get("resultType").is_none());
    let ping = legacy.post("/mcp", "ping", json!({})).await;
    assert_eq!(ping.status, StatusCode::OK);
}

#[tokio::test]
async fn a_listen_stream_tells_of_a_change_after_a_write() {
    let (app, _db) = seeded(Default::default()).await;
    let mut client = Modern::new(&app, None);
    let uri = "fhir://Observation?patient=p1";
    let (id, opened) = client
        .open(
            "subscriptions/listen",
            json!({"notifications": {"resourceSubscriptions": [uri], "toolsListChanged": true}}),
        )
        .await;
    let mut events = opened.unwrap();
    let ack = events.next().await;
    assert_eq!(ack["method"], "notifications/subscriptions/acknowledged");
    assert_eq!(
        ack["params"]["_meta"]["io.modelcontextprotocol/subscriptionId"],
        id
    );
    // Only what is honoured is acknowledged: the tool list never changes.
    assert_eq!(
        ack["params"]["notifications"],
        json!({"resourceSubscriptions": [uri]})
    );

    change_observation(&app, 150).await;
    let updated = events.next().await;
    assert_eq!(
        updated["method"], "notifications/resources/updated",
        "{updated}"
    );
    assert_eq!(updated["params"]["uri"], uri);
    assert_eq!(
        updated["params"]["_meta"]["io.modelcontextprotocol/subscriptionId"],
        id
    );
}

#[tokio::test]
async fn an_event_is_pushed_and_polled_when_a_watched_resource_changes() {
    let (app, _db) = seeded(Default::default()).await;
    let mut client = Modern::new(&app, None);
    let listed = client.result("events/list", json!({})).await;
    let event = &listed["events"][0];
    assert_eq!(event["name"], "fhir.resource.changed");
    assert_eq!(event["delivery"], json!(["push", "poll"]));

    let uri = "fhir://Observation/o1";
    let subscription = json!({"name": "fhir.resource.changed", "arguments": {"uri": uri}});
    let mut poll = subscription.clone();
    poll["cursor"] = Value::Null;
    let first = client.result("events/poll", poll.clone()).await;
    assert_eq!(first["events"], json!([]));
    let start = first["cursor"].as_str().unwrap().to_string();
    assert!(first["nextPollMs"].is_u64());

    let (id, opened) = client.open("events/stream", subscription.clone()).await;
    let mut events = opened.unwrap();
    let active = events.next().await;
    assert_eq!(active["method"], "notifications/events/active", "{active}");
    assert_eq!(active["params"]["cursor"], start.as_str());
    assert_eq!(
        active["params"]["_meta"]["io.modelcontextprotocol/subscriptionId"],
        id
    );

    change_observation(&app, 150).await;
    let pushed = events.next_told().await;
    assert_eq!(pushed["method"], "notifications/events/event", "{pushed}");
    assert_eq!(pushed["params"]["name"], "fhir.resource.changed");
    assert_eq!(pushed["params"]["data"]["uri"], uri);
    let basis = pushed["params"]["data"]["basis"].as_array().unwrap();
    assert_eq!(basis.len(), 1);
    assert!(
        basis[0].as_str().unwrap().starts_with("Observation/o1@"),
        "{pushed}"
    );
    let now = pushed["params"]["cursor"].as_str().unwrap().to_string();
    assert_ne!(now, start);

    // A poll from where the client last stood is told the same change, once.
    poll["cursor"] = json!(start);
    let polled = client.result("events/poll", poll.clone()).await;
    assert_eq!(polled["events"].as_array().unwrap().len(), 1, "{polled}");
    assert_eq!(polled["events"][0]["eventId"], pushed["params"]["eventId"]);
    assert_eq!(polled["cursor"], now.as_str());
    poll["cursor"] = json!(now);
    let quiet = client.result("events/poll", poll).await;
    assert_eq!(quiet["events"], json!([]));

    // A stream resumed from an old cursor is told what it missed.
    let mut resumed = subscription.clone();
    resumed["cursor"] = json!(start);
    let (_, opened) = client.open("events/stream", resumed).await;
    let mut again = opened.unwrap();
    assert_eq!(again.next().await["method"], "notifications/events/active");
    let missed = again.next().await;
    assert_eq!(missed["params"]["cursor"], now.as_str(), "{missed}");

    let (_, unknown) = client
        .open(
            "events/stream",
            json!({"name": "fhir.other", "arguments": {"uri": uri}}),
        )
        .await;
    assert_eq!(unknown.err().unwrap()["error"]["code"], -32023);
}

#[tokio::test]
async fn streams_are_held_to_the_callers_scopes_and_limits() {
    let smart = tokens();
    smart.install_client_token("delta", "patients", &["system/Patient.rs"], None, u64::MAX);
    let mut config = crate::ServerConfig {
        auth: true,
        smart: Some(smart),
        ..writes_on(&["Observation"])
    };
    config.mcp.max_watches = 1;
    config.mcp.max_sessions_per_caller = 1;
    let (app, _db) = seeded(config).await;

    let mut anonymous = Modern::new(&app, None);
    let refused = anonymous.post("server/discover", json!({})).await;
    assert_eq!(refused.status, StatusCode::UNAUTHORIZED);

    // A resource the token may not read is not watched, by stream or by poll.
    let mut patients = Modern::new(&app, Some("patients"));
    let (_, forbidden) = patients
        .open(
            "subscriptions/listen",
            json!({"notifications": {"resourceSubscriptions": ["fhir://Observation/o1"]}}),
        )
        .await;
    assert_eq!(forbidden.err().unwrap()["error"]["code"], -32024);
    let polled = patients
        .post(
            "events/poll",
            json!({"name": "fhir.resource.changed", "arguments": {"uri": "fhir://Observation/o1"}}),
        )
        .await;
    assert_eq!(polled.body["error"]["code"], -32024, "{}", polled.body);

    let mut full = Modern::new(&app, Some("full"));
    let (_, too_many) = full
        .open(
            "subscriptions/listen",
            json!({"notifications": {"resourceSubscriptions": ["fhir://Patient/p1", "fhir://Observation/o1"]}}),
        )
        .await;
    assert_eq!(too_many.err().unwrap()["error"]["code"], -32025);

    // One stream is all this caller may hold. It is not ended to make room for another.
    let listen = json!({"notifications": {"resourceSubscriptions": ["fhir://Patient/p1"]}});
    let (_, first) = full.open("subscriptions/listen", listen.clone()).await;
    let mut first = first.unwrap();
    first.next().await;
    let (_, second) = full.open("subscriptions/listen", listen.clone()).await;
    assert_eq!(second.err().unwrap()["error"]["code"], -32025);
    drop(first);
    tokio::time::sleep(Duration::from_millis(50)).await;
    let (_, third) = full.open("subscriptions/listen", listen).await;
    assert!(third.is_ok(), "a closed stream makes room");

    // A write made without a session names the request in its Provenance.
    let created = full
        .result(
            "tools/call",
            json!({"name": "fhir_create", "arguments": {"resource": new_observation(), "basis": ["Patient/p1@1"]}}),
        )
        .await;
    assert_eq!(created["isError"], false, "{created}");
    let id = created["structuredContent"]["result"]["id"]
        .as_str()
        .unwrap();
    let provenance = full
        .result(
            "tools/call",
            json!({"name": "fhir_search", "arguments": {"resourceType": "Provenance", "query": format!("target=Observation/{id}")}}),
        )
        .await;
    let bundle = &provenance["structuredContent"]["result"];
    let display = bundle["entry"][0]["resource"]["agent"][0]["who"]["display"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(display.starts_with("MCP request "), "{bundle}");
}

#[tokio::test]
async fn a_full_tenant_is_read_and_emptied_over_mcp_and_not_written() {
    use crate::tenancy::{HostConfig, Routing, TenantHost, TenantLimits, TenantState};
    let host = TenantHost::new(HostConfig {
        routing: Routing {
            domain: Some("fhir.example.com".into()),
            ..Routing::default()
        },
        role: "primary".into(),
        ..HostConfig::default()
    });
    let (db, catalog, store) = r4();
    let tenant = crate::tenant_app(db, catalog, store, writes_on(&["Patient"]));
    let limits = TenantLimits {
        storage_bytes: Some(10),
        ..TenantLimits::default()
    };
    host.set("a", TenantState::Ready(Arc::new(tenant)), limits);
    host.set_ready();
    let app = host.router().layer(axum::middleware::map_request(
        |mut request: Request<Body>| async move {
            let name = axum::http::HeaderValue::from_static("a.fhir.example.com");
            request.headers_mut().insert("host", name);
            request
        },
    ));
    let patient = |id: &str| json!({"resourceType": "Patient", "id": id, "active": true});
    for id in ["p1", "p2"] {
        let uri = format!("/Patient/{id}");
        let made = send(&app, "PUT", &uri, Some(patient(id)), None).await;
        assert_eq!(made.status, StatusCode::CREATED, "{}", made.body);
    }
    let counted = || host.counters("a").unwrap().json()["refused_storage"].clone();
    let code = |result: &Value| result["structuredContent"]["outcome"]["issue"][0]["code"].clone();

    host.set_storage("a", 11);
    let over_rest = send(&app, "PUT", "/Patient/p3", Some(patient("p3")), None).await;
    assert_eq!(over_rest.status, StatusCode::INSUFFICIENT_STORAGE);
    assert_eq!(counted(), 1);

    // A session is opened, and it reads, searches and tries a write out.
    let mut client = Client::new(&app, None);
    let opened = client.initialize("").await;
    assert_eq!(opened.status, StatusCode::OK, "{}", opened.body);
    assert!(client.tool_names().await.contains(&"fhir_create".into()));
    let read = client
        .tool("fhir_read", json!({"resourceType": "Patient", "id": "p1"}))
        .await;
    assert_eq!(read["isError"], false, "{read}");
    let basis = read["structuredContent"]["basis"].clone();
    let found = client
        .tool("fhir_search", json!({"resourceType": "Patient"}))
        .await;
    assert_eq!(found["structuredContent"]["result"]["total"], 2, "{found}");
    let tried = client
        .tool(
            "fhir_create",
            json!({"resource": patient("p3"), "dryRun": true}),
        )
        .await;
    assert_eq!(tried["structuredContent"]["stored"], false, "{tried}");
    assert_eq!(tried["isError"], false, "{tried}");
    assert_eq!(counted(), 1);

    // What would store more is refused, in both versions of the protocol.
    let mut modern = Modern::new(&app, None);
    for tool in ["fhir_create", "fhir_update"] {
        let arguments = json!({"resource": patient("p1"), "basis": basis});
        let refused = client.tool(tool, arguments.clone()).await;
        assert_eq!(refused["isError"], true, "{tool}: {refused}");
        assert_eq!(code(&refused), "too-costly", "{tool}: {refused}");
        assert!(diagnostics(&refused).contains("10 bytes"), "{refused}");
        let call = json!({"name": tool, "arguments": arguments});
        let refused = modern.result("tools/call", call).await;
        assert_eq!(code(&refused), "too-costly", "{tool}: {refused}");
    }
    assert_eq!(counted(), 5);
    let stored = send(&app, "GET", "/Patient", None, None).await;
    assert_eq!(stored.body["total"], 2, "{}", stored.body);

    // It can delete its way back, and then the session that is open writes again.
    let second = client
        .tool("fhir_read", json!({"resourceType": "Patient", "id": "p2"}))
        .await;
    let deleted = client
        .tool(
            "fhir_delete",
            json!({"resourceType": "Patient", "id": "p2",
                   "basis": second["structuredContent"]["basis"]}),
        )
        .await;
    assert_eq!(deleted["isError"], false, "{deleted}");
    // GraphQL is held to the same limit, and can be read and deleted from too.
    let graphql = |query: String| {
        let app = app.clone();
        async move {
            send(
                &app,
                "POST",
                "/graphql",
                Some(json!({"query": query})),
                None,
            )
            .await
        }
    };
    let resource = patient("p1").to_string();
    for action in ["Create", "Update", "Patch"] {
        let query = format!(
            "mutation {{ Patient{action}(id: \"p1\", resource: '{resource}', patch: \"[]\") {{ id }} }}"
        );
        let refused = graphql(query).await;
        let status = StatusCode::INSUFFICIENT_STORAGE;
        assert_eq!(refused.status, status, "{action}: {}", refused.body);
        let why = refused.body["errors"][0]["message"].as_str().unwrap();
        assert!(why.contains("10 bytes"), "{why}");
    }
    assert_eq!(counted(), 8);
    let read = graphql("{ Patient(id: \"p1\") { id } }".into()).await;
    assert_eq!(read.body["data"]["Patient"]["id"], "p1", "{}", read.body);
    let gone = graphql("mutation { PatientDelete(id: \"p1\") { id } }".into()).await;
    assert_eq!(gone.status, StatusCode::OK, "{}", gone.body);
    host.set_storage("a", 9);
    let query = format!("mutation {{ PatientCreate(resource: '{resource}') {{ id }} }}");
    let made = graphql(query).await;
    assert_eq!(made.status, StatusCode::OK, "{}", made.body);
    let id = made.body["data"]["PatientCreate"]["id"].as_str().unwrap();
    let read = client
        .tool("fhir_read", json!({"resourceType": "Patient", "id": id}))
        .await;
    let basis = read["structuredContent"]["basis"].clone();
    let made = client
        .tool(
            "fhir_update",
            json!({"resource": patient(id), "basis": basis}),
        )
        .await;
    assert_eq!(made["isError"], false, "{made}");
    assert_eq!(counted(), 8);
}

#[tokio::test]
async fn a_page_that_rebinds_its_name_to_the_server_is_refused() {
    let (app, _db) = seeded(Default::default()).await;
    let initialize = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
        "protocolVersion": "2025-11-25", "capabilities": {},
        "clientInfo": {"name": "test", "version": "1"}
    }});
    // The page can send the header a gateway sends, which must not stand in for a token.
    let access = "system/*.cruds";
    for (host, access, expected) in [
        ("rebound.example", None, StatusCode::FORBIDDEN),
        ("rebound.example", Some(access), StatusCode::FORBIDDEN),
        ("localhost:8080", None, StatusCode::OK),
        ("localhost:8080", Some(access), StatusCode::OK),
        ("127.0.0.1:8080", None, StatusCode::OK),
    ] {
        let mut request = Request::builder().method("POST").uri("/mcp");
        if let Some(access) = access {
            request = request.header(crate::auth::ACCESS_HEADER, access);
        }
        let request = request
            .header("host", host)
            .header("accept", "application/json, text/event-stream")
            .header("content-type", "application/json")
            .body(Body::from(initialize.to_string()))
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), expected, "{host} {access:?}");
    }
}
