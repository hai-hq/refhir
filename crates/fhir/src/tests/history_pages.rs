//! A page of history reads that page from storage, not the whole log.

use refhir_persistence::work;
use serde_json::{json, Value};

use super::{apply, patient, ready, run_op, Harness};

fn ids_of(bundle: &Value) -> Vec<String> {
    bundle["entry"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["request"]["url"].as_str().unwrap().to_string())
        .collect()
}

fn next(bundle: &Value) -> Option<String> {
    bundle["link"]
        .as_array()?
        .iter()
        .find(|link| link["relation"] == "next")
        .map(|link| link["url"].as_str().unwrap().to_string())
}

/// The arguments of a relative link `Type/_history?a=1&b=2`.
fn query_of(url: &str) -> Value {
    let mut args = serde_json::Map::new();
    if let Some((_, query)) = url.split_once('?') {
        for pair in query.split('&') {
            let (key, value) = pair.split_once('=').unwrap();
            args.insert(key.to_string(), json!(value));
        }
    }
    Value::Object(args)
}

/// Every page of a history, followed by its `next` links. The id of an instance's history is in
/// the link's path, which the operation takes as an argument.
fn all_pages(harness: &Harness, path: &str, first: Value) -> Vec<String> {
    let mut found = Vec::new();
    let id = first.get("id").cloned();
    let mut args = first;
    loop {
        let page = apply(harness, path, args);
        found.extend(ids_of(&page));
        match next(&page) {
            Some(url) => {
                args = query_of(&url);
                if let Some(id) = &id {
                    assert!(url.starts_with(&format!("Patient/{}/_history?", id.as_str().unwrap())));
                    args["id"] = id.clone();
                }
            }
            None => return found,
        }
    }
}

fn seed(harness: &Harness, patients: usize) {
    for n in 0..patients {
        apply(
            harness,
            "Patient/create",
            json!({"resource": patient(&format!("p{n}"), true, "Ann")}),
        );
    }
    for n in 0..patients {
        let mut changed = apply(harness, "Patient/read", json!({"id": format!("p{n}")}));
        changed["active"] = json!(false);
        apply(
            harness,
            "Patient/update",
            json!({"id": format!("p{n}"), "resource": changed}),
        );
    }
}

#[test]
fn a_page_of_a_types_history_reads_only_that_page() {
    let harness = ready();
    seed(&harness, 40);
    let before = work::snapshot();
    let page = apply(&harness, "Patient/history", json!({"_count": "5"}));
    let read = (work::snapshot() - before).documents_read;
    assert_eq!(ids_of(&page).len(), 5);
    assert!(read <= 6, "a page of 5 read {read} documents");
    // More remain, so there is a next link and no count of them all.
    assert!(next(&page).is_some(), "{page}");
    assert!(page.get("total").is_none(), "{page}");

    let system = apply(&harness, "system/history", json!({"_count": "5"}));
    assert_eq!(ids_of(&system).len(), 5);
    let before = work::snapshot();
    let since = apply(
        &harness,
        "Patient/history",
        json!({"_count": "5", "_since": "2000-01-01T00:00:00Z"}),
    );
    let read = (work::snapshot() - before).documents_read;
    assert_eq!(ids_of(&since).len(), 5);
    assert!(read <= 32, "a page since a moment read {read} documents");
}

#[test]
fn following_the_next_links_lists_the_whole_history_once() {
    let harness = ready();
    seed(&harness, 12);
    let whole = apply(&harness, "Patient/history", json!({}));
    assert_eq!(whole["total"], 24, "{whole}");
    let whole = ids_of(&whole);
    assert_eq!(
        all_pages(&harness, "Patient/history", json!({"_count": "5"})),
        whole
    );
    assert_eq!(
        all_pages(
            &harness,
            "Patient/history",
            json!({"_count": "7", "_since": "2000-01-01T00:00:00Z"})
        ),
        whole
    );
    let versions = all_pages(
        &harness,
        "Patient/history",
        json!({"id": "p3", "_count": "1"}),
    );
    assert_eq!(versions, ["Patient/p3", "Patient/p3"]);
    // A page past the end is empty, and a resource that is not there is still not found.
    let past = apply(
        &harness,
        "Patient/history",
        json!({"id": "p3", "_offset": "9"}),
    );
    assert!(ids_of(&past).is_empty());
    assert!(run_op(&harness, "Patient/history", &json!({"id": "nobody"})).is_err());
}
