//! An exact `total` of a search that one index range decides is counted in storage.
//!
//! `_total` is `accurate` unless a request says otherwise, so a token search with `_count=20` listed
//! every index row of its range to count them: 24,378 rows for one common LOINC code at scale S.
//! Now it lists the page and one row more, and storage counts the range in the same request. These tests hold the rows
//! listed to the page, and the answer to the one the search that reads everything gives.

use super::*;
use crate::search::{search_counted, search_reference, Handling, Work};

const COMMON: &str = "http://loinc.org|72514-3";
const RARE: &str = "http://loinc.org|10230-1";

fn params(query: &[(&str, &str)]) -> BTreeMap<String, String> {
    query
        .iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect()
}

fn observation(id: &str, code: &str) -> Value {
    let (system, code) = code.split_once('|').unwrap();
    json!({
        "resourceType": "Observation", "id": id, "status": "final",
        "code": {"coding": [{"system": system, "code": code}]},
        "subject": {"reference": "Patient/p1"}
    })
}

fn create(harness: &Harness, resource: Value) {
    let path = format!("{}/create", resource["resourceType"].as_str().unwrap());
    apply(harness, &path, json!({"resource": resource}));
}

/// `common` Observations with the common code and five with the rare one.
fn seeded(common: usize) -> Harness {
    let harness = r4();
    create(&harness, json!({"resourceType": "Patient", "id": "p1"}));
    add_common(&harness, 0, common);
    for n in 0..5 {
        create(&harness, observation(&format!("rare{n}"), RARE));
    }
    harness
}

fn add_common(harness: &Harness, from: usize, to: usize) {
    for n in from..to {
        create(harness, observation(&format!("o{n:04}"), COMMON));
    }
}

fn search(harness: &Harness, type_name: &str, query: &[(&str, &str)]) -> (Value, Work) {
    let catalog = harness.catalog.read().unwrap();
    let model = catalog.get(type_name).unwrap();
    let mut tx = harness.db.begin();
    search_counted(&mut tx, &catalog, model, &params(query), Handling::Strict).unwrap()
}

fn reference(harness: &Harness, type_name: &str, query: &[(&str, &str)]) -> Value {
    let catalog = harness.catalog.read().unwrap();
    let model = catalog.get(type_name).unwrap();
    let mut tx = harness.db.begin();
    search_reference(&mut tx, &catalog, model, &params(query)).unwrap()
}

/// The bundle and the work, after checking that the search that reads everything answers the same.
fn checked(harness: &Harness, type_name: &str, query: &[(&str, &str)]) -> (Value, Work) {
    let (bundle, work) = search(harness, type_name, query);
    assert_eq!(
        bundle,
        reference(harness, type_name, query),
        "{type_name} {query:?}"
    );
    (bundle, work)
}

#[test]
fn a_total_past_the_page_is_counted_not_listed() {
    let harness = seeded(150);
    let query = [("code", COMMON), ("_count", "20")];
    let (bundle, work) = checked(&harness, "Observation", &query);
    assert_eq!(bundle["total"], 150);
    assert_eq!(work.rows, 21, "the page and one row more");
    assert_eq!(work.counted, 150);
    assert_eq!((work.fetched, work.decoded), (20, 20));
    assert_eq!(work.index_pages, 1);

    // More matches, the same rows listed.
    add_common(&harness, 150, 450);
    let (bundle, work) = checked(&harness, "Observation", &query);
    assert_eq!(bundle["total"], 450);
    assert_eq!((work.rows, work.counted), (21, 450));

    // A later page lists up to its end.
    let later = [("code", COMMON), ("_count", "20"), ("_offset", "40")];
    let (_, work) = checked(&harness, "Observation", &later);
    assert_eq!((work.rows, work.counted, work.fetched), (61, 450, 20));
}

#[test]
fn a_range_that_ends_within_the_page_lists_only_its_rows() {
    let harness = seeded(150);
    let (bundle, work) = checked(&harness, "Observation", &[("code", RARE), ("_count", "20")]);
    assert_eq!(bundle["total"], 5);
    assert_eq!((work.rows, work.counted), (5, 5));
}

#[test]
fn summary_count_counts_without_a_page() {
    let harness = seeded(150);
    let query = [("code", COMMON), ("_summary", "count")];
    let (bundle, work) = checked(&harness, "Observation", &query);
    assert_eq!(bundle["total"], 150);
    assert_eq!((work.rows, work.counted, work.fetched), (1, 150, 0));
}

#[test]
fn total_none_still_stops_after_the_page() {
    let harness = seeded(150);
    let query = [("code", COMMON), ("_count", "20"), ("_total", "none")];
    let (_, work) = checked(&harness, "Observation", &query);
    assert_eq!((work.rows, work.counted), (21, 0));
}

#[test]
fn a_resource_with_two_keys_in_the_range_counts_once() {
    let harness = r4();
    for n in 0..40 {
        let families = if n % 2 == 0 {
            json!([{"family": "Smith"}, {"family": "Smithson"}])
        } else {
            json!([{"family": "Smith"}])
        };
        create(
            &harness,
            json!({"resourceType": "Patient", "id": format!("p{n:03}"), "name": families}),
        );
    }
    let query = [("family", "smith"), ("_count", "10")];
    let (bundle, work) = checked(&harness, "Patient", &query);
    assert_eq!(bundle["total"], 40);
    assert_eq!((work.rows, work.counted), (11, 40));
}

#[test]
fn keys_that_moved_or_were_deleted_are_not_counted() {
    let harness = seeded(60);
    for n in 0..10 {
        let id = format!("o{n:04}");
        apply(
            &harness,
            "Observation/update",
            json!({"id": id, "resource": observation(&id, RARE)}),
        );
    }
    for n in 10..15 {
        apply(
            &harness,
            "Observation/delete",
            json!({"id": format!("o{n:04}")}),
        );
    }
    for (code, total) in [(COMMON, 45), (RARE, 15)] {
        let query = [("code", code), ("_count", "5")];
        let (bundle, work) = checked(&harness, "Observation", &query);
        assert_eq!(bundle["total"], total);
        assert_eq!((work.rows, work.counted), (6, total));
    }
}

#[test]
fn a_transaction_that_has_written_lists_the_range() {
    let harness = seeded(50);
    let catalog = harness.catalog.read().unwrap();
    let model = catalog.get("Observation").unwrap();
    let mut tx = harness.db.begin();
    crate::ops::create_with(
        &mut tx,
        &catalog,
        model,
        observation("staged", COMMON),
        crate::ops::IdPolicy::Keep,
        crate::ops::Checks::Now,
    )
    .unwrap();
    let (bundle, work) = search_counted(
        &mut tx,
        &catalog,
        model,
        &params(&[("code", COMMON), ("_count", "20")]),
        Handling::Strict,
    )
    .unwrap();
    // Storage does not hold what the transaction staged, so the range is listed with it.
    assert_eq!(bundle["total"], 51);
    assert_eq!((work.rows, work.counted), (51, 0));
}

#[test]
fn several_ranges_are_listed_as_before() {
    let harness = seeded(60);
    let both = format!("{COMMON},{RARE}");
    let query = [("code", both.as_str()), ("_count", "20")];
    let (bundle, work) = checked(&harness, "Observation", &query);
    assert_eq!(bundle["total"], 65);
    assert_eq!((work.rows, work.counted), (65, 0));
}
