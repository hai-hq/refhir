//! Durable R4 Subscription delivery, on SQLite and on Postgres, with the real binary: a restart or
//! a failover in the middle of delivery loses no notification, duplicates come only after such a
//! failure, each Subscription's notifications keep commit order, a failing endpoint does not hold
//! up a healthy one, and retries stop at the limit with `status` set to `error`.
//!
//! The Postgres cases need `REFHIR_TEST_POSTGRES_URL`; without it they are skipped, unless
//! `REFHIR_REQUIRE_POSTGRES` is set.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

mod common;
use common::{admin_url, free_port, fresh_database, subscription_types, Scratch, TestDatabase};

/// Where a node keeps its data.
enum Store {
    Sqlite(PathBuf),
    Postgres(TestDatabase),
}

impl Store {
    fn args(&self) -> Vec<String> {
        match self {
            Store::Sqlite(file) => vec!["--sqlite".into(), file.display().to_string()],
            Store::Postgres(database) => vec!["--postgres".into(), database.url.clone()],
        }
    }
}

/// The SQLite store, and the Postgres one when a server is configured.
fn stores(dir: &Path, what: &str) -> Vec<(&'static str, Store)> {
    let mut stores = vec![("sqlite", Store::Sqlite(dir.join("data.sqlite")))];
    if let Some(admin) = admin_url(what) {
        stores.push(("postgres", Store::Postgres(fresh_database(&admin, "subs"))));
    }
    stores
}

struct Node {
    child: Child,
    port: u16,
    log: PathBuf,
}

impl Node {
    fn start(dir: &Path, name: &str, store: &Store, extra: &[&str]) -> Node {
        let home = dir.join(name);
        std::fs::create_dir_all(&home).unwrap();
        let port = free_port();
        let log = home.join(format!("server-{port}.log"));
        let file = std::fs::File::create(&log).unwrap();
        let minir4 = Path::new(env!("CARGO_MANIFEST_DIR")).join("../fhir/fixtures/minir4");
        let mut args: Vec<String> = store.args();
        args.extend([
            "--bind".into(),
            format!("127.0.0.1:{port}"),
            "--config".into(),
            dir.join("refhir.toml").display().to_string(),
            "--package".into(),
            minir4.display().to_string(),
            "--package".into(),
            dir.join("types").display().to_string(),
            "--export-dir".into(),
            home.join("export").display().to_string(),
        ]);
        args.extend(extra.iter().map(|arg| arg.to_string()));
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let child = common::start(
            &home,
            &args,
            &[("REFHIR_UPDATE_AS_CREATE", "true")],
            Stdio::from(file.try_clone().unwrap()),
            Stdio::from(file),
        );
        Node { child, port, log }
    }

    fn base(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    fn log(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    fn health(&self) -> Option<(u16, Value)> {
        match ureq::get(&format!("{}/healthz?verbose=1", self.base()))
            .timeout(Duration::from_secs(2))
            .call()
        {
            Ok(response) => Some((200, json_body(response)?)),
            Err(ureq::Error::Status(status, response)) => {
                Some((status, json_body(response).unwrap_or(Value::Null)))
            }
            Err(_) => None,
        }
    }

    fn wait_ready(&mut self, seconds: u64) {
        let deadline = Instant::now() + Duration::from_secs(seconds);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                panic!("the server exited ({status}):\n{}", self.log());
            }
            if let Some((200, body)) = self.health() {
                if body["role"] == "primary" {
                    return;
                }
            }
            assert!(Instant::now() < deadline, "not ready:\n{}", self.log());
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Stops it with no warning, as a crash or a lost machine does.
    fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    fn put(&self, resource: &Value) {
        let url = format!(
            "{}/{}/{}",
            self.base(),
            resource["resourceType"].as_str().unwrap(),
            resource["id"].as_str().unwrap()
        );
        let reply = ureq::put(&url)
            .set("content-type", "application/fhir+json")
            .timeout(Duration::from_secs(20))
            .send_string(&resource.to_string());
        match reply {
            Ok(response) => assert!(response.status() < 300),
            Err(error) => panic!("PUT {url}: {error}\n{}", self.log()),
        }
    }

    fn get(&self, path: &str) -> Value {
        json_body(ureq::get(&format!("{}{path}", self.base())).call().unwrap()).unwrap()
    }
}

fn json_body(response: ureq::Response) -> Option<Value> {
    serde_json::from_str(&response.into_string().ok()?).ok()
}

impl Drop for Node {
    fn drop(&mut self) {
        self.kill();
    }
}

fn setup(tag: &str) -> Scratch {
    setup_with(tag, "subscription_private_endpoints = true")
}

/// The scratch directory, its config file and the package with the Subscription type.
fn setup_with(tag: &str, features: &str) -> Scratch {
    let dir = Scratch::new(tag);
    std::fs::write(
        dir.join("refhir.toml"),
        format!(
            "[features]\n{features}\n\n\
             [subscriptions]\nretry_attempts = 3\nretry_backoff_ms = 200\nretry_max_backoff_ms = 400\n"
        ),
    )
    .unwrap();
    subscription_types(&dir.join("types"));
    dir
}

/// One notification as the receiver got it.
#[derive(Clone, Debug)]
struct Hit {
    path: String,
    event: String,
    id: String,
}

/// A rest-hook receiver. `/good` answers `204` after `delay`. `/bad` always answers `500`.
#[derive(Clone)]
struct Receiver {
    port: u16,
    hits: Arc<Mutex<Vec<Hit>>>,
    gate: Arc<Gate>,
}

/// Holds every request after the first `after` until it is opened, and then drops them unrecorded.
#[derive(Default)]
struct Gate {
    after: Mutex<Option<usize>>,
    open: std::sync::atomic::AtomicBool,
}

impl Gate {
    /// Whether a request that arrives after `seen` hits is held, and so dropped. A request that
    /// arrives once the gate is open passes.
    fn hold(&self, seen: usize) -> bool {
        if self.open.load(std::sync::atomic::Ordering::SeqCst) {
            return false;
        }
        let held = self
            .after
            .lock()
            .unwrap()
            .is_some_and(|after| seen >= after);
        if held {
            while !self.open.load(std::sync::atomic::Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        held
    }
}

impl Receiver {
    fn start(delay: Duration) -> Receiver {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(Mutex::new(Vec::new()));
        let gate = Arc::new(Gate::default());
        let (shared, shared_gate) = (hits.clone(), gate.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { break };
                let (hits, gate) = (shared.clone(), shared_gate.clone());
                std::thread::spawn(move || serve(stream, &hits, &gate, delay));
            }
        });
        Receiver { port, hits, gate }
    }

    fn hold_after(&self, count: usize) {
        *self.gate.after.lock().unwrap() = Some(count);
    }

    fn open(&self) {
        self.gate
            .open
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    fn hits(&self, path: &str) -> Vec<Hit> {
        self.hits
            .lock()
            .unwrap()
            .iter()
            .filter(|hit| hit.path == path)
            .cloned()
            .collect()
    }

    fn wait_for(&self, path: &str, count: usize, seconds: u64) {
        let deadline = Instant::now() + Duration::from_secs(seconds);
        while self.hits(path).len() < count {
            assert!(
                Instant::now() < deadline,
                "{path} got {} of {count}",
                self.hits(path).len()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Waits until `path` has been told of every id in `ids`, at least once.
    fn wait_for_all(&self, path: &str, ids: &[String], seconds: u64, node: &Node) {
        let deadline = Instant::now() + Duration::from_secs(seconds);
        loop {
            let seen: BTreeSet<String> = self.hits(path).into_iter().map(|hit| hit.id).collect();
            let missing: Vec<&String> = ids.iter().filter(|id| !seen.contains(*id)).collect();
            if missing.is_empty() {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "{path} never got {} of them, the first {:?}:\n{}",
                missing.len(),
                missing.first(),
                node.log()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

fn serve(stream: std::net::TcpStream, hits: &Mutex<Vec<Hit>>, gate: &Gate, delay: Duration) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() {
        return;
    }
    let path = line.split_whitespace().nth(1).unwrap_or("").to_string();
    let mut length = 0;
    let mut event = String::new();
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).unwrap_or(0) == 0 || header.trim().is_empty() {
            break;
        }
        let (name, value) = header.split_once(':').unwrap_or(("", ""));
        if name.eq_ignore_ascii_case("content-length") {
            length = value.trim().parse().unwrap_or(0);
        }
        if name.eq_ignore_ascii_case("x-refhir-event-id") {
            event = value.trim().to_string();
        }
    }
    let mut body = vec![0; length];
    if reader.read_exact(&mut body).is_err() {
        return;
    }
    let resource: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let id = resource["id"].as_str().unwrap_or("").to_string();
    let seen = hits.lock().unwrap().len();
    if gate.hold(seen) {
        return;
    }
    hits.lock().unwrap().push(Hit {
        path: path.clone(),
        event,
        id,
    });
    let status = if path == "/bad" {
        "500 Internal Server Error"
    } else {
        std::thread::sleep(delay);
        "204 No Content"
    };
    let mut stream = stream;
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
}

fn subscription(id: &str, endpoint: &str) -> Value {
    json!({
        "resourceType": "Subscription",
        "id": id,
        "status": "active",
        "criteria": "Patient",
        "channel": {"type": "rest-hook", "endpoint": endpoint, "payload": "application/fhir+json"}
    })
}

fn patient(id: &str) -> Value {
    json!({"resourceType": "Patient", "id": id, "active": true})
}

fn ids(count: usize, tag: &str) -> Vec<String> {
    (0..count).map(|n| format!("{tag}{n:04}")).collect()
}

/// The ids in the order they were sent, which must be the order they were written: strictly
/// rising, since each id is written once and the ids rise with the writes.
fn assert_in_order(hits: &[Hit], what: &str) {
    for pair in hits.windows(2) {
        assert!(
            pair[0].id < pair[1].id,
            "{what}: {} came before {}",
            pair[0].id,
            pair[1].id
        );
    }
}

/// Each notification sent again carries the event id it had the first time.
fn assert_stable_events(hits: &[Hit]) {
    let mut events = BTreeMap::new();
    for hit in hits {
        assert!(!hit.event.is_empty(), "no event id: {hit:?}");
        let first = events.entry(hit.id.clone()).or_insert(hit.event.clone());
        assert_eq!(*first, hit.event, "a repeat has another event id");
    }
}

/// Kills the node with notifications still to send, and checks what a node on the same data sends
/// after it: every notification, in order, and repeats only of what the first had not finished.
fn crash_in_the_middle(dir: &Path, store: &Store, label: &str, failover: bool) {
    let receiver = Receiver::start(Duration::ZERO);
    receiver.hold_after(20);
    let mut first = Node::start(dir, &format!("{label}-first"), store, &[]);
    first.wait_ready(60);
    let mut standby =
        failover.then(|| Node::start(dir, &format!("{label}-standby"), store, &["--standby"]));
    first.put(&subscription("durable", &receiver.url("/good")));
    let written = ids(120, "p");
    for id in &written {
        first.put(&patient(id));
    }
    receiver.wait_for("/good", 20, 60);
    first.kill();
    let before = receiver.hits("/good");
    receiver.open();
    let mut second = match standby.take() {
        Some(standby) => standby,
        None => Node::start(dir, &format!("{label}-second"), store, &[]),
    };
    second.wait_ready(60);
    receiver.wait_for_all("/good", &written, 90, &second);

    let hits = receiver.hits("/good");
    assert!(
        before.len() < written.len(),
        "{label}: the crash came too late"
    );
    assert_in_order(&before, &format!("{label} before the crash"));
    let after = &hits[before.len()..];
    assert_in_order(after, &format!("{label} after the crash"));
    assert_stable_events(&hits);

    // Nothing left to send, and `/healthz` says so.
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let (_, health) = second.health().unwrap();
        let delivery = &health["subscriptions"];
        if delivery["pending"] == 0 && delivery["lag_ts"] == 0 {
            break;
        }
        assert!(Instant::now() < deadline, "{label}: {health}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn a_restart_in_the_middle_of_delivery_loses_no_notification() {
    let dir = setup("subs-restart");
    for (label, store) in stores(&dir, "durable delivery: restart") {
        crash_in_the_middle(&dir, &store, &format!("restart-{label}"), false);
    }
}

#[test]
fn a_standby_that_takes_over_resumes_delivery_from_the_checkpoint() {
    let dir = setup("subs-failover");
    for (label, store) in stores(&dir, "durable delivery: failover") {
        crash_in_the_middle(&dir, &store, &format!("failover-{label}"), true);
    }
}

#[test]
fn a_failing_endpoint_does_not_hold_up_a_healthy_one_and_ends_in_error() {
    let dir = setup("subs-failing");
    for (label, store) in stores(&dir, "durable delivery: failing endpoint") {
        let receiver = Receiver::start(Duration::ZERO);
        let mut node = Node::start(&dir, &format!("failing-{label}"), &store, &[]);
        node.wait_ready(60);
        node.put(&subscription("down", &receiver.url("/bad")));
        node.put(&subscription("up", &receiver.url("/good")));
        let written = ids(20, "q");
        let started = Instant::now();
        for id in &written {
            node.put(&patient(id));
        }
        receiver.wait_for_all("/good", &written, 20, &node);
        // Each failing notification takes three attempts and two waits; the healthy one waits for
        // none of them.
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{label}: the healthy endpoint waited {:?}",
            started.elapsed()
        );
        let good = receiver.hits("/good");
        assert_eq!(
            good.len(),
            written.len(),
            "{label}: no failure, so no repeat"
        );
        assert_in_order(&good, label);
        assert_stable_events(&good);

        // Three attempts at each notification, and no more.
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let subscription = node.get("/Subscription/down");
            if subscription["status"] == "error" {
                let error = subscription["error"].as_str().unwrap();
                assert!(error.contains("3 attempts"), "{error}");
                assert!(error.contains("500"), "{error}");
                break;
            }
            assert!(Instant::now() < deadline, "{label}: {subscription}");
            std::thread::sleep(Duration::from_millis(100));
        }
        receiver.wait_for("/bad", 3 * written.len(), 60);
        std::thread::sleep(Duration::from_millis(800));
        let bad = receiver.hits("/bad");
        assert_eq!(bad.len(), 3 * written.len(), "{label}");
        let mut attempts = BTreeMap::<String, usize>::new();
        for hit in &bad {
            *attempts.entry(hit.event.clone()).or_default() += 1;
        }
        assert!(attempts.values().all(|count| *count == 3), "{attempts:?}");
        // Retried in order: the attempts at one notification come before the next one's.
        let firsts: Vec<&str> = bad.iter().step_by(3).map(|hit| hit.id.as_str()).collect();
        assert!(
            firsts.windows(2).all(|pair| pair[0] < pair[1]),
            "{firsts:?}"
        );

        let (_, health) = node.health().unwrap();
        assert!(
            health["subscriptions"]["failing_count"].as_u64().is_some(),
            "{health}"
        );
        node.kill();
    }
}

/// Both receivers are on this machine, and only one is in the list.
#[test]
fn a_listed_private_endpoint_is_delivered_to_and_another_is_refused() {
    let listed = Receiver::start(Duration::ZERO);
    let other = Receiver::start(Duration::ZERO);
    let dir = setup_with(
        "subs-listed",
        &format!(
            "subscription_allowed_endpoints = [\"http://127.0.0.1:{}\"]",
            listed.port
        ),
    );
    let store = Store::Sqlite(dir.join("data.sqlite"));
    let mut node = Node::start(&dir, "listed", &store, &[]);
    node.wait_ready(60);
    node.put(&subscription("other", &other.url("/good")));
    node.put(&subscription("listed", &listed.url("/good")));
    node.put(&patient("p1"));
    listed.wait_for("/good", 1, 20);
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let refused = node.get("/Subscription/other");
        if refused["status"] == "error" {
            let error = refused["error"].as_str().unwrap();
            assert!(
                error.ends_with(": the endpoint is not a public address"),
                "{error}"
            );
            break;
        }
        assert!(Instant::now() < deadline, "{refused}\n{}", node.log());
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(other.hits("/good").is_empty());
    assert_eq!(node.get("/Subscription/listed")["status"], "active");
}
