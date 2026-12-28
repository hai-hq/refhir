//! One `refhir --all-tenants` process serving many tenants of a shared Postgres database, which
//! tenants are created in over HTTP. These start the real binary, as `cluster.rs` does, and need
//! `REFHIR_TEST_POSTGRES_URL` (a role that may `CREATE DATABASE` and `CREATE ROLE`).

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

mod common;
use common::{admin_url, database_of_an_ordinary_role, free_port};

const TOKEN: &str = "test-admin-token";

/// A directory with the resource types a user needs, so a tenant has more than the core ones.
/// The keys of the store in the tests that have one.
const S3_TEST_KEYS: [(&str, &str); 2] = [
    ("REFHIR_S3_ACCESS_KEY_ID", "TESTKEY"),
    ("REFHIR_S3_SECRET_ACCESS_KEY", "testsecret"),
];

fn types_package(tag: &str) -> PathBuf {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "refhir-host-{tag}-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("package.json"),
        format!(r#"{{"name":"example.{tag}","version":"1.2.3","fhirVersion":"4.0.1"}}"#),
    )
    .unwrap();
    std::fs::write(
        dir.join("StructureDefinition-Basic.json"),
        r#"{"resourceType":"StructureDefinition","url":"http://hl7.org/fhir/StructureDefinition/Basic","name":"Basic","status":"active","kind":"resource","abstract":false,"type":"Basic","fhirVersion":"4.0.1","derivation":"specialization","snapshot":{"element":[{"path":"Basic","min":0,"max":"*"}]}}"#,
    )
    .unwrap();
    dir
}

struct NoNetwork;

impl refhir_fhir::PackageFetcher for NoNetwork {
    fn fetch(&self, name: &str, version: &str, _dest: &Path) -> Result<(), refhir_fhir::FhirError> {
        panic!("{name}@{version} was fetched, and nothing here may fetch");
    }
}

/// A file of prepared packages for the release (R4 core and SDC, tiny ones), as a release archive
/// has, so that every tenant is given them from the one shared copy.
fn prepared_packages(tag: &str) -> PathBuf {
    let scratch =
        std::env::temp_dir().join(format!("refhir-host-bundle-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&scratch);
    let minir4 = Path::new(env!("CARGO_MANIFEST_DIR")).join("../fhir/fixtures/minir4");
    let core = scratch.join("core");
    std::fs::create_dir_all(&core).unwrap();
    for entry in std::fs::read_dir(&minir4).unwrap() {
        let entry = entry.unwrap();
        std::fs::copy(entry.path(), core.join(entry.file_name())).unwrap();
    }
    std::fs::write(
        core.join("package.json"),
        r#"{"name":"hl7.fhir.r4.core","version":"4.0.1","fhirVersion":"4.0.1"}"#,
    )
    .unwrap();
    std::fs::write(core.join(".complete"), "ab".repeat(32)).unwrap();
    let sdc = types_package("sdc");
    std::fs::write(
        sdc.join("package.json"),
        r#"{"name":"hl7.fhir.uv.sdc","version":"4.0.0","fhirVersion":"4.0.1"}"#,
    )
    .unwrap();
    std::fs::write(sdc.join(".complete"), "cd".repeat(32)).unwrap();
    let bundle = scratch.join("packages.bundle");
    refhir_fhir::write_prepared(
        &bundle,
        &[
            core.to_str().unwrap().to_string(),
            sdc.to_str().unwrap().to_string(),
        ],
        &NoNetwork,
        &scratch.join("cache"),
    )
    .unwrap();
    bundle
}

struct Host {
    child: Child,
    port: u16,
    dir: PathBuf,
    log: PathBuf,
}

impl Host {
    fn start(name: &str, database: &str, args: &[&str]) -> Host {
        Self::spawn(name, database, args, None, false, None)
    }

    /// A host whose tenants are given the FHIR package in `package` (a directory) instead of the
    /// small one the other tests use.
    fn start_with_package(name: &str, database: &str, args: &[&str], package: &Path) -> Host {
        Self::spawn(name, database, args, None, false, Some(package))
    }

    /// A host whose tenants are given the release's packages from `bundle` (a file of prepared
    /// packages, as a release archive has), which tenants share, instead of a package directory.
    fn start_with_bundle(name: &str, database: &str, args: &[&str], bundle: &Path) -> Host {
        Self::spawn(name, database, args, Some(bundle), false, None)
    }

    /// [`Host::start_with_bundle`] for a host that gets ready for its first tenant, as it does by
    /// default, in the background.
    fn start_warming_up(name: &str, database: &str, args: &[&str], bundle: &Path) -> Host {
        Self::spawn(name, database, args, Some(bundle), true, None)
    }

    fn spawn(
        name: &str,
        database: &str,
        args: &[&str],
        bundle: Option<&Path>,
        warm_up: bool,
        package: Option<&Path>,
    ) -> Host {
        let port = free_port();
        let dir = std::env::temp_dir().join(format!("refhir-host-{name}-{port}"));
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("server.log");
        let file = std::fs::File::create(&log).unwrap();
        let minir4 = package.map(Path::to_path_buf).unwrap_or_else(|| {
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../fhir/fixtures/minir4")
        });
        let mut command = Command::new(env!("CARGO_BIN_EXE_refhir"));
        command
            .current_dir(&dir)
            .args(["--postgres", database, "--all-tenants"])
            .args(["--bind", &format!("127.0.0.1:{port}")])
            .args(["--export-dir", dir.join("export").to_str().unwrap()])
            .args(args);
        match bundle {
            Some(bundle) => command.env("REFHIR_PACKAGE_BUNDLE", bundle),
            None => command
                .arg("--package")
                .arg(&minir4)
                .env("REFHIR_SKIP_DEFAULT_PACKAGES", "1"),
        };
        let child = command
            .env("REFHIR_ADMIN_TOKEN", TOKEN)
            // Read only by a host whose configuration turns the commit stream on.
            .env("REFHIR_CLUSTER_SECRET", "test-cluster-secret-0123456789")
            // What a host does in the background at its start is for the tests of it to ask for.
            .env("REFHIR_TENANTS_WARM_UP", if warm_up { "1" } else { "0" })
            // The same on every process of a deployment, as tenants' SMART secrets come from them.
            .env("REFHIR_SMART_DCR_TOKEN", "test-dcr-token")
            .env(
                "REFHIR_SMART_CONFIDENTIAL_SECRET",
                "test-confidential-secret",
            )
            .env("REFHIR_PACKAGE_CACHE", dir.join("packages"))
            // For a host whose configuration names an object store.
            .envs(S3_TEST_KEYS)
            .stdout(Stdio::from(file.try_clone().unwrap()))
            .stderr(Stdio::from(file))
            .spawn()
            .expect("start refhir");
        Host {
            child,
            port,
            dir,
            log,
        }
    }

    fn base(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    fn log(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    fn wait_ready(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(90);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                panic!("the host exited ({status}):\n{}", self.log());
            }
            if call("GET", &format!("{}/readyz", self.base()), &[], None).0 == 200 {
                return;
            }
            assert!(Instant::now() < deadline, "not ready:\n{}", self.log());
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Waits until the host has made what a new tenant starts from (it does, in the background,
    /// from its start), so that what a test measures is not slowed by it.
    fn wait_warm(&self) {
        let deadline = Instant::now() + Duration::from_secs(90);
        loop {
            let log = self.log();
            if log.contains("ready to make tenants") || log.contains("are not warmed up") {
                return;
            }
            assert!(Instant::now() < deadline, "not warmed up:\n{log}");
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    fn admin(&self, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        call(
            method,
            &format!("{}{path}", self.base()),
            &[("authorization", &format!("Bearer {TOKEN}"))],
            body.as_ref(),
        )
    }

    /// Waits until a tenant's FHIR API answers 200 on `/metadata`.
    fn wait_serving(&self, tenant: &str) {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if call(
                "GET",
                &format!("{}/t/{tenant}/metadata", self.base()),
                &[],
                None,
            )
            .0 == 200
            {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "tenant {tenant} was not served:\n{}",
                self.log()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        self.kill();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn call(method: &str, url: &str, headers: &[(&str, &str)], body: Option<&Value>) -> (u16, Value) {
    let mut request = ureq::request(method, url).timeout(Duration::from_secs(60));
    for (name, value) in headers {
        request = request.set(name, value);
    }
    let outcome = match body {
        Some(body) => request
            .set("content-type", "application/json")
            .send_string(&body.to_string()),
        None => request.call(),
    };
    match outcome {
        Ok(response) | Err(ureq::Error::Status(_, response)) => {
            let status = response.status();
            let text = response.into_string().unwrap_or_default();
            (
                status,
                serde_json::from_str(&text).unwrap_or(Value::String(text)),
            )
        }
        Err(_) => (0, Value::Null),
    }
}

fn put_patient(host: &Host, tenant: &str, id: &str, family: &str) -> u16 {
    call(
        "PUT",
        &format!("{}/t/{tenant}/Patient/{id}", host.base()),
        &[],
        Some(&json!({"resourceType": "Patient", "id": id, "active": true, "name": [{"family": family}]})),
    )
    .0
}

fn family(host: &Host, tenant: &str, id: &str) -> (u16, Value) {
    let (status, body) = call(
        "GET",
        &format!("{}/t/{tenant}/Patient/{id}", host.base()),
        &[],
        None,
    );
    (status, body["name"][0]["family"].clone())
}

fn cli(database: &str, args: &[&str]) -> (i32, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_refhir"))
        .arg("tenant")
        .args(args)
        .args(["--postgres", database])
        .output()
        .expect("run refhir tenant");
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    (output.status.code().unwrap_or(-1), text)
}

/// What the list of tenants says of how tenant `name` is served.
fn listed(host: &Host, name: &str) -> Value {
    let (_, body) = host.admin("GET", "/admin/tenants", None);
    let tenants = body["tenants"].as_array().expect("tenants");
    let tenant = tenants.iter().find(|tenant| tenant["name"] == name);
    tenant.expect("a listed tenant")["served"].clone()
}

fn create_body(name: &str) -> Value {
    json!({"name": name, "update_as_create": true, "smart": false})
}

#[test]
fn tenants_are_created_over_http_and_served_at_once_by_the_one_process() {
    let Some(admin) = admin_url("tenants host: admin API") else {
        return;
    };
    let (_database, app) = database_of_an_ordinary_role(&admin, "hostadmin");
    let mut host = Host::start("admin", &app, &[]);
    host.wait_ready();

    // Without the admin credentials nothing is created, listed or deleted.
    for (method, path, body) in [
        ("GET", "/admin/tenants", None),
        ("POST", "/admin/tenants", Some(create_body("nope"))),
        ("GET", "/admin/tenants/nope", None),
        ("DELETE", "/admin/tenants/nope", None),
    ] {
        let (status, _) = call(
            method,
            &format!("{}{path}", host.base()),
            &[],
            body.as_ref(),
        );
        assert_eq!(status, 401, "{method} {path}");
        let (status, _) = call(
            method,
            &format!("{}{path}", host.base()),
            &[("authorization", "Bearer wrong")],
            body.as_ref(),
        );
        assert_eq!(status, 401, "{method} {path} with a wrong token");
    }
    assert_eq!(
        host.admin("GET", "/admin/tenants", None).1["tenants"],
        json!([])
    );

    // Creating a tenant is one call, and idempotent.
    let package = types_package("acme");
    let mut acme = create_body("acme");
    acme["packages"] = json!([package.to_str().unwrap()]);
    acme["limits"] = json!({"requests_per_second": 1000.0, "connections": 2});
    let (status, created) = host.admin("POST", "/admin/tenants", Some(acme.clone()));
    assert_eq!(status, 201, "{created}\n{}", host.log());
    assert_eq!(created["name"], "acme");
    assert_eq!(created["status"], "active");
    assert_eq!(
        created["public_url"],
        format!("http://127.0.0.1:{}/t/acme", host.port)
    );
    assert_eq!(created["served"]["status"], "ready");
    let (status, again) = host.admin("POST", "/admin/tenants", Some(acme.clone()));
    assert_eq!(status, 200, "{again}");
    assert_eq!(again["id"], created["id"]);
    // The same name with other settings is a conflict, not a change.
    let (status, _) = host.admin("POST", "/admin/tenants", Some(create_body("acme")));
    assert_eq!(status, 409);
    for bad in [
        json!({"name": "Not Valid"}),
        json!({"name": "x", "bogus": 1}),
        json!({}),
    ] {
        let (status, _) = host.admin("POST", "/admin/tenants", Some(bad));
        assert!(status == 400 || status == 422, "{status}");
    }
    let (status, body) = host.admin(
        "POST",
        "/admin/tenants",
        Some(json!({"name": "smarty", "smart": true})),
    );
    assert_eq!(status, 422, "SMART needs a login: {body}");
    let (status, body) = host.admin(
        "POST",
        "/admin/tenants",
        Some(json!({"name": "broken", "packages": ["/no/such/package/dir"]})),
    );
    assert_eq!(status, 422, "{body}");
    assert_eq!(
        host.admin("GET", "/admin/tenants/broken", None).0,
        404,
        "a tenant that cannot open is not kept"
    );

    let (status, _) = host.admin("POST", "/admin/tenants", Some(create_body("beta")));
    assert_eq!(status, 201);

    // What an operator installs is not counted against the tenant that is given it.
    let (_, empty) = host.admin("GET", "/admin/tenants/acme", None);
    assert_eq!(empty["served"]["disk_bytes"], 0, "{empty}");
    assert_eq!(empty["served"]["audit_bytes"], 0, "{empty}");

    // Each is its own server at its own address.
    assert_eq!(put_patient(&host, "acme", "p1", "Ann"), 201);
    assert_eq!(put_patient(&host, "beta", "p1", "Bee"), 201);
    assert_eq!(family(&host, "acme", "p1"), (200, json!("Ann")));
    assert_eq!(family(&host, "beta", "p1"), (200, json!("Bee")));
    assert_eq!(
        call(
            "GET",
            &format!("{}/t/nobody/Patient/p1", host.base()),
            &[],
            None
        )
        .0,
        404
    );
    // The package made for acme alone is acme's.
    let basic = |tenant: &str| {
        call(
            "GET",
            &format!("{}/t/{tenant}/Basic", host.base()),
            &[],
            None,
        )
        .0
    };
    assert_eq!(basic("acme"), 200);
    assert_ne!(basic("beta"), 200, "beta has no Basic");

    // Status, size and package versions.
    let (status, shown) = host.admin("GET", "/admin/tenants/acme", None);
    assert_eq!(status, 200);
    assert!(shown["size"]["documents"].as_u64().unwrap() >= 1, "{shown}");
    assert!(shown["size"]["bytes"].as_u64().unwrap() > 0);
    // Records take more disk than their rows alone, for the indexes on them.
    let served = &shown["served"];
    assert_eq!(served["storage_bytes"], shown["size"]["bytes"], "{shown}");
    assert!(
        served["disk_bytes"].as_u64().unwrap() > served["storage_bytes"].as_u64().unwrap(),
        "{shown}"
    );
    assert!(
        served["disk_measured_seconds_ago"].as_u64().is_some(),
        "{shown}"
    );
    let packages = shown["packages"].to_string();
    assert!(
        packages.contains("example.acme") && packages.contains("1.2.3"),
        "{packages}"
    );
    assert_eq!(shown["settings"]["limits"]["connections"], 2);
    let (_, listed) = host.admin("GET", "/admin/tenants", None);
    assert_eq!(listed["tenants"].as_array().unwrap().len(), 2);

    // Per-tenant counters.
    let metrics = call(
        "GET",
        &format!("{}/admin/metrics", host.base()),
        &[("authorization", &format!("Bearer {TOKEN}"))],
        None,
    )
    .1;
    let metrics = metrics.as_str().unwrap();
    assert!(
        metrics.contains("refhir_tenant_up{tenant=\"acme\"} 1"),
        "{metrics}"
    );
    assert!(
        metrics.contains("refhir_tenant_connections_max{tenant=\"acme\"} 2"),
        "{metrics}"
    );

    // The CLI is the same registry: a tenant it creates is served by the running process.
    let (code, said) = cli(&app, &["create", "gamma", "--update-as-create"]);
    assert_eq!(code, 0, "{said}");
    host.wait_serving("gamma");
    assert_eq!(put_patient(&host, "gamma", "p1", "Gus"), 201);
    let (code, said) = cli(&app, &["list"]);
    assert!(said.contains("gamma") && said.contains("acme"), "{said}");
    assert_eq!(code, 0);
    let (_, shown) = host.admin("GET", "/admin/tenants/gamma", None);
    assert_eq!(shown["status"], "active");
    let _ = std::fs::remove_dir_all(package);
}

/// What a process that serves many tenants costs per tenant depends on tenants with the same
/// definitions holding one compiled copy of them, which happens only if every step of opening a
/// tenant (its packages, the built-in terminology, the repair) leaves it with what the others
/// have. The admin API says whether a tenant holds the shared one.
#[test]
fn tenants_given_the_same_packages_share_one_catalog() {
    let Some(admin) = admin_url("tenants host: shared catalog") else {
        return;
    };
    let (_database, app) = database_of_an_ordinary_role(&admin, "hostshare");
    let bundle = prepared_packages("share");
    let mut host = Host::start_with_bundle("share", &app, &[], &bundle);
    host.wait_ready();
    for name in ["a", "b"] {
        let (status, created) = host.admin("POST", "/admin/tenants", Some(create_body(name)));
        assert_eq!(status, 201, "{created}\n{}", host.log());
        assert_eq!(created["served"]["status"], "ready", "{created}");
        host.wait_serving(name);
    }
    // Two given a package from a directory as well: it is stored once, the second tenant is given
    // it without reading it, and they hold one catalog with each other.
    let own = types_package("own");
    let compiled = |host: &Host| {
        host.log()
            .matches("compiled a catalog for tenants to share")
            .count()
    };
    let mut compiles = Vec::new();
    for name in ["own", "own-too"] {
        let before = compiled(&host);
        let mut body = create_body(name);
        body["packages"] = json!([own.to_str().unwrap()]);
        let (status, created) = host.admin("POST", "/admin/tenants", Some(body));
        assert_eq!(status, 201, "{created}\n{}", host.log());
        host.wait_serving(name);
        compiles.push(compiled(&host) - before);
    }
    // The second compiles nothing: every catalog it passes through on its way was kept.
    assert!(
        compiles[0] > 0 && compiles[1] == 0,
        "{compiles:?}\n{}",
        host.log()
    );
    let log = host.log();
    let own_installs = |how: &str| {
        log.lines()
            .filter(|line| line.contains("installed example.own@1.2.3") && line.contains(how))
            .count()
    };
    assert_eq!(own_installs(", store "), 1, "{log}");
    assert_eq!(own_installs("; linked "), 1, "{log}");
    for (name, shared) in [("a", true), ("b", true), ("own", true), ("own-too", true)] {
        let (status, tenant) = host.admin("GET", &format!("/admin/tenants/{name}"), None);
        assert_eq!(status, 200, "{tenant}");
        assert_eq!(
            tenant["served"]["shared_catalog"],
            json!(shared),
            "tenant {name}: {tenant}\n{}",
            host.log()
        );
    }
    // A restart gives the same: the tenants are opened again and put with each other's.
    host.kill();
    let mut host = Host::start_with_bundle("share-again", &app, &[], &bundle);
    host.wait_ready();
    for name in ["a", "b"] {
        host.wait_serving(name);
        let (_, tenant) = host.admin("GET", &format!("/admin/tenants/{name}"), None);
        assert_eq!(tenant["served"]["shared_catalog"], json!(true), "{tenant}");
    }
}

/// What a tenant costs to make: the process gets ready for the first before one is asked for, and
/// a tenant made after that is given the shared packages and the catalog that was compiled, and
/// nothing is read from the prepared file or compiled for it. A create that takes tens of seconds,
/// as one that compiled the catalog again does, is what this keeps out; it counts what is done and
/// not how long it takes, so a slow machine does not flake it.
#[test]
fn a_tenant_made_after_the_start_compiles_no_catalog() {
    let Some(admin) = admin_url("tenants host: tenants made later") else {
        return;
    };
    let (_database, app) = database_of_an_ordinary_role(&admin, "hostlater");
    let bundle = prepared_packages("later");
    let mut host = Host::start_warming_up("later", &app, &[], &bundle);
    host.wait_ready();
    // The process makes a tenant of its own to get ready, and removes it again.
    host.wait_warm();
    assert!(
        host.log().contains("ready to make tenants"),
        "{}",
        host.log()
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    let (status, listed) = loop {
        let (status, listed) = host.admin("GET", "/admin/tenants", None);
        if status != 200
            || listed["tenants"]
                .as_array()
                .is_some_and(|tenants| tenants.is_empty())
        {
            break (status, listed);
        }
        assert!(
            Instant::now() < deadline,
            "the warm-up tenant stayed: {listed}"
        );
        std::thread::sleep(Duration::from_millis(100));
    };
    assert_eq!(status, 200, "{listed}");
    assert_eq!(
        listed["tenants"],
        json!([]),
        "no tenant is left from the warm-up"
    );
    // Nobody can have a tenant of that name, or see one.
    let (status, body) = host.admin("POST", "/admin/tenants", Some(create_body("refhir-warm")));
    assert!(status == 400 || status == 422, "{status} {body}");
    let (status, _) = host.admin("GET", "/admin/tenants/refhir-warm", None);
    assert_eq!(status, 404);
    let (status, _) = host.admin("DELETE", "/admin/tenants/refhir-warm", None);
    assert_eq!(status, 404);

    let compiled = |host: &Host| {
        host.log()
            .matches("compiled a catalog for tenants to share")
            .count()
    };
    let after_warm_up = compiled(&host);
    assert!(
        after_warm_up > 0,
        "the warm-up compiles the catalog:\n{}",
        host.log()
    );
    for name in ["first", "second", "third"] {
        let started = Instant::now();
        let (status, created) = host.admin("POST", "/admin/tenants", Some(create_body(name)));
        assert_eq!(status, 201, "{created}\n{}", host.log());
        assert_eq!(
            created["served"]["shared_catalog"],
            json!(true),
            "{created}"
        );
        eprintln!("tenant {name} was made in {:.1?}", started.elapsed());
        assert_eq!(
            compiled(&host),
            after_warm_up,
            "tenant {name} compiled a catalog that the warm-up had compiled:\n{}",
            host.log()
        );
    }
    // Each was given the packages from the copy the warm-up stored, and none was read for it.
    let log = host.log();
    assert!(
        log.matches("without reading it; linked").count() >= 3,
        "{log}"
    );
}

#[test]
fn a_restart_serves_every_tenant_as_it_was() {
    let Some(admin) = admin_url("tenants host: restart") else {
        return;
    };
    let (_database, app) = database_of_an_ordinary_role(&admin, "hostrestart");
    let settings = types_package("restart");
    let config = |file: &str, tenants: &str| {
        let path = settings.join(file);
        std::fs::write(&path, format!("[tenants]\n{tenants}\n")).unwrap();
        path.to_str().unwrap().to_string()
    };
    let often = config("storage.toml", "storage_check_interval = \"1s\"");
    let mut host = Host::start("restart", &app, &["--config", &often]);
    host.wait_ready();
    let names: Vec<String> = (0..6).map(|n| format!("t{n}")).collect();
    for name in &names {
        let (status, body) = host.admin("POST", "/admin/tenants", Some(create_body(name)));
        assert_eq!(status, 201, "{body}");
        assert_eq!(put_patient(&host, name, "p1", name), 201);
    }

    // A tenant's disk is measured when it is asked for and not otherwise, by default: not by the
    // background, which has been round again once it has seen another write, nor by the list or
    // the metrics, which leave out what was never measured.
    let metrics = |host: &Host| host.admin("GET", "/admin/metrics", None).1.to_string();
    let another_round = |id: &str| {
        wait_until("a measurement of storage", &host, || {
            listed(&host, "t0")["storage_bytes"].is_u64()
        });
        let before = listed(&host, "t0")["storage_bytes"].clone();
        assert_eq!(put_patient(&host, "t0", id, "more"), 201);
        wait_until("another measurement of storage", &host, || {
            listed(&host, "t0")["storage_bytes"] != before
        });
    };
    another_round("more1");
    for name in &names {
        let served = listed(&host, name);
        assert_eq!(served["disk_bytes"], Value::Null, "{name}: {served}");
        assert_eq!(served["audit_bytes"], Value::Null, "{name}: {served}");
    }
    assert!(!metrics(&host).contains("refhir_tenant_disk_bytes"));
    let (_, asked) = host.admin("GET", "/admin/tenants/t0", None);
    let disk = asked["served"]["disk_bytes"].as_u64().unwrap();
    assert!(disk > 0, "{asked}");
    another_round("more2");
    let served = listed(&host, "t0");
    assert_eq!(served["disk_bytes"], disk, "the last figure: {served}");
    assert!(served["disk_measured_seconds_ago"].is_u64(), "{served}");
    assert_eq!(listed(&host, "t1")["disk_bytes"], Value::Null);
    let text = metrics(&host);
    assert_eq!(text.matches("refhir_tenant_disk_bytes{").count(), 1);

    let (status, _) = host.admin("DELETE", "/admin/tenants/t5?export=false", None);
    assert_eq!(status, 200);
    host.kill();

    // With `disk_check_interval` the background measures every tenant, with nobody asking.
    let disks = config("disk.toml", "disk_check_interval = \"1s\"");
    let mut host = Host::start("restart-again", &app, &["--config", &disks]);
    host.wait_ready();
    wait_until("a measurement of every tenant's disk", &host, || {
        names[..5]
            .iter()
            .all(|name| listed(&host, name)["disk_bytes"].is_u64())
    });
    let disk = listed(&host, "t0")["disk_bytes"].clone();
    for name in &names[..5] {
        host.wait_serving(name);
        assert_eq!(family(&host, name, "p1"), (200, json!(name)));
    }
    // The tenant that was deleted is still deleted.
    let (status, _) = call(
        "GET",
        &format!("{}/t/t5/Patient/p1", host.base()),
        &[],
        None,
    );
    assert_eq!(status, 410);
    let (_, shown) = host.admin("GET", "/admin/tenants/t5", None);
    assert_eq!(shown["status"], "deleted");
    // And what the tenants have in common did not leak: one tenant's writes since are its own.
    assert_eq!(put_patient(&host, "t0", "p2", "new"), 201);
    assert_eq!(family(&host, "t1", "p2").0, 404);
    wait_until("another measurement of the disk", &host, || {
        listed(&host, "t0")["disk_bytes"] != disk
    });
}

#[test]
fn deleting_a_tenant_while_it_serves_traffic_leaves_the_others_serving() {
    let Some(admin) = admin_url("tenants host: delete under traffic") else {
        return;
    };
    let (_database, app) = database_of_an_ordinary_role(&admin, "hostdelete");
    let mut host = Host::start("delete", &app, &["--tenant-domain", "fhir.test"]);
    host.wait_ready();
    for name in ["doomed", "stays"] {
        let (status, body) = host.admin("POST", "/admin/tenants", Some(create_body(name)));
        assert_eq!(status, 201, "{body}");
        assert_eq!(put_patient(&host, name, "p1", name), 201);
    }
    let (status, _) = host.admin("DELETE", "/admin/tenants/ghost", None);
    assert_eq!(status, 404);

    // Traffic on both tenants, from threads, while one is deleted.
    let stop = Arc::new(AtomicBool::new(false));
    let base = host.base();
    let workers: Vec<_> = ["doomed", "stays"]
        .into_iter()
        .flat_map(|name| (0..3).map(move |worker| (name, worker)))
        .map(|(name, worker)| {
            let (stop, base) = (stop.clone(), base.clone());
            std::thread::spawn(move || {
                // (answers by status, 5xx or no answer)
                let mut seen: std::collections::BTreeMap<u16, u32> = Default::default();
                let mut count = 0u32;
                while !stop.load(Ordering::SeqCst) {
                    count += 1;
                    let status = if count % 3 == 0 {
                        call(
                            "PUT",
                            &format!("{base}/t/{name}/Patient/w{worker}-{count}"),
                            &[],
                            Some(&json!({"resourceType": "Patient", "id": format!("w{worker}-{count}")})),
                        )
                        .0
                    } else {
                        call("GET", &format!("{base}/t/{name}/Patient/p1"), &[], None).0
                    };
                    *seen.entry(status).or_default() += 1;
                    // Each request is a connection of its own: without a pause a worker uses up
                    // the machine's ports, and a request then fails in the client.
                    std::thread::sleep(Duration::from_millis(2));
                }
                (name, seen)
            })
        })
        .collect();
    std::thread::sleep(Duration::from_millis(800));
    let started = Instant::now();
    let (status, deleted) = host.admin("DELETE", "/admin/tenants/doomed?grace=1h", None);
    assert_eq!(status, 200, "{deleted}\n{}", host.log());
    assert_eq!(deleted["status"], "deleted");
    // Its resources were written out first, for whoever takes over its data.
    let export = deleted["export"]["file"].as_str().expect("an export file");
    let exported = std::fs::read_to_string(export).unwrap();
    assert!(exported.contains("\"doomed\""), "{exported}");
    assert!(!exported.contains("\"stays\""));
    std::thread::sleep(Duration::from_millis(800));
    stop.store(true, Ordering::SeqCst);
    let results: Vec<_> = workers
        .into_iter()
        .map(|worker| worker.join().unwrap())
        .collect();
    eprintln!("deleted in {:?}", started.elapsed());

    for (name, seen) in &results {
        let bad: Vec<_> = seen
            .iter()
            .filter(|(status, _)| **status == 0 || **status >= 500)
            .collect();
        assert!(
            bad.is_empty(),
            "{name} saw {bad:?} (all: {seen:?})\n{}",
            host.log()
        );
        if *name == "stays" {
            assert!(
                seen.keys().all(|status| *status < 300),
                "stays saw {seen:?}"
            );
        } else {
            // Before it was deleted it answered, after it said 410, and nothing else.
            assert!(
                seen.keys().all(|status| *status < 300 || *status == 410),
                "doomed saw {seen:?}"
            );
            assert!(
                seen.contains_key(&410),
                "doomed never answered 410: {seen:?}"
            );
        }
    }
    assert_eq!(family(&host, "doomed", "p1").0, 410);
    assert_eq!(family(&host, "stays", "p1"), (200, json!("stays")));
    // Its lease is given up, and its rows are still there until the grace period is over.
    let (code, said) = cli(&app, &["list"]);
    assert_eq!(code, 0);
    let doomed_line = said
        .lines()
        .find(|line| line.starts_with("doomed"))
        .unwrap();
    assert!(
        doomed_line.contains("deleted") && !doomed_line.contains("running"),
        "{said}"
    );

    // Restoring brings back what it held.
    let (status, _) = host.admin("POST", "/admin/tenants/doomed/restore", None);
    assert_eq!(status, 200);
    assert_eq!(family(&host, "doomed", "p1"), (200, json!("doomed")));

    // Deleted for good, its rows are removed and its name is free.
    let (status, removed) =
        host.admin("DELETE", "/admin/tenants/doomed?grace=0&export=false", None);
    assert_eq!(status, 200, "{removed}");
    assert_eq!(removed["status"], "removed");
    assert!(removed["removed_rows"].as_u64().unwrap() > 0);
    assert_eq!(host.admin("GET", "/admin/tenants/doomed", None).0, 404);
    assert_eq!(
        call(
            "GET",
            &format!("{}/t/doomed/Patient/p1", host.base()),
            &[],
            None
        )
        .0,
        404
    );
    let (status, _) = host.admin("POST", "/admin/tenants", Some(create_body("doomed")));
    assert_eq!(status, 201);
    assert_eq!(
        family(&host, "doomed", "p1").0,
        404,
        "the new tenant holds nothing of the old one"
    );

    // Host names tell tenants apart too.
    let (status, body) = call(
        "GET",
        &format!("{}/Patient/p1", host.base()),
        &[("host", "stays.fhir.test")],
        None,
    );
    assert_eq!(status, 200);
    assert_eq!(body["name"][0]["family"], "stays");
}

#[test]
fn a_replica_of_the_host_follows_its_tenants_and_sends_changes_to_the_primary() {
    let Some(admin) = admin_url("tenants host: replica") else {
        return;
    };
    let (_database, app) = database_of_an_ordinary_role(&admin, "hostreplica");
    let mut primary = Host::start("primary", &app, &[]);
    primary.wait_ready();
    let (status, body) = primary.admin("POST", "/admin/tenants", Some(create_body("acme")));
    assert_eq!(status, 201, "{body}");
    assert_eq!(put_patient(&primary, "acme", "p1", "Ann"), 201);

    let mut replica = Host::start(
        "replica",
        &app,
        &["--role", "replica", "--primary-url", &primary.base()],
    );
    replica.wait_ready();
    replica.wait_serving("acme");
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let (status, body) = call(
            "GET",
            &format!("{}/t/acme/Patient/p1", replica.base()),
            &[],
            None,
        );
        if status == 200 {
            assert_eq!(body["name"][0]["family"], "Ann");
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the replica never caught up:\n{}",
            replica.log()
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    // A write sent to the replica reaches the tenant's primary, and only that tenant.
    assert_eq!(put_patient(&replica, "acme", "via", "Via"), 201);
    assert_eq!(family(&primary, "acme", "via"), (200, json!("Via")));

    // A tenant created through the replica is created by the primary, and the replica follows.
    let (status, body) = replica.admin("POST", "/admin/tenants", Some(create_body("later")));
    assert_eq!(status, 201, "{body}");
    primary.wait_serving("later");
    replica.wait_serving("later");
    assert_eq!(put_patient(&primary, "later", "p1", "Lee"), 201);
    let deadline = Instant::now() + Duration::from_secs(30);
    while family(&replica, "later", "p1").0 != 200 {
        assert!(
            Instant::now() < deadline,
            "the replica never saw the new tenant's write"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    // Deleting it stops the replica serving it as well.
    let (status, _) = replica.admin("DELETE", "/admin/tenants/later?export=false", None);
    assert_eq!(status, 200);
    let deadline = Instant::now() + Duration::from_secs(30);
    while family(&replica, "later", "p1").0 != 410 {
        assert!(
            Instant::now() < deadline,
            "the replica kept serving a deleted tenant"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(family(&primary, "later", "p1").0, 410);
    assert_eq!(family(&replica, "acme", "p1"), (200, json!("Ann")));
}

/// Every process asks for a gateway token, and a replica still reaches its primary with a write, a
/// change to the tenants, and the commit stream. It sends a token of its own, not its caller's: here
/// the callers of the replica still use one that the primary no longer takes.
#[test]
fn a_replica_of_a_host_with_gateway_tokens_still_reaches_its_primary() {
    let Some(admin) = admin_url("tenants host: gateway tokens") else {
        return;
    };
    const NEW: &str = "the-gateways-new-token";
    const OLD: &str = "the-gateways-old-token";
    let (_database, app) = database_of_an_ordinary_role(&admin, "hostgateway");
    let dir = common::Scratch::new("host-gateway");
    let config = |name: &str, tokens: &str| {
        let file = dir.join(name);
        let text =
            format!("[server]\ngateway_tokens = [{tokens}]\n[cluster]\ncommit_bus = \"primary\"\n");
        std::fs::write(&file, text).unwrap();
        file.display().to_string()
    };
    let only_new = config("primary.toml", &format!("\"{NEW}\""));
    let both = config("replica.toml", &format!("\"{NEW}\", \"{OLD}\""));

    let bearer = format!("Bearer {TOKEN}");
    let ask = |host: &Host, method: &str, path: &str, token: Option<&str>, body: Option<Value>| {
        let mut headers = vec![("authorization", bearer.as_str())];
        headers.extend(token.map(|token| (refhir_server::GATEWAY_HEADER, token)));
        let url = format!("{}{path}", host.base());
        call(method, &url, &headers, body.as_ref())
    };
    let mut primary = Host::start("gw-primary", &app, &["--config", &only_new]);
    primary.wait_ready();
    let mut replica = Host::start(
        "gw-replica",
        &app,
        &[
            "--config",
            &both,
            "--role",
            "replica",
            "--primary-url",
            &primary.base(),
        ],
    );
    replica.wait_ready();

    // The admin token alone opens nothing on this listener.
    for (host, token) in [(&primary, None), (&primary, Some(OLD)), (&replica, None)] {
        let (status, body) = ask(host, "GET", "/admin/tenants", token, None);
        assert_eq!(status, 401, "{body}");
        assert_eq!(body["resourceType"], "OperationOutcome", "{body}");
    }
    let made = ask(
        &replica,
        "POST",
        "/admin/tenants",
        Some(OLD),
        Some(create_body("acme")),
    );
    assert_eq!(made.0, 201, "{}\n{}", made.1, replica.log());
    wait_until("the replica serving the tenant", &replica, || {
        ask(&replica, "GET", "/t/acme/metadata", Some(OLD), None).0 == 200
    });
    let patient = json!({"resourceType": "Patient", "id": "via", "active": true});
    let path = "/t/acme/Patient/via";
    let written = ask(&replica, "PUT", path, Some(OLD), Some(patient));
    assert_eq!(written.0, 201, "{}", written.1);
    assert_eq!(ask(&primary, "GET", path, Some(NEW), None).0, 200);
    wait_until("the commit stream connecting", &replica, || {
        let (_, health) = ask(&replica, "GET", "/healthz?verbose=1", None, None);
        health["commit_stream"]["state"] == "connected"
    });
    for host in [&primary, &replica] {
        for token in [NEW, OLD] {
            assert!(!host.log().contains(token), "{}", host.log());
        }
    }
}

/// Both receivers are on this machine, and the host's settings list only one.
#[test]
fn a_tenant_delivers_to_a_private_endpoint_the_host_lists_and_to_no_other() {
    let Some(admin) = admin_url("tenants host: listed endpoint") else {
        return;
    };
    let (_database, app) = database_of_an_ordinary_role(&admin, "hosthooks");
    let allowed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let other = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let hook = |listener: &std::net::TcpListener| {
        format!("http://{}/hook", listener.local_addr().unwrap())
    };
    let dir = common::Scratch::new("host-hooks");
    common::subscription_types(&dir.join("types"));
    let config = dir.join("refhir.toml");
    let origin = hook(&allowed).replace("/hook", "");
    std::fs::write(
        &config,
        format!("[features]\nsubscription_allowed_endpoints = [\"{origin}\"]\n"),
    )
    .unwrap();
    let mut host = Host::start("hooks", &app, &["--config", config.to_str().unwrap()]);
    host.wait_ready();
    let mut acme = create_body("acme");
    acme["packages"] = json!([dir.join("types").to_str().unwrap()]);
    let (status, body) = host.admin("POST", "/admin/tenants", Some(acme));
    assert_eq!(status, 201, "{body}\n{}", host.log());
    host.wait_serving("acme");

    let tenant = format!("{}/t/acme", host.base());
    for (id, endpoint) in [("other", hook(&other)), ("listed", hook(&allowed))] {
        let subscription = json!({
            "resourceType": "Subscription", "id": id, "status": "active", "criteria": "Patient",
            "channel": {"type": "rest-hook", "endpoint": endpoint}
        });
        let url = format!("{tenant}/Subscription/{id}");
        let (status, body) = call("PUT", &url, &[], Some(&subscription));
        assert_eq!(status, 201, "{body}");
    }
    assert_eq!(put_patient(&host, "acme", "p1", "Told"), 201);
    allowed.set_nonblocking(true).unwrap();
    wait_until("the listed receiver being called", &host, || {
        allowed.accept().is_ok()
    });
    wait_until("the other endpoint being refused", &host, || {
        let (_, refused) = call("GET", &format!("{tenant}/Subscription/other"), &[], None);
        let error = refused["error"].as_str().unwrap_or("");
        error.ends_with(": the endpoint is not a public address")
    });
    other.set_nonblocking(true).unwrap();
    assert!(other.accept().is_err());
}

#[test]
fn a_tenant_that_failed_to_open_is_tried_again_without_a_restart() {
    let Some(admin) = admin_url("tenants host: retry") else {
        return;
    };
    let (_database, app) = database_of_an_ordinary_role(&admin, "hostretry");
    let mut host = Host::start("retry", &app, &[]);
    host.wait_ready();
    // The tenant is registered (as the CLI does) naming a package that is not there yet.
    let package = std::env::temp_dir().join(format!("refhir-host-late-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&package);
    let (code, said) = cli(
        &app,
        &[
            "create",
            "late",
            "--update-as-create",
            "--package",
            package.to_str().unwrap(),
        ],
    );
    assert_eq!(code, 0, "{said}");
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let (_, health) = call(
            "GET",
            &format!("{}/healthz", host.base()),
            &[("authorization", &format!("Bearer {TOKEN}"))],
            None,
        );
        if health["tenants"]["late"]["status"] == "unavailable" {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "late never failed to open:\n{}",
            host.log()
        );
        std::thread::sleep(Duration::from_millis(200));
    }
    assert_eq!(
        call(
            "GET",
            &format!("{}/t/late/metadata", host.base()),
            &[],
            None
        )
        .0,
        503
    );
    // Nothing else changes in the registry; the package appears, and the process finds it.
    let made = types_package("late");
    std::fs::rename(&made, &package).unwrap();
    host.wait_serving("late");
    assert_eq!(put_patient(&host, "late", "p1", "Lee"), 201);
    let _ = std::fs::remove_dir_all(package);
}

#[test]
fn a_replica_or_standby_of_the_host_refuses_to_start_without_pinned_smart_secrets() {
    let Some(admin) = admin_url("tenants host: pinned secrets") else {
        return;
    };
    let (_database, app) = database_of_an_ordinary_role(&admin, "hostsecrets");
    for role in [
        ["--standby"].as_slice(),
        ["--role", "replica", "--primary-url", "http://127.0.0.1:1"].as_slice(),
    ] {
        let dir = std::env::temp_dir().join(format!("refhir-host-secrets-{}", free_port()));
        std::fs::create_dir_all(&dir).unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_refhir"))
            .current_dir(&dir)
            .args(["--postgres", &app, "--all-tenants"])
            .args(["--bind", &format!("127.0.0.1:{}", free_port())])
            .args(role)
            .env("REFHIR_SKIP_DEFAULT_PACKAGES", "1")
            .env_remove("REFHIR_SMART_DCR_TOKEN")
            .env_remove("REFHIR_SMART_CONFIDENTIAL_SECRET")
            .output()
            .expect("run refhir");
        let said = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{role:?} started");
        assert!(said.contains("--smart-dcr-token"), "{role:?}: {said}");
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// A patient with one immunization, which is what a health card for `Immunization` holds.
fn seed_card_material(host: &Host, tenant: &str) {
    let base = host.base();
    let (status, body) = call(
        "PUT",
        &format!("{base}/t/{tenant}/Patient/p1"),
        &[],
        Some(
            &json!({"resourceType": "Patient", "id": "p1", "birthDate": "1815-12-10",
            "name": [{"family": "Lovelace", "given": ["Ada"]}]}),
        ),
    );
    assert!(status == 200 || status == 201, "{tenant}: {status} {body}");
    let (status, body) = call(
        "PUT",
        &format!("{base}/t/{tenant}/Immunization/i1"),
        &[],
        Some(
            &json!({"resourceType": "Immunization", "id": "i1", "status": "completed",
            "vaccineCode": {"coding": [{"system": "http://hl7.org/fhir/sid/cvx", "code": "140"}]},
            "patient": {"reference": "Patient/p1"}, "occurrenceDateTime": "2023-10-01"}),
        ),
    );
    assert!(status == 200 || status == 201, "{tenant}: {status} {body}");
}

/// A health card for p1, as `host` issues it for `tenant`.
fn issue_card(host: &Host, tenant: &str) -> String {
    let (status, body) = call(
        "POST",
        &format!("{}/t/{tenant}/Patient/p1/$health-cards-issue", host.base()),
        &[],
        Some(&json!({"resourceType": "Parameters",
            "parameter": [{"name": "credentialType", "valueUri": "Immunization"}]})),
    );
    assert_eq!(status, 200, "{tenant}: {body}");
    body["parameter"][0]["valueString"]
        .as_str()
        .unwrap_or_else(|| panic!("{tenant} issued no card: {body}"))
        .to_string()
}

/// The `MutationResponse` to `Patient/$health-cards-issue` for p1, sent over `tenant`'s `/sync`.
fn issue_over_sync(host: &Host, tenant: &str) -> Value {
    mutate_over_sync(
        host,
        tenant,
        "Patient/$health-cards-issue",
        json!({"id": "p1", "resource": {"resourceType": "Parameters",
            "parameter": [{"name": "credentialType", "valueUri": "Immunization"}]}}),
    )
}

/// The `MutationResponse` to one operation, on a socket of its own.
fn mutate_over_sync(host: &Host, tenant: &str, path: &str, args: Value) -> Value {
    let url = format!(
        "{}/t/{tenant}/sync",
        host.base().replacen("http://", "ws://", 1)
    );
    let (mut socket, _) = tungstenite::connect(url).expect("open /sync");
    socket
        .send(tungstenite::Message::Text(
            json!({"type": "Mutation", "requestId": 1, "udfPath": path, "args": args})
                .to_string()
                .into(),
        ))
        .unwrap();
    loop {
        if let tungstenite::Message::Text(text) = socket.read().expect("a reply") {
            let reply: Value = serde_json::from_str(&text).unwrap();
            if reply["type"] == "MutationResponse" {
                return reply;
            }
        }
    }
}

/// The card of a `/sync` answer to `$health-cards-issue`.
fn synced_card(tenant: &str, reply: &Value) -> String {
    assert_eq!(reply["success"], true, "{tenant}: {reply}");
    reply["result"]["parameter"][0]["valueString"]
        .as_str()
        .unwrap_or_else(|| panic!("{tenant} issued no card over /sync: {reply}"))
        .to_string()
}

/// The key set `host` publishes for `tenant`, by path.
fn key_set(host: &Host, tenant: &str) -> Value {
    let (status, body) = call(
        "GET",
        &format!(
            "{}/t/{tenant}/health-cards/.well-known/jwks.json",
            host.base()
        ),
        &[],
        None,
    );
    assert_eq!(status, 200, "{tenant}: {body}");
    body
}

fn kids(key_set: &Value) -> Vec<String> {
    key_set["keys"]
        .as_array()
        .unwrap()
        .iter()
        .map(|key| key["kid"].as_str().unwrap().to_string())
        .collect()
}

/// The claims of `card` once its signature checks against the key of `key_set` that its header
/// names: what a verifier does. `None` when the key set holds no such key or the signature fails.
fn verified_claims(card: &str, key_set: &Value) -> Option<Value> {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine;
    use ring::signature::{UnparsedPublicKey, ECDSA_P256_SHA256_FIXED};
    use std::io::Read;

    let parts: Vec<&str> = card.split('.').collect();
    assert_eq!(parts.len(), 3, "{card}");
    let header: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[0]).unwrap()).unwrap();
    let key = key_set["keys"]
        .as_array()
        .unwrap()
        .iter()
        .find(|key| key["kid"] == header["kid"])?;
    let mut point = vec![4u8];
    point.extend(URL_SAFE_NO_PAD.decode(key["x"].as_str().unwrap()).unwrap());
    point.extend(URL_SAFE_NO_PAD.decode(key["y"].as_str().unwrap()).unwrap());
    UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, point)
        .verify(
            format!("{}.{}", parts[0], parts[1]).as_bytes(),
            &URL_SAFE_NO_PAD.decode(parts[2]).unwrap(),
        )
        .ok()?;
    let mut payload = String::new();
    flate2::read::DeflateDecoder::new(&URL_SAFE_NO_PAD.decode(parts[1]).unwrap()[..])
        .read_to_string(&mut payload)
        .unwrap();
    Some(serde_json::from_str(&payload).unwrap())
}

fn card_kid(card: &str) -> String {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine;
    let header: Value = serde_json::from_slice(
        &URL_SAFE_NO_PAD
            .decode(card.split('.').next().unwrap())
            .unwrap(),
    )
    .unwrap();
    header["kid"].as_str().unwrap().to_string()
}

fn wait_until(what: &str, host: &Host, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(
            Instant::now() < deadline,
            "{what} never happened:\n{}",
            host.log()
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// `key_set` holds the key that signs first, and then exactly the keys that were replaced.
fn assert_signs_then_keeps(key_set: &Value, signing: &str, replaced: &[&str]) {
    let all = kids(key_set);
    assert_eq!(all[0], signing, "{all:?}");
    let mut kept: Vec<&str> = all[1..].iter().map(String::as_str).collect();
    kept.sort_unstable();
    let mut expected = replaced.to_vec();
    expected.sort_unstable();
    assert_eq!(kept, expected, "{all:?}");
}

fn card_tenant(name: &str, health_cards: Value) -> Value {
    let mut body = create_body(name);
    body["health_cards"] = health_cards;
    body
}

#[test]
fn each_tenant_names_its_own_issuer_and_keeps_every_key_it_replaced() {
    let Some(admin) = admin_url("tenants host: health cards") else {
        return;
    };
    let (_database, app) = database_of_an_ordinary_role(&admin, "hostcards");
    let mut host = Host::start_with_package(
        "cards",
        &app,
        &["--tenant-domain", "fhir.test"],
        refhir_fhir::cards_dir(),
    );
    host.wait_ready();

    // Tenants made with an issuer, with the flag, and with none.
    let shared = "https://cards.example.com";
    for (name, cards) in [
        (
            "shared-a",
            json!({"enabled": true, "issuer": format!("{shared}/")}),
        ),
        ("shared-b", json!({"enabled": true, "issuer": shared})),
        (
            "clinic",
            json!({"issuer": "https://health.theclinic.example/cards"}),
        ),
        ("plain", json!(true)),
    ] {
        let (status, body) = host.admin("POST", "/admin/tenants", Some(card_tenant(name, cards)));
        assert_eq!(status, 201, "{name}: {body}");
        seed_card_material(&host, name);
    }
    let (status, nocards) = host.admin("POST", "/admin/tenants", Some(create_body("nocards")));
    assert_eq!(status, 201, "{nocards}");
    assert_eq!(
        nocards["settings"]["health_cards"],
        json!({"enabled": false, "issuer": null})
    );

    // The cards say exactly the issuer, with the slash trimmed; with none, the tenant's address.
    let own_address = |name: &str| format!("{}/t/{name}/health-cards", host.base());
    let sets: Vec<(&str, Value)> = ["shared-a", "shared-b", "clinic", "plain"]
        .into_iter()
        .map(|name| (name, key_set(&host, name)))
        .collect();
    for (name, expected) in [
        ("shared-a", shared.to_string()),
        ("shared-b", shared.to_string()),
        (
            "clinic",
            "https://health.theclinic.example/cards".to_string(),
        ),
        ("plain", own_address("plain")),
    ] {
        let card = issue_card(&host, name);
        let set = &sets.iter().find(|(tenant, _)| *tenant == name).unwrap().1;
        let claims = verified_claims(&card, set)
            .unwrap_or_else(|| panic!("{name}'s card does not verify against its own key set"));
        assert_eq!(claims["iss"], expected, "{name}");
        assert_eq!(kids(set).len(), 1, "{name}");
        // Over `/sync`, the same card from the same key: only when it was signed differs.
        let synced = synced_card(name, &issue_over_sync(&host, name));
        assert_eq!(card_kid(&synced), card_kid(&card), "{name}");
        let mut synced_claims = verified_claims(&synced, set)
            .unwrap_or_else(|| panic!("{name}'s /sync card does not verify"));
        let mut claims = claims;
        synced_claims.as_object_mut().unwrap().remove("nbf");
        claims.as_object_mut().unwrap().remove("nbf");
        assert_eq!(synced_claims, claims, "{name}");
    }
    // Two tenants of one issuer still sign with a key each, and no tenant's card checks
    // against another's.
    assert_ne!(kids(&sets[0].1), kids(&sets[1].1));
    let a_card = issue_card(&host, "shared-a");
    assert!(verified_claims(&a_card, &sets[1].1).is_none());

    // The same request again is the same tenant; another issuer is a conflict.
    let (status, again) = host.admin(
        "POST",
        "/admin/tenants",
        Some(card_tenant(
            "clinic",
            json!({"enabled": true, "issuer": "https://health.theclinic.example/cards/"}),
        )),
    );
    assert_eq!(status, 200, "{again}");
    let (status, _) = host.admin(
        "POST",
        "/admin/tenants",
        Some(card_tenant(
            "clinic",
            json!({"issuer": "https://elsewhere.example"}),
        )),
    );
    assert_eq!(status, 409);

    // An issuer a verifier would not take is refused, and nothing changes: no tenant is made,
    // and the one that exists keeps its issuer.
    for issuer in [
        "http://cards.example.com",
        "https://cards.example.com/?x=1",
        "https://cards.example.com/#top",
        "https://user:secret@cards.example.com",
        "",
    ] {
        let (status, body) = host.admin(
            "POST",
            "/admin/tenants",
            Some(card_tenant(
                "refused",
                json!({"enabled": true, "issuer": issuer}),
            )),
        );
        assert_eq!(status, 400, "{issuer:?}: {body}");
        let (status, body) = host.admin(
            "PATCH",
            "/admin/tenants/clinic",
            Some(json!({"health_cards": {"issuer": issuer}})),
        );
        assert_eq!(status, 400, "{issuer:?}: {body}");
    }
    assert_eq!(host.admin("GET", "/admin/tenants/refused", None).0, 404);
    let (_, clinic) = host.admin("GET", "/admin/tenants/clinic", None);
    assert_eq!(
        clinic["settings"]["health_cards"],
        json!({"enabled": true, "issuer": "https://health.theclinic.example/cards"})
    );
    let card = issue_card(&host, "clinic");
    assert_eq!(
        verified_claims(&card, &key_set(&host, "clinic")).unwrap()["iss"],
        "https://health.theclinic.example/cards"
    );

    // An issuer set afterwards is used by the next card, with no restart; the old cards are
    // still checked by the same key. `null` takes it away.
    let old_card = issue_card(&host, "plain");
    let plain_set = key_set(&host, "plain");
    let (status, body) = host.admin(
        "PATCH",
        "/admin/tenants/plain",
        Some(json!({"health_cards": {"issuer": "https://plain.example.org/"}})),
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["settings"]["health_cards"],
        json!({"enabled": true, "issuer": "https://plain.example.org"})
    );
    let card = issue_card(&host, "plain");
    let claims = verified_claims(&card, &key_set(&host, "plain")).unwrap();
    assert_eq!(claims["iss"], "https://plain.example.org");
    assert!(verified_claims(&old_card, &plain_set).is_some());
    let (status, _) = host.admin(
        "PATCH",
        "/admin/tenants/plain",
        Some(json!({"health_cards": {"issuer": null}})),
    );
    assert_eq!(status, 200);
    let card = issue_card(&host, "plain");
    assert_eq!(
        verified_claims(&card, &plain_set).unwrap()["iss"],
        own_address("plain")
    );

    // Turning cards on for a tenant that had none: it is opened again and then issues them.
    let (status, no_key) = call(
        "POST",
        &format!("{}/t/nocards/Patient/p1/$health-cards-issue", host.base()),
        &[],
        Some(&json!({"resourceType": "Parameters",
            "parameter": [{"name": "credentialType", "valueUri": "Immunization"}]})),
    );
    assert_eq!(status, 501, "{no_key}");
    // Over `/sync`, the same OperationOutcome.
    let refused = issue_over_sync(&host, "nocards");
    assert_eq!(refused["success"], false, "{refused}");
    assert_eq!(refused["result"], no_key);
    // An issuer alone does not turn them on: it is for a tenant that issues cards.
    let (status, body) = host.admin(
        "PATCH",
        "/admin/tenants/nocards",
        Some(json!({"health_cards": {"issuer": "https://late.example.org"}})),
    );
    assert_eq!(status, 400, "{body}");
    let (status, body) = host.admin(
        "PATCH",
        "/admin/tenants/nocards",
        Some(json!({"health_cards": {"enabled": true, "issuer": "https://late.example.org"}})),
    );
    assert_eq!(status, 200, "{body}");
    host.wait_serving("nocards");
    seed_card_material(&host, "nocards");
    wait_until("nocards issuing cards", &host, || {
        call(
            "GET",
            &format!(
                "{}/t/nocards/health-cards/.well-known/jwks.json",
                host.base()
            ),
            &[],
            None,
        )
        .0 == 200
    });
    let card = issue_card(&host, "nocards");
    assert_eq!(
        verified_claims(&card, &key_set(&host, "nocards")).unwrap()["iss"],
        "https://late.example.org"
    );

    // Turning cards off takes the issuer with it and the tenant stops issuing them; turning them
    // on again makes the key it had.
    let nocards_kid = kids(&key_set(&host, "nocards"));
    let (status, body) = host.admin(
        "PATCH",
        "/admin/tenants/nocards",
        Some(json!({"health_cards": false})),
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["settings"]["health_cards"],
        json!({"enabled": false, "issuer": null})
    );
    host.wait_serving("nocards");
    wait_until("nocards issuing no cards", &host, || {
        call(
            "POST",
            &format!("{}/t/nocards/Patient/p1/$health-cards-issue", host.base()),
            &[],
            Some(&json!({"resourceType": "Parameters"})),
        )
        .0 == 501
    });
    let (status, body) = host.admin(
        "PATCH",
        "/admin/tenants/nocards",
        Some(json!({"health_cards": true})),
    );
    assert_eq!(status, 200, "{body}");
    host.wait_serving("nocards");
    wait_until("nocards issuing cards again", &host, || {
        call(
            "GET",
            &format!(
                "{}/t/nocards/health-cards/.well-known/jwks.json",
                host.base()
            ),
            &[],
            None,
        )
        .0 == 200
    });
    assert_eq!(kids(&key_set(&host, "nocards")), nocards_kid);

    // A rotation: the new key signs, the replaced key stays, and each is a thumbprint kid.
    let before = issue_card(&host, "plain");
    let first = kids(&plain_set);
    let clinic_set = key_set(&host, "clinic");
    let (status, rotated) = host.admin("POST", "/admin/tenants/plain/health-cards/rotate", None);
    assert_eq!(status, 200, "{rotated}");
    assert_eq!(rotated["replaced_kid"], json!(first[0]));
    let second = rotated["kid"].as_str().unwrap().to_string();
    assert_ne!(second, first[0]);
    assert_eq!(rotated["keys"], json!([second, first[0]]));
    let set = key_set(&host, "plain");
    assert_eq!(kids(&set), [second.clone(), first[0].clone()]);
    for key in set["keys"].as_array().unwrap() {
        assert!(key.get("d").is_none(), "no private member: {key}");
    }
    assert!(!set.to_string().contains("PRIVATE"));
    let after = issue_card(&host, "plain");
    assert_eq!(card_kid(&before), first[0]);
    assert_eq!(card_kid(&after), second);
    let synced = synced_card("plain", &issue_over_sync(&host, "plain"));
    assert_eq!(card_kid(&synced), second, "/sync signs with the new key");
    assert_eq!(
        verified_claims(&synced, &set).unwrap()["iss"],
        own_address("plain")
    );
    assert!(
        verified_claims(&before, &set).is_some(),
        "signed before the rotation"
    );
    assert!(verified_claims(&after, &set).is_some(), "signed after it");
    // The key set by host name is the same.
    let (status, by_host) = call(
        "GET",
        &format!("{}/health-cards/.well-known/jwks.json", host.base()),
        &[("host", "plain.fhir.test")],
        None,
    );
    assert_eq!(status, 200, "{by_host}");
    assert_eq!(by_host, set);
    // Another tenant's key set did not change, and its cards do not check against this one.
    assert_eq!(key_set(&host, "clinic"), clinic_set);
    assert!(verified_claims(&issue_card(&host, "clinic"), &set).is_none());
    let (_, described) = host.admin("GET", "/admin/tenants/plain", None);
    assert_eq!(described["health_cards"]["kid"], json!(second));

    // Twice: all three keys.
    let (status, rotated_again) =
        host.admin("POST", "/admin/tenants/plain/health-cards/rotate", None);
    assert_eq!(status, 200, "{rotated_again}");
    assert_eq!(rotated_again["replaced_kid"], json!(second));
    let third = rotated_again["kid"].as_str().unwrap().to_string();
    let set = key_set(&host, "plain");
    assert_signs_then_keeps(&set, &third, &[&second, &first[0]]);
    for card in [&before, &after, &issue_card(&host, "plain")] {
        assert!(verified_claims(card, &set).is_some());
    }

    // Rotation needs a tenant that exists and issues cards.
    assert_eq!(
        host.admin("POST", "/admin/tenants/ghost/health-cards/rotate", None)
            .0,
        404
    );
    let (status, _) = host.admin("POST", "/admin/tenants", Some(create_body("silent")));
    assert_eq!(status, 201);
    assert_eq!(
        host.admin("POST", "/admin/tenants/silent/health-cards/rotate", None)
            .0,
        409
    );

    // A replica follows: it publishes the same keys, signs with the new one when another process
    // rotates, and sends an admin request that changes a tenant to the primary.
    let mut replica = Host::start_with_package(
        "cards-replica",
        &app,
        &["--role", "replica", "--primary-url", &host.base()],
        refhir_fhir::cards_dir(),
    );
    replica.wait_ready();
    replica.wait_serving("plain");
    assert_eq!(kids(&key_set(&replica, "plain")), kids(&set));
    let (status, via) = replica.admin("POST", "/admin/tenants/plain/health-cards/rotate", None);
    assert_eq!(status, 200, "{via}");
    let fourth = via["kid"].as_str().unwrap().to_string();
    let latest = key_set(&host, "plain");
    assert_signs_then_keeps(&latest, &fourth, &[&third, &second, &first[0]]);
    wait_until("the replica following the rotation", &replica, || {
        kids(&key_set(&replica, "plain")) == kids(&latest)
    });
    let from_replica = issue_card(&replica, "plain");
    assert_eq!(card_kid(&from_replica), fourth);
    assert!(verified_claims(&from_replica, &latest).is_some());
    let (status, _) = replica.admin(
        "PATCH",
        "/admin/tenants/plain",
        Some(json!({"health_cards": {"issuer": "https://replica.example.org"}})),
    );
    assert_eq!(status, 200);
    wait_until("the replica naming the issuer", &replica, || {
        verified_claims(&issue_card(&replica, "plain"), &latest)
            .is_some_and(|claims| claims["iss"] == "https://replica.example.org")
    });
    assert_eq!(
        verified_claims(&issue_card(&host, "plain"), &latest).unwrap()["iss"],
        "https://replica.example.org"
    );

    // A tenant that is closed and restored keeps the keys it replaced.
    let (status, body) = host.admin("DELETE", "/admin/tenants/plain?export=false", None);
    assert_eq!(status, 200, "{body}");
    let (status, body) = host.admin("POST", "/admin/tenants/plain/restore", None);
    assert_eq!(status, 200, "{body}");
    host.wait_serving("plain");
    assert_eq!(key_set(&host, "plain"), latest);
    for card in [&before, &after, &from_replica] {
        assert!(verified_claims(card, &key_set(&host, "plain")).is_some());
    }
    assert_eq!(
        card_kid(&issue_card(&host, "plain")),
        fourth,
        "it signs with the key it had"
    );

    // The settings change and the rotations are in the tenant's audit trail: who, which tenant,
    // which keys, never a key.
    let audit_text = |tenant: &str| {
        call(
            "GET",
            &format!("{}/t/{tenant}/_audit?_count=100", host.base()),
            &[],
            None,
        )
        .1
        .to_string()
    };
    wait_until("the rotations in the audit trail", &host, || {
        let text = audit_text("plain");
        text.contains("health-cards-rotate") && text.contains("health-cards-settings")
    });
    let trail = audit_text("plain");
    for kid in [&first[0], &second, &third, &fourth] {
        assert!(
            trail.contains(kid.as_str()),
            "{kid} is not in the audit trail: {trail}"
        );
    }
    assert!(trail.contains("admin-api") && trail.contains("https://replica.example.org"));
    assert!(
        !trail.contains("PRIVATE") && !trail.contains("\"d\\\":"),
        "{trail}"
    );
    assert!(
        !audit_text("clinic").contains("health-cards-rotate"),
        "another tenant's audit trail holds nothing of it"
    );
    replica.kill();
}

#[test]
fn a_tenant_given_its_own_address_names_it_and_can_be_moved_without_a_restart() {
    let Some(admin) = admin_url("tenants host: a tenant's own address") else {
        return;
    };
    let (_database, app) = database_of_an_ordinary_role(&admin, "hostaddress");
    let args = ["--smart-demo-login"];
    let mut host = Host::start_with_package("address", &app, &args, refhir_fhir::cards_dir());
    host.wait_ready();

    // A proxy in front serves the tenant at an address no template makes: its server ID, with an
    // underscore that a tenant name cannot hold.
    let tenant = "fs-9f71220f06a50a94";
    let gateway = "http://localhost:3007/fhir/fs_9f71220f06a50a94";
    let mut body = card_tenant(tenant, json!(true));
    body["public_url"] = json!(format!("{gateway}/"));
    let (status, own) = host.admin("POST", "/admin/tenants", Some(body));
    assert_eq!(status, 201, "{own}");
    assert_eq!(own["public_url"], gateway, "{own}");
    assert_eq!(own["settings"]["public_url"], gateway, "{own}");
    let (status, plain) = host.admin(
        "POST",
        "/admin/tenants",
        Some(card_tenant("plain", json!(true))),
    );
    assert_eq!(status, 201, "{plain}");
    let template = |name: &str| format!("{}/t/{name}", host.base());
    assert_eq!(plain["public_url"], template("plain"));
    assert!(plain["settings"].get("public_url").is_none(), "{plain}");
    // One with SMART on, which has an authorization server for discovery to name.
    let login = "fs-login";
    let login_gateway = "http://localhost:3007/fhir/fs_login";
    let mut body = create_body(login);
    body["smart"] = json!(true);
    body["public_url"] = json!(login_gateway);
    let (status, body) = host.admin("POST", "/admin/tenants", Some(body));
    assert_eq!(status, 201, "{body}");

    // SMART discovery and the cards name it; requests still find the tenant by its path.
    let discovery = |name: &str| {
        let url = format!("{}/t/{name}/.well-known/smart-configuration", host.base());
        call("GET", &url, &[], None)
    };
    let smart = |name: &str| {
        let (status, document) = discovery(name);
        assert_eq!(status, 200, "{name}: {document}");
        document
    };
    let iss = |name: &str| {
        let card = issue_card(&host, name);
        verified_claims(&card, &key_set(&host, name)).unwrap()["iss"].clone()
    };
    let document = smart(login);
    assert_eq!(document["issuer"], login_gateway);
    for (member, path) in [
        ("authorization_endpoint", "/oauth/authorize"),
        ("token_endpoint", "/oauth/token"),
        ("jwks_uri", "/.well-known/jwks.json"),
    ] {
        assert_eq!(
            document[member],
            format!("{login_gateway}{path}"),
            "{member}"
        );
    }
    assert_eq!(discovery(tenant).0, 404, "SMART is off, so there is none");
    seed_card_material(&host, tenant);
    seed_card_material(&host, "plain");
    assert_eq!(iss(tenant), format!("{gateway}/health-cards"));
    // The tenant without one keeps the template's address.
    assert_eq!(iss("plain"), format!("{}/health-cards", template("plain")));

    // What is not an absolute http(s) address with no query or fragment is refused: no tenant is
    // made, and the one that exists keeps its address.
    let patch = |name: &str, url: Value| {
        let path = format!("/admin/tenants/{name}");
        host.admin("PATCH", &path, Some(json!({"public_url": url})))
    };
    for url in [
        "gw.example.org/fhir",
        "ftp://gw.example.org/fhir",
        "https://gw.example.org/fhir?server=1",
        "https://gw.example.org/fhir#top",
        "https://gw.example.org/fhir/{tenant}",
        "",
    ] {
        let mut body = create_body("refused");
        body["public_url"] = json!(url);
        let (status, body) = host.admin("POST", "/admin/tenants", Some(body));
        assert_eq!(status, 400, "{url:?}: {body}");
        for name in [tenant, login] {
            let (status, body) = patch(name, json!(url));
            assert_eq!(status, 400, "{url:?}: {body}");
        }
    }
    assert_eq!(host.admin("GET", "/admin/tenants/refused", None).0, 404);
    assert_eq!(iss(tenant), format!("{gateway}/health-cards"));
    assert_eq!(smart(login)["issuer"], login_gateway);

    // Moved with PATCH, it names the new address from the next request, with no restart; `null`
    // gives it the template's again.
    let moved = "https://gw.example.org/fhir/fs_9f71220f06a50a94";
    let login_moved = "https://gw.example.org/fhir/fs_login";
    for (name, moved) in [(tenant, moved), (login, login_moved)] {
        let (status, body) = patch(name, json!(moved));
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["public_url"], moved);
    }
    assert_eq!(
        smart(login)["token_endpoint"],
        format!("{login_moved}/oauth/token")
    );
    assert_eq!(iss(tenant), format!("{moved}/health-cards"));
    for name in [tenant, login] {
        let (status, body) = patch(name, Value::Null);
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["public_url"], template(name));
        assert!(body["settings"].get("public_url").is_none(), "{body}");
    }
    assert_eq!(smart(login)["issuer"], template(login));
    assert_eq!(iss(tenant), format!("{}/health-cards", template(tenant)));
}

const TARIFF: &str = "https://example.org/fhir/CodeSystem/tariff";
const TARIFF_SET: &str = "https://example.org/fhir/ValueSet/tariff";

/// Writes version `version` of a package of tariff codes into `dir`, in place of what is there: a
/// code system with `codes` and a value set of all of it, as a package of an organization's own
/// codes has.
fn write_tariff_package(dir: &Path, version: &str, codes: &[&str]) {
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(
        dir.join("package.json"),
        json!({"name": "example.tariff", "version": version, "fhirVersion": "4.0.1"}).to_string(),
    )
    .unwrap();
    let concepts: Vec<Value> = codes
        .iter()
        .map(|code| json!({"code": code, "display": format!("Tariff {code}")}))
        .collect();
    std::fs::write(
        dir.join("CodeSystem-tariff.json"),
        json!({
            "resourceType": "CodeSystem", "id": "tariff", "url": TARIFF, "version": version,
            "name": "Tariff", "status": "active", "content": "complete", "concept": concepts,
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        dir.join("ValueSet-tariff.json"),
        json!({
            "resourceType": "ValueSet", "id": "tariff", "url": TARIFF_SET, "version": version,
            "name": "Tariff", "status": "active", "compose": {"include": [{"system": TARIFF}]},
        })
        .to_string(),
    )
    .unwrap();
}

/// Whether tenant `tenant` finds `code` of the tariff code system with `$lookup`, checked against
/// what `$expand` of the value set of it says.
fn finds_tariff_code(host: &Host, tenant: &str, code: &str) -> bool {
    let (status, found) = call(
        "GET",
        &format!(
            "{}/t/{tenant}/CodeSystem/$lookup?system={TARIFF}&code={code}",
            host.base()
        ),
        &[],
        None,
    );
    let (expanded, expansion) = call(
        "GET",
        &format!(
            "{}/t/{tenant}/ValueSet/$expand?url={TARIFF_SET}",
            host.base()
        ),
        &[],
        None,
    );
    let listed = expansion["expansion"]["contains"]
        .as_array()
        .is_some_and(|codes| codes.iter().any(|entry| entry["code"] == code));
    // A code that is not there is an OperationOutcome, not Parameters.
    if status == 200 && found["resourceType"] == "Parameters" {
        assert_eq!(expanded, 200, "{expansion}");
        assert!(listed, "{code} is looked up and not expanded: {expansion}");
        true
    } else {
        assert!(!listed, "{code} is expanded and not looked up: {found}");
        false
    }
}

#[test]
fn a_tenant_is_given_a_package_and_its_newer_versions_without_being_made_again() {
    let Some(admin) = admin_url("tenants host: a tenant's packages changed") else {
        return;
    };
    let (_database, app) = database_of_an_ordinary_role(&admin, "hostpackages");
    let mut host = Host::start("packages", &app, &[]);
    host.wait_ready();
    let tenant = "clinic";
    let path = format!("/admin/tenants/{tenant}");
    let (status, body) = host.admin("POST", "/admin/tenants", Some(create_body(tenant)));
    assert_eq!(status, 201, "{body}");
    assert_eq!(body["settings"]["packages"], json!([]), "{body}");
    assert!(!finds_tariff_code(&host, tenant, "A-1"));

    // Given the package by PATCH, the tenant serves its code system at once, and lists it.
    let package = host.dir.join("tariff-package");
    let spec = package.to_str().unwrap().to_string();
    write_tariff_package(&package, "1.0.0", &["A-1", "OLD-1"]);
    let (status, body) = host.admin("PATCH", &path, Some(json!({"packages": [spec]})));
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["settings"]["packages"], json!([spec]), "{body}");
    assert!(
        body["packages"]
            .as_array()
            .unwrap()
            .contains(&json!({"name": "example.tariff", "version": "1.0.0"})),
        "{body}"
    );
    assert!(finds_tariff_code(&host, tenant, "A-1"));
    assert!(finds_tariff_code(&host, tenant, "OLD-1"));
    let (_, read) = host.admin("GET", &path, None);
    assert_eq!(read["settings"]["packages"], json!([spec]), "{read}");

    // A newer version where the package was. With a package that cannot be read beside it, the
    // request is refused and nothing of it is installed or recorded.
    write_tariff_package(&package, "2.0.0", &["A-1", "NEW-1"]);
    let missing = host.dir.join("no-such-package");
    let missing = missing.to_str().unwrap();
    let (status, body) = host.admin("PATCH", &path, Some(json!({"packages": [spec, missing]})));
    assert_eq!(status, 422, "{body}");
    assert!(body["error"].as_str().unwrap().contains(missing), "{body}");
    let (_, read) = host.admin("GET", &path, None);
    assert_eq!(read["settings"]["packages"], json!([spec]), "{read}");
    assert!(
        read["packages"]
            .as_array()
            .unwrap()
            .contains(&json!({"name": "example.tariff", "version": "1.0.0"})),
        "{read}"
    );
    assert!(finds_tariff_code(&host, tenant, "OLD-1"));
    assert!(!finds_tariff_code(&host, tenant, "NEW-1"));

    // The same list again installs the newer version over the older: what it removed is gone,
    // what it added is found.
    let (status, body) = host.admin("PATCH", &path, Some(json!({"packages": [spec]})));
    assert_eq!(status, 200, "{body}");
    let tariffs: Vec<&Value> = body["packages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|package| package["name"] == "example.tariff")
        .collect();
    assert_eq!(
        tariffs,
        [&json!({"name": "example.tariff", "version": "2.0.0"})],
        "{body}"
    );
    assert!(finds_tariff_code(&host, tenant, "A-1"));
    assert!(finds_tariff_code(&host, tenant, "NEW-1"));
    assert!(!finds_tariff_code(&host, tenant, "OLD-1"));

    // The same version again changes nothing.
    let installs = |log: &str| log.matches("`clinic`: installed example.tariff@").count();
    let before = installs(&host.log());
    assert_eq!(before, 2, "{}", host.log());
    let (status, again) = host.admin("PATCH", &path, Some(json!({"packages": [spec]})));
    assert_eq!(status, 200, "{again}");
    assert_eq!(again["settings"], body["settings"]);
    assert_eq!(again["packages"], body["packages"]);
    assert_eq!(installs(&host.log()), before, "{}", host.log());
    assert!(finds_tariff_code(&host, tenant, "NEW-1"));

    // A tenant that cannot open, for a package that is not there, is put right by PATCH: the list
    // is checked, kept, and installed as the tenant opens.
    let (code, said) = cli(&app, &["create", "broken", "--package", missing]);
    assert_eq!(code, 0, "{said}");
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let (_, health) = call(
            "GET",
            &format!("{}/healthz", host.base()),
            &[("authorization", &format!("Bearer {TOKEN}"))],
            None,
        );
        if health["tenants"]["broken"]["status"] == "unavailable" {
            break;
        }
        assert!(Instant::now() < deadline, "broken opened:\n{}", host.log());
        std::thread::sleep(Duration::from_millis(200));
    }
    let (status, body) = host.admin(
        "PATCH",
        "/admin/tenants/broken",
        Some(json!({"packages": [missing]})),
    );
    assert_eq!(status, 422, "{body}");
    let (status, body) = host.admin(
        "PATCH",
        "/admin/tenants/broken",
        Some(json!({"packages": [spec]})),
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["settings"]["packages"], json!([spec]), "{body}");
    host.wait_serving("broken");
    assert!(finds_tariff_code(&host, "broken", "NEW-1"));
}

#[test]
fn a_tenant_trusts_an_authorization_server_set_and_taken_away_without_a_restart() {
    let Some(admin) = admin_url("tenants host: a trusted authorization server") else {
        return;
    };
    let (_database, app) = database_of_an_ordinary_role(&admin, "hosttrust");
    let mut host = Host::start("trust", &app, &[]);
    host.wait_ready();

    let issuer = "https://auth.example.com/api/auth";
    let trust = json!({
        "issuer": issuer,
        "jwks_uri": "https://auth.example.com/api/auth/jwks",
        "authorization_endpoint": format!("{issuer}/oauth2/authorize"),
        "token_endpoint": format!("{issuer}/oauth2/token"),
        "scopes_supported": ["openid", "patient/*.rs"],
        "capabilities": ["launch-standalone"]
    });
    let mut body = create_body("gated");
    body["smart_trust"] = trust.clone();
    let (status, created) = host.admin("POST", "/admin/tenants", Some(body.clone()));
    assert_eq!(status, 201, "{created}");
    assert_eq!(created["settings"]["smart_trust"], trust, "{created}");
    // The same body again is the tenant that is there.
    assert_eq!(host.admin("POST", "/admin/tenants", Some(body)).0, 200);
    host.wait_serving("gated");

    let base = format!("{}/t/gated", host.base());
    let discover = || {
        let url = format!("{base}/.well-known/smart-configuration");
        call("GET", &url, &[], None)
    };
    let discovery = || {
        let (status, document) = discover();
        assert_eq!(status, 200, "{document}");
        document
    };
    let patients = |token: Option<&str>| {
        let bearer = token.map(|token| format!("Bearer {token}"));
        let headers: Vec<(&str, &str)> = bearer
            .iter()
            .map(|value| ("authorization", value.as_str()))
            .collect();
        call("GET", &format!("{base}/Patient"), &headers, None).0
    };
    assert_eq!(
        discovery()["authorization_endpoint"],
        trust["authorization_endpoint"]
    );
    assert_eq!(patients(None), 200);
    assert_eq!(patients(Some("not-a-token")), 401);

    // `null` takes it away from the next request: with SMART off the tenant has no authorization
    // server left for discovery to name, and it ignores a token again.
    let (status, body) = host.admin(
        "PATCH",
        "/admin/tenants/gated",
        Some(json!({"smart_trust": null})),
    );
    assert_eq!(status, 200, "{body}");
    assert!(body["settings"].get("smart_trust").is_none(), "{body}");
    assert_eq!(discover().0, 404);
    assert_eq!(patients(Some("not-a-token")), 200);

    let (status, body) = host.admin(
        "PATCH",
        "/admin/tenants/gated",
        Some(json!({"smart_trust": trust})),
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(discovery()["issuer"], issuer);
    assert_eq!(patients(Some("not-a-token")), 401);

    // A setting that is not valid is refused, and the one there stays.
    let mut plain_http = trust.clone();
    plain_http["jwks_uri"] = json!("http://auth.example.com/jwks");
    let (status, body) = host.admin(
        "PATCH",
        "/admin/tenants/gated",
        Some(json!({"smart_trust": plain_http})),
    );
    assert_eq!(status, 400, "{body}");
    assert_eq!(discovery()["jwks_uri"], trust["jwks_uri"]);
}

/// The rows of a tenant are not all it keeps: files in the object store count towards its limit,
/// each once, until the store has let go of them.
#[test]
fn files_in_the_object_store_count_towards_a_tenants_limit() {
    use base64::Engine as _;
    let Some(admin) = admin_url("tenants host: object bytes") else {
        return;
    };
    let (_database, app) = database_of_an_ordinary_role(&admin, "hostobjects");
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../fhir/fixtures");
    let package = types_package("files");
    for entry in std::fs::read_dir(fixtures.join("minir4")).unwrap() {
        let path = entry.unwrap().path();
        std::fs::copy(&path, package.join(path.file_name().unwrap())).unwrap();
    }
    let binary = "StructureDefinition-Binary.json";
    std::fs::copy(fixtures.join("r4").join(binary), package.join(binary)).unwrap();
    let fake = refhir_fhir::fake_s3::FakeS3::start();
    let config = package.join("objects.toml");
    std::fs::write(
        &config,
        format!(
            "[tenants]\nstorage_check_interval = \"1h\"\n[objects]\nbackend = \"s3\"\n\
             endpoint = \"{}\"\nbucket = \"{}\"\nbinary_inline_limit = 1000\n\
             sweep_interval = \"1s\"\nsweep_grace = \"1h\"\n",
            fake.endpoint, fake.bucket
        ),
    )
    .unwrap();
    // Files of a tenant of that name, as an earlier release left them in the store.
    let (old, other) = ("a".repeat(64), "b".repeat(64));
    fake.insert(&format!("acme/binary/{old}"), &[1; 50_000]);
    fake.insert(&format!("other/binary/{other}"), &[1; 9_000]);
    let args = ["--config", config.to_str().unwrap()];
    let mut host = Host::start_with_package("objects", &app, &args, &package);
    host.wait_ready();
    let (status, body) = host.admin("POST", "/admin/tenants", Some(create_body("acme")));
    assert_eq!(status, 201, "{body}");

    let show = || host.admin("GET", "/admin/tenants/acme", None).1;
    let wait_for = |objects: u64| {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let shown = show();
            if shown["served"]["object_bytes"] == objects {
                return shown;
            }
            assert!(Instant::now() < deadline, "not {objects}: {shown}");
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    wait_for(50_000);
    let put_file = |id: &str, bytes: usize, seed: u8| {
        let content: Vec<u8> = (0..bytes).map(|at| (at % 251) as u8 ^ seed).collect();
        let data = base64::engine::general_purpose::STANDARD.encode(content);
        let url = format!("{}/t/acme/Binary/{id}", host.base());
        let file = json!({"resourceType": "Binary", "id": id,
            "contentType": "application/pdf", "data": data});
        call("PUT", &url, &[], Some(&file)).0
    };
    // One file in two resources is one object, and a small one stays in the database.
    assert_eq!(put_file("f1", 300_000, 1), 201);
    assert_eq!(put_file("f2", 300_000, 1), 201);
    assert_eq!(put_file("small", 900, 2), 201);
    let shown = show();
    let (served, size) = (&shown["served"], &shown["size"]);
    assert_eq!(served["object_bytes"], 350_000, "{shown}");
    assert_eq!(size["objects"], 2, "{shown}");
    assert_eq!(size["object_bytes"], 350_000, "{shown}");
    assert_eq!(served["storage_bytes"], size["bytes"], "{shown}");
    let part = |name: &str| size[name].as_u64().unwrap();
    let database = part("document_bytes") + part("index_bytes");
    assert_eq!(part("bytes"), database + 350_000, "{shown}");
    assert!(database < 100_000, "{shown}");
    let line = "refhir_tenant_object_bytes{tenant=\"acme\"} 350000";
    let (_, metrics) = host.admin("GET", "/admin/metrics", None);
    assert!(metrics.as_str().unwrap().contains(line), "{metrics}");

    // Over the limit by its files alone, the tenant takes nothing more, and can be read.
    let limit = |bytes: u64| {
        let limits = json!({"limits": {"storage_bytes": bytes}});
        host.admin("PATCH", "/admin/tenants/acme", Some(limits)).0
    };
    assert_eq!(limit(330_000), 200);
    assert_eq!(put_patient(&host, "acme", "p1", "Ann"), 507);
    assert_eq!(put_file("f3", 2_000, 3), 507);
    // One too large to have been sent by the time it is refused gets the answer too.
    assert_eq!(put_file("f3", 6_000_000, 3), 507);
    assert_eq!(fake.keys().len(), 3, "{:?}", fake.keys());
    let url = format!("{}/t/acme/Binary/f1", host.base());
    let (status, file) = call("GET", &url, &[("accept", "application/fhir+json")], None);
    assert_eq!(status, 200, "{file}");
    assert_eq!(file["data"].as_str().unwrap().len(), 400_000);

    // What no resource refers to is deleted from the store by the sweep, and then makes room.
    fake.age(&format!("acme/binary/{old}"), 7_200);
    wait_for(300_000);
    assert_eq!(put_patient(&host, "acme", "p1", "Ann"), 201);

    // Removed for good, the tenant leaves nothing in the store, and no other tenant loses a file.
    fake.insert("acme/export/job.ndjson", b"{}");
    fake.insert("acme-2/binary/file", b"another tenant's");
    let others = [
        "acme-2/binary/file".to_string(),
        format!("other/binary/{other}"),
    ];
    let delete = |query: &str| {
        let path = format!("/admin/tenants/acme?export=false&{query}");
        host.admin("DELETE", &path, None)
    };
    fake.set_down(true);
    let (status, body) = delete("grace=0s");
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["status"], "deleted", "{body}");
    fake.set_down(false);
    assert_eq!(fake.keys().len(), 4, "{:?}", fake.keys());
    // The store was down, so the tenant is still there to be removed: here by the command.
    let purge = |config: &Path| {
        let output = Command::new(env!("CARGO_BIN_EXE_refhir"))
            .args(["tenant", "purge", "--config", config.to_str().unwrap()])
            .args(["--postgres", &app])
            .envs(S3_TEST_KEYS)
            .output()
            .expect("run refhir tenant purge");
        (
            output.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&output.stdout).into_owned()
                + &String::from_utf8_lossy(&output.stderr),
        )
    };
    fake.set_down(true);
    let (code, said) = purge(&config);
    assert_eq!(code, 1, "{said}");
    assert!(said.contains("tenant acme not removed yet"), "{said}");
    fake.set_down(false);
    let (code, said) = purge(&config);
    assert_eq!(code, 0, "{said}");
    assert!(said.contains("removed 2 files of tenant acme"), "{said}");
    assert_eq!(fake.keys(), others);

    // The host does it too, in the request that deletes a tenant at once.
    let (status, body) = host.admin("POST", "/admin/tenants", Some(create_body("acme")));
    assert_eq!(status, 201, "{body}");
    assert_eq!(put_file("f1", 300_000, 1), 201);
    assert_eq!(fake.keys().len(), 3);
    let (status, body) = delete("grace=0s");
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["status"], "removed", "{body}");
    assert_eq!(fake.keys(), others);
}

#[test]
fn a_tenants_limits_change_while_it_is_served_on_every_process_and_after_a_restart() {
    let Some(admin) = admin_url("tenants host: limits changed") else {
        return;
    };
    let (_database, app) = database_of_an_ordinary_role(&admin, "hostlimits");
    // Storage is measured by the background once, before there is a tenant, and then not for an
    // hour: what a new limit does here, it does without that.
    let settings = types_package("limits");
    let config = settings.join("limits.toml");
    std::fs::write(
        &config,
        "[tenants]\nstorage_check_interval = \"1h\"\nconnections_per_tenant = 3\n\
         [tenants.limits]\nstorage_bytes = 500000000\n",
    )
    .unwrap();
    let config = config.to_str().unwrap();
    let mut host = Host::start("limits", &app, &["--config", config]);
    host.wait_ready();
    let mut replica = Host::start(
        "limits-replica",
        &app,
        &[
            "--config",
            config,
            "--role",
            "replica",
            "--primary-url",
            &host.base(),
        ],
    );
    replica.wait_ready();
    let mut body = create_body("sandbox");
    body["limits"] = json!({"storage_bytes": 100000000, "connections": 2});
    let (status, body) = host.admin("POST", "/admin/tenants", Some(body));
    assert_eq!(status, 201, "{body}");
    assert_eq!(
        host.admin("POST", "/admin/tenants", Some(create_body("other")))
            .0,
        201
    );
    assert_eq!(put_patient(&host, "sandbox", "p1", "Ann"), 201);
    assert_eq!(put_patient(&host, "sandbox", "p2", "Bee"), 201);
    replica.wait_serving("sandbox");

    let patch = |through: &Host, limits: Value| {
        through.admin(
            "PATCH",
            "/admin/tenants/sandbox",
            Some(json!({"limits": limits})),
        )
    };
    let share = |host: &Host| {
        let (_, health) = host.admin("GET", "/healthz?verbose=1", None);
        health["tenants"]["sandbox"]["pool"]["max"].clone()
    };
    assert_eq!(share(&host), 2);

    // Lowered under what the tenant holds, it refuses the next write, and keeps what it has.
    let (status, body) = patch(&host, json!({"storage_bytes": 1}));
    assert_eq!(status, 200, "{body}");
    let own = json!({"storage_bytes": 1, "connections": 2});
    assert_eq!(body["settings"]["limits"], own, "{body}");
    assert_eq!(body["served"]["limits"], own, "{body}");
    assert!(body["served"]["storage_bytes"].as_u64().unwrap() > 1);
    assert_eq!(put_patient(&host, "sandbox", "p3", "Cat"), 507);
    // Over `/sync` as well, where a replica hands the write to the primary and its refusal back.
    let sync = |host: &Host, id: &str| {
        let resource = json!({"resourceType": "Patient", "id": id, "active": true});
        let args = json!({"id": id, "resource": resource});
        mutate_over_sync(host, "sandbox", "Patient/update", args)
    };
    for through in [&host, &replica] {
        let refused = sync(through, "s1");
        assert_eq!(refused["success"], false, "{refused}");
        let code = &refused["result"]["issue"][0]["code"];
        assert_eq!(code, "too-costly", "{refused}");
    }
    // Asked for the tenant, the replica measures it too. It does not go on refusing by that.
    let (_, seen) = replica.admin("GET", "/admin/tenants/sandbox", None);
    assert!(seen["served"]["storage_bytes"].as_u64().unwrap() > 1);
    assert_eq!(family(&host, "sandbox", "p1"), (200, json!("Ann")));
    let url = format!("{}/t/sandbox/Patient/p2", host.base());
    assert!(matches!(call("DELETE", &url, &[], None).0, 200 | 204));
    assert_eq!(put_patient(&host, "other", "p1", "Oti"), 201);

    // What is not valid is refused and changes nothing, the valid member beside it included.
    for (limits, refusal) in [
        (json!({"storage_bytes": 900, "burst": 0}), 422),
        (json!({"storage_bytes": -1}), 400),
        (json!({"disk_bytes": 1}), 400),
    ] {
        let (status, body) = patch(&host, limits.clone());
        assert_eq!(status, refusal, "{limits}: {body}");
    }
    let (_, body) = host.admin("GET", "/admin/tenants/sandbox", None);
    assert_eq!(body["settings"]["limits"], own, "{body}");
    assert_eq!(body["served"]["limits"], own, "{body}");

    // Raised, the full tenant takes the next write. A change can be sent to the replica, too.
    let (status, body) = patch(&replica, json!({"storage_bytes": 200000000}));
    assert_eq!(status, 200, "{body}");
    assert_eq!(put_patient(&host, "sandbox", "p3", "Cat"), 201);
    for (through, id) in [(&host, "s1"), (&replica, "s2")] {
        let made = sync(through, id);
        assert_eq!(made["success"], true, "{made}");
    }
    let own = json!({"storage_bytes": 200000000, "connections": 2});
    assert_eq!(body["settings"]["limits"], own, "{body}");

    // `null` takes the tenant's own value away: the host's default is in force again.
    let (status, body) = patch(&host, json!({"storage_bytes": null, "connections": null}));
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["settings"]["limits"], json!({}), "{body}");
    let default = json!({"storage_bytes": 500000000});
    assert_eq!(body["served"]["limits"], default, "{body}");
    assert_eq!(share(&host), 3);

    // The rate, the burst and the share of the pool are changed on the other process as well.
    let rate = json!({"requests_per_second": 0.001, "burst": 1, "connections": 1});
    let (status, body) = patch(&host, rate.clone());
    assert_eq!(status, 200, "{body}");
    assert_eq!(share(&host), 1);
    let metadata = |host: &Host| {
        let url = format!("{}/t/sandbox/metadata", host.base());
        call("GET", &url, &[], None).0
    };
    assert_eq!((metadata(&host), metadata(&host)), (200, 429));
    let mut in_force = rate.clone();
    in_force["storage_bytes"] = json!(500000000);
    wait_until("the change on the replica", &replica, || {
        listed(&replica, "sandbox")["limits"] == in_force
    });
    assert_eq!(share(&replica), 1);
    assert_eq!((metadata(&replica), metadata(&replica)), (200, 429));

    // None of it opened the tenant again.
    for host in [&host, &replica] {
        let log = host.log();
        assert_eq!(log.matches("serving tenant sandbox").count(), 1, "{log}");
    }

    // A restart serves it with the limits it was given last.
    replica.kill();
    host.kill();
    let mut host = Host::start("limits-again", &app, &["--config", config]);
    host.wait_ready();
    wait_until("the tenant", &host, || {
        listed(&host, "sandbox")["status"] == "ready"
    });
    assert_eq!(listed(&host, "sandbox")["limits"], in_force);
    assert_eq!(share(&host), 1);
    assert_eq!((metadata(&host), metadata(&host)), (200, 429));

    // `null` in place of the object takes all of them away, and the change is in the audit trail.
    let (status, body) = patch(&host, Value::Null);
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["settings"]["limits"], json!({}), "{body}");
    assert_eq!(body["served"]["limits"], default, "{body}");
    assert_eq!(family(&host, "sandbox", "p1"), (200, json!("Ann")));
    assert_eq!(family(&host, "sandbox", "p3"), (200, json!("Cat")));
    let trail = format!("{}/t/sandbox/_audit?_count=100", host.base());
    wait_until("the change in the audit trail", &host, || {
        let trail = call("GET", &trail, &[], None).1.to_string();
        trail.contains("\"code\":\"limits\"") && trail.contains("0.001")
    });
}

#[test]
fn changes_sent_to_one_tenant_at_the_same_moment_all_stand() {
    let Some(admin) = admin_url("tenants host: changes at once") else {
        return;
    };
    let (_database, app) = database_of_an_ordinary_role(&admin, "hostatonce");
    let mut host = Host::start("at-once", &app, &[]);
    host.wait_ready();
    let (status, body) = host.admin("POST", "/admin/tenants", Some(create_body("busy")));
    assert_eq!(status, 201, "{body}");

    for round in 1..=10u64 {
        let address = format!("https://gw.example.org/fhir/r{round}");
        let changes = [
            json!({"limits": {"storage_bytes": 1_000_000_000 + round}}),
            json!({"limits": {"burst": 1000 + round}}),
            json!({"limits": {"requests_per_second": 1000 + round}}),
            json!({"limits": {"connections": 1 + round % 5}}),
            json!({"public_url": address}),
            json!({"health_cards": {"enabled": false}}),
        ];
        let together = std::sync::Barrier::new(changes.len());
        std::thread::scope(|scope| {
            for change in &changes {
                let (host, together) = (&host, &together);
                scope.spawn(move || {
                    together.wait();
                    let sent = Some(change.clone());
                    let (status, body) = host.admin("PATCH", "/admin/tenants/busy", sent);
                    assert_eq!(status, 200, "{change}: {body}");
                });
            }
        });
        let (_, body) = host.admin("GET", "/admin/tenants/busy", None);
        let limits = json!({
            "storage_bytes": 1_000_000_000 + round,
            "burst": 1000 + round,
            "requests_per_second": (1000 + round) as f64,
            "connections": 1 + round % 5,
        });
        assert_eq!(body["settings"]["limits"], limits, "round {round}: {body}");
        assert_eq!(body["served"]["limits"], limits, "round {round}: {body}");
        assert_eq!(body["public_url"], address, "round {round}: {body}");
    }
}

/// A process that lost the connection it hears announcements on looks at the registry only every
/// few seconds. When it rotates a tenant's key before it has seen a change another process made, it
/// serves that change too, and does not take its own rotation for all that was new.
#[test]
fn rotating_a_key_does_not_hide_a_change_made_just_before_it() {
    let Some(admin) = admin_url("tenants host: a change before a rotation") else {
        return;
    };
    let (database, app) = database_of_an_ordinary_role(&admin, "hostrotatechange");
    let mut host = Host::start_with_package("rotate-change", &app, &[], refhir_fhir::cards_dir());
    host.wait_ready();
    let (status, body) = host.admin(
        "POST",
        "/admin/tenants",
        Some(card_tenant("clinic", json!(true))),
    );
    assert_eq!(status, 201, "{body}");
    host.wait_serving("clinic");
    seed_card_material(&host, "clinic");

    let mut registry = postgres::Client::connect(&database.url, postgres::NoTls).unwrap();
    let mut server = postgres::Client::connect(&admin, postgres::NoTls).unwrap();
    let mut accept_connections = |yes: bool| {
        server
            .batch_execute(&format!(
                "ALTER DATABASE {} WITH ALLOW_CONNECTIONS {yes}",
                refhir_postgres::test_support::database_name(&database.url)
            ))
            .unwrap();
    };
    accept_connections(false);
    let ended = registry
        .query(
            "SELECT pg_terminate_backend(pid) FROM pg_stat_activity \
             WHERE datname = current_database() AND pid <> pg_backend_pid() \
             AND query LIKE 'LISTEN %'",
            &[],
        )
        .unwrap();
    assert!(!ended.is_empty(), "nothing was listening");

    let address = "https://gw.example.org/fhir/clinic";
    let change = json!({"public_url": address, "limits": {"burst": 77}}).to_string();
    let changed = registry
        .execute(
            "UPDATE refhir_tenants SET settings = settings || $1::text::jsonb, \
             updated_at = now() WHERE name = 'clinic'",
            &[&change],
        )
        .unwrap();
    assert_eq!(changed, 1);
    let (status, rotated) = host.admin("POST", "/admin/tenants/clinic/health-cards/rotate", None);
    assert_eq!(status, 200, "{rotated}");
    let (_, body) = host.admin("GET", "/admin/tenants/clinic", None);
    assert_eq!(body["settings"]["limits"]["burst"], 77, "{body}");
    assert_eq!(body["served"]["limits"]["burst"], 77, "{body}");
    accept_connections(true);

    let card = issue_card(&host, "clinic");
    assert_eq!(card_kid(&card), rotated["kid"].as_str().unwrap());
    let claims = verified_claims(&card, &key_set(&host, "clinic")).unwrap();
    assert_eq!(claims["iss"], format!("{address}/health-cards"));
}
