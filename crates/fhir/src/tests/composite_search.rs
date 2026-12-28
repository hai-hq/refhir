//! A composite search of a token and a value reads the index rows whose value can match, not every
//! resource with the token.
//!
//! `Observation?code-value-quantity=http://loinc.org|72514-3$gt5.005` read every Observation with
//! the code, decoded each one, and compared the value in memory. On a data set of 1,000 patients
//! that is 24,378 rows for 1,848 matches. These tests hold the search to its matches: its rows do
//! not grow when Observations of the same code with other values are added, and its answer is the
//! answer that the values seeded below give, and that of the reference search.

use super::*;
use crate::search::{search_counted, search_reference, Handling, Work};

const PAIN: &str = "http://loinc.org|72514-3";
const SYSTOLIC: &str = "http://loinc.org|8480-6";
const DIASTOLIC: &str = "http://loinc.org|8462-4";

fn params(query: &[(&str, &str)]) -> BTreeMap<String, String> {
    let mut params = BTreeMap::new();
    for (name, value) in query {
        crate::search::add_param(&mut params, name.to_string(), value.to_string());
    }
    params
}

fn coding(token: &str) -> Value {
    let (system, code) = token.split_once('|').unwrap();
    json!({"coding": [{"system": system, "code": code}]})
}

fn score(value: f64) -> Value {
    json!({"value": value, "unit": "{score}", "system": "http://unitsofmeasure.org",
        "code": "{score}"})
}

fn pressure(value: f64) -> Value {
    json!({"value": value, "unit": "mm[Hg]", "system": "http://unitsofmeasure.org",
        "code": "mm[Hg]"})
}

fn create(harness: &Harness, resource: Value) {
    apply(harness, "Observation/create", json!({"resource": resource}));
}

/// A pain score `value` for each id.
fn add_scores(harness: &Harness, scores: &[(&str, f64)]) {
    for (id, value) in scores {
        create(
            harness,
            json!({"resourceType": "Observation", "id": id, "status": "final",
                "code": coding(PAIN), "valueQuantity": score(*value)}),
        );
    }
}

/// A blood pressure, systolic and diastolic, for each id.
fn add_pressures(harness: &Harness, pressures: &[(&str, f64, f64)]) {
    for (id, systolic, diastolic) in pressures {
        create(
            harness,
            json!({"resourceType": "Observation", "id": id, "status": "final",
            "code": coding("http://loinc.org|85354-9"),
            "component": [
                {"code": coding(SYSTOLIC), "valueQuantity": pressure(*systolic)},
                {"code": coding(DIASTOLIC), "valueQuantity": pressure(*diastolic)}
            ]}),
        );
    }
}

/// Scores of 0 to 4: below every value asked for. Ids `low-{n}`.
fn add_low_scores(harness: &Harness, from: usize, to: usize) {
    for n in from..to {
        add_scores(harness, &[(&format!("low-{n:03}"), (n % 5) as f64)]);
    }
}

fn search(harness: &Harness, query: &[(&str, &str)]) -> (Value, Work) {
    let catalog = harness.catalog.read().unwrap();
    let model = catalog.get("Observation").unwrap();
    let mut tx = harness.db.begin();
    search_counted(&mut tx, &catalog, model, &params(query), Handling::Strict).unwrap()
}

fn reference(harness: &Harness, query: &[(&str, &str)]) -> Value {
    let catalog = harness.catalog.read().unwrap();
    let model = catalog.get("Observation").unwrap();
    let mut tx = harness.db.begin();
    search_reference(&mut tx, &catalog, model, &params(query)).unwrap()
}

fn ids(bundle: &Value) -> Vec<String> {
    let mut ids: Vec<String> = bundle["entry"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .filter(|entry| entry["search"]["mode"] == "match")
        .map(|entry| entry["resource"]["id"].as_str().unwrap().to_string())
        .collect();
    ids.sort();
    ids
}

/// Pain scores around 5.005, the value of the benchmark search. 5.0051 is above it; 5.005 and
/// 5.0049 are not.
const SCORES: &[(&str, f64)] = &[
    ("s-4", 4.0),
    ("s-5", 5.0),
    ("s-5.0049", 5.0049),
    ("s-5.005", 5.005),
    ("s-5.0051", 5.0051),
    ("s-6", 6.0),
    ("s-7", 7.0),
    ("s-10", 10.0),
];

fn clinic() -> Harness {
    let harness = r4();
    add_scores(&harness, SCORES);
    add_low_scores(&harness, 0, 20);
    harness
}

/// Each query, what it matches of `SCORES` (no low score matches any), worked out from the values.
const PAIN_QUERIES: &[(&str, &[&str])] = &[
    (
        "http://loinc.org|72514-3$gt5.005",
        &["s-10", "s-5.0051", "s-6", "s-7"],
    ),
    ("72514-3$gt5.005", &["s-10", "s-5.0051", "s-6", "s-7"]),
    ("http://loinc.org|72514-3$ge7", &["s-10", "s-7"]),
    // `eq5` is 4.5 up to 5.5.
    (
        "http://loinc.org|72514-3$5",
        &["s-5", "s-5.0049", "s-5.005", "s-5.0051"],
    ),
    // `eq5.005` is 5.0045 up to 5.0055.
    (
        "http://loinc.org|72514-3$5.005",
        &["s-5.0049", "s-5.005", "s-5.0051"],
    ),
    (
        "http://loinc.org|72514-3$gt5|http://unitsofmeasure.org|{score}",
        &["s-10", "s-5.0049", "s-5.005", "s-5.0051", "s-6", "s-7"],
    ),
    ("http://loinc.org|72514-3$gt5|mg", &[]),
    ("http://loinc.org|8867-4$gt5", &[]),
];

const PAGES: [&[(&str, &str)]; 4] = [
    &[],
    &[("_count", "2")],
    &[("_count", "2"), ("_offset", "2")],
    &[("_summary", "count")],
];

#[test]
fn a_composite_search_reads_the_rows_of_the_values_that_match() {
    let harness = clinic();
    let measure = || {
        PAIN_QUERIES
            .iter()
            .flat_map(|(value, wanted)| {
                PAGES.map(|page| {
                    let query: Vec<(&str, &str)> = [("code-value-quantity", *value)]
                        .iter()
                        .chain(page)
                        .copied()
                        .collect();
                    let (mut bundle, work) = search(&harness, &query);
                    assert_eq!(bundle["total"], wanted.len(), "{query:?}");
                    if page.is_empty() {
                        assert_eq!(ids(&bundle), *wanted, "{query:?}");
                    }
                    // A query with a unit reads the values whatever their unit, and checks it.
                    if !value.contains("|{score}") && !value.ends_with("|mg") {
                        assert_eq!(work.rows, wanted.len(), "{query:?}: {work:?}");
                    }
                    assert_eq!(bundle, reference(&harness, &query), "{query:?}");
                    // A `next` link holds the snapshot, which the writes below move.
                    bundle.as_object_mut().unwrap().remove("link");
                    (bundle, work)
                })
            })
            .collect::<Vec<_>>()
    };
    let few = measure();
    add_low_scores(&harness, 20, 220);
    assert_eq!(few, measure());
}

/// A search of one component's code and value matches that component only, not the code of one
/// and the value of another.
#[test]
fn a_component_search_pairs_each_code_with_its_own_value() {
    let harness = r4();
    add_pressures(
        &harness,
        &[
            ("bp-high", 150.0, 95.0),
            ("bp-normal", 115.0, 75.0),
            ("bp-odd", 100.0, 130.0),
        ],
    );
    add_scores(&harness, SCORES);
    for (value, wanted) in [
        ("http://loinc.org|8480-6$gt120", vec!["bp-high"]),
        ("http://loinc.org|8462-4$gt120", vec!["bp-odd"]),
        ("http://loinc.org|8462-4$lt80", vec!["bp-normal"]),
        ("http://loinc.org|8480-6$ap110", vec!["bp-normal", "bp-odd"]),
    ] {
        let query = [("component-code-value-quantity", value)];
        let (bundle, work) = search(&harness, &query);
        assert_eq!(ids(&bundle), wanted, "{value}");
        assert_eq!(work.rows, wanted.len(), "{value}: {work:?}");
        assert_eq!(bundle, reference(&harness, &query), "{value}");
    }
    // `combo` reads the code and value of the Observation and of each component.
    let query = [("combo-code-value-quantity", "http://loinc.org|72514-3$gt6")];
    let (bundle, work) = search(&harness, &query);
    assert_eq!(ids(&bundle), ["s-10", "s-7"]);
    assert_eq!(work.rows, 2, "{work:?}");
}

/// With another parameter, the search reads the fewer rows of the two.
#[test]
fn a_composite_search_with_a_token_reads_the_narrower_of_the_two() {
    let harness = clinic();
    for query in [
        vec![
            ("code", PAIN),
            ("code-value-quantity", "http://loinc.org|72514-3$gt5.005"),
        ],
        vec![
            ("code-value-quantity", "http://loinc.org|72514-3$gt5.005"),
            ("status", "final"),
        ],
    ] {
        let (bundle, work) = search(&harness, &query);
        assert_eq!(bundle["total"], 4, "{query:?}");
        assert_eq!(work.rows, 4, "{query:?}: {work:?}");
        assert_eq!(bundle, reference(&harness, &query), "{query:?}");
    }
}

/// R4's `Observation` with its `code` and `value-quantity`, and `parameters` beside them. Adding a
/// parameter to the whole of R4 compiles all of it again, which takes most of a minute.
fn observations_with(parameters: &[Value]) -> Harness {
    let dir = std::env::temp_dir().join(format!(
        "refhir-composites-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    for name in [
        "package.json",
        "StructureDefinition-CodeableConcept.json",
        "StructureDefinition-Coding.json",
        "StructureDefinition-Observation.json",
        "StructureDefinition-Quantity.json",
        "SearchParameter-clinical-code.json",
        "SearchParameter-Observation-value-quantity.json",
    ] {
        std::fs::copy(r4_dir().join(name), dir.join(name)).unwrap();
    }
    for (at, parameter) in parameters.iter().enumerate() {
        std::fs::write(
            dir.join(format!("SearchParameter-{at}.json")),
            parameter.to_string(),
        )
        .unwrap();
    }
    let harness = empty();
    install_package_dir(&harness.store, &harness.db, &harness.catalog, &dir).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    harness
}

/// A composite of your own can begin with the number or the quantity. No index row holds such a
/// value, so the search checks each resource, and finds the ones that the token first would.
#[test]
fn a_composite_that_begins_with_a_value_finds_what_the_token_first_does() {
    let parameter = |code: &str, kind: &str, expression: &str| {
        json!({"resourceType": "SearchParameter", "name": code, "code": code, "type": kind,
            "url": format!("http://example.org/SearchParameter/{code}"), "status": "active",
            "description": code, "base": ["Observation"], "expression": expression})
    };
    let value_first = |code: &str, definition: &str, expression: &str| {
        let mut composite = parameter(code, "composite", "Observation");
        composite["component"] = json!([
            {"definition": definition, "expression": expression},
            {"definition": "http://hl7.org/fhir/SearchParameter/clinical-code",
                "expression": "code"}
        ]);
        composite
    };
    let harness = observations_with(&[
        parameter("score", "number", "Observation.value.as(Quantity).value"),
        value_first(
            "quantity-code",
            "http://hl7.org/fhir/SearchParameter/Observation-value-quantity",
            "value.as(Quantity)",
        ),
        value_first(
            "number-code",
            "http://example.org/SearchParameter/score",
            "value.as(Quantity).value",
        ),
    ]);
    add_scores(&harness, SCORES);
    add_low_scores(&harness, 0, 20);
    for (value, wanted) in PAIN_QUERIES {
        let (token, amount) = value.split_once('$').unwrap();
        let turned = format!("{amount}${token}");
        for code in ["quantity-code", "number-code"] {
            // A number has no unit.
            if code == "number-code" && amount.contains('|') {
                continue;
            }
            let query = [(code, turned.as_str())];
            let (bundle, _) = search(&harness, &query);
            assert_eq!(ids(&bundle), *wanted, "{query:?}");
            assert_eq!(bundle, reference(&harness, &query), "{query:?}");
        }
    }
}
