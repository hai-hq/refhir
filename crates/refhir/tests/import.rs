//! `refhir import`: what it loads must read, search and page as what the API loads, on both
//! engines, and it must refuse or recover where it says it does.
//!
//! The parity test loads a small Synthea set (three patients, cut down, with the hospitals and
//! practitioners they refer to) through `POST /` into one database and with `refhir import` into
//! another, then asks both servers the same questions. The two loads give every resource a new
//! id, so a resource is known by a label made from its content, with each reference replaced by
//! the label of what it points at.

mod common;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::process::{Child, Output, Stdio};
use std::time::{Duration, Instant};

use common::{admin_url, free_port, fresh_database, start, Scratch};
use serde_json::{json, Value};

const SYNTHEA: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/synthea");
const R4: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../fhir/fixtures/r4");
const MINI_R4: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../fhir/fixtures/minir4");
/// Installing all of R4 into a new database, in a debug build.
const STARTUP: Duration = Duration::from_secs(600);

/// A running server, stopped when dropped.
struct Server {
    child: Child,
    base: String,
    log: PathBuf,
}

impl Server {
    fn start(dir: &Path, name: &str, database: &[&str], package: &str) -> Server {
        let bind = format!("127.0.0.1:{}", free_port());
        let log = dir.join(format!("{name}.log"));
        let file = std::fs::File::create(&log).unwrap();
        let mut args = database.to_vec();
        args.extend(["--bind", &bind, "--package", package]);
        let mut child = start(
            dir,
            &args,
            &[],
            Stdio::from(file.try_clone().unwrap()),
            Stdio::from(file),
        );
        let base = format!("http://{bind}");
        let deadline = Instant::now() + STARTUP;
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                panic!(
                    "{name} exited ({status}) before it was ready:\n{}",
                    std::fs::read_to_string(&log).unwrap_or_default()
                );
            }
            let ready = ureq::get(&format!("{base}/readyz"))
                .timeout(Duration::from_secs(2))
                .call()
                .is_ok();
            if ready {
                break;
            }
            assert!(Instant::now() < deadline, "{name} was not ready in time");
            std::thread::sleep(Duration::from_millis(200));
        }
        Server { child, base, log }
    }

    fn get(&self, path: &str) -> Value {
        let url = format!("{}/{path}", self.base);
        match ureq::get(&url)
            .set("Accept", "application/fhir+json")
            .call()
        {
            Ok(response) => serde_json::from_str(&response.into_string().unwrap()).unwrap(),
            Err(ureq::Error::Status(code, response)) => {
                panic!(
                    "GET {url}: {code}: {}",
                    response.into_string().unwrap_or_default()
                )
            }
            Err(err) => panic!("GET {url}: {err}"),
        }
    }

    fn post_bundle(&self, path: &Path) {
        let body = std::fs::read_to_string(path).unwrap();
        let response = ureq::post(&format!("{}/", self.base))
            .set("Content-Type", "application/fhir+json")
            .send_string(&body);
        let value: Value = match response {
            Ok(response) => serde_json::from_str(&response.into_string().unwrap()).unwrap(),
            Err(ureq::Error::Status(code, response)) => {
                panic!(
                    "{}: HTTP {code}: {}",
                    path.display(),
                    response.into_string().unwrap()
                )
            }
            Err(err) => panic!("{}: {err}", path.display()),
        };
        for entry in value["entry"].as_array().unwrap() {
            let status = entry["response"]["status"].as_str().unwrap_or("");
            assert!(status.starts_with('2'), "{}: {status}", path.display());
        }
    }

    fn stop(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!(
                "--- {} ---\n{}",
                self.base,
                std::fs::read_to_string(&self.log).unwrap_or_default()
            );
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Runs `refhir import` to the end.
fn import(dir: &Path, args: &[&str]) -> Output {
    let mut full = vec!["import"];
    full.extend(args);
    let mut child = start(dir, &full, &[], Stdio::piped(), Stdio::piped());
    let deadline = Instant::now() + STARTUP;
    while child.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("`refhir {}` was still running", full.join(" "));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    child.wait_with_output().unwrap()
}

fn imported(dir: &Path, args: &[&str]) -> String {
    let output = import(dir, args);
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.status.success(), "refhir import failed:\n{text}");
    text
}

fn refused(dir: &Path, args: &[&str]) -> String {
    let output = import(dir, args);
    let text = String::from_utf8_lossy(&output.stderr).to_string();
    assert!(
        !output.status.success(),
        "refhir import should have failed:\n{text}"
    );
    text
}

/// The Synthea files in the order the API is given them: hospitals, practitioners, patients.
fn synthea_files() -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(SYNTHEA)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    files.sort_by_key(|path| {
        let name = path.file_name().unwrap().to_str().unwrap().to_string();
        let rank = if name.starts_with("hospital") {
            0
        } else if name.starts_with("practitioner") {
            1
        } else {
            2
        };
        (rank, name)
    });
    files
}

fn synthea_types() -> BTreeSet<String> {
    let mut types = BTreeSet::new();
    for path in synthea_files() {
        let bundle: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        for entry in bundle["entry"].as_array().unwrap() {
            types.insert(
                entry["resource"]["resourceType"]
                    .as_str()
                    .unwrap()
                    .to_string(),
            );
        }
    }
    types
}

/// What one server holds, known by content.
struct Labels {
    /// `Type/id` to label.
    of: HashMap<String, String>,
    /// Label to one `Type/id` that has it.
    id: HashMap<String, String>,
}

impl Labels {
    fn read(server: &Server, types: &BTreeSet<String>) -> Labels {
        let mut resources = HashMap::new();
        for type_name in types {
            let page = server.get(&format!("{type_name}?_count=1000"));
            assert!(page
                .get("link")
                .and_then(|links| links.as_array())
                .is_none_or(|links| { links.iter().all(|link| link["relation"] != "next") }));
            for entry in page["entry"].as_array().cloned().unwrap_or_default() {
                let resource = entry["resource"].clone();
                let key = format!("{type_name}/{}", resource["id"].as_str().unwrap());
                resources.insert(key, resource);
            }
        }
        let mut of = HashMap::new();
        let keys: Vec<String> = resources.keys().cloned().collect();
        for key in keys {
            label(&key, &resources, &mut of, &mut BTreeSet::new());
        }
        let id = of
            .iter()
            .map(|(key, label)| (label.clone(), key.clone()))
            .collect();
        Labels { of, id }
    }

    /// The JSON of a resource or a search entry with ids and `meta` taken out and every reference
    /// replaced by the label of its target.
    fn canonical(&self, value: &Value) -> Value {
        canonical(value, &self.of)
    }

    fn label_of(&self, key: &str) -> &str {
        self.of
            .get(key)
            .unwrap_or_else(|| panic!("no resource {key}"))
    }
}

fn label(
    key: &str,
    resources: &HashMap<String, Value>,
    of: &mut HashMap<String, String>,
    visiting: &mut BTreeSet<String>,
) -> String {
    if let Some(label) = of.get(key) {
        return label.clone();
    }
    let type_name = key.split('/').next().unwrap();
    if !visiting.insert(key.to_string()) {
        return format!("{type_name}#cycle");
    }
    let resource = &resources[key];
    let mut targets = BTreeSet::new();
    references(resource, &mut targets);
    let mut known = HashMap::new();
    for target in targets {
        if resources.contains_key(&target) {
            let target_label = label(&target, resources, of, visiting);
            known.insert(target, target_label);
        }
    }
    let text = canonical(resource, &known).to_string();
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    let made = format!("{type_name}#{:016x}", hasher.finish());
    visiting.remove(key);
    of.insert(key.to_string(), made.clone());
    made
}

fn references(value: &Value, found: &mut BTreeSet<String>) {
    match value {
        Value::Object(map) => {
            for (name, item) in map {
                match (name.as_str(), item) {
                    ("reference", Value::String(text)) => {
                        found.insert(text.clone());
                    }
                    _ => references(item, found),
                }
            }
        }
        Value::Array(items) => items.iter().for_each(|item| references(item, found)),
        _ => {}
    }
}

fn canonical(value: &Value, labels: &HashMap<String, String>) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (name, item) in map {
                match (name.as_str(), item) {
                    ("id" | "meta" | "fullUrl" | "link" | "lastModified" | "etag", _) => {}
                    ("location", Value::String(_)) => {}
                    ("reference", Value::String(text)) => {
                        let label = labels.get(text).cloned().unwrap_or_else(|| text.clone());
                        out.insert(name.clone(), json!(label));
                    }
                    _ => {
                        out.insert(name.clone(), canonical(item, labels));
                    }
                }
            }
            Value::Object(out)
        }
        Value::Array(items) => {
            Value::Array(items.iter().map(|item| canonical(item, labels)).collect())
        }
        _ => value.clone(),
    }
}

/// The labels of a Bundle's entries with their search mode, and its total, sorted.
fn page(labels: &Labels, bundle: &Value) -> (Option<u64>, Vec<String>) {
    let mut found = Vec::new();
    for entry in bundle["entry"].as_array().cloned().unwrap_or_default() {
        let resource = &entry["resource"];
        let type_name = resource["resourceType"].as_str().unwrap_or("");
        let id = resource["id"].as_str().unwrap_or("");
        let what = match labels.of.get(&format!("{type_name}/{id}")) {
            Some(label) => label.clone(),
            // An OperationOutcome, or a resource the type list left out.
            None => labels.canonical(resource).to_string(),
        };
        let mode = entry["search"]["mode"].as_str().unwrap_or("");
        let method = entry["request"]["method"].as_str().unwrap_or("");
        found.push(format!("{mode}{method} {what}"));
    }
    found.sort();
    (bundle["total"].as_u64(), found)
}

/// Loads the Synthea set both ways on one engine and compares what the two servers answer.
/// `database` makes the server's database flags for a name.
fn parity(dir: &Path, database: impl Fn(&str) -> Vec<String>) {
    let api_flags = database("api");
    let api_flags: Vec<&str> = api_flags.iter().map(String::as_str).collect();
    let api = Server::start(dir, "api", &api_flags, R4);
    let loading = Instant::now();
    let files = synthea_files();
    for path in &files {
        api.post_bundle(path);
    }
    let api_seconds = loading.elapsed().as_secs_f64();

    let bulk_flags = database("bulk");
    let mut args: Vec<&str> = bulk_flags.iter().map(String::as_str).collect();
    args.extend(["--package", R4, "--batch", "100", SYNTHEA]);
    let report = imported(dir, &args);
    eprintln!("API load: {api_seconds:.1} s. Import: {}", report.trim());
    let bulk_flags: Vec<&str> = bulk_flags.iter().map(String::as_str).collect();
    let bulk = Server::start(dir, "bulk", &bulk_flags, R4);

    let types = synthea_types();
    let left = Labels::read(&api, &types);
    let right = Labels::read(&bulk, &types);
    let census = |labels: &Labels| {
        let mut all: Vec<&String> = labels.of.values().collect();
        all.sort();
        all.into_iter().cloned().collect::<Vec<_>>()
    };
    assert!(
        left.of.len() > 300,
        "the API load holds {} resources",
        left.of.len()
    );
    assert_eq!(
        census(&left),
        census(&right),
        "the two loads hold different resources"
    );

    // Reads: each resource, by the id each server gave it.
    for (key, label) in &left.of {
        let other = &right.id[label];
        let one = api.get(key);
        let two = bulk.get(other);
        assert_eq!(left.canonical(&one), right.canonical(&two), "read of {key}");
        assert_eq!(
            one["meta"]["versionId"].is_string(),
            two["meta"]["versionId"].is_string()
        );
    }

    // Searches. `{patient}` is a patient's id on each server.
    let patients: Vec<&String> = left
        .of
        .keys()
        .filter(|key| key.starts_with("Patient/"))
        .collect();
    assert_eq!(patients.len(), 3);
    let searches = [
        "Patient?name=Hellen346",
        "Patient?gender=female&_sort=birthdate",
        "Practitioner?identifier=http://hl7.org/fhir/sid/us-npi|9999999999&_total=accurate",
        "Organization?_count=100&_total=accurate",
        "Observation?code=http://loinc.org|8302-2&_total=accurate",
        "Observation?code=http://loinc.org|29463-7&value-quantity=gt50&_total=accurate",
        "Observation?patient={patient}&date=ge2020-01-01&_total=accurate",
        "Observation?patient={patient}&category=vital-signs&_include=Observation:encounter",
        "Encounter?patient={patient}&_sort=date&_count=3",
        "Encounter?patient={patient}&_revinclude=Condition:encounter",
        "Condition?patient={patient}&clinical-status=active",
        "Immunization?patient={patient}&date=lt2018",
        "Observation?subject:Patient.name=Jacob959&_total=accurate",
        "Patient?_has:Observation:patient:code=http://loinc.org|8302-2",
        "Encounter?service-provider:Organization.identifier=https://github.com/synthetichealth/synthea|dd9914b0-9491-3330-a890-d34e95e497ea&_total=accurate",
        "CarePlan?patient={patient}&status=active",
    ];
    for patient in &patients {
        let label = left.label_of(patient);
        let one_id = patient.trim_start_matches("Patient/");
        let two_id = right.id[label].trim_start_matches("Patient/");
        for search in searches {
            let one = api.get(&search.replace("{patient}", one_id));
            let two = bulk.get(&search.replace("{patient}", two_id));
            assert_eq!(
                page(&left, &one),
                page(&right, &two),
                "{search} for {patient}"
            );
        }
        let one = api.get(&format!("Patient/{one_id}/$everything?_count=1000"));
        let two = bulk.get(&format!("Patient/{two_id}/$everything?_count=1000"));
        assert_eq!(
            page(&left, &one),
            page(&right, &two),
            "$everything of {patient}"
        );
        let one = api.get(&format!("Patient/{one_id}/_history"));
        let two = bulk.get(&format!("Patient/{two_id}/_history"));
        assert_eq!(
            page(&left, &one),
            page(&right, &two),
            "history of {patient}"
        );
    }
    for type_name in &types {
        let one = api.get(&format!("{type_name}/_history?_count=1000"));
        let two = bulk.get(&format!("{type_name}/_history?_count=1000"));
        assert_eq!(
            page(&left, &one),
            page(&right, &two),
            "{type_name}/_history"
        );
    }
    let one = api.get("_history?_count=1000");
    let two = bulk.get("_history?_count=1000");
    assert_eq!(page(&left, &one), page(&right, &two), "_history");
    api.stop();
    bulk.stop();
}

#[test]
fn an_import_answers_as_the_same_data_loaded_through_the_api_on_sqlite() {
    let dir = Scratch::new("import-parity-sqlite");
    let path = dir.to_path_buf();
    parity(&dir, |name| {
        vec![
            "--sqlite".into(),
            path.join(format!("{name}.sqlite")).display().to_string(),
        ]
    });
}

#[test]
fn an_import_answers_as_the_same_data_loaded_through_the_api_on_postgres() {
    let Some(admin) = admin_url("import parity") else {
        return;
    };
    let api = fresh_database(&admin, "import_api");
    let bulk = fresh_database(&admin, "import_bulk");
    let dir = Scratch::new("import-parity-postgres");
    parity(&dir, |name| {
        let url = if name == "api" { &api.url } else { &bulk.url };
        vec!["--postgres".into(), url.clone()]
    });
}

fn write_ndjson(dir: &Path) -> PathBuf {
    let data = dir.join("data");
    std::fs::create_dir_all(&data).unwrap();
    let patients = (1..=3)
        .map(|n| {
            json!({"resourceType": "Patient", "id": format!("p{n}"), "name": [{"family": format!("Family{n}")}]})
                .to_string()
        })
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(data.join("Patient.ndjson"), patients + "\n").unwrap();
    let observations = (1..=5)
        .map(|n| {
            json!({
                "resourceType": "Observation",
                "id": format!("o{n}"),
                "status": "final",
                "code": {"coding": [{"system": "http://loinc.org", "code": "8302-2"}]},
                "subject": {"reference": format!("Patient/p{}", 1 + n % 3)}
            })
            .to_string()
        })
        .collect::<Vec<_>>()
        .join("\n");
    // Named to sort before Patient.ndjson: the import still loads the patients first.
    std::fs::write(data.join("Observation.ndjson"), observations).unwrap();
    data
}

#[test]
fn ndjson_keeps_the_ids_it_names_and_the_server_serves_them() {
    let dir = Scratch::new("import-ndjson");
    let data = write_ndjson(&dir);
    let db = dir.join("refhir.sqlite");
    let db = db.to_str().unwrap();
    let report = imported(
        &dir,
        &[
            "--sqlite",
            db,
            "--package",
            MINI_R4,
            "--batch",
            "2",
            "--jobs",
            "3",
            data.to_str().unwrap(),
        ],
    );
    assert!(
        report.contains("imported 8 resources from 2 files"),
        "{report}"
    );
    let server = Server::start(&dir, "server", &["--sqlite", db], MINI_R4);
    assert_eq!(server.get("Patient/p2")["name"][0]["family"], "Family2");
    let found = server.get("Observation?subject=Patient/p2&_total=accurate");
    assert_eq!(found["total"], 2);
    let history = server.get("_history?_count=100");
    assert_eq!(history["entry"].as_array().unwrap().len(), 8);
}

#[test]
fn an_import_refuses_a_database_that_holds_resources() {
    let dir = Scratch::new("import-not-empty");
    let data = write_ndjson(&dir);
    let db = dir.join("refhir.sqlite");
    let db = db.to_str().unwrap();
    let args = ["--sqlite", db, "--package", MINI_R4, data.to_str().unwrap()];
    imported(&dir, &args);
    let message = refused(&dir, &args);
    assert!(message.contains("already holds resources"), "{message}");
}

#[test]
fn bad_input_names_the_file_and_the_entry_or_line() {
    let dir = Scratch::new("import-bad");
    let data = dir.join("data");
    std::fs::create_dir_all(&data).unwrap();
    let bundle = json!({
        "resourceType": "Bundle",
        "type": "transaction",
        "entry": [
            {"fullUrl": "urn:uuid:1", "resource": {"resourceType": "Patient"},
             "request": {"method": "POST", "url": "Patient"}},
            {"resource": {"resourceType": "Observation", "status": "not-a-status",
                          "code": {"text": "x"}},
             "request": {"method": "POST", "url": "Observation"}}
        ]
    });
    std::fs::write(data.join("bad.json"), bundle.to_string()).unwrap();
    let db = dir.join("refhir.sqlite");
    let db = db.to_str().unwrap();
    let message = refused(
        &dir,
        &["--sqlite", db, "--package", MINI_R4, data.to_str().unwrap()],
    );
    assert!(message.contains("bad.json: entry 1:"), "{message}");

    std::fs::remove_file(data.join("bad.json")).unwrap();
    std::fs::write(
        data.join("Patient.ndjson"),
        "{\"resourceType\":\"Patient\"}\n{oops\n",
    )
    .unwrap();
    let message = refused(
        &dir,
        &["--sqlite", db, "--package", MINI_R4, data.to_str().unwrap()],
    );
    assert!(message.contains("Patient.ndjson:2: not JSON"), "{message}");
}

/// An import that stopped leaves its marker: the server will not start, and the same command run
/// again removes what was written and loads it all once more.
#[test]
fn an_interrupted_import_is_removed_and_loaded_again() {
    let dir = Scratch::new("import-again");
    let data = write_ndjson(&dir);
    let path = dir.join("refhir.sqlite");
    let db = path.to_str().unwrap();
    let args = [
        "--sqlite",
        db,
        "--package",
        MINI_R4,
        "--batch",
        "2",
        data.to_str().unwrap(),
    ];
    imported(&dir, &args);
    {
        // As an import that was stopped after its last commit and before it published.
        let connection = rusqlite::Connection::open(&path).unwrap();
        let first: i64 = connection
            .query_row("SELECT MIN(ts) FROM documents", [], |row| row.get(0))
            .unwrap();
        connection
            .execute(
                "INSERT OR REPLACE INTO persistence_globals (key, json_value) \
                 VALUES ('import_in_progress', ?1)",
                [(first - 1).to_string()],
            )
            .unwrap();
    }
    // The index rows that a stopped import still held.
    let held = dir.join("refhir.sqlite-bulk");
    std::fs::write(&held, b"rows of a stopped import").unwrap();
    let started = common::exits(&dir, &["--sqlite", db, "--bind", "127.0.0.1:0"]);
    let said = String::from_utf8_lossy(&started.stderr);
    assert!(!started.status.success());
    assert!(
        said.contains("an import into this database did not finish"),
        "{said}"
    );

    let report = imported(&dir, &args);
    assert!(
        report.contains("removing what an unfinished import wrote"),
        "{report}"
    );
    assert!(report.contains("imported 8 resources"), "{report}");
    let connection = rusqlite::Connection::open(&path).unwrap();
    let counts: BTreeMap<String, i64> = connection
        .prepare("SELECT CAST(table_id AS TEXT), COUNT(*) FROM documents GROUP BY table_id")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        counts,
        BTreeMap::from([("Observation".into(), 5), ("Patient".into(), 3)])
    );
    assert!(!held.exists(), "the import left its held index rows");
}

/// With `[objects] backend = "s3"`, an import moves large `Binary` content to the store, under
/// its hash, and keeps small content in the database.
#[test]
fn an_import_puts_large_binary_content_in_the_object_store() {
    use base64::Engine as _;
    let fake = refhir_fhir::fake_s3::FakeS3::start();
    let dir = Scratch::new("import-objects");
    let package = dir.join("package");
    std::fs::create_dir_all(&package).unwrap();
    for entry in std::fs::read_dir(MINI_R4).unwrap() {
        let path = entry.unwrap().path();
        std::fs::copy(&path, package.join(path.file_name().unwrap())).unwrap();
    }
    std::fs::copy(
        Path::new(R4).join("StructureDefinition-Binary.json"),
        package.join("StructureDefinition-Binary.json"),
    )
    .unwrap();
    std::fs::write(
        dir.join("refhir.toml"),
        format!(
            "[objects]\nbackend = \"s3\"\nendpoint = \"{}\"\nregion = \"eu-west-1\"\n\
             bucket = \"{}\"\nbinary_inline_limit = 1024\n",
            fake.endpoint, fake.bucket
        ),
    )
    .unwrap();
    let large: Vec<u8> = (0..4096u32).map(|n| (n * 31 % 251) as u8).collect();
    let encode = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
    let data = dir.join("data");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(
        data.join("Binary.ndjson"),
        format!(
            "{}\n{}\n",
            json!({"resourceType": "Binary", "id": "large", "contentType": "application/pdf",
                "data": encode(&large)}),
            json!({"resourceType": "Binary", "id": "small", "contentType": "text/plain",
                "data": encode(b"small")}),
        ),
    )
    .unwrap();
    let db = dir.join("refhir.sqlite");
    let mut child = start(
        &dir,
        &[
            "import",
            "--sqlite",
            db.to_str().unwrap(),
            "--package",
            package.to_str().unwrap(),
            data.to_str().unwrap(),
        ],
        &[
            ("REFHIR_S3_ACCESS_KEY_ID", "TESTKEY"),
            ("REFHIR_S3_SECRET_ACCESS_KEY", "testsecret"),
        ],
        Stdio::piped(),
        Stdio::piped(),
    );
    let deadline = Instant::now() + STARTUP;
    while child.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "refhir import was still running");
        std::thread::sleep(Duration::from_millis(100));
    }
    let output = child.wait_with_output().unwrap();
    let report = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.status.success(), "refhir import failed:\n{report}");
    assert!(report.contains("imported 2 resources"), "{report}");

    let keys = fake.keys();
    assert_eq!(keys.len(), 1, "{keys:?}");
    let hash = keys[0]
        .strip_prefix("default/binary/")
        .expect("a tenant key");
    assert_eq!(fake.object(&keys[0]).unwrap(), large);

    let connection = rusqlite::Connection::open(&db).unwrap();
    let stored: HashMap<String, Value> = connection
        .prepare("SELECT json_value FROM documents WHERE CAST(table_id AS TEXT) = 'Binary'")
        .unwrap()
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .map(|text| {
            let value: Value = serde_json::from_str(&text.unwrap()).unwrap();
            (value["id"].as_str().unwrap().to_string(), value)
        })
        .collect();
    assert!(stored["large"].get("data").is_none());
    assert_eq!(
        stored["large"]["_data"]["extension"][0]["valueString"],
        hash
    );
    assert_eq!(stored["small"]["data"], encode(b"small"));
}
