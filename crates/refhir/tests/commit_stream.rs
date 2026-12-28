//! The commit stream between two `refhir` processes on one Postgres database
//! (`commit_bus = "primary"`): a primary that sends a note for each commit, and a replica that
//! follows the notes and serves `/sync` live queries.
//!
//! These need `REFHIR_TEST_POSTGRES_URL` (a role that may `CREATE DATABASE`); without it they are
//! skipped, unless `REFHIR_REQUIRE_POSTGRES` is set, as it is in CI.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

mod common;
use common::{admin_url, free_port, fresh_database};

const SECRET: &str = "commit-stream-test-secret-0123456789";

struct Node {
    name: String,
    child: Child,
    port: u16,
    dir: PathBuf,
}

impl Node {
    /// A process on `database` with the commit stream on. `port` keeps a restarted primary at the
    /// address its replicas know.
    fn start(name: &str, database: &str, port: Option<u16>, args: &[&str]) -> Node {
        let port = port.unwrap_or_else(free_port);
        let dir = std::env::temp_dir().join(format!("refhir-stream-{name}-{port}"));
        std::fs::create_dir_all(&dir).unwrap();
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("server.log"))
            .unwrap();
        let minir4 = Path::new(env!("CARGO_MANIFEST_DIR")).join("../fhir/fixtures/minir4");
        let child = Command::new(env!("CARGO_BIN_EXE_refhir"))
            .current_dir(&dir)
            .args(["--postgres", database])
            .args(["--bind", &format!("127.0.0.1:{port}")])
            .arg("--package")
            .arg(&minir4)
            .args(["--export-dir", dir.join("export").to_str().unwrap()])
            .args(args)
            .env("REFHIR_SKIP_DEFAULT_PACKAGES", "1")
            .env("REFHIR_UPDATE_AS_CREATE", "true")
            .env("REFHIR_PACKAGE_CACHE", dir.join("packages"))
            .env("REFHIR_COMMIT_BUS", "primary")
            .env("REFHIR_CLUSTER_SECRET", SECRET)
            .stdout(Stdio::from(log.try_clone().unwrap()))
            .stderr(Stdio::from(log))
            .spawn()
            .expect("start refhir");
        Node {
            name: name.to_string(),
            child,
            port,
            dir,
        }
    }

    fn base(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.dir.join("server.log")).unwrap_or_default()
    }

    fn health(&self) -> Option<(u16, Value)> {
        match ureq::get(&format!("{}/healthz?verbose=1", self.base()))
            .timeout(Duration::from_secs(2))
            .call()
        {
            Ok(response) => Some((
                200,
                serde_json::from_str(&response.into_string().ok()?).ok()?,
            )),
            Err(ureq::Error::Status(status, response)) => Some((
                status,
                serde_json::from_str(&response.into_string().unwrap_or_default())
                    .unwrap_or(Value::Null),
            )),
            Err(_) => None,
        }
    }

    fn wait_ready(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(90);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                panic!("{} exited ({status}):\n{}", self.name, self.log());
            }
            if let Some((200, _)) = self.health() {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "{} was not ready:\n{}",
                self.name,
                self.log()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Waits until `/healthz?verbose=1` satisfies `ok`, and returns the body.
    fn wait_health(&self, what: &str, ok: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some((_, body)) = self.health() {
                if ok(&body) {
                    return body;
                }
                assert!(
                    Instant::now() < deadline,
                    "{}: {what} never happened: {body}\n{}",
                    self.name,
                    self.log()
                );
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn wait_streaming(&self) -> Value {
        self.wait_health("streaming", |body| {
            body["commit_stream"]["source"]["state"] == "streaming"
        })
    }

    fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        self.kill();
        if !std::thread::panicking() {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

fn write(base: &str, method: &str, id: &str, active: bool) -> u64 {
    let url = format!("{base}/Patient/{id}");
    let request = ureq::request(method, &url).timeout(Duration::from_secs(20));
    let response = if method == "DELETE" {
        request.call()
    } else {
        request
            .set("content-type", "application/fhir+json")
            .send_string(
                &json!({"resourceType": "Patient", "id": id, "active": active}).to_string(),
            )
    }
    .unwrap_or_else(|err| panic!("{method} {url}: {err}"));
    response
        .header("x-refhir-commit-ts")
        .and_then(|value| value.parse().ok())
        .expect("a commit timestamp")
}

/// A blocking `/sync` client with one live query: active Patients.
struct Live {
    socket: tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<std::net::TcpStream>>,
    /// The last result set read.
    shown: Option<BTreeSet<String>>,
}

impl Live {
    fn open(base: &str) -> Live {
        let url = format!("{}/sync", base.replace("http://", "ws://"));
        let (mut socket, _) = tungstenite::connect(url).expect("open /sync");
        socket
            .send(tungstenite::Message::Text(
                json!({
                    "type": "ModifyQuerySet", "baseVersion": 0, "newVersion": 1,
                    "modifications": [{
                        "type": "Add", "queryId": 1, "udfPath": "Patient/search",
                        "args": {"active": "true", "_count": "1000"}
                    }]
                })
                .to_string()
                .into(),
            ))
            .unwrap();
        if let tungstenite::stream::MaybeTlsStream::Plain(stream) = socket.get_mut() {
            stream
                .set_read_timeout(Some(Duration::from_millis(200)))
                .unwrap();
        }
        Live {
            socket,
            shown: None,
        }
    }

    /// The next result set, with the snapshot it was read at, or `None` after `within`.
    fn next(&mut self, within: Duration) -> Option<(u64, BTreeSet<String>)> {
        let deadline = Instant::now() + within;
        while Instant::now() < deadline {
            match self.socket.read() {
                Ok(tungstenite::Message::Text(text)) => {
                    let message: Value = serde_json::from_str(&text).unwrap();
                    if message["type"] != "Transition" {
                        continue;
                    }
                    let ts = message["endVersion"]["ts"]
                        .as_str()
                        .and_then(|ts| ts.parse().ok())
                        .or_else(|| message["endVersion"]["ts"].as_u64())
                        .unwrap_or(0);
                    let ids = message["modifications"][0]["value"]["entry"]
                        .as_array()
                        .map(|entries| {
                            entries
                                .iter()
                                .filter_map(|entry| entry["resource"]["id"].as_str())
                                .map(str::to_string)
                                .collect()
                        })
                        .unwrap_or_default();
                    return Some((ts, ids));
                }
                Ok(_) => continue,
                Err(tungstenite::Error::Io(err))
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    continue
                }
                Err(err) => panic!("/sync failed: {err}"),
            }
        }
        None
    }

    /// Reads result sets until one equals `expected`, and checks that each one read on the way
    /// was the truth at some commit (`views`, in commit order): never a wrong view.
    /// A change that leaves the result as it is sends nothing, so one already shown counts.
    fn until(&mut self, expected: &BTreeSet<String>, views: &[BTreeSet<String>]) -> usize {
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut seen = 0;
        loop {
            if self.shown.as_ref() == Some(expected) {
                return seen;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            let Some((_, ids)) = self.next(left) else {
                panic!("the live query never showed {expected:?}");
            };
            seen += 1;
            assert!(
                views.contains(&ids),
                "a wrong view: {ids:?} was never the result of any commit"
            );
            self.shown = Some(ids);
        }
    }
}

/// The truth after each change, as the primary applies them in order.
struct Truth {
    active: BTreeSet<String>,
    exists: BTreeSet<String>,
    views: Vec<BTreeSet<String>>,
}

impl Truth {
    fn new() -> Truth {
        Truth {
            active: BTreeSet::new(),
            exists: BTreeSet::new(),
            views: vec![BTreeSet::new()],
        }
    }

    /// Makes one change on `base` and records the result it leaves.
    fn change(&mut self, base: &str, step: usize) -> u64 {
        let id = format!("p{}", step % 7);
        let (method, active) = match step % 5 {
            3 => ("PUT", false),
            // Only a Patient that exists can be deleted.
            4 if self.exists.contains(&id) => ("DELETE", false),
            4 => ("PUT", false),
            _ => ("PUT", true),
        };
        let ts = write(base, method, &id, active);
        if method == "DELETE" {
            self.exists.remove(&id);
        } else {
            self.exists.insert(id.clone());
        }
        if active {
            self.active.insert(id);
        } else {
            self.active.remove(&id);
        }
        self.views.push(self.active.clone());
        ts
    }
}

fn log_reads(node: &Node) -> u64 {
    node.health().unwrap().1["log_reads"].as_u64().unwrap()
}

#[test]
fn a_live_query_on_the_replica_sees_every_add_and_remove_from_notes_alone() {
    let Some(admin) = admin_url("commit stream: live queries") else {
        return;
    };
    let database = fresh_database(&admin, "stream_live");
    let mut primary = Node::start("primary", &database, None, &[]);
    primary.wait_ready();
    let mut replica = Node::start(
        "replica",
        &database,
        None,
        &["--role", "replica", "--primary-url", &primary.base()],
    );
    replica.wait_ready();
    replica.wait_streaming();
    primary.wait_health("quiet NOTIFY", |body| {
        body["commit_stream"]["announcing"] == false
    });

    // A commit that lands during the catch-up after connecting is read from the log. After this
    // one, the replica follows notes alone.
    let warm_up = write(&primary.base(), "PUT", "warm-up", false);
    replica.wait_health("the warm-up commit", |body| {
        body["latest_ts"]
            .as_str()
            .and_then(|ts| ts.parse::<u64>().ok())
            >= Some(warm_up)
    });
    let mut live = Live::open(&replica.base());
    let mut truth = Truth::new();
    live.until(&truth.active, &truth.views);
    let reads_before = log_reads(&replica);
    let before = replica.health().unwrap().1["commit_stream"].clone();
    let count = |stream: &Value, name: &str| stream[name].as_u64().unwrap();

    // One change at a time: each add and each remove shows on its own.
    for step in 0..30 {
        truth.change(&primary.base(), step);
        live.until(&truth.active, &truth.views);
    }
    // A burst: the query may skip states, and each one it shows is the truth at some commit.
    for step in 30..80 {
        truth.change(&primary.base(), step);
    }
    live.until(&truth.active, &truth.views);

    // The result can match before the last notes are applied.
    let applied_before = count(&before, "notes_applied");
    let health = replica.wait_health("80 notes applied", |body| {
        body["commit_stream"]["notes_applied"].as_u64() >= Some(applied_before + 80)
    });
    let stream = &health["commit_stream"];
    assert_eq!(
        count(stream, "notes_refused"),
        count(&before, "notes_refused"),
        "{health}"
    );
    assert_eq!(
        count(stream, "notes_skipped"),
        count(&before, "notes_skipped"),
        "{health}"
    );
    assert_eq!(
        log_reads(&replica),
        reads_before,
        "the replica read the index log for commits that notes covered: {health}"
    );
    let sent = primary.health().unwrap().1;
    assert_eq!(sent["commit_stream"]["followers"], 1, "{sent}");
}

#[test]
fn a_primary_restart_loses_no_change_and_the_replica_streams_again() {
    let Some(admin) = admin_url("commit stream: restart") else {
        return;
    };
    let database = fresh_database(&admin, "stream_restart");
    let port = free_port();
    let mut primary = Node::start("primary", &database, Some(port), &[]);
    primary.wait_ready();
    let mut replica = Node::start(
        "replica",
        &database,
        None,
        &["--role", "replica", "--primary-url", &primary.base()],
    );
    replica.wait_ready();
    replica.wait_streaming();
    let mut live = Live::open(&replica.base());
    let mut truth = Truth::new();
    for step in 0..10 {
        truth.change(&primary.base(), step);
    }
    live.until(&truth.active, &truth.views);

    // The primary dies. A new one takes the lease on the same address and writes before the
    // replica is back on the stream: those commits come from the log.
    primary.kill();
    replica.wait_health("fallback", |body| {
        body["commit_stream"]["source"]["state"] == "fallback"
    });
    let mut primary = Node::start("primary-2", &database, Some(port), &[]);
    primary.wait_ready();
    for step in 10..20 {
        truth.change(&primary.base(), step);
    }
    live.until(&truth.active, &truth.views);

    // Back on the stream, notes carry the rest.
    let health = replica.wait_streaming();
    assert!(
        health["commit_stream"]["source"]["connection"]["connects"].as_u64() >= Some(2),
        "{health}"
    );
    for step in 20..40 {
        truth.change(&primary.base(), step);
        live.until(&truth.active, &truth.views);
    }
    assert!(replica.health().unwrap().0 == 200);
}

#[test]
fn the_stream_refuses_a_connection_without_the_cluster_secret() {
    let Some(admin) = admin_url("commit stream: secret") else {
        return;
    };
    let database = fresh_database(&admin, "stream_secret");
    let mut primary = Node::start("primary", &database, None, &[]);
    primary.wait_ready();
    let url = format!(
        "{}/cluster/commits",
        primary.base().replace("http://", "ws://")
    );
    for secret in [None, Some("not-the-cluster-secret-at-all")] {
        let mut request =
            tungstenite::client::IntoClientRequest::into_client_request(url.as_str()).unwrap();
        if let Some(secret) = secret {
            request
                .headers_mut()
                .insert("x-refhir-cluster-secret", secret.parse().unwrap());
        }
        match tungstenite::connect(request) {
            Err(tungstenite::Error::Http(response)) => assert_eq!(response.status(), 401),
            Err(err) => panic!("expected 401, got {err}"),
            Ok(_) => panic!("a connection without the secret was let in"),
        }
    }
    // A process that is not given the secret does not start.
    let mut node = Command::new(env!("CARGO_BIN_EXE_refhir"))
        .args(["--postgres", &database, "--bind", "127.0.0.1:0"])
        .args(["--role", "replica", "--primary-url", &primary.base()])
        .env("REFHIR_COMMIT_BUS", "primary")
        .env_remove("REFHIR_CLUSTER_SECRET")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while node.try_wait().unwrap().is_none() {
        assert!(
            Instant::now() < deadline,
            "a replica without the secret started"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let output = node.wait_with_output().unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("REFHIR_CLUSTER_SECRET"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
