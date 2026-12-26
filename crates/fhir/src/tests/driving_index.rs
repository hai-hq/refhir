//! A search with several parameters reads the index range that holds the least, not the one of the
//! parameter that comes first.
//!
//! `Patient?active=true&general-practitioner=Practitioner/x` is a worklist: a few of thousands of
//! patients. Reading it through `active` decoded every active patient, and recorded all of them as
//! read, so a live query of one worklist ran again for a write to any patient. These tests hold a
//! search to three things: its work and its reads follow the worklist, a write that changes the
//! worklist still wakes it, and the answer (matches, order, pages, total) is what it was.

use refhir_database::{Invalidation, SubToken};
use refhir_types::Timestamp;
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};

use super::*;
use crate::search::{search_counted, search_reference, Handling, Work};

fn params(query: &[(&str, &str)]) -> BTreeMap<String, String> {
    query
        .iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect()
}

fn patient(id: &str, active: bool, practitioner: &str) -> Value {
    json!({
        "resourceType": "Patient",
        "id": id,
        "active": active,
        "name": [{"family": format!("Family {id}")}],
        "generalPractitioner": [{"reference": format!("Practitioner/{practitioner}")}]
    })
}

fn create(harness: &Harness, resource: Value) {
    let path = format!("{}/create", resource["resourceType"].as_str().unwrap());
    apply(harness, &path, json!({"resource": resource}));
}

fn update(harness: &Harness, resource: Value) {
    let path = format!("{}/update", resource["resourceType"].as_str().unwrap());
    apply(
        harness,
        &path,
        json!({"id": resource["id"], "resource": resource}),
    );
}

fn practitioners(harness: &Harness, ids: &[&str]) {
    for id in ids {
        create(
            harness,
            json!({"resourceType": "Practitioner", "id": id, "active": true}),
        );
    }
}

/// Two practitioners. `mine` has five active patients and one who is not, `other` has `others`.
fn practice(others: usize) -> Harness {
    let harness = r4();
    practitioners(&harness, &["mine", "other"]);
    for n in 0..5 {
        create(&harness, patient(&format!("m{n}"), true, "mine"));
    }
    create(&harness, patient("left", false, "mine"));
    for n in 0..others {
        create(&harness, patient(&format!("x{n:04}"), true, "other"));
    }
    harness
}

const WORKLIST: &[(&str, &str)] = &[
    ("active", "true"),
    ("general-practitioner", "Practitioner/mine"),
];

/// The bundle, the work, and what the search read, with the snapshot it read at.
fn search(
    harness: &Harness,
    type_name: &str,
    query: &[(&str, &str)],
) -> (Value, Work, refhir_database::ReadSet, Timestamp) {
    let catalog = harness.catalog.read().unwrap();
    let model = catalog.get(type_name).unwrap();
    let mut tx = harness.db.begin();
    let (bundle, work) =
        search_counted(&mut tx, &catalog, model, &params(query), Handling::Strict).unwrap();
    let reads = tx.read_set().clone();
    (bundle, work, reads, tx.begin_timestamp())
}

/// The bundle of the search that the parameters alone choose the index of.
fn reference(harness: &Harness, type_name: &str, query: &[(&str, &str)]) -> Value {
    let catalog = harness.catalog.read().unwrap();
    let model = catalog.get(type_name).unwrap();
    let mut tx = harness.db.begin();
    search_reference(&mut tx, &catalog, model, &params(query)).unwrap()
}

fn in_order(bundle: &Value) -> Vec<String> {
    bundle["entry"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["resource"]["id"].as_str().unwrap().to_string())
        .collect()
}

/// A live query of `mine`, as `/sync` holds one: subscribed with what the search read, and run
/// again when a commit touches that.
struct Live<'a> {
    harness: &'a Harness,
    token: SubToken,
    woken: UnboundedReceiver<Invalidation>,
    shown: Vec<String>,
}

impl<'a> Live<'a> {
    fn open(harness: &'a Harness) -> Self {
        let (bundle, _, reads, ts) = search(harness, "Patient", WORKLIST);
        let (sender, woken) = unbounded_channel();
        Self {
            harness,
            token: harness.db.subscribe(reads, ts, 1, sender).unwrap(),
            woken,
            shown: in_order(&bundle),
        }
    }

    /// Whether anything woke the query since it last ran. If so it runs again.
    fn runs_again(&mut self) -> bool {
        let mut woken = false;
        while self.woken.try_recv().is_ok() {
            woken = true;
        }
        if woken {
            let (bundle, _, reads, ts) = search(self.harness, "Patient", WORKLIST);
            self.harness
                .db
                .refresh_subscription(self.token, reads, ts)
                .unwrap();
            self.shown = in_order(&bundle);
        }
        woken
    }
}

#[test]
fn a_worklist_reads_its_own_patients_however_many_are_active() {
    let harness = practice(20);
    let pages: [&[(&str, &str)]; 4] = [
        &[],
        &[("_sort", "family")],
        &[("_count", "2")],
        &[("_summary", "count")],
    ];
    let measure = || {
        pages.map(|page| {
            let query: Vec<(&str, &str)> = WORKLIST.iter().chain(page).copied().collect();
            let (mut bundle, work, reads, _) = search(&harness, "Patient", &query);
            // A `next` link holds the snapshot, which the writes below move.
            bundle.as_object_mut().unwrap().remove("link");
            assert_eq!(bundle["total"], 5, "{page:?}");
            // The five who match and the one who is not active.
            assert_eq!(work.rows, 6, "{page:?}");
            assert_eq!(reads.summary(), "1 index(es), 1 interval(s)");
            // Sizing counts the wide range no further than the first limit.
            assert!(work.sized <= 6 + 64, "{page:?}: sized {}", work.sized);
            let work = Work { sized: 0, ..work };
            (bundle, work, reads)
        })
    };
    let few = measure();
    for n in 20..400 {
        create(&harness, patient(&format!("x{n:04}"), true, "other"));
    }
    assert_eq!(few, measure());
}

/// The same for the other shape this takes: `code` comes before `subject`, and `status` too.
#[test]
fn a_chart_is_read_by_its_patient_whatever_else_is_asked() {
    let harness = practice(3);
    for n in 0..150 {
        let subject = if n % 50 == 0 { "m1" } else { "x0001" };
        create(
            &harness,
            json!({
                "resourceType": "Observation", "id": format!("o{n:03}"), "status": "final",
                "code": {"coding": [{"system": "http://loinc.org", "code": "8867-4"}]},
                "subject": {"reference": format!("Patient/{subject}")}
            }),
        );
    }
    // A bare id stands for each type the parameter can point at, so it is several ranges. What
    // `patient` finds is read through `subject`.
    for (name, value) in [
        ("subject", "Patient/m1"),
        ("subject", "m1"),
        ("patient", "Patient/m1"),
        ("patient", "m1"),
    ] {
        let query = [
            ("code", "http://loinc.org|8867-4"),
            ("status", "final"),
            (name, value),
        ];
        let (bundle, work, _, _) = search(&harness, "Observation", &query);
        assert_eq!(
            in_order(&bundle),
            ["o000", "o050", "o100"],
            "{name}={value}"
        );
        assert_eq!(work.rows, 3, "{name}={value}");
    }
}

/// An Observation stored before the patient it names has no key as a `patient`, since that
/// parameter asks what the reference leads to. A search that reads `code` finds it once the patient
/// is there, and has to go on finding it when it reads the range of the patient.
#[test]
fn what_was_stored_before_its_patient_is_still_found() {
    let harness = r4();
    harness
        .catalog
        .write()
        .unwrap()
        .set_reference_policy(ReferencePolicy::Fhir);
    let observation = |id: &str, subject: &str| {
        json!({
            "resourceType": "Observation", "id": id, "status": "final",
            "code": {"coding": [{"system": "http://loinc.org", "code": "8867-4"}]},
            "subject": {"reference": subject}
        })
    };
    create(&harness, observation("early", "Patient/late"));
    for n in 0..90 {
        create(&harness, observation(&format!("o{n}"), "Patient/someone"));
    }
    let query = [
        ("code", "http://loinc.org|8867-4"),
        ("patient", "Patient/late"),
    ];
    let (bundle, work, reads, ts) = search(&harness, "Observation", &query);
    assert!(in_order(&bundle).is_empty());
    assert_eq!(work.rows, 1, "read by its patient");
    let (sender, mut woken) = unbounded_channel();
    harness.db.subscribe(reads, ts, 1, sender).unwrap();
    create(&harness, json!({"resourceType": "Patient", "id": "late"}));
    assert!(woken.try_recv().is_ok(), "the patient makes it a match");
    let (bundle, _, _, _) = search(&harness, "Observation", &query);
    assert_eq!(in_order(&bundle), ["early"]);
    assert_eq!(bundle, reference(&harness, "Observation", &query));
}

#[test]
fn a_write_to_another_patient_does_not_run_a_worklist_again() {
    let harness = practice(30);
    let mut live = Live::open(&harness);
    let before = live.shown.clone();
    // Every kind of write to someone else's patient, `active` staying, going and coming back.
    create(&harness, patient("new", true, "other"));
    update(&harness, patient("x0001", true, "other"));
    update(&harness, patient("x0002", false, "other"));
    update(&harness, patient("x0002", true, "other"));
    apply(&harness, "Patient/delete", json!({"id": "x0003"}));
    assert!(!live.runs_again(), "none of those is on the list");
    // The query still listens.
    update(&harness, patient("m0", false, "mine"));
    assert!(live.runs_again());
    assert_ne!(live.shown, before);
}

/// Each way onto the list and off it wakes the query, and it then shows what is true.
#[test]
fn every_way_onto_and_off_a_worklist_wakes_it() {
    let harness = practice(30);
    let mut live = Live::open(&harness);
    let mut expect = |what: &str, ids: &[&str]| {
        assert!(live.runs_again(), "{what} did not wake the query");
        assert_eq!(live.shown, ids, "{what}");
        assert_eq!(
            live.shown,
            in_order(&reference(&harness, "Patient", WORKLIST)),
            "{what}"
        );
    };

    create(&harness, patient("m5", true, "mine"));
    expect("created", &["m0", "m1", "m2", "m3", "m4", "m5"]);

    apply(&harness, "Patient/delete", json!({"id": "m5"}));
    expect("deleted", &["m0", "m1", "m2", "m3", "m4"]);

    update(&harness, patient("m1", false, "mine"));
    expect("active turned off", &["m0", "m2", "m3", "m4"]);

    update(&harness, patient("m1", true, "mine"));
    expect("active turned on", &["m0", "m1", "m2", "m3", "m4"]);

    let mut no_flag = patient("m2", true, "mine");
    no_flag.as_object_mut().unwrap().remove("active");
    update(&harness, no_flag);
    expect("active removed", &["m0", "m1", "m3", "m4"]);

    update(&harness, patient("m3", true, "other"));
    expect("practitioner changed away", &["m0", "m1", "m4"]);

    update(&harness, patient("x0004", true, "mine"));
    expect(
        "practitioner changed to this one",
        &["m0", "m1", "m4", "x0004"],
    );

    let mut nobody = patient("m4", true, "mine");
    nobody
        .as_object_mut()
        .unwrap()
        .remove("generalPractitioner");
    update(&harness, nobody);
    expect("practitioner removed", &["m0", "m1", "x0004"]);

    // A change of someone on the list, which stays the same length.
    let mut renamed = patient("m0", true, "mine");
    renamed["name"][0]["family"] = json!("Renamed");
    update(&harness, renamed);
    expect("renamed", &["m0", "m1", "x0004"]);

    // Both at once: a transaction that takes one off and puts one on.
    apply(
        &harness,
        "Bundle/transaction",
        json!({"resource": {"resourceType": "Bundle", "type": "transaction", "entry": [
            {"resource": patient("m0", false, "mine"),
             "request": {"method": "PUT", "url": "Patient/m0"}},
            {"resource": patient("left", true, "mine"),
             "request": {"method": "PUT", "url": "Patient/left"}}
        ]}}),
    );
    expect("a transaction", &["left", "m1", "x0004"]);
}

/// With nothing stored yet neither range holds anything, and the query must still hear of the first
/// match, and must not go on listening to every patient.
#[test]
fn a_worklist_that_starts_empty_hears_of_its_first_patient() {
    let harness = r4();
    practitioners(&harness, &["mine", "other"]);
    let mut live = Live::open(&harness);
    assert!(live.shown.is_empty());
    create(&harness, patient("x", true, "other"));
    assert!(!live.runs_again());
    create(&harness, patient("a", true, "mine"));
    assert!(live.runs_again());
    assert_eq!(live.shown, ["a"]);
}

/// A write that rests on a search is refused when another commit changed what the search finds,
/// though the search read the range of one parameter only.
#[test]
fn a_commit_that_changes_the_search_a_write_rests_on_conflicts() {
    type Change = fn(&Harness);
    let changes: [(&str, Change, bool); 5] = [
        (
            "joins",
            |harness| create(harness, patient("m9", true, "mine")),
            true,
        ),
        (
            "is switched off",
            |harness| update(harness, patient("m0", false, "mine")),
            true,
        ),
        (
            "moves in",
            |harness| update(harness, patient("x0001", true, "mine")),
            true,
        ),
        (
            "is deleted",
            |harness| {
                apply(harness, "Patient/delete", json!({"id": "m1"}));
            },
            true,
        ),
        (
            "is someone else's",
            |harness| update(harness, patient("x0002", true, "other")),
            false,
        ),
    ];
    let harness = practice(10);
    let catalog = harness.catalog.read().unwrap();
    for (what, change, conflicts) in changes {
        let mut tx = harness.db.begin();
        let model = catalog.get("Patient").unwrap();
        crate::search::search(&mut tx, &catalog, model, &params(WORKLIST)).unwrap();
        crate::run::dispatch(
            &mut tx,
            &catalog,
            "Basic/create",
            &json!({"resource": {"resourceType": "Basic", "code": {"text": "note"}}}),
        )
        .unwrap();
        change(&harness);
        let result = harness.db.commit(tx);
        assert_eq!(
            matches!(result, Err(refhir_database::CommitError::Occ(_))),
            conflicts,
            "a patient {what}: {result:?}"
        );
    }
}

/// A search inside a transaction sees what the transaction has staged, whichever index it reads.
#[test]
fn a_search_sees_what_its_own_transaction_staged() {
    let harness = practice(100);
    let catalog = harness.catalog.read().unwrap();
    let model = catalog.get("Patient").unwrap();
    let mut tx = harness.db.begin();
    for resource in [patient("m0", false, "mine"), patient("x0007", true, "mine")] {
        let args = json!({"id": resource["id"], "resource": resource});
        crate::run::dispatch(&mut tx, &catalog, "Patient/update", &args).unwrap();
    }
    let bundle = crate::search::search(&mut tx, &catalog, model, &params(WORKLIST)).unwrap();
    assert_eq!(in_order(&bundle), ["m1", "m2", "m3", "m4", "x0007"]);
}

/// Patients whose parameters are shared by very different numbers of them, so that searches read
/// an index other than the one that gives the order: a token, several tokens, or a string.
fn mixed() -> Harness {
    let harness = r4();
    for n in 0..30 {
        practitioners(&harness, &[&format!("g{n}")]);
    }
    for n in 0..240usize {
        // Ids that do not follow the order they are created in, or any value.
        let id = format!("p{:03}", (n * 97) % 240);
        let family = ["Smith", "Smythe", "Jones", "Small"][n % 4];
        let gender = ["male", "female", "other"][n % 3];
        let mut names = vec![json!({"family": family})];
        if n % 10 == 0 {
            names.push(json!({"family": "Smart"}));
        }
        create(
            &harness,
            json!({
                "resourceType": "Patient", "id": id,
                "active": n % 8 != 0,
                "gender": gender,
                "birthDate": format!("{}-{:02}-11", 1950 + n % 50, 1 + n % 12),
                "name": names,
                "address": [{"city": if n % 20 == 0 { "Rare" } else { "Lagos" }}],
                "generalPractitioner": [{"reference": format!("Practitioner/g{}", n % 30)}]
            }),
        );
    }
    harness
}

/// Searches, and whether they read another index than the parameters alone would choose.
const MIXED: &[(&[(&str, &str)], bool)] = &[
    // The order is by id: the first choice is one token.
    (
        &[
            ("active", "true"),
            ("general-practitioner", "Practitioner/g3"),
        ],
        true,
    ),
    // A date's index may hold too little for what an old release stored, so it is not read instead.
    (&[("active", "true"), ("birthdate", "1961")], false),
    (&[("active", "true"), ("address-city", "rare")], true),
    (
        &[
            ("active", "true"),
            ("general-practitioner", "Practitioner/g3,Practitioner/g4"),
        ],
        true,
    ),
    // By the keys of several tokens, a patient under each of its own.
    (
        &[
            ("gender", "male,female"),
            ("general-practitioner", "Practitioner/g3,Practitioner/g4"),
        ],
        true,
    ),
    // By name: a prefix, and prefixes that overlap and that a patient has two names in.
    (&[("address-city", "l"), ("family", "smart")], true),
    (&[("address-city", "l,la,r"), ("family", "smart")], false),
    (
        &[("family", "sm,smi,jo"), ("name", "smart,nobody,none,nil")],
        true,
    ),
    (&[("family", "sm"), ("address-city", "rare")], false),
    // The first choice is the narrowest.
    (&[("active", "false"), ("gender", "male")], false),
];

#[test]
fn the_index_that_is_read_changes_no_answer() {
    let harness = mixed();
    let pages: &[&[(&str, &str)]] = &[
        &[],
        &[("_count", "4")],
        &[("_count", "4"), ("_offset", "3")],
        &[("_count", "4"), ("_total", "none")],
        &[("_count", "0")],
        &[("_offset", "2")],
        &[("_summary", "count")],
        &[("_sort", "-birthdate"), ("_count", "5")],
    ];
    for (base, switches) in MIXED {
        let (_, work, _, _) = search(&harness, "Patient", base);
        let first = {
            let catalog = harness.catalog.read().unwrap();
            let model = catalog.get("Patient").unwrap();
            let mut tx = harness.db.begin();
            search_reference(&mut tx, &catalog, model, &params(base)).unwrap();
            tx.read_set().clone()
        };
        let (_, _, reads, _) = search(&harness, "Patient", base);
        assert_eq!(first != reads, *switches, "{base:?} reads another index");
        assert!(work.rows < 240, "{base:?}");
        for page in pages {
            let query: Vec<(&str, &str)> = base.iter().chain(*page).copied().collect();
            let (bundle, _, _, _) = search(&harness, "Patient", &query);
            assert_eq!(
                bundle,
                reference(&harness, "Patient", &query),
                "the answer differs for {query:?}"
            );
        }
    }
}

/// The index that is read can change between two pages, as resources are written. The order does
/// not follow it, so no match is repeated and none is skipped.
#[test]
fn pages_do_not_shift_when_another_index_becomes_the_narrowest() {
    let harness = r4();
    let person = |id: String, city: &str, family: &str| {
        json!({"resourceType": "Patient", "id": id, "address": [{"city": city}],
               "name": [{"family": family}]})
    };
    // Ten match. Their cities, which give the order, go one way and their names the other.
    for n in 0..10u8 {
        create(
            &harness,
            person(
                format!("m{n}"),
                &format!("Lagos {}", (b'a' + n) as char),
                &format!("Smith {}", (b'z' - n) as char),
            ),
        );
    }
    let query = [("address-city", "lagos"), ("family", "smith")];
    let whole = in_order(&search(&harness, "Patient", &query).0);
    assert_eq!(whole.len(), 10);
    let mut paged = Vec::new();
    let mut read = Vec::new();
    for page in 0..5usize {
        // More who share the city, then more still who share the name, and so on.
        for n in 0..20 * page {
            let id = format!("f{page}x{n}");
            create(
                &harness,
                match page % 2 {
                    0 => person(id, "Abuja", "Smith"),
                    _ => person(id, "Lagos", "Jones"),
                },
            );
        }
        let offset = (page * 2).to_string();
        let mut query = query.to_vec();
        query.extend([("_count", "2"), ("_offset", offset.as_str())]);
        let (bundle, _, reads, _) = search(&harness, "Patient", &query);
        assert_eq!(bundle["total"], 10);
        paged.extend(in_order(&bundle));
        read.push(reads);
    }
    assert_eq!(paged, whole);
    assert!(
        read.windows(2).any(|pair| pair[0] != pair[1]),
        "the pages were read through different indexes"
    );
}
