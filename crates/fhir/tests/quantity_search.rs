//! Quantity, approximate, and composite searches find exactly the resources they name, on SQLite
//! and on Postgres, and a search paged while others write finds each resource once.
//!
//! Each expected answer is worked out by hand from the data below, and none is copied from what a
//! search returned. A search that is accepted but answers wrongly fails.
//!
//! A search in a UCUM unit compares the UCUM values of the same dimension in canonical units:
//! `gt80|http://unitsofmeasure.org|kg` finds 85000 `g` and 190 `[lb_av]` too. A composite search,
//! and a unit with no system, compare in the unit of the search only. A search with no unit
//! compares the numbers alone.
//!
//! The Postgres test runs against the server named by `REFHIR_TEST_POSTGRES_URL`. It is skipped
//! when that is not set, and fails when `REFHIR_REQUIRE_POSTGRES` is.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, RwLock};

use postgres::{Client, NoTls};
use refhir_database::Database;
use refhir_fhir::{
    import_resource, install_package_dir, r4_dir, run, take_search_work, Catalog, ConformanceStore,
};
use refhir_postgres::test_support::with_database;
use refhir_postgres::PostgresPersistence;
use refhir_sqlite::SqlitePersistence;
use serde_json::{json, Value};

const UCUM: &str = "http://unitsofmeasure.org";
const LOINC: &str = "http://loinc.org";
const EXAMPLE: &str = "http://example.org";
const BODY_WEIGHT: &str = "29463-7";

/// Body weights: id, value, UCUM code. In kg: 85000 g is 85, 79000 g is 79, 190 [lb_av] is 86.2,
/// and 150 [lb_av] is 68.0.
const WEIGHTS: &[(&str, f64, &str)] = &[
    ("wt-kg-70", 70.0, "kg"),
    ("wt-kg-71-9", 71.9, "kg"),
    ("wt-kg-72", 72.0, "kg"),
    ("wt-kg-80", 80.0, "kg"),
    ("wt-kg-81", 81.0, "kg"),
    ("wt-kg-88", 88.0, "kg"),
    ("wt-kg-88-1", 88.1, "kg"),
    ("wt-g-85000", 85000.0, "g"),
    ("wt-g-79000", 79000.0, "g"),
    ("wt-lb-190", 190.0, "[lb_av]"),
    ("wt-lb-150", 150.0, "[lb_av]"),
];

/// Blood pressure panels: id, systolic, diastolic, in mm[Hg].
const PRESSURES: &[(&str, f64, f64)] = &[
    ("bp-high", 150.0, 85.0),
    ("bp-normal", 120.0, 80.0),
    // The diastolic is above 140 and the systolic is not. Two separate parameters, one for the
    // code and one for the value, find it. The composite must not.
    ("bp-trap", 130.0, 145.0),
    ("bp-edge", 140.0, 90.0),
];

fn observation(id: &str, code: &str, value: Value) -> Value {
    json!({
        "resourceType": "Observation", "id": id, "status": "final",
        "code": {"coding": [{"system": LOINC, "code": code}]},
        "subject": {"reference": "Patient/p1"},
        "valueQuantity": value
    })
}

fn weight(id: &str, value: f64, code: &str) -> Value {
    observation(
        id,
        BODY_WEIGHT,
        json!({"value": value, "unit": code, "system": UCUM, "code": code}),
    )
}

fn pressure(id: &str, systolic: f64, diastolic: f64) -> Value {
    let component = |code: &str, value: f64| {
        json!({
            "code": {"coding": [{"system": LOINC, "code": code}]},
            "valueQuantity": {"value": value, "unit": "mm[Hg]", "system": UCUM, "code": "mm[Hg]"}
        })
    };
    json!({
        "resourceType": "Observation", "id": id, "status": "final",
        "code": {"coding": [{"system": LOINC, "code": "85354-9"}]},
        "subject": {"reference": "Patient/p1"},
        "component": [component("8480-6", systolic), component("8462-4", diastolic)]
    })
}

/// Every resource the semantic cases search.
fn fixture() -> Vec<Value> {
    let mut resources = vec![json!({"resourceType": "Patient", "id": "p1"})];
    for (id, value, code) in WEIGHTS {
        resources.push(weight(id, *value, code));
    }
    // 85 with the unit text "kg" and no system or code.
    resources.push(observation(
        "wt-kg-nosystem",
        BODY_WEIGHT,
        json!({"value": 85, "unit": "kg"}),
    ));
    // Another code: body weight measured, 95 kg.
    resources.push(observation(
        "wt-other-code",
        "3141-9",
        json!({"value": 95, "unit": "kg", "system": UCUM, "code": "kg"}),
    ));
    // 90 kg in a system that is not UCUM.
    resources.push(observation(
        "wt-kg-example",
        "3141-9",
        json!({"value": 90, "unit": "kg", "system": EXAMPLE, "code": "kg"}),
    ));
    // A score, a unit with no canonical unit, in UCUM and in another system.
    resources.push(observation(
        "score-ucum",
        "72514-3",
        json!({"value": 7, "system": UCUM, "code": "{score}"}),
    ));
    resources.push(observation(
        "score-example",
        "72514-3",
        json!({"value": 8, "system": EXAMPLE, "code": "{score}"}),
    ));
    // Body height, 180 cm.
    resources.push(observation(
        "ht-cm-180",
        "8302-2",
        json!({"value": 180, "unit": "cm", "system": UCUM, "code": "cm"}),
    ));
    for (id, systolic, diastolic) in PRESSURES {
        resources.push(pressure(id, *systolic, *diastolic));
    }
    resources
}

/// A search and the ids it must find, in any order.
struct Case {
    params: &'static [(&'static str, &'static str)],
    expected: &'static [&'static str],
}

const CASES: &[Case] = &[
    // 1. No unit: the number alone, whatever the unit. 85000 g, 190 [lb_av], and 180 cm are all
    //    above 80. 80 is not above 80.
    Case {
        params: &[("value-quantity", "gt80")],
        expected: &[
            "wt-kg-81",
            "wt-kg-88",
            "wt-kg-88-1",
            "wt-g-85000",
            "wt-g-79000",
            "wt-lb-190",
            "wt-lb-150",
            "wt-kg-nosystem",
            "wt-other-code",
            "wt-kg-example",
            "ht-cm-180",
        ],
    },
    // 2. In kg of UCUM: every UCUM mass above 80 kg, 85000 g and 190 [lb_av] (86.18 kg) too. Not
    //    the value with no system, and not 79000 g or 150 [lb_av] (68.04 kg).
    Case {
        params: &[("value-quantity", "gt80|http://unitsofmeasure.org|kg")],
        expected: &[
            "wt-kg-81",
            "wt-kg-88",
            "wt-kg-88-1",
            "wt-g-85000",
            "wt-lb-190",
            "wt-other-code",
        ],
    },
    Case {
        params: &[
            ("code", "http://loinc.org|29463-7"),
            ("value-quantity", "gt80|http://unitsofmeasure.org|kg"),
        ],
        expected: &[
            "wt-kg-81",
            "wt-kg-88",
            "wt-kg-88-1",
            "wt-g-85000",
            "wt-lb-190",
        ],
    },
    // 190 [lb_av] is not above itself.
    Case {
        params: &[("value-quantity", "gt190|http://unitsofmeasure.org|[lb_av]")],
        expected: &["wt-kg-88", "wt-kg-88-1", "wt-other-code"],
    },
    // 85 kg names 84.5 kg up to 85.5 kg.
    Case {
        params: &[("value-quantity", "eq85|http://unitsofmeasure.org|kg")],
        expected: &["wt-g-85000"],
    },
    // A code with no system matches the code or the unit text of the value, in any system, and
    // does not convert.
    Case {
        params: &[("value-quantity", "gt80||kg")],
        expected: &[
            "wt-kg-81",
            "wt-kg-88",
            "wt-kg-88-1",
            "wt-kg-nosystem",
            "wt-other-code",
            "wt-kg-example",
        ],
    },
    // Another system: its own values, and no conversion.
    Case {
        params: &[("value-quantity", "gt80|http://example.org|kg")],
        expected: &["wt-kg-example"],
    },
    // A unit with no canonical unit: the system decides, and no system takes both.
    Case {
        params: &[("value-quantity", "gt5|http://unitsofmeasure.org|{score}")],
        expected: &["score-ucum"],
    },
    Case {
        params: &[("value-quantity", "gt5|http://example.org|{score}")],
        expected: &["score-example"],
    },
    Case {
        params: &[("value-quantity", "gt5||{score}")],
        expected: &["score-ucum", "score-example"],
    },
    // The same search in g finds the same resources.
    Case {
        params: &[("value-quantity", "gt80000|http://unitsofmeasure.org|g")],
        expected: &[
            "wt-kg-81",
            "wt-kg-88",
            "wt-kg-88-1",
            "wt-g-85000",
            "wt-lb-190",
            "wt-other-code",
        ],
    },
    // Two units of one search, OR: each resource once.
    Case {
        params: &[(
            "value-quantity",
            "gt80|http://unitsofmeasure.org|kg,gt80000|http://unitsofmeasure.org|g",
        )],
        expected: &[
            "wt-kg-81",
            "wt-kg-88",
            "wt-kg-88-1",
            "wt-g-85000",
            "wt-lb-190",
            "wt-other-code",
        ],
    },
    // 200 [lb_av] is 90.72 kg: every UCUM weight but 95 kg. Not 180 cm, a length.
    Case {
        params: &[("value-quantity", "lt200|http://unitsofmeasure.org|[lb_av]")],
        expected: &[
            "wt-kg-70",
            "wt-kg-71-9",
            "wt-kg-72",
            "wt-kg-80",
            "wt-kg-81",
            "wt-kg-88",
            "wt-kg-88-1",
            "wt-g-85000",
            "wt-g-79000",
            "wt-lb-190",
            "wt-lb-150",
        ],
    },
    // 3. Approximately 80 kg: within 10% of 80, from 72 to 88 kg inclusive, in any unit of mass.
    Case {
        params: &[("value-quantity", "ap80|http://unitsofmeasure.org|kg")],
        expected: &[
            "wt-kg-72",
            "wt-kg-80",
            "wt-kg-81",
            "wt-kg-88",
            "wt-g-85000",
            "wt-g-79000",
            "wt-lb-190",
        ],
    },
    Case {
        params: &[("value-quantity", "ap80")],
        expected: &[
            "wt-kg-72",
            "wt-kg-80",
            "wt-kg-81",
            "wt-kg-88",
            "wt-kg-nosystem",
        ],
    },
    // 4. The code and the value of the same Observation, in kg. A composite parameter compares in
    //    the unit of the search only, so 85000 g is not found.
    Case {
        params: &[(
            "code-value-quantity",
            "29463-7$gt80|http://unitsofmeasure.org|kg",
        )],
        expected: &["wt-kg-81", "wt-kg-88", "wt-kg-88-1"],
    },
    Case {
        params: &[(
            "code-value-quantity",
            "http://loinc.org|29463-7$gt80|http://unitsofmeasure.org|kg",
        )],
        expected: &["wt-kg-81", "wt-kg-88", "wt-kg-88-1"],
    },
    Case {
        params: &[(
            "code-value-quantity",
            "http://loinc.org|29463-7$ap80|http://unitsofmeasure.org|kg",
        )],
        expected: &["wt-kg-72", "wt-kg-80", "wt-kg-81", "wt-kg-88"],
    },
    // No unit: the number alone, in any unit.
    Case {
        params: &[("code-value-quantity", "http://loinc.org|29463-7$gt80")],
        expected: &[
            "wt-kg-81",
            "wt-kg-88",
            "wt-kg-88-1",
            "wt-g-85000",
            "wt-g-79000",
            "wt-lb-190",
            "wt-lb-150",
            "wt-kg-nosystem",
        ],
    },
    Case {
        params: &[("code-value-quantity", "http://loinc.org|29463-7$lt72")],
        expected: &["wt-kg-70", "wt-kg-71-9"],
    },
    // A code with no system: that code in any system, or in none.
    Case {
        params: &[("code-value-quantity", "http://loinc.org|29463-7$gt80||kg")],
        expected: &["wt-kg-81", "wt-kg-88", "wt-kg-88-1", "wt-kg-nosystem"],
    },
    // A system and a code: that unit alone.
    Case {
        params: &[(
            "code-value-quantity",
            "http://loinc.org|72514-3$gt5|http://example.org|{score}",
        )],
        expected: &["score-example"],
    },
    Case {
        params: &[(
            "code-value-quantity",
            "http://loinc.org|72514-3$gt5||{score}",
        )],
        expected: &["score-ucum", "score-example"],
    },
    // 5. A systolic pressure above 140: the code and the value of the same component.
    Case {
        params: &[(
            "component-code-value-quantity",
            "http://loinc.org|8480-6$gt140",
        )],
        expected: &["bp-high"],
    },
    Case {
        params: &[(
            "component-code-value-quantity",
            "8480-6$gt140|http://unitsofmeasure.org|mm[Hg]",
        )],
        expected: &["bp-high"],
    },
    Case {
        params: &[(
            "component-code-value-quantity",
            "http://loinc.org|8480-6$ge140|http://unitsofmeasure.org|mm[Hg]",
        )],
        expected: &["bp-high", "bp-edge"],
    },
    // Two separate parameters find the trap too: they may match different components.
    Case {
        params: &[
            ("component-code", "http://loinc.org|8480-6"),
            ("component-value-quantity", "gt140"),
        ],
        expected: &["bp-high", "bp-trap"],
    },
];

/// Calls an operation and returns its result.
type Call<'a> = &'a dyn Fn(&str, Value) -> Value;

fn sorted<S: AsRef<str>>(ids: impl IntoIterator<Item = S>) -> Vec<String> {
    let mut ids: Vec<String> = ids.into_iter().map(|id| id.as_ref().to_string()).collect();
    ids.sort();
    ids
}

fn matched(bundle: &Value) -> Vec<String> {
    bundle["entry"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|entry| entry["search"]["mode"] == "match")
        .map(|entry| entry["resource"]["id"].as_str().unwrap().to_string())
        .collect()
}

fn search_args(params: &[(&str, &str)]) -> Value {
    let mut args: BTreeMap<String, Vec<&str>> = BTreeMap::new();
    for (name, value) in params {
        args.entry(name.to_string()).or_default().push(value);
    }
    let args: serde_json::Map<String, Value> = args
        .into_iter()
        .map(|(name, values)| (name, json!(values.join("\u{1f}"))))
        .collect();
    Value::Object(args)
}

fn check_cases(call: Call) {
    for resource in fixture() {
        call("import", resource);
    }
    let mut failures = Vec::new();
    for case in CASES {
        let mut args = search_args(case.params);
        args["_count"] = json!("100");
        let bundle = call("Observation/search", args);
        let found = matched(&bundle);
        let expected = sorted(case.expected);
        if sorted(&found) != expected || bundle["total"] != json!(expected.len()) {
            failures.push(format!(
                "{:?}: expected {expected:?}, found {:?} (total {})",
                case.params,
                sorted(&found),
                bundle["total"]
            ));
        }
    }
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
    check_work(call);
}

/// A search in the UCUM system counts its matches from the index and reads only the page. A search
/// of a code in any system checks each value it reads. A composite of a code and a quantity does
/// the same, with no unit too.
fn check_work(call: Call) {
    let search = |query: &str| {
        take_search_work();
        let bundle = call(
            "Observation/search",
            json!({"value-quantity": query, "_count": "2"}),
        );
        (
            matched(&bundle).len(),
            bundle["total"].clone(),
            take_search_work(),
        )
    };
    let (page, total, work) = search("gt80|http://unitsofmeasure.org|kg");
    assert_eq!((page, total), (2, json!(6)));
    assert_eq!((work.index_pages, work.decoded), (1, 2), "{work}");
    let (page, total, work) = search("gt5|http://unitsofmeasure.org|{score}");
    assert_eq!((page, total), (1, json!(1)));
    assert_eq!((work.index_pages, work.decoded), (1, 1), "{work}");
    let (page, total, work) = search("gt80||kg");
    assert_eq!((page, total), (2, json!(6)));
    assert_eq!((work.checked_pages, work.decoded), (1, 8), "{work}");

    // A composite compared at one end, with no unit or with a system and a code, does the same.
    let composite = |query: &str| {
        take_search_work();
        let bundle = call(
            "Observation/search",
            json!({"code-value-quantity": query, "_count": "2"}),
        );
        (
            matched(&bundle).len(),
            bundle["total"].clone(),
            take_search_work(),
        )
    };
    let weight = "http://loinc.org|29463-7";
    let (page, total, work) = composite(&format!("{weight}$gt80"));
    assert_eq!((page, total), (2, json!(8)));
    assert_eq!((work.index_pages, work.decoded), (1, 2), "{work}");
    let (page, total, work) = composite(&format!("{weight}$gt80|http://unitsofmeasure.org|kg"));
    assert_eq!((page, total), (2, json!(3)));
    assert_eq!((work.index_pages, work.decoded), (1, 2), "{work}");
    let (page, total, work) = composite(&format!("{weight}$gt80||kg"));
    assert_eq!((page, total), (2, json!(4)));
    assert_eq!((work.checked_pages, work.decoded), (1, 8), "{work}");
}

/// The query of a `next` link, as the arguments of a search.
fn link_args(url: &str) -> Value {
    let query = url.split_once('?').map(|(_, query)| query).unwrap_or("");
    let params: Vec<(&str, &str)> = query
        .split('&')
        .filter(|part| !part.is_empty())
        .map(|part| part.split_once('=').unwrap_or((part, "")))
        .collect();
    search_args(&params)
}

fn next_link(bundle: &Value) -> Option<String> {
    bundle["link"]
        .as_array()?
        .iter()
        .find(|link| link["relation"] == "next")
        .map(|link| link["url"].as_str().unwrap().to_string())
}

/// 6. Pages through 300 matches while resources that match are created and deleted between pages.
///
/// Each resource that matched before the first page and that no write touched is on exactly one
/// page. A `next` link followed again after more writes gives the same page as it did before.
fn check_paging(call: Call) {
    const MATCHES: usize = 300;
    const PAGE: usize = 25;
    let wt = |n: usize, value: f64| weight(&format!("page-{n:04}"), value, "kg");
    call("import", json!({"resourceType": "Patient", "id": "p1"}));
    for n in 0..MATCHES {
        call("import", wt(n, 100.0 + n as f64 / 10.0));
    }
    let query = [
        ("code", "http://loinc.org|29463-7"),
        ("value-quantity", "gt99|http://unitsofmeasure.org|kg"),
    ];
    let mut args = search_args(&query);
    args["_count"] = json!(PAGE.to_string());
    let mut bundle = call("Observation/search", args);
    let mut seen: Vec<String> = Vec::new();
    let mut deleted: BTreeSet<String> = BTreeSet::new();
    let mut created = MATCHES;
    let mut links: Vec<(String, Vec<String>)> = Vec::new();
    loop {
        let page = matched(&bundle);
        seen.extend(page.iter().cloned());
        let Some(next) = next_link(&bundle) else {
            break;
        };
        links.push((next.clone(), Vec::new()));
        // Writes between pages: two new matches with the lowest values and the first ids, and the
        // delete of a match already seen.
        for _ in 0..2 {
            created += 1;
            let mut resource = wt(created, 99.5);
            resource["id"] = json!(format!("new-{created:04}"));
            call("import", resource);
        }
        if let Some(gone) = page.first() {
            if gone.starts_with("page-") && deleted.insert(gone.clone()) {
                call("Observation/delete", json!({"id": gone}));
            }
        }
        bundle = call("Observation/search", link_args(&next));
        let index = links.len() - 1;
        links[index].1 = matched(&bundle);
        assert!(links.len() <= MATCHES, "the pages do not end");
    }

    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for id in &seen {
        *counts.entry(id.as_str()).or_default() += 1;
    }
    let twice: Vec<&&str> = counts
        .iter()
        .filter(|(_, count)| **count > 1)
        .map(|(id, _)| id)
        .collect();
    let missing: Vec<String> = (0..MATCHES)
        .map(|n| format!("page-{n:04}"))
        .filter(|id| !counts.contains_key(id.as_str()))
        .collect();
    assert!(twice.is_empty(), "on more than one page: {twice:?}");
    assert!(missing.is_empty(), "on no page: {missing:?}");

    // More writes, then each link again: the same page as before.
    for n in 0..20 {
        let mut resource = wt(0, 99.5);
        resource["id"] = json!(format!("late-{n:04}"));
        call("import", resource);
    }
    for (url, before) in &links {
        let again = matched(&call("Observation/search", link_args(url)));
        assert_eq!(&again, before, "{url}");
    }
}

/// Runs `check` with the operations of a server on `store`, the R4 package installed.
fn with_store<P>(store: P, check: impl FnOnce(Call))
where
    P: refhir_persistence::Persistence + ConformanceStore + Clone + 'static,
{
    let db = Database::open(Arc::new(store.clone())).unwrap();
    let catalog = RwLock::new(Catalog::empty());
    install_package_dir(&store, &db, &catalog, r4_dir()).unwrap();
    let catalog = catalog.read().unwrap();
    check(&|path, args| {
        if path == "import" {
            return import_resource(&db, &catalog, &args).expect("import").value;
        }
        run(&db, &catalog, path, &args)
            .unwrap_or_else(|error| panic!("{path} {args}: {error:?}"))
            .value
    });
}

#[test]
fn quantity_and_composite_searches_on_sqlite() {
    with_store(SqlitePersistence::open_in_memory().unwrap(), check_cases);
}

#[test]
fn paging_while_writing_on_sqlite() {
    with_store(SqlitePersistence::open_in_memory().unwrap(), check_paging);
}

/// A database of its own on the Postgres server of the tests, or `None` when there is none.
fn postgres(name: &str) -> Option<PostgresPersistence> {
    let admin_url = match std::env::var("REFHIR_TEST_POSTGRES_URL") {
        Ok(url) => url,
        Err(_) if std::env::var("REFHIR_REQUIRE_POSTGRES").is_ok() => {
            panic!("REFHIR_REQUIRE_POSTGRES is set but REFHIR_TEST_POSTGRES_URL is not")
        }
        Err(_) => {
            eprintln!("REFHIR_TEST_POSTGRES_URL unset, skipping the Postgres {name} test");
            return None;
        }
    };
    let database = format!("refhir_{name}_{}", std::process::id());
    let mut admin = Client::connect(&admin_url, NoTls).expect("admin connection");
    admin
        .batch_execute(&format!("DROP DATABASE IF EXISTS {database}"))
        .unwrap();
    admin
        .batch_execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    Some(PostgresPersistence::connect(&with_database(&admin_url, &database)).unwrap())
}

#[test]
fn quantity_and_composite_searches_on_postgres() {
    if let Some(store) = postgres("quantity_search") {
        with_store(store, check_cases);
    }
}

#[test]
fn paging_while_writing_on_postgres() {
    if let Some(store) = postgres("paging_writes") {
        with_store(store, check_paging);
    }
}
