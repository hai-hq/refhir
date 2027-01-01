//! A FHIR decimal comes back with the digits it was sent with, on every way in and out, on SQLite
//! and on Postgres, with the real binary: R4 has `0.010` be another value than `0.01`, since the
//! digits say how precise a measurement is.
//!
//! What is sent and what is read are compared as text. Two JSON values would be equal here if both
//! had lost their digits.
//!
//! The Postgres case needs `REFHIR_TEST_POSTGRES_URL`; without it the case is skipped, unless
//! `REFHIR_REQUIRE_POSTGRES` is set.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

mod common;
use common::{admin_url, free_port, fresh_database, start, Scratch};

/// Decimals as a client writes them. The last has more digits than a double holds.
const DIGITS: [&str; 8] = [
    "38.60",
    "0.010",
    "5.00",
    "100",
    "0.0",
    "-1.50",
    "7.000000000000000000",
    "3.14159265358979323846",
];

const R4: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../fhir/fixtures/r4");
const SDC: &str = "http://hl7.org/fhir/uv/sdc/StructureDefinition/sdc-questionnaire";

/// Each number of `text` that is the value of a `value` or a `valueDecimal`, as it is written.
fn decimals(text: &str) -> Vec<String> {
    text.split_inclusive(':')
        .zip(text.split(':').skip(1))
        .filter(|(before, _)| {
            before.ends_with("\"value\":") || before.ends_with("\"valueDecimal\":")
        })
        .map(|(_, after)| {
            after
                .trim_start()
                .chars()
                .take_while(|ch| ch.is_ascii_digit() || "+-.eE".contains(*ch))
                .collect::<String>()
        })
        .filter(|number| !number.is_empty())
        .collect()
}

#[track_caller]
fn assert_decimals(text: &str, expected: &[&str], way: &str) {
    assert_eq!(decimals(text), expected, "{way}: {text}");
}

/// The `meta.versionId` of a resource.
fn version(resource: &str) -> String {
    let resource: serde_json::Value = serde_json::from_str(resource).unwrap();
    resource["meta"]["versionId"].as_str().unwrap().to_string()
}

fn observation(id: &str, value: &str) -> String {
    format!(
        r#"{{"resourceType":"Observation","id":"{id}","status":"final",
        "code":{{"coding":[{{"system":"http://loinc.org","code":"8310-5"}}]}},
        "valueQuantity":{{"value":{value},"unit":"Cel","system":"http://unitsofmeasure.org","code":"Cel"}}}}"#
    )
}

/// An Observation with a component for each of [`DIGITS`].
fn panel(id: &str) -> String {
    let components: Vec<String> = DIGITS
        .iter()
        .map(|value| {
            format!(
                r#"{{"code":{{"text":"part"}},"valueQuantity":{{"value":{value},"unit":"1"}}}}"#
            )
        })
        .collect();
    format!(
        r#"{{"resourceType":"Observation","id":"{id}","status":"final","code":{{"text":"panel"}},"component":[{}]}}"#,
        components.join(",")
    )
}

/// A package with the few R4 types used here, so that a server is ready soon.
fn package(dir: &Path) -> PathBuf {
    let package = dir.join("types");
    std::fs::create_dir_all(&package).unwrap();
    std::fs::write(
        package.join("package.json"),
        r#"{"name":"example.decimals","version":"1.0.0","fhirVersion":"4.0.1"}"#,
    )
    .unwrap();
    for name in [
        "StructureDefinition-BackboneElement",
        "StructureDefinition-CodeableConcept",
        "StructureDefinition-Coding",
        "StructureDefinition-Element",
        "StructureDefinition-Expression",
        "StructureDefinition-Extension",
        "StructureDefinition-Observation",
        "StructureDefinition-Quantity",
        "StructureDefinition-Questionnaire",
        "StructureDefinition-QuestionnaireResponse",
        "StructureDefinition-Subscription",
        "StructureDefinition-decimal",
        "SearchParameter-Observation-value-quantity",
        "SearchParameter-clinical-code",
    ] {
        let file = format!("{name}.json");
        std::fs::copy(Path::new(R4).join(&file), package.join(&file)).unwrap();
    }
    package
}

struct Server {
    child: Child,
    base: String,
    log: PathBuf,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if std::thread::panicking() {
            eprintln!("{}", std::fs::read_to_string(&self.log).unwrap_or_default());
        }
    }
}

impl Server {
    fn start(dir: &Path, args: &[&str]) -> Server {
        let bind = format!("127.0.0.1:{}", free_port());
        let log = dir.join("server.log");
        let file = std::fs::File::create(&log).unwrap();
        let mut args = args.to_vec();
        args.extend(["--bind", &bind]);
        let child = start(
            dir,
            &args,
            &[("REFHIR_UPDATE_AS_CREATE", "true")],
            Stdio::from(file.try_clone().unwrap()),
            Stdio::from(file),
        );
        let mut server = Server {
            child,
            base: format!("http://{bind}"),
            log,
        };
        let deadline = Instant::now() + Duration::from_secs(120);
        while ureq::get(&format!("{}/readyz", server.base))
            .timeout(Duration::from_secs(2))
            .call()
            .is_err()
        {
            assert!(server.child.try_wait().unwrap().is_none(), "it exited");
            assert!(Instant::now() < deadline, "not ready");
            std::thread::sleep(Duration::from_millis(50));
        }
        server
    }

    /// Sends `body` as `content_type`, and gives the answer's text.
    #[track_caller]
    fn sends(&self, method: &str, path: &str, content_type: &str, body: &str) -> String {
        let request = ureq::request(method, &format!("{}{path}", self.base))
            .set("content-type", content_type)
            .set("prefer", "return=representation")
            .timeout(Duration::from_secs(30));
        match request.send_string(body) {
            Ok(response) => response.into_string().unwrap(),
            Err(ureq::Error::Status(status, response)) => {
                panic!(
                    "{method} {path}: {status}: {}",
                    response.into_string().unwrap()
                )
            }
            Err(error) => panic!("{method} {path}: {error}"),
        }
    }

    #[track_caller]
    fn put(&self, path: &str, body: &str) -> String {
        self.sends("PUT", path, "application/fhir+json", body)
    }

    #[track_caller]
    fn post(&self, path: &str, body: &str) -> String {
        self.sends("POST", path, "application/fhir+json", body)
    }

    fn get(&self, path: &str) -> String {
        self.accepts(path, "application/fhir+json")
    }

    fn accepts(&self, path: &str, media: &str) -> String {
        ureq::get(&format!("{}{path}", self.base))
            .set("accept", media)
            .call()
            .unwrap_or_else(|error| panic!("GET {path}: {error}"))
            .into_string()
            .unwrap()
    }
}

/// `/sync`, with its messages as text.
struct Sync(tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<std::net::TcpStream>>);

impl Sync {
    fn connect(base: &str) -> Sync {
        let (mut socket, _) =
            tungstenite::connect(format!("{}/sync", base.replace("http://", "ws://"))).unwrap();
        if let tungstenite::stream::MaybeTlsStream::Plain(stream) = socket.get_mut() {
            stream
                .set_read_timeout(Some(Duration::from_secs(20)))
                .unwrap();
        }
        Sync(socket)
    }

    fn send(&mut self, message: &str) {
        self.0
            .send(tungstenite::Message::Text(message.to_string().into()))
            .unwrap();
    }

    /// The next message of this type.
    fn next(&mut self, kind: &str) -> String {
        loop {
            if let tungstenite::Message::Text(text) = self.0.read().expect("a message") {
                if text.contains(&format!("\"type\":\"{kind}\"")) {
                    return text.to_string();
                }
            }
        }
    }
}

/// Answers every request `204`, and keeps their bodies.
fn receiver() -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/hook", listener.local_addr().unwrap());
    let bodies = Arc::new(Mutex::new(Vec::new()));
    let kept = bodies.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut length = 0;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                    break;
                }
                let line = line.to_ascii_lowercase();
                if let Some(value) = line.strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            kept.lock().unwrap().push(String::from_utf8(body).unwrap());
            let mut stream = stream;
            let _ = stream.write_all(b"HTTP/1.1 204 No Content\r\nconnection: close\r\n\r\n");
        }
    });
    (url, bodies)
}

fn wait_for<T>(what: &str, mut found: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(found) = found() {
            return found;
        }
        assert!(Instant::now() < deadline, "{what} did not come");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn a_decimal_keeps_its_digits_on_every_way_in_and_out_on_sqlite() {
    let dir = Scratch::new("decimals-sqlite");
    let file = dir.join("data.sqlite");
    every_way(&dir, &["--sqlite", file.to_str().unwrap()]);
}

#[test]
fn a_decimal_keeps_its_digits_on_every_way_in_and_out_on_postgres() {
    let Some(admin) = admin_url("decimals on Postgres") else {
        return;
    };
    let database = fresh_database(&admin, "decimals");
    let dir = Scratch::new("decimals-postgres");
    every_way(&dir, &["--postgres", &database.url]);
}

fn every_way(dir: &Path, store: &[&str]) {
    let package = package(dir);
    let package = package.to_str().unwrap();
    std::fs::write(
        dir.join("refhir.toml"),
        "[features]\nsubscription_private_endpoints = true\n",
    )
    .unwrap();

    // Loaded before there is a server.
    let data = dir.join("data");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(data.join("Observation.ndjson"), panel("loaded")).unwrap();
    let mut args = vec!["import"];
    args.extend(store);
    args.extend(["--package", package, data.to_str().unwrap()]);
    let import = start(dir, &args, &[], Stdio::piped(), Stdio::piped())
        .wait_with_output()
        .unwrap();
    assert!(
        import.status.success(),
        "{}",
        String::from_utf8_lossy(&import.stderr)
    );

    let export = dir.join("export");
    let mut args = store.to_vec();
    let config = dir.join("refhir.toml");
    args.extend(["--config", config.to_str().unwrap()]);
    args.extend([
        "--package",
        package,
        "--export-dir",
        export.to_str().unwrap(),
    ]);
    let server = Server::start(dir, &args);

    assert_decimals(&server.get("/Observation/loaded"), &DIGITS, "import");
    reads_and_writes(&server);
    searches(&server);
    graphql_and_sync(&server);
    notifications(&server);
    forms(&server);

    // Everything stored, in the end.
    let accepted = ureq::post(&format!("{}/Observation/$export", server.base))
        .call()
        .unwrap();
    let location = accepted.header("content-location").unwrap().to_string();
    let path = &location[location.find("/export/").unwrap()..];
    let exported = wait_for("the export", || {
        let file = format!("{}{path}/file", server.base);
        ureq::get(&file).call().ok()?.into_string().ok()
    });
    let line = |id: &str| {
        exported
            .lines()
            .find(|line| line.contains(&format!("\"id\":\"{id}\"")))
            .unwrap_or_else(|| panic!("{id} is not in {exported}"))
    };
    assert_decimals(line("loaded"), &DIGITS, "export of what was imported");
    assert_decimals(line("panel"), &DIGITS, "export");
}

fn reads_and_writes(server: &Server) {
    let answer = server.put("/Observation/panel", &panel("panel"));
    assert_decimals(&answer, &DIGITS, "the answer to an update");
    assert_decimals(&server.get("/Observation/panel"), &DIGITS, "read");
    let answer = server.post("/Observation", &observation("ignored", "0.010"));
    assert_decimals(&answer, &["0.010"], "the answer to a create");

    // An update that changes the digits and nothing else is a version of its own.
    let written = ["38.6", "38.60"].map(|digits| {
        let answer = server.put("/Observation/temp", &observation("temp", digits));
        (version(&answer), digits)
    });
    assert_ne!(written[0].0, written[1].0);
    assert_decimals(&server.get("/Observation/temp"), &["38.60"], "read");
    for (version, digits) in &written {
        let answer = server.get(&format!("/Observation/temp/_history/{version}"));
        assert_decimals(&answer, &[digits], "vread");
    }
    let history = server.get("/Observation/temp/_history");
    assert_decimals(&history, &["38.60", "38.6"], "history");

    // JSON Patch compares by value (RFC 6902, 4.6), and writes what it is given.
    let patch = r#"[{"op":"test","path":"/valueQuantity/value","value":38.6},
        {"op":"replace","path":"/valueQuantity/value","value":5.00}]"#;
    let answer = server.sends(
        "PATCH",
        "/Observation/temp",
        "application/json-patch+json",
        patch,
    );
    assert_decimals(&answer, &["5.00"], "JSON Patch");
    let patch = r#"{"resourceType":"Parameters","parameter":[{"name":"operation","part":[
        {"name":"type","valueCode":"replace"},
        {"name":"path","valueString":"Observation.valueQuantity.value"},
        {"name":"value","valueDecimal":0.010}]}]}"#;
    let answer = server.sends("PATCH", "/Observation/temp", "application/fhir+json", patch);
    assert_decimals(&answer, &["0.010"], "FHIRPath Patch");
    // What a patch does not touch is as it was.
    let patch = r#"[{"op":"replace","path":"/status","value":"amended"}]"#;
    let answer = server.sends(
        "PATCH",
        "/Observation/panel",
        "application/json-patch+json",
        patch,
    );
    assert_decimals(&answer, &DIGITS, "a patch of another element");
    assert_decimals(&server.get("/Observation/panel"), &DIGITS, "read");

    for kind in ["transaction", "batch"] {
        let bundle = format!(
            r#"{{"resourceType":"Bundle","type":"{kind}","entry":[
            {{"resource":{},"request":{{"method":"PUT","url":"Observation/{kind}"}}}},
            {{"request":{{"method":"GET","url":"Observation/panel"}}}}]}}"#,
            panel(kind)
        );
        let answer = server.post("/", &bundle);
        let read: Vec<String> = decimals(&answer);
        assert!(
            read.ends_with(&DIGITS.map(String::from)),
            "{kind}: {answer}"
        );
        let stored = server.get(&format!("/Observation/{kind}"));
        assert_decimals(&stored, &DIGITS, kind);
    }

    let xml = server.accepts("/Observation/panel", "application/fhir+xml");
    for digits in DIGITS {
        assert!(
            xml.contains(&format!("<value value=\"{digits}\"/>")),
            "{xml}"
        );
    }
}

/// The ids a search finds, in order.
fn found(server: &Server, query: &str) -> Vec<String> {
    let bundle: serde_json::Value =
        serde_json::from_str(&server.get(&format!("/Observation?{query}"))).unwrap();
    let mut ids: Vec<String> = bundle["entry"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|entry| entry["resource"]["id"].as_str().unwrap().to_string())
        .collect();
    ids.sort();
    ids
}

fn searches(server: &Server) {
    let page = server.get("/Observation?_id=panel");
    assert_decimals(&page, &DIGITS, "search");

    // R4: the digits of the search say how near a value must be, and those of the stored value do
    // not matter. 38.6 is [38.55, 38.65) and 38.60 is [38.595, 38.605).
    for (id, value) in [("s-6", "38.6"), ("s-60", "38.60"), ("s-64", "38.64")] {
        server.put(&format!("/Observation/{id}"), &observation(id, value));
    }
    let unit = "http://unitsofmeasure.org|Cel";
    for (query, ids) in [
        ("38.6", &["s-6", "s-60", "s-64"][..]),
        ("38.60", &["s-6", "s-60"]),
        ("38.64", &["s-64"]),
        ("38.640", &["s-64"]),
        ("38.600", &["s-6", "s-60"]),
        ("gt38.60", &["s-64"]),
        ("ge38.60", &["s-6", "s-60", "s-64"]),
        ("ne38.60", &["s-64"]),
    ] {
        for query in [query.to_string(), format!("{query}|{unit}")] {
            let query = query.replace('|', "%7C");
            let mut held = found(server, &format!("value-quantity={query}&_count=100"));
            held.retain(|id| id.starts_with("s-"));
            assert_eq!(held, ids, "value-quantity={query}");
        }
    }
}

fn graphql_and_sync(server: &Server) {
    let json = |text: &str| serde_json::Value::String(text.to_string()).to_string();
    let ask = |query: &str| {
        let body = format!(r#"{{"query":{}}}"#, json(query));
        server.sends("POST", "/graphql", "application/json", &body)
    };
    let sent = panel("graph").replace('\n', "");
    ask(&format!(
        "mutation {{ ObservationUpdate(id: \"graph\", resource: '{sent}') {{ id }} }}"
    ));
    let answer = ask("{ Observation(id: \"graph\") { id component } }");
    assert_decimals(&answer, &DIGITS, "GraphQL");

    let mut sync = Sync::connect(&server.base);
    sync.send(
        r#"{"type":"ModifyQuerySet","baseVersion":0,"newVersion":1,"modifications":[
        {"type":"Add","queryId":1,"udfPath":"Observation/search","args":{"_id":"live"}}]}"#,
    );
    assert_decimals(&sync.next("Transition"), &[], "nothing is stored yet");
    let mut writer = Sync::connect(&server.base);
    // The second changes the digits and nothing else, and those who watch are told.
    for (request, value) in [(1, "38.6"), (2, "38.60")] {
        writer.send(&format!(
            r#"{{"type":"Mutation","requestId":{request},"udfPath":"Observation/update","args":{{"id":"live","resource":{}}}}}"#,
            observation("live", value)
        ));
        let answer = writer.next("MutationResponse");
        assert!(answer.contains("\"success\":true"), "{answer}");
        assert_decimals(&sync.next("Transition"), &[value], "a live search");
    }
    assert_decimals(&server.get("/Observation/live"), &["38.60"], "read");
}

fn notifications(server: &Server) {
    let (url, bodies) = receiver();
    server.put(
        "/Subscription/watch",
        &format!(
            r#"{{"resourceType":"Subscription","id":"watch","status":"active","reason":"test",
            "criteria":"Observation?_id=told",
            "channel":{{"type":"rest-hook","endpoint":"{url}","payload":"application/fhir+json"}}}}"#
        ),
    );
    server.put("/Observation/told", &panel("told"));
    let body = wait_for("the notification", || {
        let bodies = bodies.lock().unwrap();
        bodies.iter().find(|body| body.contains("told")).cloned()
    });
    assert_decimals(&body, &DIGITS, "a notification");
}

/// `$extract` and `$populate`: FHIRPath reads the digits of an answer and gives them on.
fn forms(server: &Server) {
    let observation = "http://hl7.org/fhir/StructureDefinition/Observation";
    let filled = |path: &str, expression: &str| {
        format!(
            r#"{{"url":"{SDC}-definitionExtractValue","extension":[
            {{"url":"definition","valueUri":"{observation}#{path}"}},
            {{"url":"expression","valueExpression":{{"language":"text/fhirpath","expression":"{expression}"}}}}]}}"#
        )
    };
    let extracts = format!(
        r#"{{"url":"{SDC}-definitionExtract","extension":[{{"url":"definition","valueCanonical":"{observation}"}}]}}"#
    );
    let value = "Observation.value[x].value";
    let typed = filled(value, "item.answer.value.toDecimal()");
    let read = filled(value, "item.answer.value");
    let worked_out = filled(value, "item.answer.value * 2");
    for (kind, answer, extension, expected) in [
        ("string", r#"{"valueString":"92"}"#, &typed, "92"),
        ("string", r#"{"valueString":"38.60"}"#, &typed, "38.60"),
        ("string", r#"{"valueString":"5.00"}"#, &typed, "5.00"),
        ("decimal", r#"{"valueDecimal":38.60}"#, &read, "38.60"),
        ("decimal", r#"{"valueDecimal":0.010}"#, &read, "0.010"),
        ("decimal", r#"{"valueDecimal":19.30}"#, &worked_out, "38.60"),
    ] {
        let response = format!(
            r##"{{"resourceType":"QuestionnaireResponse","status":"completed","questionnaire":"#form",
            "contained":[{{"resourceType":"Questionnaire","id":"form","status":"active","item":[
                {{"linkId":"group","type":"group","extension":[{extracts},{extension}],
                "item":[{{"linkId":"a","type":"{kind}"}}]}}]}}],
            "item":[{{"linkId":"group","item":[{{"linkId":"a","answer":[{answer}]}}]}}]}}"##
        );
        let bundle = server.post("/QuestionnaireResponse/$extract", &response);
        assert_decimals(&bundle, &[expected], &format!("$extract of {answer}"));
    }

    let initial = |link: &str, kind: &str, expression: &str| {
        format!(
            r#"{{"linkId":"{link}","type":"{kind}","extension":[{{"url":"{SDC}-initialExpression",
            "valueExpression":{{"language":"text/fhirpath","expression":"{expression}"}}}}]}}"#
        )
    };
    let form = format!(
        r#"{{"resourceType":"Questionnaire","status":"active","item":[{},{},{}]}}"#,
        initial("a", "decimal", "38.60"),
        initial("b", "decimal", "'0.010'.toDecimal()"),
        initial("c", "quantity", "5.00 'mg'"),
    );
    let response = server.post("/Questionnaire/$populate", &form);
    assert_decimals(&response, &["38.60", "0.010", "5.00"], "$populate");
}
