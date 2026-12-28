//! Text and trigram rows: `_text` and `:contains` read an index range, `_content` checks every
//! resource, all three answer what a check of every resource answers, and a live query stays
//! live. The same scenario runs on SQLite and, when `REFHIR_TEST_POSTGRES_URL` is set, on Postgres.
//! `REFHIR_REQUIRE_POSTGRES` makes a missing Postgres a failure.

use std::collections::BTreeSet;
use std::sync::{Arc, RwLock};

use postgres::{Client, NoTls};
use refhir_database::{Database, Invalidation, ReadSet};
use refhir_fhir::{
    import_resource, install_package_dir, r4_dir, run, start_text_rows, start_text_rows_within,
    BackfillLimits, Catalog, TextRows, MAX_TERMS,
};
use refhir_persistence::{ConformanceStore, Persistence, PersistenceGlobalKey, TimestampRange};
use refhir_postgres::test_support::with_database;
use refhir_postgres::PostgresPersistence;
use refhir_sqlite::SqlitePersistence;
use refhir_types::{exact_key, IndexId, Interval, Order, Timestamp};
use serde_json::{json, Value};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};

struct Server {
    name: &'static str,
    db: Database,
    catalog: RwLock<Catalog>,
}

impl Server {
    fn new(
        name: &'static str,
        store: impl Persistence + ConformanceStore + Clone + 'static,
    ) -> Self {
        let db = Database::open(Arc::new(store.clone())).unwrap();
        let catalog = RwLock::new(Catalog::empty());
        install_package_dir(&store, &db, &catalog, r4_dir()).unwrap();
        Self { name, db, catalog }
    }

    fn import(&self, resource: &Value) {
        import_resource(&self.db, &self.catalog.read().unwrap(), resource).expect("import");
    }

    fn write(&self, path: &str, args: Value) {
        run(&self.db, &self.catalog.read().unwrap(), path, &args).expect(path);
    }

    fn set(&self, text_rows: TextRows) {
        self.catalog.write().unwrap().set_text_rows(text_rows);
    }

    /// The ids found, sorted, the total, and what the search read.
    fn search(&self, type_name: &str, args: &Value) -> (Vec<String>, Value, ReadSet, Timestamp) {
        let result = run(
            &self.db,
            &self.catalog.read().unwrap(),
            &format!("{type_name}/search"),
            args,
        )
        .unwrap_or_else(|err| panic!("{}: {type_name} {args}: {err:?}", self.name));
        let mut ids: Vec<String> = result.value["entry"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|entry| entry["resource"]["id"].as_str().unwrap().to_string())
            .collect();
        ids.sort();
        (ids, result.value["total"].clone(), result.reads, result.ts)
    }

    fn found(&self, type_name: &str, args: Value) -> Vec<String> {
        self.search(type_name, &args).0
    }

    /// The ids with a row in `index` within `interval`.
    fn rows(&self, index: &str, interval: Interval) -> BTreeSet<String> {
        self.db
            .reader()
            .index_scan_ids(
                &IndexId::new(index),
                self.db.latest_ts(),
                &interval,
                Order::Asc,
                None,
            )
            .unwrap()
            .into_iter()
            .filter_map(|row| row.id.id_str().map(str::to_string))
            .collect()
    }

    /// The indexes with a row of the resource `id` that was written or removed from `ts` on.
    fn written_since(&self, ts: Timestamp, id: &str) -> BTreeSet<String> {
        self.db
            .reader()
            .load_index_writes(TimestampRange {
                start_inclusive: ts,
                end_exclusive: Timestamp::MAX_PERSISTED,
            })
            .unwrap()
            .into_iter()
            .filter(|row| row.key.ends_with(id.as_bytes()))
            .map(|row| row.index_id.to_string())
            .collect()
    }

    fn row_count(&self, index: &str) -> usize {
        self.rows(index, Interval::all()).len()
    }
}

fn trigram(text: &str) -> Interval {
    let mut prefix = text.as_bytes().to_vec();
    prefix.push(0);
    Interval::prefix(prefix)
}

fn narrative(text: &str) -> Value {
    json!({"status": "generated",
           "div": format!("<div xmlns=\"http://www.w3.org/1999/xhtml\"><p>{text}</p></div>")})
}

fn patient(id: &str, family: &str, given: &str, text: &str) -> Value {
    json!({"resourceType": "Patient", "id": id, "text": narrative(text),
           "name": [{"family": family, "given": [given]}],
           "address": [{"city": "Lagos"}]})
}

fn data() -> Vec<Value> {
    let mut resources = vec![
        patient("p-jose", "Müller", "José", "José Müller has chest pain."),
        patient(
            "p-jose2",
            "MULLER",
            "JOSE",
            "JOSE MULLER: CHEST PAIN, ACUTE",
        ),
        patient(
            "p-ann",
            "Smith",
            "Ann",
            "Ann Smith, follow up for diabetes.",
        ),
        patient(
            "p-smithson",
            "Smithson",
            "Zoë",
            "Zoë Smithson: diabetic retinopathy.",
        ),
        patient("p-lee", "Lee", "Bo", "Bo Lee. No complaints."),
        json!({"resourceType": "Patient", "id": "p-bare", "name": [{"family": "Ng"}]}),
        json!({"resourceType": "Observation", "id": "o-1", "status": "final",
               "code": {"text": "Hémoglobine A1c"}, "subject": {"reference": "Patient/p-ann"}}),
        json!({"resourceType": "Observation", "id": "o-2", "status": "final",
               "code": {"text": "Body weight"}, "subject": {"reference": "Patient/p-lee"},
               "note": [{"text": "Weighed after diabetes clinic"}]}),
    ];
    for n in 0..30 {
        resources.push(patient(
            &format!("p-x{n:02}"),
            &format!("Family{n}"),
            "Pat",
            &format!("Routine visit number {n}."),
        ));
    }
    resources
}

/// The searches compared between the index and a check of every resource.
fn queries() -> Vec<(&'static str, Value)> {
    vec![
        ("Patient", json!({"_text": "jose"})),
        ("Patient", json!({"_text": "JOSÉ chest"})),
        ("Patient", json!({"_text": "chest diabetes"})),
        ("Patient", json!({"_text": "diabet"})),
        ("Patient", json!({"_text": "pain,retinopathy"})),
        ("Patient", json!({"_text": "routine\u{1f}number"})),
        ("Patient", json!({"_text": "!!"})),
        ("Patient", json!({"_text": "x"})),
        ("Patient", json!({"_content": "lagos"})),
        ("Patient", json!({"_content": "zoe smith"})),
        ("Observation", json!({"_content": "hemoglobine"})),
        ("Observation", json!({"_content": "diabetes"})),
        ("Patient", json!({"name:contains": "ulle"})),
        ("Patient", json!({"name:contains": "MÜLL"})),
        ("Patient", json!({"name:contains": "smith"})),
        ("Patient", json!({"name:contains": "mith,ee"})),
        ("Patient", json!({"name:contains": "mu"})),
        ("Patient", json!({"name:contains": "z"})),
        ("Patient", json!({"family:contains": "amily1"})),
        (
            "Patient",
            json!({"name:contains": "smith", "_text": "diabetes"}),
        ),
        ("Patient", json!({"name:contains": "smith", "_count": "1"})),
        (
            "Patient",
            json!({"_text": "routine", "_count": "5", "_offset": "5"}),
        ),
        (
            "Patient",
            json!({"_text": "routine", "_sort": "-family", "_count": "4"}),
        ),
        ("Patient", json!({"_text:not": "pain"})),
        ("Patient", json!({"family": "smith", "_text": "diabetes"})),
    ]
}

/// What a check of every resource answers: text rows on, not read.
fn by_checking(server: &Server, type_name: &str, args: &Value) -> (Vec<String>, Value) {
    server.set(TextRows {
        on: true,
        ready: false,
    });
    let (ids, total, _, _) = server.search(type_name, args);
    server.set(TextRows {
        on: true,
        ready: true,
    });
    (ids, total)
}

/// A live query, as `/sync` holds one.
struct Live<'a> {
    server: &'a Server,
    args: Value,
    token: refhir_database::SubToken,
    woken: UnboundedReceiver<Invalidation>,
    shown: Vec<String>,
}

impl<'a> Live<'a> {
    fn open(server: &'a Server, args: Value) -> Self {
        let (shown, _, reads, ts) = server.search("Patient", &args);
        let (sender, woken) = unbounded_channel();
        let token = server.db.subscribe(reads, ts, 1, sender).unwrap();
        Self {
            server,
            args,
            token,
            woken,
            shown,
        }
    }

    /// Whether a commit woke the query. If one did, it runs again.
    fn runs_again(&mut self) -> bool {
        let mut woken = false;
        while self.woken.try_recv().is_ok() {
            woken = true;
        }
        if woken {
            let (shown, _, reads, ts) = self.server.search("Patient", &self.args);
            self.server
                .db
                .refresh_subscription(self.token, reads, ts)
                .unwrap();
            self.shown = shown;
        }
        woken
    }
}

fn scenario(server: &Server) {
    let name = server.name;
    for resource in data() {
        server.import(&resource);
    }

    // Off: no text rows, and the answers of plain lowercase matching, accents and all.
    assert_eq!(
        server.catalog.read().unwrap().text_rows(),
        TextRows::default()
    );
    assert_eq!(server.row_count("Patient/_text"), 0, "{name}");
    assert_eq!(server.row_count("Patient/name:contains"), 0, "{name}");
    assert_eq!(
        server.found("Patient", json!({"_text": "jose"})),
        ["p-jose2"],
        "{name}"
    );
    assert_eq!(
        server.found("Patient", json!({"name:contains": "mull"})),
        ["p-jose2"],
        "{name}"
    );
    assert_eq!(
        server.found("Patient", json!({"_text": "chest pain"})),
        ["p-jose", "p-jose2"],
        "{name}"
    );

    // On: the rows of every stored resource are built, and the state says so.
    start_text_rows(&server.db, &server.catalog, true, true).unwrap();
    assert_eq!(
        server.catalog.read().unwrap().text_rows(),
        TextRows {
            on: true,
            ready: true
        }
    );
    let state = server.db.global(PersistenceGlobalKey::TextRows).unwrap();
    assert_eq!(state.unwrap()["built"], true, "{name}");
    assert_eq!(server.row_count("Patient/_text"), 35, "{name}");
    assert_eq!(server.row_count("Patient/_content"), 0, "{name}");
    assert_eq!(
        server.rows("Patient/name:contains", trigram("mul")),
        BTreeSet::from(["p-jose".to_string(), "p-jose2".to_string()]),
        "{name}"
    );

    // Case and accents fold, words are AND, a comma is OR, and a word matches the start of one.
    assert_eq!(
        server.found("Patient", json!({"_text": "jose"})),
        ["p-jose", "p-jose2"],
        "{name}"
    );
    assert_eq!(
        server.found("Patient", json!({"_text": "acute chest"})),
        ["p-jose2"],
        "{name}"
    );
    assert_eq!(
        server.found("Patient", json!({"_text": "diabet"})),
        ["p-ann", "p-smithson"],
        "{name}"
    );
    assert_eq!(
        server.found("Patient", json!({"name:contains": "MÜLL"})),
        ["p-jose", "p-jose2"],
        "{name}"
    );
    assert_eq!(
        server.found("Observation", json!({"_content": "hemoglobine"})),
        ["o-1"],
        "{name}"
    );
    // A pattern shorter than three characters reads no trigram range and still answers.
    assert_eq!(
        server.found("Patient", json!({"name:contains": "mü"})),
        ["p-jose", "p-jose2"],
        "{name}"
    );
    assert_eq!(
        server.found("Patient", json!({"_text": "!!"})),
        Vec::<String>::new()
    );

    // Every search answers what a check of every resource answers.
    for (type_name, args) in queries() {
        let (ids, total, _, _) = server.search(type_name, &args);
        let (expected, expected_total) = by_checking(server, type_name, &args);
        assert_eq!(ids, expected, "{name}: {type_name} {args}");
        assert_eq!(total, expected_total, "{name}: {type_name} {args}");
    }

    // The index is read, not the whole type.
    let by_id = IndexId::new("Patient/by_id");
    let (_, _, reads, _) = server.search("Patient", &json!({"_text": "diabetes"}));
    assert!(!reads.overlaps(&by_id, &exact_key("p-x01")), "{name}");
    let (_, _, reads, _) = server.search("Patient", &json!({"name:contains": "smith"}));
    assert!(!reads.overlaps(&by_id, &exact_key("p-x01")), "{name}");
    // `_content` has no rows: the whole type.
    let (_, _, reads, _) = server.search("Patient", &json!({"_content": "lagos"}));
    assert!(reads.overlaps(&by_id, &exact_key("p-x01")), "{name}");
    // Too short for a trigram: the whole type.
    let (_, _, reads, _) = server.search("Patient", &json!({"name:contains": "sm"}));
    assert!(reads.overlaps(&by_id, &exact_key("p-x01")), "{name}");

    // Pages in id order do not repeat or skip.
    let mut paged = Vec::new();
    for offset in (0..30).step_by(7) {
        paged.extend(server.found(
            "Patient",
            json!({"_text": "routine", "_count": "7", "_offset": offset.to_string()}),
        ));
    }
    assert_eq!(paged.len(), 30, "{name}");
    assert_eq!(paged.iter().collect::<BTreeSet<_>>().len(), 30, "{name}");

    // An update and a delete take the old rows away.
    server.write(
        "Patient/update",
        json!({"id": "p-jose", "resource": patient("p-jose", "Moreno", "José", "Back pain.")}),
    );
    server.write("Patient/delete", json!({"id": "p-jose2"}));
    assert!(
        server
            .rows("Patient/name:contains", trigram("mul"))
            .is_empty(),
        "{name}"
    );
    assert!(
        server.rows("Patient/_text", trigram("chest")).is_empty(),
        "{name}"
    );
    assert_eq!(
        server.found("Patient", json!({"_text": "chest"})),
        Vec::<String>::new()
    );
    assert_eq!(
        server.found("Patient", json!({"name:contains": "moren"})),
        ["p-jose"],
        "{name}"
    );

    // Past the term limit a resource writes one overflow row, and is still found.
    let many: Vec<String> = (0..=MAX_TERMS).map(|n| format!("w{n:05}")).collect();
    server.import(&patient("p-long", "Long", "Al", &many.join(" ")));
    let mut overflow = vec![0u8];
    overflow.extend_from_slice(b"p-long");
    assert!(
        !server
            .rows("Patient/_text", Interval::point(overflow))
            .is_empty(),
        "{name}"
    );
    assert!(
        !server
            .rows("Patient/_text", trigram("w00001"))
            .contains("p-long"),
        "{name}"
    );
    assert_eq!(
        server.found("Patient", json!({"_text": "w00999"})),
        ["p-long"],
        "{name}"
    );
    assert_eq!(
        server.found("Patient", json!({"_text": "chest"})),
        Vec::<String>::new()
    );

    // A live query on `_text` gets the resource that comes to match and loses the one that stops.
    let mut text = Live::open(server, json!({"_text": "fever"}));
    assert!(text.shown.is_empty(), "{name}");
    server.import(&patient("p-unrelated", "Okafor", "Ada", "Sprained ankle."));
    assert!(!text.runs_again(), "{name}: a write that does not match");
    server.import(&patient(
        "p-fever",
        "Okoro",
        "Chi",
        "High fever since Monday.",
    ));
    assert!(text.runs_again(), "{name}");
    assert_eq!(text.shown, ["p-fever"], "{name}");
    server.write(
        "Patient/update",
        json!({"id": "p-fever", "resource": patient("p-fever", "Okoro", "Chi", "Recovered.")}),
    );
    assert!(text.runs_again(), "{name}");
    assert!(text.shown.is_empty(), "{name}");

    // The same on `:contains`, and a delete.
    let mut contains = Live::open(server, json!({"name:contains": "kor"}));
    assert_eq!(contains.shown, ["p-fever"], "{name}");
    server.import(&patient("p-korede", "Korede", "Tolu", "Checkup."));
    assert!(contains.runs_again(), "{name}");
    assert_eq!(contains.shown, ["p-fever", "p-korede"], "{name}");
    server.write("Patient/delete", json!({"id": "p-fever"}));
    assert!(contains.runs_again(), "{name}");
    assert_eq!(contains.shown, ["p-korede"], "{name}");

    // Off again: the state says the rows are no longer kept, writes add none, and search answers
    // as it did before text rows.
    start_text_rows(&server.db, &server.catalog, false, true).unwrap();
    let state = server.db.global(PersistenceGlobalKey::TextRows).unwrap();
    assert_eq!(state.unwrap()["built"], false, "{name}");
    server.import(&patient("p-off", "Offline", "Ola", "Written while off."));
    assert!(
        server
            .rows("Patient/name:contains", trigram("ffl"))
            .is_empty(),
        "{name}"
    );
    server.write(
        "Patient/update",
        json!({"id": "p-korede", "resource": patient("p-korede", "Bello", "Tolu", "Checkup.")}),
    );
    assert_eq!(
        server.found("Patient", json!({"_text": "jose"})),
        Vec::<String>::new()
    );

    // The first patient by id, two beside each other and the last: they leave their rows.
    let gone = ["p-ann", "p-x05", "p-x06", "p-x29"];
    for id in gone {
        server.write("Patient/delete", json!({"id": id}));
        assert!(
            server.rows("Patient/_text", Interval::all()).contains(id),
            "{name}"
        );
    }

    // On again: the build writes what was missed and takes away what went stale, also when it can
    // hold the stored rows of only a few resources at once.
    let few = BackfillLimits {
        batch: 2,
        page: 3,
        key_bytes: 1000,
    };
    let off = server.db.latest_ts();
    start_text_rows_within(&server.db, &server.catalog, true, true, few).unwrap();
    for index in ["Patient/_text", "Patient/name:contains"] {
        let rows = server.rows(index, Interval::all());
        for id in gone {
            assert!(!rows.contains(id), "{name}: {index} {id}");
        }
    }
    // The name of this patient changed and the narrative did not, whose rows are left as they are.
    let written = server.written_since(off, "p-korede");
    assert!(written.contains("Patient/name:contains"), "{name}");
    assert!(!written.contains("Patient/_text"), "{name}");
    // A build that holds all of them at once finds nothing to change.
    let built = server.db.latest_ts();
    start_text_rows(&server.db, &server.catalog, false, true).unwrap();
    start_text_rows(&server.db, &server.catalog, true, true).unwrap();
    assert_eq!(server.db.latest_ts(), built, "{name}");
    assert!(
        !server
            .rows("Patient/name:contains", trigram("ffl"))
            .is_empty(),
        "{name}"
    );
    assert!(
        server
            .rows("Patient/name:contains", trigram("kor"))
            .is_empty(),
        "{name}"
    );
    for (type_name, args) in queries() {
        let (ids, _, _, _) = server.search(type_name, &args);
        let (expected, _) = by_checking(server, type_name, &args);
        assert_eq!(
            ids, expected,
            "{name}: {type_name} {args} after the rebuild"
        );
    }
}

#[test]
fn text_rows_answer_as_a_check_of_every_resource_does_on_sqlite() {
    scenario(&Server::new(
        "sqlite",
        SqlitePersistence::open_in_memory().unwrap(),
    ));
}

#[test]
fn text_rows_answer_as_a_check_of_every_resource_does_on_postgres() {
    let admin_url = match std::env::var("REFHIR_TEST_POSTGRES_URL") {
        Ok(url) => url,
        Err(_) if std::env::var("REFHIR_REQUIRE_POSTGRES").is_ok() => {
            panic!("REFHIR_REQUIRE_POSTGRES is set but REFHIR_TEST_POSTGRES_URL is not")
        }
        Err(_) => {
            eprintln!("REFHIR_TEST_POSTGRES_URL unset, skipping the Postgres text rows test");
            return;
        }
    };
    let database = format!("refhir_text_rows_{}", std::process::id());
    let mut admin = Client::connect(&admin_url, NoTls).expect("admin connection");
    admin
        .batch_execute(&format!("DROP DATABASE IF EXISTS {database}"))
        .unwrap();
    admin
        .batch_execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    let store = PostgresPersistence::connect(&with_database(&admin_url, &database)).unwrap();
    scenario(&Server::new("postgres", store));
}
