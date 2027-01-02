//! Archiving a tenant and loading it again, read-only tenants, and how long a closed one is kept.

use std::io::{Read, Write};

use base64::Engine as _;

use super::*;

/// What the tests keep in the object store: larger than `binary_inline_limit`, and than one line of
/// an archive carries.
const FILE_BYTES: usize = 2_500_000;

/// Hosts on one database, whose tenants have patients, observations, files and subscriptions.
struct Deployment {
    fake: refhir_fhir::fake_s3::FakeS3,
    package: PathBuf,
    config: String,
    app: String,
    admin: postgres::Client,
    _database: Box<dyn std::any::Any>,
}

impl Deployment {
    fn new(tag: &str) -> Option<Deployment> {
        let admin = admin_url(&format!("tenants host: {tag}"))?;
        let (database, app) = database_of_an_ordinary_role(&admin, &format!("host{tag}"));
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../fhir/fixtures");
        let package = types_package(tag);
        std::fs::write(
            package.join("package.json"),
            r#"{"name":"example.archive","version":"1.2.3","fhirVersion":"4.0.1"}"#,
        )
        .unwrap();
        for entry in std::fs::read_dir(fixtures.join("minir4")).unwrap() {
            let path = entry.unwrap().path();
            if path.file_name().unwrap() != "package.json" {
                std::fs::copy(&path, package.join(path.file_name().unwrap())).unwrap();
            }
        }
        for name in [
            "Binary",
            "CodeSystem",
            "Observation",
            "Quantity",
            "Subscription",
            "ValueSet",
        ] {
            let file = format!("StructureDefinition-{name}.json");
            std::fs::copy(fixtures.join("r4").join(&file), package.join(&file)).unwrap();
        }
        let fake = refhir_fhir::fake_s3::FakeS3::start();
        let config = package.join("host.toml");
        std::fs::write(
            &config,
            format!(
                "[objects]\nbackend = \"s3\"\nendpoint = \"{}\"\nbucket = \"{}\"\n\
                 binary_inline_limit = 1000\n",
                fake.endpoint, fake.bucket
            ),
        )
        .unwrap();
        let admin = postgres::Client::connect(&database.url, postgres::NoTls).unwrap();
        Some(Deployment {
            fake,
            config: config.to_str().unwrap().to_string(),
            package,
            app,
            admin,
            _database: Box::new(database),
        })
    }

    fn start(&self, name: &str, args: &[&str]) -> Host {
        let mut all = vec!["--config", &self.config];
        all.extend(args);
        let mut host = Host::start_with_package(name, &self.app, &all, &self.package);
        host.wait_ready();
        host
    }

    fn id(&mut self, tenant: &str) -> i32 {
        let sql = "SELECT id FROM refhir_tenants WHERE name = $1";
        self.admin.query_one(sql, &[&tenant]).unwrap().get(0)
    }

    /// The tables that hold a row of a tenant that is not in the registry.
    fn leftovers(&mut self) -> Vec<String> {
        let sql = "SELECT table_name FROM information_schema.columns \
                   WHERE column_name = 'instance_id' AND table_schema = 'public'";
        let rows = self.admin.query(sql, &[]).unwrap();
        let tables: Vec<String> = rows.iter().map(|row| row.get(0)).collect();
        let mut left = Vec::new();
        for table in tables {
            let sql = format!(
                "SELECT count(*) FROM {table} t WHERE t.instance_id <> 0 AND NOT EXISTS \
                 (SELECT 1 FROM refhir_tenants r WHERE r.id = t.instance_id)"
            );
            let rows: i64 = self.admin.query_one(&sql, &[]).unwrap().get(0);
            if rows > 0 {
                left.push(format!("{table}: {rows}"));
            }
        }
        left
    }

    /// The audit trail of a tenant, as the rows are but for the ids, which are the database's.
    fn trail(&mut self, tenant: &str) -> Vec<String> {
        let id = self.id(tenant);
        let sql = "SELECT (to_jsonb(a) - 'id' - 'instance_id')::text FROM audit_log a \
                   WHERE instance_id = $1 ORDER BY id";
        let rows = self.admin.query(sql, &[&id]).unwrap();
        rows.iter().map(|row| row.get(0)).collect()
    }
}

fn get(host: &Host, tenant: &str, path: &str) -> (u16, Value) {
    let url = format!("{}/t/{tenant}/{path}", host.base());
    call("GET", &url, &[("accept", "application/fhir+json")], None)
}

fn send(host: &Host, tenant: &str, method: &str, path: &str, body: Value) -> (u16, Value) {
    let url = format!("{}/t/{tenant}/{path}", host.base());
    call(method, &url, &[], Some(&body))
}

fn take_archive(host: &Host, tenant: &str) -> Vec<u8> {
    let url = format!("{}/admin/tenants/{tenant}/archive", host.base());
    let response = ureq::get(&url)
        .set("authorization", &format!("Bearer {TOKEN}"))
        .call()
        .unwrap_or_else(|err| panic!("{err}:\n{}", host.log()));
    let mut bytes = Vec::new();
    let read = response.into_reader().read_to_end(&mut bytes);
    read.unwrap_or_else(|err| panic!("{err}:\n{}", host.log()));
    bytes
}

fn load_archive(host: &Host, tenant: &str, query: &str, archive: &[u8]) -> (u16, Value) {
    let url = format!("{}/admin/tenants/{tenant}/archive{query}", host.base());
    let sent = ureq::post(&url)
        .set("authorization", &format!("Bearer {TOKEN}"))
        .set("content-type", "application/vnd.refhir.tenant-archive")
        .send(archive);
    match sent {
        Ok(response) | Err(ureq::Error::Status(_, response)) => {
            let status = response.status();
            let text = response.into_string().unwrap();
            (status, serde_json::from_str(&text).unwrap())
        }
        Err(err) => panic!("{err}:\n{}", host.log()),
    }
}

fn unpacked(archive: &[u8]) -> String {
    let mut text = String::new();
    flate2::read::GzDecoder::new(archive)
        .read_to_string(&mut text)
        .unwrap();
    text
}

fn packed(text: &str) -> Vec<u8> {
    let mut out = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    out.write_all(text.as_bytes()).unwrap();
    out.finish().unwrap()
}

/// A tenant with resources of several versions, one deleted, one deleted and made again, a file in
/// the object store that two resources share, and terminology of its own: a code system, a value set
/// of its codes, and one that cannot be expanded.
fn fill(host: &Host, tenant: &str, family: &str) {
    for (id, name) in [("p1", family), ("p2", "Gone"), ("p3", "First")] {
        assert_eq!(put_patient(host, tenant, id, name), 201);
    }
    assert_eq!(
        put_patient(host, tenant, "p1", &format!("{family}-two")),
        200
    );
    for id in ["p2", "p3"] {
        let (status, _) = send(
            host,
            tenant,
            "DELETE",
            &format!("Patient/{id}"),
            json!(null),
        );
        assert!(status == 200 || status == 204, "{status}");
    }
    assert_eq!(put_patient(host, tenant, "p3", "Again"), 201);
    for n in 0..30 {
        let observation = json!({"resourceType": "Observation", "id": format!("o{n}"),
            "status": "final", "code": {"text": format!("code {n}")},
            "subject": {"reference": if n % 3 == 0 { "Patient/p3" } else { "Patient/p1" }},
            "effectiveDateTime": format!("2026-01-{:02}", n + 1)});
        let path = format!("Observation/o{n}");
        assert_eq!(send(host, tenant, "PUT", &path, observation).0, 201);
    }
    let content: Vec<u8> = (0..FILE_BYTES).map(|at| (at % 253) as u8).collect();
    let data = base64::engine::general_purpose::STANDARD.encode(content);
    for id in ["f1", "f2"] {
        let file = json!({"resourceType": "Binary", "id": id, "contentType": "application/pdf",
            "data": data});
        assert_eq!(
            send(host, tenant, "PUT", &format!("Binary/{id}"), file).0,
            201
        );
    }
    let include = |system: &str| json!({"include": [{"system": system}]});
    for resource in [
        json!({"resourceType": "CodeSystem", "id": "own", "url": "http://example.org/own",
            "version": "1", "status": "active", "content": "complete",
            "concept": [{"code": "a", "display": family}]}),
        json!({"resourceType": "ValueSet", "id": "own", "url": "http://example.org/own-set",
            "status": "active", "compose": include("http://example.org/own")}),
        json!({"resourceType": "ValueSet", "id": "waiting", "url": "http://example.org/waiting",
            "status": "active", "compose": include("http://example.org/not-installed")}),
    ] {
        let text = |name: &str| resource[name].as_str().unwrap().to_string();
        let path = format!("{}/{}", text("resourceType"), text("id"));
        let (status, body) = send(host, tenant, "PUT", &path, resource);
        assert_eq!(status, 201, "{body}");
    }
}

/// What a client sees of what [`fill`] made.
fn seen(host: &Host, tenant: &str) -> Vec<(String, u16, Value)> {
    let mut paths = vec![
        "Patient/p1".to_string(),
        "Patient/p2".into(),
        "Patient/p3".into(),
        "Binary/f1".into(),
        "Patient/p1/_history".into(),
        "Patient/p2/_history".into(),
        "Patient/p3/_history".into(),
        "Patient?name=Again".into(),
        "Patient?name=First".into(),
        "Patient?active=true&_sort=_id".into(),
        "Patient?_id=p1".into(),
        "Observation?subject=Patient/p3&_sort=date&_count=50".into(),
        "Observation?date=ge2026-01-20&_sort=-date&_count=50".into(),
        "Observation?_summary=count".into(),
        "Observation?subject:Patient.name=Again&_sort=date&_include=Observation:subject&_count=50"
            .into(),
        "CodeSystem/$lookup?system=http://example.org/own&code=a".into(),
    ];
    for (set, code) in [("own-set", "a"), ("own-set", "b"), ("waiting", "a")] {
        paths.push(format!(
            "ValueSet/$validate-code?url=http://example.org/{set}\
             &system=http://example.org/own&code={code}"
        ));
    }
    for id in ["p1", "p3"] {
        let (_, history) = get(host, tenant, &format!("Patient/{id}/_history"));
        for entry in history["entry"].as_array().expect("a history") {
            let etag = entry["response"]["etag"].as_str().expect("an ETag");
            let version = etag.trim_start_matches("W/").trim_matches('"');
            paths.push(format!("Patient/{id}/_history/{version}"));
        }
    }
    paths
        .into_iter()
        .map(|path| {
            let (status, mut body) = get(host, tenant, &path);
            // When the answer was made, and the id it has of its own.
            if body["resourceType"] == "Bundle" {
                let bundle = body.as_object_mut().unwrap();
                bundle.remove("id");
                bundle.remove("meta");
                bundle.remove("timestamp");
            }
            (path, status, body)
        })
        .collect()
}

fn delete(host: &Host, tenant: &str, query: &str) -> (u16, Value) {
    let path = format!("/admin/tenants/{tenant}?export=false{query}");
    host.admin("DELETE", &path, None)
}

#[test]
fn a_tenant_is_archived_removed_and_loaded_as_it_was() {
    let Some(mut deployment) = Deployment::new("archive") else {
        return;
    };
    let host = deployment.start("archive", &[]);
    for (name, family) in [("acme", "Ann"), ("other", "Otherfamily")] {
        let (status, body) = host.admin("POST", "/admin/tenants", Some(create_body(name)));
        assert_eq!(status, 201, "{body}");
        fill(&host, name, family);
    }
    let before = seen(&host, "acme");
    assert_eq!(before[0].1, 200);
    assert_eq!(before[1].1, 404);
    assert!(before.iter().any(|(_, status, _)| *status == 410));
    assert_eq!(before[9].2["total"], 2, "{}", before[9].2);
    // What no archive may hold: credentials, and what this process works on.
    let id = deployment.id("acme");
    deployment
        .admin
        .batch_execute(&format!(
            "INSERT INTO smart_oauth (instance_id, kind, id, json, exp) \
             VALUES ({id}, 'client', 'c', '{{\"secret\": \"a-live-credential\"}}', 9999999999)"
        ))
        .unwrap();

    // Open, it is archived as it is at that moment.
    let open = unpacked(&take_archive(&host, "acme"));
    assert!(open.contains("\"kind\":\"trailer\""));

    // Closed with no end, its rows stay, and it is archived still.
    let (status, closed) = delete(&host, "acme", "&grace=none");
    assert_eq!(status, 200, "{closed}");
    assert_eq!(closed["status"], "deleted");
    assert_eq!(closed["purge_after"], Value::Null, "{closed}");
    assert_eq!(get(&host, "acme", "Patient/p1").0, 410);
    let trail = deployment.trail("acme");
    assert!(trail.len() > 40, "{} audit rows", trail.len());
    let archive = take_archive(&host, "acme");
    let text = unpacked(&archive);
    let lines: Vec<Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let (manifest, trailer) = (&lines[0], &lines[lines.len() - 1]);
    assert_eq!(manifest["format"], "refhir-tenant-archive");
    assert_eq!(manifest["version"], 1);
    assert_eq!(manifest["tenant"], "acme");
    assert_eq!(manifest["fhir_version"], "4.0.1");
    assert!(manifest["packages"]
        .as_array()
        .unwrap()
        .contains(&json!("example.archive@1.2.3")));
    let of = |kind: &str| lines.iter().filter(|line| line["kind"] == kind).count();
    // p1 twice, p2 and its deletion, p3 with a deletion between, 30 observations, two files, and
    // the terminology.
    assert_eq!(of("document"), 2 + 2 + 3 + 30 + 2 + 3);
    assert_eq!(trailer["documents"], 42);
    assert_eq!(
        trailer["objects"], 1,
        "a file two resources share is there once"
    );
    assert_eq!(of("object"), 3);
    assert_eq!(trailer["audit_rows"], trail.len());
    for other in [
        "Otherfamily",
        "a-live-credential",
        "test-dcr-token",
        "smart_oauth",
        "refhir.builtin",
    ] {
        assert!(!text.contains(other), "the archive has `{other}` in it");
    }

    // Removed, nothing of it is left, and nothing of the other tenant is gone.
    let (status, removed) = delete(&host, "acme", "&grace=0");
    assert_eq!(status, 200, "{removed}");
    assert_eq!(removed["status"], "removed", "{removed}");
    assert!(removed["removed_rows"].as_u64().unwrap() > 42);
    assert_eq!(
        host.admin("GET", "/admin/tenants/acme/archive", None).0,
        404
    );
    assert_eq!(deployment.leftovers(), Vec::<String>::new());
    assert_eq!(
        deployment.fake.keys().len(),
        1,
        "{:?}",
        deployment.fake.keys()
    );
    assert_eq!(get(&host, "other", "Patient/p1").0, 200);

    // What costs as much as all the packages hold, however small the tenant is: compiling their
    // definitions, and expanding all their value sets. A tenant with terminology of its own is
    // loaded and opened with neither, since another tenant holds what the packages give it.
    let everything_read = |host: &Host| {
        let log = host.log();
        ["compiled a catalog", "expanded every value set again"]
            .map(|line| log.matches(line).count())
    };
    let read_before = everything_read(&host);

    // Loaded under its own name, it answers as it did. Whoever asks for it meanwhile is told that
    // it is active once it is served, and not when its last row is written.
    let (status, loaded) = std::thread::scope(|scope| {
        let load = scope.spawn(|| load_archive(&host, "acme", "", &archive));
        let mut statuses = Vec::new();
        while statuses.last() != Some(&json!("active")) && !load.is_finished() {
            let (_, now) = host.admin("GET", "/admin/tenants/acme", None);
            if now["status"] == "active" {
                assert_eq!(now["served"]["status"], "ready", "{now}");
                assert_eq!(get(&host, "acme", "Patient/p1").0, 200);
            }
            statuses.push(now["status"].clone());
        }
        assert!(statuses.contains(&json!("loading")), "{statuses:?}");
        load.join().unwrap()
    });
    assert_eq!(status, 201, "{loaded}\n{}", host.log());
    assert_eq!(loaded["status"], "active", "{loaded}");
    assert_eq!(
        loaded["served"]["status"],
        "ready",
        "{loaded}\n{}",
        host.log()
    );
    assert_eq!(
        loaded["loaded"],
        json!({"documents": 42, "objects": 1, "audit_rows": trail.len()})
    );
    assert_eq!(loaded["missing_packages"], json!([]));
    for (was, is) in before.iter().zip(seen(&host, "acme")) {
        assert_eq!(was, &is);
    }
    assert_eq!(everything_read(&host), read_before, "{}", host.log());
    let after = deployment.trail("acme");
    assert_eq!(after[..trail.len()], trail[..], "the trail is as it was");
    let (status, chain) = get(&host, "acme", "_audit/verify");
    assert_eq!(status, 200, "{chain}");
    assert_eq!(chain["verified"], true, "{chain}");

    // It goes on from where it was: no version id is given out twice.
    let newest = manifest["last_version_id"].as_str().unwrap();
    assert_eq!(put_patient(&host, "acme", "p1", "Later"), 200);
    let (_, later) = get(&host, "acme", "Patient?name=Later");
    assert_eq!(later["total"], 1, "{later}");
    let version = &later["entry"][0]["resource"]["meta"]["versionId"];
    let number = |text: &str| text.parse::<u64>().unwrap();
    assert!(
        number(version.as_str().unwrap()) > number(newest),
        "{version}"
    );
    assert_eq!(get(&host, "acme", "Patient?name=Ann").1["total"], 0);

    // Closed and opened again, it has its terminology, and reads no more for it than that.
    assert_eq!(delete(&host, "acme", "&grace=none").0, 200);
    let (status, body) = host.admin("POST", "/admin/tenants/acme/restore", None);
    assert_eq!(status, 200, "{body}");
    let terminology = |answers: Vec<(String, u16, Value)>| -> Vec<(String, u16, Value)> {
        let asked = answers.into_iter();
        asked.filter(|(path, _, _)| path.contains('$')).collect()
    };
    assert_eq!(
        terminology(seen(&host, "acme")),
        terminology(before.clone())
    );
    assert_eq!(everything_read(&host), read_before, "{}", host.log());

    // A name that is taken, by a tenant that is open or closed.
    assert_eq!(load_archive(&host, "acme", "", &archive).0, 409);
    assert_eq!(delete(&host, "other", "&grace=none").0, 200);
    let (status, body) = load_archive(&host, "other", "", &archive);
    assert_eq!(status, 409, "{body}");

    // Under another name, and to be read only.
    let (status, copy) = load_archive(&host, "copy", "?read_only=true", &archive);
    assert_eq!(status, 201, "{copy}");
    assert_eq!(copy["settings"]["read_only"], true, "{copy}");
    assert_eq!(family(&host, "copy", "p1"), (200, json!("Ann-two")));
    assert_eq!(get(&host, "copy", "Patient?name=Again").1["total"], 1);
    assert_eq!(get(&host, "copy", "Binary/f1").1, before[3].2);
    assert_eq!(put_patient(&host, "copy", "p1", "No"), 403);
}

#[test]
fn an_archive_that_is_not_whole_leaves_nothing() {
    let Some(mut deployment) = Deployment::new("badarchive") else {
        return;
    };
    let mut host = deployment.start("badarchive", &[]);
    let (status, body) = host.admin("POST", "/admin/tenants", Some(create_body("acme")));
    assert_eq!(status, 201, "{body}");
    fill(&host, "acme", "Ann");
    let archive = take_archive(&host, "acme");
    assert_eq!(delete(&host, "acme", "&grace=0").1["status"], "removed");

    let text = unpacked(&archive);
    let without_trailer = text[..text.trim_end().rfind('\n').unwrap() + 1].to_string();
    let mut flipped = archive.clone();
    let middle = flipped.len() / 2;
    flipped[middle] ^= 1;
    let altered = |from: &str, to: &str| {
        assert!(text.contains(from), "{from}");
        packed(&text.replacen(from, to, 1))
    };
    let cases = [
        ("cut short", archive[..archive.len() * 2 / 3].to_vec()),
        ("cut short", packed(&without_trailer)),
        ("nothing was loaded", flipped),
        ("was changed", altered("Ann-two", "Bob-two")),
        (
            "version 2 of the format",
            altered("\"version\":1", "\"version\":2"),
        ),
        (
            "FHIR 5.0.0",
            altered("\"fhir_version\":\"4.0.1\"", "\"fhir_version\":\"5.0.0\""),
        ),
        ("not", b"this is no archive".to_vec()),
    ];
    for (why, sent) in &cases {
        let (status, body) = load_archive(&host, "acme", "", sent);
        assert_eq!(status, 422, "{why}: {body}");
        assert!(
            body["error"].as_str().unwrap().contains(why),
            "{why}: {body}"
        );
        assert_eq!(
            host.admin("GET", "/admin/tenants/acme", None).0,
            404,
            "{why}"
        );
        assert_eq!(deployment.leftovers(), Vec::<String>::new(), "{why}");
        assert_eq!(deployment.fake.keys(), Vec::<String>::new(), "{why}");
    }

    // Half of it sent, and no more for now: the name is taken, and nothing is served.
    let mut slow = std::net::TcpStream::connect(("127.0.0.1", host.port)).unwrap();
    write!(
        slow,
        "POST /admin/tenants/acme/archive HTTP/1.1\r\nhost: localhost\r\n\
         authorization: Bearer {TOKEN}\r\ncontent-length: {}\r\n\r\n",
        archive.len()
    )
    .unwrap();
    slow.write_all(&archive[..archive.len() / 2]).unwrap();
    let status_of = |host: &Host| host.admin("GET", "/admin/tenants/acme", None);
    let deadline = Instant::now() + Duration::from_secs(20);
    while status_of(&host).1["status"] != "loading" {
        assert!(Instant::now() < deadline, "{:?}", status_of(&host));
        std::thread::sleep(Duration::from_millis(50));
    }
    std::thread::sleep(Duration::from_millis(500));
    assert_ne!(get(&host, "acme", "Patient/p1").0, 200);
    let (status, body) = load_archive(&host, "acme", "", &archive);
    assert_eq!(status, 409, "{body}");
    for query in ["", "&grace=0", "&grace=none"] {
        assert_eq!(delete(&host, "acme", query).0, 409, "{query}");
    }
    assert_eq!(
        host.admin("POST", "/admin/tenants/acme/restore", None).0,
        409
    );
    assert_eq!(
        host.admin("GET", "/admin/tenants/acme/archive", None).0,
        409
    );

    // The process is gone: another serves nothing of it, and the same request makes it whole.
    host.kill();
    drop(slow);
    let host = deployment.start("badarchive2", &[]);
    assert_ne!(get(&host, "acme", "Patient/p1").0, 200);
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        // Until the database has noticed that the first process is gone.
        let (status, body) = load_archive(&host, "acme", "", &archive);
        if status == 201 {
            break;
        }
        assert_eq!(status, 409, "{body}");
        assert!(Instant::now() < deadline, "{body}");
        std::thread::sleep(Duration::from_millis(200));
    }
    assert_eq!(family(&host, "acme", "p1"), (200, json!("Ann-two")));
    assert_eq!(get(&host, "acme", "Patient?name=Again").1["total"], 1);
    assert_eq!(deployment.leftovers(), Vec::<String>::new());
}

/// Every route a write can come by, each of which would succeed on a tenant that takes writes.
fn writes(host: &Host, tenant: &str) -> Vec<(&'static str, u16, Value)> {
    let patient = |family: &str| json!({"resourceType": "Patient", "name": [{"family": family}]});
    let named = |id: &str| json!({"resourceType": "Patient", "id": id, "active": false});
    let bundle = |kind: &str| {
        json!({"resourceType": "Bundle", "type": kind, "entry": [
            {"request": {"method": "POST", "url": "Patient"}, "resource": patient("Bundled")}]})
    };
    let rest = |what, method: &str, path: &str, body: Value| {
        let (status, body) = send(host, tenant, method, path, body);
        (what, status, body)
    };
    let url = |path: &str| format!("{}/t/{tenant}/{path}", host.base());
    let patched = call(
        "PATCH",
        &url("Patient/p1"),
        &[("content-type", "application/json-patch+json")],
        Some(&json!([{"op": "replace", "path": "/active", "value": false}])),
    );
    let once = call(
        "POST",
        &url("Patient"),
        &[("if-none-exist", "name=Nobody")],
        Some(&patient("Nobody")),
    );
    let meta = json!({"resourceType": "Parameters", "parameter": [{"name": "meta",
        "valueMeta": {"tag": [{"system": "urn:x", "code": "t"}]}}]});
    let graphql = json!({"query": "mutation { PatientDelete(id: \"p3\") { id } }"});
    let sync = mutate_over_sync(
        host,
        tenant,
        "Patient/update",
        json!({"id": "p1", "resource": named("p1")}),
    );
    let sync_status = match &sync["success"] {
        Value::Bool(true) => 200,
        _ if sync.to_string().contains("read-only") => 403,
        _ => 500,
    };
    let mut batch = rest("batch", "POST", "", bundle("batch"));
    if let Some(status) = batch.2["entry"][0]["response"]["status"].as_str() {
        batch.1 = status[..3].parse().unwrap();
    }
    vec![
        rest("create", "POST", "Patient", patient("New")),
        rest("update", "PUT", "Patient/p1", named("p1")),
        rest("update that creates", "PUT", "Patient/made", named("made")),
        rest("conditional update", "PUT", "Patient?_id=p1", named("p1")),
        ("patch", patched.0, patched.1),
        ("conditional create", once.0, once.1),
        rest(
            "a write that is not valid",
            "POST",
            "Patient",
            json!({"resourceType": "Patient", "nope": 1}),
        ),
        rest("transaction", "POST", "", bundle("transaction")),
        batch,
        rest("$meta", "POST", "Patient/p1/$meta", meta),
        rest(
            "a subscription",
            "POST",
            "Subscription",
            json!({"resourceType": "Subscription", "status": "requested", "reason": "r",
                "criteria": "Patient?active=true",
                "channel": {"type": "rest-hook", "endpoint": "https://example.com/hook"}}),
        ),
        ("/sync", sync_status, sync),
        rest("graphql", "POST", "graphql", graphql),
        rest("delete", "DELETE", "Patient/p1", json!(null)),
    ]
}

#[test]
fn a_read_only_tenant_refuses_every_kind_of_write() {
    let Some(mut deployment) = Deployment::new("readonly") else {
        return;
    };
    let host = deployment.start("readonly", &[]);
    for (name, read_only) in [("acme", false), ("sealed", true)] {
        let mut body = create_body(name);
        body["read_only"] = json!(read_only);
        let (status, body) = host.admin("POST", "/admin/tenants", Some(body));
        assert_eq!(status, 201, "{body}");
        assert_eq!(body["settings"]["read_only"] == true, read_only, "{body}");
    }
    assert_eq!(put_patient(&host, "sealed", "p1", "No"), 403);
    fill(&host, "acme", "Ann");
    let set = |host: &Host, read_only: bool| {
        let change = json!({"read_only": read_only});
        let (status, body) = host.admin("PATCH", "/admin/tenants/acme", Some(change));
        assert_eq!(status, 200, "{body}");
        let (_, shown) = host.admin("GET", "/admin/tenants/acme", None);
        assert_eq!(shown["settings"]["read_only"] == true, read_only, "{shown}");
    };
    set(&host, true);
    let id = deployment.id("acme");
    let documents = |deployment: &mut Deployment| -> i64 {
        let sql = "SELECT count(*) FROM documents WHERE instance_id = $1";
        deployment.admin.query_one(sql, &[&id]).unwrap().get(0)
    };
    let stored = documents(&mut deployment);
    let replica = deployment.start(
        "readonlyreplica",
        &["--role", "replica", "--primary-url", &host.base()],
    );
    replica.wait_serving("acme");
    for through in [&host, &replica] {
        for (what, status, body) in writes(through, "acme") {
            // GraphQL says it in its own way; the HTTP status is its errors'.
            let refused =
                status == 403 || (what == "graphql" && body.to_string().contains("read-only"));
            assert!(refused, "{what}: {status} {body}");
            if what == "create" {
                assert_eq!(body["resourceType"], "OperationOutcome", "{body}");
            }
        }
    }
    assert_eq!(documents(&mut deployment), stored, "something was written");

    // Everything that reads goes on, and is recorded.
    let audited = deployment.trail("acme").len();
    assert!(seen(&host, "acme")
        .iter()
        .all(|(_, status, _)| [200, 404, 410].contains(status)));
    let bundle = json!({"resourceType": "Bundle", "type": "batch", "entry": [
        {"request": {"method": "GET", "url": "Patient/p1"}},
        {"request": {"method": "DELETE", "url": "Patient/p1"}}]});
    let (status, answers) = send(&host, "acme", "POST", "", bundle);
    assert_eq!(status, 200, "{answers}");
    let answer = |n: usize| answers["entry"][n]["response"]["status"].as_str().unwrap();
    assert!(
        answer(0).starts_with("200") && answer(1).starts_with("403"),
        "{answers}"
    );
    let query = json!({"query": "{ Patient(id: \"p1\") { id } }"});
    let (status, answer) = send(&host, "acme", "POST", "graphql", query);
    assert_eq!(
        (status, &answer["data"]["Patient"]["id"]),
        (200, &json!("p1")),
        "{answer}"
    );
    wait_until("the reads to be in the trail", &host, || {
        deployment.trail("acme").len() > audited + 10
    });

    // After a restart too, until it is said otherwise.
    drop((host, replica));
    let host = deployment.start("readonly2", &[]);
    host.wait_serving("acme");
    assert_eq!(put_patient(&host, "acme", "p1", "No"), 403);
    set(&host, false);
    for (what, status, body) in writes(&host, "acme") {
        let invalid = what == "a write that is not valid";
        assert!(
            if invalid {
                status == 400 || status == 422
            } else {
                (200..300).contains(&status)
            },
            "{what}: {status} {body}"
        );
    }
}

#[test]
fn a_closed_tenant_is_kept_until_it_is_told_otherwise() {
    let Some(mut deployment) = Deployment::new("closed") else {
        return;
    };
    let host = deployment.start("closed", &[]);
    let (status, body) = host.admin("POST", "/admin/tenants", Some(create_body("acme")));
    assert_eq!(status, 201, "{body}");
    assert_eq!(put_patient(&host, "acme", "p1", "Ann"), 201);

    let (status, held) = delete(&host, "acme", "&grace=none");
    assert_eq!(
        (status, &held["purge_after"]),
        (200, &Value::Null),
        "{held}"
    );
    // With nothing said, nothing changes.
    let (status, same) = delete(&host, "acme", "");
    assert_eq!(
        (status, &same["purge_after"]),
        (200, &Value::Null),
        "{same}"
    );
    assert_eq!(delete(&host, "acme", "&grace=soon").0, 400);
    let (status, body) = host.admin("POST", "/admin/tenants", Some(create_body("acme")));
    assert_eq!(status, 409, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("grace=0"),
        "{body}"
    );
    let (status, back) = host.admin("POST", "/admin/tenants/acme/restore", None);
    assert_eq!(status, 200, "{back}");
    assert_eq!(family(&host, "acme", "p1"), (200, json!("Ann")));
    // One that is open already stays as it is.
    let (status, open) = host.admin("POST", "/admin/tenants/acme/restore", None);
    assert_eq!((status, &open["status"]), (200, &json!("active")), "{open}");

    // Given a day, and then no end again, here and by the command.
    let (_, day) = delete(&host, "acme", "&grace=7d");
    assert!(day["purge_after"].is_string(), "{day}");
    let (_, none) = delete(&host, "acme", "&grace=none");
    assert_eq!(none["purge_after"], Value::Null, "{none}");
    let command = |args: &[&str]| cli(&deployment.app, args);
    let (code, said) = command(&["delete", "acme", "--yes", "--grace", "30d"]);
    assert_eq!(code, 0, "{said}");
    let shown = host.admin("GET", "/admin/tenants/acme", None).1;
    assert!(shown["purge_after"].is_string(), "{shown}");
    let (code, said) = command(&["delete", "acme", "--yes", "--grace", "none"]);
    assert_eq!(code, 0, "{said}");
    assert!(said.contains("kept until"), "{said}");
    let (_, said) = command(&["show", "acme"]);
    assert!(said.contains("kept until told otherwise"), "{said}");

    // Not under an archive that is being read, which holds this lock.
    let id = deployment.id("acme");
    let mut reader = deployment.admin.transaction().unwrap();
    reader
        .execute(
            "SELECT pg_advisory_xact_lock_shared($1, $2)",
            &[&0x7265_6669i32, &id],
        )
        .unwrap();
    let (status, busy) = delete(&host, "acme", "&grace=0");
    assert_eq!(status, 409, "{busy}");
    assert!(
        busy["error"].as_str().unwrap().contains("being archived"),
        "{busy}"
    );
    let shown = host.admin("GET", "/admin/tenants/acme", None).1;
    assert_eq!(
        (&shown["status"], &shown["purge_after"]),
        (&json!("deleted"), &Value::Null)
    );
    // One that is open is closed all the same, and the answer does not say that it is removed.
    let (status, back) = host.admin("POST", "/admin/tenants/acme/restore", None);
    assert_eq!(status, 200, "{back}");
    let (status, closed) = delete(&host, "acme", "&grace=0s");
    assert_eq!(
        (status, &closed["status"]),
        (200, &json!("deleted")),
        "{closed}"
    );
    reader.commit().unwrap();

    let (status, removed) = delete(&host, "acme", "&grace=0s");
    assert_eq!(
        (status, &removed["status"]),
        (200, &json!("removed")),
        "{removed}"
    );
    for (method, path) in [
        ("GET", "/admin/tenants/acme"),
        ("GET", "/admin/tenants/acme/archive"),
        ("POST", "/admin/tenants/acme/restore"),
        ("DELETE", "/admin/tenants/acme?grace=0s"),
    ] {
        assert_eq!(host.admin(method, path, None).0, 404, "{method} {path}");
    }
    assert_eq!(deployment.leftovers(), Vec::<String>::new());
}

#[test]
fn a_replica_sends_archives_to_and_from_the_primary() {
    let Some(deployment) = Deployment::new("archivereplica") else {
        return;
    };
    let primary = deployment.start("archiveprimary", &[]);
    // With a package from a directory, which is not there any more when the archive is opened.
    let own = types_package("own");
    let mut body = create_body("acme");
    body["packages"] = json!([own.to_str().unwrap()]);
    let (status, body) = primary.admin("POST", "/admin/tenants", Some(body));
    assert_eq!(status, 201, "{body}");
    fill(&primary, "acme", "Ann");
    let replica = deployment.start(
        "archivereplica",
        &["--role", "replica", "--primary-url", &primary.base()],
    );
    let archive = take_archive(&replica, "acme");
    assert!(unpacked(&archive).contains("\"kind\":\"trailer\""));
    std::fs::remove_dir_all(&own).unwrap();
    assert_eq!(
        replica.admin("GET", "/admin/tenants/ghost/archive", None).0,
        404
    );
    let (status, loaded) = load_archive(&replica, "copy", "?read_only=true", &archive);
    assert_eq!(status, 201, "{loaded}");
    assert_eq!(loaded["loaded"]["objects"], 1, "{loaded}");
    assert_eq!(loaded["missing_packages"], json!(["example.own@1.2.3"]));
    assert_eq!(loaded["settings"]["packages"], json!([]), "{loaded}");
    assert_eq!(family(&primary, "copy", "p1"), (200, json!("Ann-two")));
    replica.wait_serving("copy");
    wait_until("the replica to serve it", &replica, || {
        family(&replica, "copy", "p1") == (200, json!("Ann-two"))
    });
    assert_eq!(get(&replica, "copy", "Patient?name=Again").1["total"], 1);
    assert_eq!(put_patient(&replica, "copy", "p9", "No"), 403);
    let cut = &archive[..archive.len() / 2];
    assert_eq!(load_archive(&replica, "cut", "", cut).0, 422);
}

/// An archive ReFHIR 0.3 wrote, kept as it is: whatever becomes of ReFHIR, version 1 of the format is
/// this, and has to load. Its tenant had a package, `example.gone`, that can no longer be had. The
/// temperature in `Observation/o1` is written `38.60`, as a client may send it.
const VERSION_1: &[u8] = include_bytes!("fixtures/version-1.tenant-archive");

#[test]
fn an_archive_of_version_1_loads_without_a_package_that_is_gone() {
    let Some(mut deployment) = Deployment::new("version1") else {
        return;
    };
    let host = deployment.start("version1", &[]);
    let (status, loaded) = load_archive(&host, "again", "?read_only=true", VERSION_1);
    assert_eq!(status, 201, "{loaded}\n{}", host.log());
    assert_eq!(loaded["missing_packages"], json!(["example.gone@1.0.0"]));
    assert_eq!(loaded["settings"]["packages"], json!([]), "{loaded}");
    assert_eq!(loaded["settings"]["update_as_create"], true, "{loaded}");
    assert_eq!(loaded["settings"]["limits"]["connections"], 3, "{loaded}");

    assert_eq!(family(&host, "again", "p1"), (200, json!("Third")));
    let total = |path: &str| get(&host, "again", path).1["total"].clone();
    assert_eq!(total("Patient/p1/_history"), 3);
    assert_eq!(total("Patient?name=Third"), 1);
    assert_eq!(total("Patient?name=Second"), 0);
    assert_eq!(total("Observation?subject=Patient/p1"), 2);
    assert_eq!(get(&host, "again", "Patient/p2").0, 404);
    let (status, file) = get(&host, "again", "Binary/f1");
    assert_eq!(status, 200, "{file}");
    let data = file["data"].as_str().expect("the content");
    let data = base64::engine::general_purpose::STANDARD
        .decode(data)
        .unwrap();
    assert_eq!(data, vec![b'f'; 1_500]);
    assert_eq!(get(&host, "again", "_audit/verify").1["verified"], true);

    // Written out again it is the same lines, to the byte, but for the audit rows made since.
    let lines = |text: &str| -> Vec<String> {
        let kept = [
            "{\"kind\":\"document\"",
            "{\"kind\":\"object\"",
            "{\"kind\":\"audit\"",
        ];
        let lines = text
            .lines()
            .filter(|line| kept.iter().any(|kind| line.starts_with(kind)));
        lines.map(str::to_string).collect()
    };
    let (was, is) = (unpacked(VERSION_1), unpacked(&take_archive(&host, "again")));
    assert!(was.contains("\"value\":38.60"));
    let (was, is) = (lines(&was), lines(&is));
    assert!(was.len() > 15 && is.len() >= was.len());
    assert_eq!(is[..was.len()], was[..]);
    assert_eq!(deployment.leftovers(), Vec::<String>::new());
}
