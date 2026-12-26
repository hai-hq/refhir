//! The change feed over each backend: SQLite, and Postgres when `REFHIR_TEST_POSTGRES_URL` is set
//! (a role that may `CREATE DATABASE`).

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use refhir_database::feed::{self, Change, ReadLimits};
use refhir_database::{Database, Delete, Put};
use refhir_persistence::Persistence;
use refhir_sqlite::SqlitePersistence;
use refhir_types::{exact_key, IndexId, TabletId, Timestamp};
use serde_json::json;

fn by_id(tablet: &str) -> IndexId {
    IndexId::new(format!("{tablet}/by_id"))
}

/// Writes `ids` (each `Type/id`) in one commit, and deletes `deletes` in it.
fn commit(db: &Database, ids: &[&str], deletes: &[&str]) -> Timestamp {
    let mut tx = db.begin();
    for reference in ids {
        let (tablet, id) = reference.split_once('/').unwrap();
        let key = (by_id(tablet), exact_key(id));
        let prev = tx
            .get(&TabletId::new(tablet), id, &key.0)
            .unwrap()
            .and_then(|stored| stored.ts);
        tx.stage_put(Put {
            tablet: TabletId::new(tablet),
            id: id.into(),
            json: json!({"resourceType": tablet, "id": id}),
            new_keys: vec![key.clone()],
            old_keys: if prev.is_some() { vec![key] } else { vec![] },
            prev_ts: prev,
        })
        .unwrap();
    }
    for reference in deletes {
        let (tablet, id) = reference.split_once('/').unwrap();
        let prev = tx
            .get(&TabletId::new(tablet), id, &by_id(tablet))
            .unwrap()
            .and_then(|stored| stored.ts)
            .expect("a delete of a resource that is there");
        tx.stage_delete(Delete {
            tablet: TabletId::new(tablet),
            id: id.into(),
            old_keys: vec![(by_id(tablet), exact_key(id))],
            prev_ts: prev,
        })
        .unwrap();
    }
    db.commit(tx).unwrap()
}

/// Every change after `after`, read `max` documents at a time, and the last checkpoint.
fn follow(db: &Database, after: Timestamp, max: usize) -> (Vec<Change>, Timestamp) {
    let mut through = after;
    let mut out = Vec::new();
    loop {
        let batch = feed::read(
            db,
            through,
            ReadLimits {
                max_documents: max,
                index_writes: false,
            },
        )
        .unwrap();
        let caught_up = batch.caught_up();
        out.extend(batch.changes);
        assert!(batch.through >= through, "a checkpoint never moves back");
        through = batch.through;
        if caught_up {
            return (out, through);
        }
    }
}

fn references(change: &Change) -> Vec<String> {
    change
        .documents
        .iter()
        .map(|doc| {
            format!(
                "{}/{}{}",
                doc.id.tablet.as_str(),
                doc.id.id_str().unwrap(),
                if doc.deleted() { " (deleted)" } else { "" }
            )
        })
        .collect()
}

/// What every backend must do. `prefix` keeps the ids of tenants that share a database apart.
fn suite(writer: &Database, replica: &Database, prefix: &str) {
    let start = writer.latest_ts();
    let p = |id: &str| format!("Patient/{prefix}{id}");
    let o = |id: &str| format!("Observation/{prefix}{id}");
    let one = commit(writer, &[&p("a")], &[]);
    let transaction = commit(writer, &[&p("b"), &o("1"), &o("2")], &[]);
    let update = commit(writer, &[&p("a")], &[]);
    let delete = commit(writer, &[], &[&p("b")]);

    // In order, with no gap, one commit at a time even when a commit is larger than a batch.
    let (changes, through) = follow(writer, start, 1);
    assert_eq!(through, delete);
    let stamps: Vec<_> = changes.iter().map(|change| change.ts).collect();
    assert_eq!(stamps, [one, transaction, update, delete]);
    let mut prev = start;
    for change in &changes {
        assert_eq!(change.prev_ts, prev);
        prev = change.ts;
    }
    assert_eq!(
        references(&changes[1]),
        [o("1"), o("2"), p("b")],
        "a transaction is one change"
    );
    assert_eq!(references(&changes[3]), [format!("{} (deleted)", p("b"))]);

    // A resume from a checkpoint gives what came after it: nothing missed, nothing again.
    let (resumed, _) = follow(writer, transaction, 10);
    assert_eq!(
        resumed.iter().map(|change| change.ts).collect::<Vec<_>>(),
        [update, delete]
    );
    assert!(follow(writer, delete, 10).0.is_empty());

    // A replica reads only up to its own snapshot, however far the log has gone.
    replica.refresh().unwrap();
    let seen = replica.latest_ts();
    let unseen = commit(writer, &[&p("c")], &[]);
    let (behind, stopped) = follow(replica, start, 10);
    assert_eq!(stopped, seen);
    assert!(behind.iter().all(|change| change.ts <= seen));
    replica.refresh().unwrap();
    let (caught_up, _) = follow(replica, stopped, 10);
    assert_eq!(caught_up.last().map(|change| change.ts), Some(unseen));
}

/// Commits from many threads at once, while a reader follows the feed: it sees every commit once,
/// in order.
fn concurrent(writer: &Arc<Database>, prefix: &str) {
    let start = writer.latest_ts();
    let threads = 4;
    let per_thread = 25;
    let committed: Vec<Timestamp> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..threads)
            .map(|thread| {
                let writer = writer.clone();
                scope.spawn(move || {
                    (0..per_thread)
                        .map(|n| commit(&writer, &[&format!("Patient/{prefix}t{thread}-{n}")], &[]))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        let mut through = start;
        let mut seen = Vec::new();
        while seen.len() < threads * per_thread {
            let batch = feed::read(
                writer,
                through,
                ReadLimits {
                    max_documents: 7,
                    index_writes: false,
                },
            )
            .unwrap();
            seen.extend(batch.changes.iter().map(|change| change.ts));
            through = batch.through;
        }
        let mut committed: Vec<_> = handles
            .into_iter()
            .flat_map(|handle| handle.join().unwrap())
            .collect();
        committed.sort();
        assert_eq!(seen, committed, "every commit once, in order");
        committed
    });
    assert_eq!(
        committed.iter().collect::<BTreeSet<_>>().len(),
        threads * per_thread
    );
}

fn temp_path(tag: &str) -> std::path::PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    std::env::temp_dir().join(format!(
        "refhir-feed-{tag}-{}-{}.sqlite",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ))
}

fn remove_db(path: &std::path::Path) {
    for suffix in ["", "-wal", "-shm", ".lock"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
}

#[test]
fn sqlite_feed() {
    let path = temp_path("suite");
    {
        let persistence: Arc<dyn Persistence> = Arc::new(SqlitePersistence::open(&path).unwrap());
        let writer = Arc::new(Database::open(persistence).unwrap());
        let replica =
            Database::open_read_only(Arc::new(SqlitePersistence::open(&path).unwrap())).unwrap();
        suite(&writer, &replica, "");
        concurrent(&writer, "");
    }
    remove_db(&path);
}

fn postgres_url() -> Option<String> {
    match std::env::var("REFHIR_TEST_POSTGRES_URL") {
        Ok(url) => Some(url),
        Err(_) if std::env::var("REFHIR_REQUIRE_POSTGRES").is_ok() => {
            panic!("REFHIR_REQUIRE_POSTGRES is set but REFHIR_TEST_POSTGRES_URL is not")
        }
        Err(_) => {
            eprintln!("REFHIR_TEST_POSTGRES_URL unset, skipping the Postgres change feed");
            None
        }
    }
}

/// A database of its own, dropped when the test ends.
struct FreshDatabase {
    admin: String,
    name: String,
    url: String,
}

impl FreshDatabase {
    fn new(admin: &str, tag: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let name = format!(
            "refhir_t_feed_{tag}_{}_{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        );
        postgres::Client::connect(admin, postgres::NoTls)
            .unwrap()
            .batch_execute(&format!("CREATE DATABASE {name} TEMPLATE template0"))
            .unwrap();
        let url = refhir_postgres::test_support::with_database(admin, &name);
        Self {
            admin: admin.to_string(),
            name,
            url,
        }
    }
}

impl Drop for FreshDatabase {
    fn drop(&mut self) {
        if let Ok(mut admin) = postgres::Client::connect(&self.admin, postgres::NoTls) {
            let _ = admin.batch_execute(&format!(
                "DROP DATABASE IF EXISTS {} WITH (FORCE)",
                self.name
            ));
        }
    }
}

fn connect(url: &str, tenant: Option<&str>) -> Arc<dyn Persistence> {
    match refhir_postgres::PostgresPersistence::connect_with(
        url,
        &refhir_postgres::ConnectOptions {
            pool_size: 4,
            tenant: tenant.map(str::to_string),
            announce_interval: Some(std::time::Duration::ZERO),
            ..refhir_postgres::ConnectOptions::default()
        },
    ) {
        Ok(persistence) => Arc::new(persistence),
        Err(err) => panic!("connect: {err}"),
    }
}

#[test]
fn postgres_feed() {
    let Some(admin) = postgres_url() else {
        return;
    };
    let database = FreshDatabase::new(&admin, "classic");
    let writer = Arc::new(Database::open(connect(&database.url, None)).unwrap());
    let replica = Database::open_read_only(connect(&database.url, None)).unwrap();
    suite(&writer, &replica, "");
    concurrent(&writer, "");
}

/// Two tenants of one database write at the same timestamps: each one's feed holds only its own.
#[test]
fn postgres_feed_keeps_to_its_tenant() {
    let Some(admin) = postgres_url() else {
        return;
    };
    let database = FreshDatabase::new(&admin, "tenants");
    for name in ["north", "south"] {
        refhir_postgres::create_tenant(&database.url, name).unwrap();
    }
    let north = Database::open(connect(&database.url, Some("north"))).unwrap();
    let south = Database::open(connect(&database.url, Some("south"))).unwrap();
    let north_replica = Database::open_read_only(connect(&database.url, Some("north"))).unwrap();
    commit(&south, &["Patient/south-only"], &[]);
    suite(&north, &north_replica, "n-");
    let south_start = Timestamp::ZERO;
    commit(&south, &["Patient/s-late"], &[]);
    let (north_changes, _) = follow(&north, Timestamp::ZERO, 100);
    assert!(north_changes
        .iter()
        .flat_map(references)
        .all(|reference| reference.starts_with("Patient/n-")
            || reference.starts_with("Observation/n-")));
    let (south_changes, _) = follow(&south, south_start, 100);
    let south_refs: Vec<_> = south_changes.iter().flat_map(references).collect();
    assert_eq!(south_refs, ["Patient/south-only", "Patient/s-late"]);
}
