//! The commit stream over a real socket, with a writer and a reader on one SQLite file. The
//! Postgres tests with two processes are in `crates/refhir/tests/commit_stream.rs`.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::AtomicUsize;

use refhir_database::{Invalidation, Put};
use refhir_persistence::Persistence;
use refhir_sqlite::SqlitePersistence;
use refhir_types::{exact_key, TabletId};
use tokio::net::TcpListener;

use super::*;

const SECRET: &str = "a-cluster-secret-for-tests";

fn temp_path() -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    std::env::temp_dir().join(format!(
        "refhir-stream-{}-{}.sqlite",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ))
}

fn by_id() -> IndexId {
    IndexId::new("t/by_id")
}

/// A primary's database and stream, served on `addr` (or any free port).
struct Primary {
    db: Arc<Database>,
    stream: Arc<CommitStream>,
    addr: SocketAddr,
    server: tokio::task::JoinHandle<()>,
}

impl Primary {
    async fn start(path: &std::path::Path, addr: Option<SocketAddr>) -> Primary {
        let db =
            Arc::new(Database::open(Arc::new(SqlitePersistence::open(path).unwrap())).unwrap());
        let stream = CommitStream::new(SECRET);
        stream.attach(None, &db);
        let listener = TcpListener::bind(addr.unwrap_or_else(|| "127.0.0.1:0".parse().unwrap()))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let router = stream.router();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        Primary {
            db,
            stream,
            addr,
            server,
        }
    }

    fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn put(&self, id: &str, body: &str) -> Timestamp {
        let mut tx = self.db.begin();
        let prev = tx
            .get(&TabletId::new("t"), id, &by_id())
            .unwrap()
            .and_then(|doc| doc.ts);
        let key = (by_id(), exact_key(id));
        tx.stage_put(Put {
            tablet: TabletId::new("t"),
            id: id.into(),
            json: json!({"id": id, "body": body}),
            new_keys: vec![key.clone()],
            old_keys: if prev.is_some() { vec![key] } else { vec![] },
            prev_ts: prev,
        })
        .unwrap();
        self.db.commit(tx).unwrap()
    }

    async fn stop(self) {
        self.stream.shut_down();
        self.server.abort();
        let _ = self.server.await;
        drop(self.stream);
        drop(self.db);
    }
}

struct Replica {
    db: Arc<Database>,
    source: Arc<StreamSource>,
}

impl Replica {
    fn start(path: &std::path::Path, primary: &str, tick: Duration) -> Replica {
        let persistence: Arc<dyn Persistence> = Arc::new(SqlitePersistence::open(path).unwrap());
        let db = Arc::new(Database::open_read_only(persistence.clone()).unwrap());
        let follower = CommitFollower::new(primary, SECRET, None, false).unwrap();
        let source = follower.source(None, persistence);
        db.start_follower(source.clone(), tick);
        Replica { db, source }
    }

    fn watch(&self, id: &str) -> tokio::sync::mpsc::UnboundedReceiver<Invalidation> {
        let mut tx = self.db.begin();
        tx.get(&TabletId::new("t"), id, &by_id()).unwrap();
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        self.db
            .subscribe(tx.read_set().clone(), tx.begin_timestamp(), 1, sender)
            .unwrap();
        receiver
    }

    async fn wait_streaming(&self, on: bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.source.streaming() != on {
            assert!(Instant::now() < deadline, "the stream never became {on}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    async fn reach(&self, ts: Timestamp) {
        let db = self.db.clone();
        let reached =
            tokio::task::spawn_blocking(move || db.wait_for_ts(ts, Duration::from_secs(10)))
                .await
                .unwrap();
        assert!(reached, "the replica never reached {ts}");
    }
}

/// A counter goes up just after the commit it counts becomes visible.
async fn settle(
    what: &str,
    read: impl Fn() -> serde_json::Value,
    done: impl Fn(&serde_json::Value) -> bool,
) -> serde_json::Value {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let value = read();
        if done(&value) {
            return value;
        }
        assert!(Instant::now() < deadline, "never {what}: {value}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// What a live query was told, up to the commit at `last`: a replica tells its live queries of a
/// commit just after the commit becomes visible.
async fn told_up_to(
    receiver: &mut tokio::sync::mpsc::UnboundedReceiver<Invalidation>,
    last: Timestamp,
) -> Vec<Timestamp> {
    let mut seen = Vec::new();
    while seen.last() < Some(&last) {
        let event = tokio::time::timeout(Duration::from_secs(10), receiver.recv())
            .await
            .unwrap_or_else(|_| panic!("never told of {last}: {seen:?}"));
        seen.push(event.expect("the subscription is open").write_ts);
    }
    while let Ok(event) = receiver.try_recv() {
        seen.push(event.write_ts);
    }
    seen
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_applies_notes_from_the_socket_without_reading_the_log() {
    let path = temp_path();
    let primary = Primary::start(&path, None).await;
    let replica = Replica::start(&path, &primary.url(), Duration::from_secs(30));
    replica.wait_streaming(true).await;
    // The catch-up after connecting is handled before the first note, so after this commit the
    // replica follows notes alone.
    replica.reach(primary.put("w", "warm-up")).await;
    let mut watched = replica.watch("a");
    let before = replica.db.stats().log_reads;
    let applied_before = replica.db.commit_stream_status().unwrap()["notes_applied"]
        .as_u64()
        .unwrap();

    let mut expected = Vec::new();
    let mut last = Timestamp::ZERO;
    for n in 0..20 {
        let id = if n % 2 == 0 { "a" } else { "b" };
        last = primary.put(id, &format!("v{n}"));
        if id == "a" {
            expected.push(last);
        }
    }
    replica.reach(last).await;
    assert_eq!(
        told_up_to(&mut watched, *expected.last().unwrap()).await,
        expected
    );
    assert_eq!(
        replica.db.stats().log_reads,
        before,
        "notes covered every commit"
    );
    let status = settle(
        "applied 20 notes",
        || replica.db.commit_stream_status().unwrap(),
        |s| s["notes_applied"].as_u64() >= Some(applied_before + 20),
    )
    .await;
    assert_eq!(
        status["notes_applied"].as_u64().unwrap() - applied_before,
        20,
        "{status}"
    );
    assert_eq!(status["source"]["state"], "streaming", "{status}");
    let sent = settle(
        "sent 21 notes",
        || primary.db.commit_stream_status().unwrap(),
        |s| s["notes_sent"].as_u64() >= Some(21),
    )
    .await;
    assert_eq!(sent["notes_sent"], 21, "{sent}");
    assert_eq!(sent["followers"], 1, "{sent}");
    assert_eq!(sent["announcing"], false, "{sent}");
    primary.stop().await;
    let _ = std::fs::remove_file(&path);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_connection_without_the_cluster_secret_is_refused() {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let path = temp_path();
    let primary = Primary::start(&path, None).await;
    let url = stream_url(&primary.url()).unwrap();
    for secret in [None, Some("wrong-secret-of-some-length")] {
        let mut request = url.as_str().into_client_request().unwrap();
        if let Some(secret) = secret {
            request
                .headers_mut()
                .insert(SECRET_HEADER, secret.parse().unwrap());
        }
        match tokio_tungstenite::connect_async(request).await {
            Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
                assert_eq!(response.status(), 401)
            }
            other => panic!("expected a refusal, got {:?}", other.map(|_| ())),
        }
    }
    let mut request = url.as_str().into_client_request().unwrap();
    request
        .headers_mut()
        .insert(SECRET_HEADER, SECRET.parse().unwrap());
    assert!(tokio_tungstenite::connect_async(request).await.is_ok());
    primary.stop().await;
    let _ = std::fs::remove_file(&path);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_reads_the_log_while_the_stream_is_away_and_misses_nothing_across_a_restart() {
    let path = temp_path();
    let primary = Primary::start(&path, None).await;
    let addr = primary.addr;
    let replica = Replica::start(&path, &primary.url(), Duration::from_millis(50));
    replica.wait_streaming(true).await;
    let mut watched = replica.watch("a");
    let mut expected = vec![primary.put("a", "one")];

    // The primary stops streaming the tenant: the replica hears `Dropped` and reads the log.
    primary.stream.detach(&None);
    replica.wait_streaming(false).await;
    let before = replica.db.stats().log_reads;
    expected.push(primary.put("a", "two"));
    replica.reach(*expected.last().unwrap()).await;
    assert!(replica.db.stats().log_reads > before, "the log was read");

    // The primary restarts on the same address. Commits made while it is away are read from the
    // log; the replica connects again and follows notes.
    primary.stop().await;
    replica.wait_streaming(false).await;
    {
        let writer = Database::open(Arc::new(SqlitePersistence::open(&path).unwrap())).unwrap();
        let mut tx = writer.begin();
        tx.stage_put(Put {
            tablet: TabletId::new("t"),
            id: "a".into(),
            json: json!({"id": "a", "body": "three"}),
            new_keys: vec![(by_id(), exact_key("a"))],
            old_keys: vec![(by_id(), exact_key("a"))],
            prev_ts: Some(*expected.last().unwrap()),
        })
        .unwrap();
        expected.push(writer.commit(tx).unwrap());
    }
    let primary = Primary::start(&path, Some(addr)).await;
    replica.wait_streaming(true).await;
    for body in ["four", "five"] {
        expected.push(primary.put("a", body));
    }
    replica.reach(*expected.last().unwrap()).await;
    assert_eq!(
        told_up_to(&mut watched, *expected.last().unwrap()).await,
        expected
    );
    let status = replica.db.commit_stream_status().unwrap();
    assert!(
        status["source"]["connection"]["connects"].as_u64() >= Some(2),
        "{status}"
    );
    primary.stop().await;
    let _ = std::fs::remove_file(&path);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_tenant_streamed_again_reaches_the_replicas_that_asked_for_it_by_name() {
    let path = temp_path();
    let primary = Primary::start(&path, None).await;
    let replica = Replica::start(&path, &primary.url(), Duration::from_secs(30));
    replica.wait_streaming(true).await;
    primary.stream.detach(&None);
    replica.wait_streaming(false).await;
    // The tenant reopens: a new database for it.
    let reopened =
        Arc::new(Database::open(Arc::new(SqlitePersistence::open(&path).unwrap())).unwrap());
    primary.stream.attach(None, &reopened);
    replica.wait_streaming(true).await;
    primary.stop().await;
    replica.wait_streaming(false).await;
    let _ = std::fs::remove_file(&path);
}

#[test]
fn a_note_survives_the_wire() {
    let note = CommitNote {
        ts: Timestamp::from_u64(9).unwrap(),
        prev_ts: Timestamp::from_u64(7).unwrap(),
        keys: vec![(by_id(), vec![0, 255, 10]), (IndexId::new("x"), Vec::new())],
    };
    let frame = commit_frame(&Some("acme".into()), &note);
    let value: Value = serde_json::from_str(&frame).unwrap();
    assert_eq!(value["tenant"], "acme");
    assert_eq!(parse_note(&value), Some(note));
    assert!(!frame.contains("body"), "a note holds keys only");
}

#[test]
fn the_stream_is_on_the_primarys_address() {
    assert_eq!(
        stream_url("https://fhir.example.com/").unwrap(),
        "wss://fhir.example.com/cluster/commits"
    );
    assert_eq!(
        stream_url("http://10.0.0.5:8080").unwrap(),
        "ws://10.0.0.5:8080/cluster/commits"
    );
    assert!(stream_url("fhir.example.com").is_err());
    assert!(check_secret("short").is_err());
    assert!(check_secret(SECRET).is_ok());
}
