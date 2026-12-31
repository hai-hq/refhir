//! A package that carries several versions of one code system, or of one value set, answers for
//! each of them: on SQLite, on Postgres, and for a tenant of a Postgres database whose packages
//! are shared. So does a store whose rows an older release wrote, as far as those rows go.
//!
//! The Postgres tests run against the server named by `REFHIR_TEST_POSTGRES_URL`. They are skipped
//! when that is not set, and fail when `REFHIR_REQUIRE_POSTGRES` is.

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use postgres::{Client, NoTls};
use refhir_database::Database;
use refhir_fhir::{install_package_dir, run, Catalog, ConformanceStore, FhirError, RunError};
use refhir_persistence::{NewTerminology, Persistence};
use refhir_postgres::test_support::with_database;
use refhir_postgres::{PostgresPersistence, SharedConnections, SharedOptions};
use refhir_sqlite::SqlitePersistence;
use serde_json::{json, Value};

const CODES: &str = "http://example.org/procedures";
/// A value set that is loaded and cannot be expanded: it includes a version that is not held.
const BROKEN: &str = "http://example.org/ValueSet/broken";
const OPEN: &str = "http://example.org/ValueSet/procedures";
const PINNED: &str = "http://example.org/ValueSet/procedures-pinned";

fn code_system(version: &str, codes: &[(&str, &str)]) -> Value {
    let concepts: Vec<Value> = codes
        .iter()
        .map(|(code, display)| json!({"code": code, "display": display}))
        .collect();
    json!({
        "resourceType": "CodeSystem", "url": CODES, "version": version, "name": "Procedures",
        "status": "active", "content": "complete", "concept": concepts
    })
}

fn first() -> Value {
    code_system("2026-01-05", &[("a", "Old a"), ("gone", "Gone")])
}

fn second() -> Value {
    code_system("2026-11-23", &[("a", "New a"), ("b", "New b")])
}

/// A type whose codes are bound, all `required`: `code` to the value set that names no version of
/// the code system, and the others to a version of the one that does. The package holds the one
/// `old` names and not the one `absent` names.
fn definition() -> Value {
    let bound = |name: &str, value_set: &str| {
        json!({
            "path": format!("Basic.{name}"), "min": 0, "max": "1", "type": [{"code": "Coding"}],
            "binding": {"strength": "required", "valueSet": value_set}
        })
    };
    json!({
        "resourceType": "StructureDefinition", "name": "Basic", "type": "Basic",
        "url": "http://hl7.org/fhir/StructureDefinition/Basic", "status": "active",
        "kind": "resource", "abstract": false, "fhirVersion": "4.0.1",
        "derivation": "specialization",
        "snapshot": {"element": [
            {"path": "Basic", "min": 0, "max": "*"},
            bound("code", OPEN),
            bound("old", &format!("{PINNED}|2026-01-05")),
            bound("absent", &format!("{PINNED}|2027-01-01")),
        ]}
    })
}

/// `example.versions@version`, with both versions of the code system and of a value set that names
/// the version it includes, a value set that names none, a type bound to them, and what else is
/// given.
fn package(dir: &Path, version: &str, more: &[Value]) -> PathBuf {
    let dir = dir.join(version);
    std::fs::create_dir_all(&dir).unwrap();
    let pinned = |version: &str| {
        json!({
            "resourceType": "ValueSet", "url": PINNED, "version": version, "status": "active",
            "compose": {"include": [{"system": CODES, "version": version}]}
        })
    };
    let open = json!({
        "resourceType": "ValueSet", "url": OPEN, "status": "active",
        "compose": {"include": [{"system": CODES}]}
    });
    let broken = json!({
        "resourceType": "ValueSet", "url": BROKEN, "status": "active",
        "compose": {"include": [{"system": CODES}, {"valueSet": [format!("{PINNED}|2027-01-01")]}]}
    });
    // The newest is written first and last, so that no order of reading is what is relied on.
    let own = [
        second(),
        first(),
        pinned("2026-11-23"),
        pinned("2026-01-05"),
        open,
        broken,
        definition(),
        json!({
            "resourceType": "SearchParameter", "name": "code", "code": "code", "type": "token",
            "url": "http://hl7.org/fhir/SearchParameter/Basic-code", "status": "active",
            "base": ["Basic"], "expression": "Basic.code"
        }),
    ];
    for (position, resource) in own.iter().chain(more).enumerate() {
        let name = format!(
            "{}-{position}.json",
            resource["resourceType"].as_str().unwrap()
        );
        std::fs::write(dir.join(name), resource.to_string()).unwrap();
    }
    let manifest = json!({
        "name": "example.versions", "version": version, "fhirVersions": ["4.0.1"]
    });
    std::fs::write(dir.join("package.json"), manifest.to_string()).unwrap();
    dir
}

struct Host<P> {
    store: P,
    db: Database,
    catalog: RwLock<Catalog>,
}

impl<P: Persistence + ConformanceStore + Clone + 'static> Host<P> {
    fn new(store: P) -> Self {
        let db = Database::open(Arc::new(store.clone())).unwrap();
        let catalog = RwLock::new(Catalog::empty());
        Self { store, db, catalog }
    }

    fn install(&self, dir: &Path) {
        install_package_dir(&self.store, &self.db, &self.catalog, dir).unwrap();
    }

    /// Read everything again from the store, as a start does. The catalog held goes first: one that
    /// tenants share is kept, and given again, for as long as anyone holds it.
    fn restart(&self) {
        *self.catalog.write().unwrap() = Catalog::empty();
        *self.catalog.write().unwrap() = Catalog::open(&self.store).unwrap();
    }

    fn ask(&self, operation: &str, args: Value) -> Result<Value, RunError> {
        let catalog = self.catalog.read().unwrap();
        run(&self.db, &catalog, operation, &args).map(|done| done.value)
    }

    /// The display `$lookup` gives, and the version it says it is from.
    fn lookup(&self, version: Option<&str>, code: &str) -> Result<(String, String), String> {
        let mut args = json!({"system": CODES, "code": code});
        if let Some(version) = version {
            args["version"] = json!(version);
        }
        match self.ask("CodeSystem/$lookup", args) {
            Ok(found) => Ok((said(&found, "display"), said(&found, "version"))),
            Err(RunError::Fhir(FhirError::NotFound(why))) => Err(why),
            Err(other) => panic!("{version:?} {code}: {other:?}"),
        }
    }

    /// What `ValueSet/$validate-code` answers, which is the same however the code is given: with a
    /// `systemVersion`, as a `coding`, or as a `codeableConcept` that has only that coding.
    fn check(&self, value_set: &str, version: Option<&str>, code: &str) -> (bool, String) {
        let mut plain = json!({"url": value_set, "system": CODES, "code": code});
        let mut coding = json!({"system": CODES, "code": code});
        if let Some(version) = version {
            plain["systemVersion"] = json!(version);
            coding["version"] = json!(version);
        }
        let parameters = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "url", "valueUri": value_set},
                {"name": "coding", "valueCoding": coding}
            ]
        });
        let [plain, coded] =
            [plain, parameters].map(|args| self.ask("ValueSet/$validate-code", args).unwrap());
        assert_eq!(plain, coded);
        assert_eq!(
            plain,
            self.check_concept("ValueSet", value_set, json!([coding]))
        );
        let result = plain["parameter"][0]["valueBoolean"].as_bool();
        let what = if result == Some(true) {
            "display"
        } else {
            "message"
        };
        (
            result.unwrap_or_else(|| panic!("{value_set} {version:?} {code}: {plain}")),
            said(&plain, what),
        )
    }

    /// What `$validate-code` answers for a `codeableConcept` with these codings, which is the same
    /// for a Parameters resource and for a plain body.
    fn check_concept(&self, type_name: &str, url: &str, codings: Value) -> Value {
        let concept = json!({"coding": codings, "text": "as written"});
        let parameters = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "url", "valueUri": url},
                {"name": "codeableConcept", "valueCodeableConcept": concept}
            ]
        });
        let plain = json!({"url": url, "codeableConcept": concept});
        let [plain, parameters] = [plain, parameters].map(|args| {
            self.ask(&format!("{type_name}/$validate-code"), args)
                .unwrap()
        });
        assert_eq!(plain, parameters);
        plain
    }

    /// A concept is valid when one of its codings is, each at its own version. When none is, and
    /// one cannot be judged, there is no result to give.
    fn answers_for_a_concept(&self) {
        const LOCAL: &str = "http://example.org/local";
        let coding =
            |version: &str, code: &str| json!({"system": CODES, "version": version, "code": code});
        let (old, new) = ("2026-01-05", "2026-11-23");
        let local = json!({"system": LOCAL, "code": "a"});
        let latest = json!({"system": CODES, "code": "b"});
        let misnamed = json!({"system": CODES, "code": "a", "display": "Wrong"});
        let answer = |result: bool, display: Option<&str>, message: Option<String>| {
            let mut parameter = vec![json!({"name": "result", "valueBoolean": result})];
            parameter.extend(display.map(|text| json!({"name": "display", "valueString": text})));
            parameter.extend(message.map(|text| json!({"name": "message", "valueString": text})));
            json!({"resourceType": "Parameters", "parameter": parameter})
        };
        let not_loaded = format!(
            "code system {CODES} version 2025-01-01 is not loaded; installed: {old}, {new}"
        );
        let cannot_say = json!({
            "resourceType": "OperationOutcome",
            "issue": [{"severity": "warning", "code": "not-found", "diagnostics": not_loaded}]
        });
        let other_system = format!("the coding is from code system {LOCAL}, not {CODES}");
        for (type_name, url, codings, expected) in [
            // One is valid, wherever it stands. Nothing is said of one that is not.
            (
                "ValueSet",
                OPEN,
                json!([local, coding(old, "gone")]),
                answer(true, Some("Gone"), None),
            ),
            (
                "CodeSystem",
                CODES,
                json!([coding(old, "gone"), local]),
                answer(true, Some("Gone"), None),
            ),
            // What is said of a valid one, and of one that cannot be judged, is a hint.
            (
                "ValueSet",
                OPEN,
                json!([misnamed, latest]),
                answer(
                    true,
                    Some("New b"),
                    Some(format!("{CODES}#a: display does not match New a")),
                ),
            ),
            (
                "ValueSet",
                OPEN,
                json!([coding("2025-01-01", "a"), latest]),
                answer(
                    true,
                    Some("New b"),
                    Some(format!("{CODES}|2025-01-01#a: {not_loaded}")),
                ),
            ),
            // None is valid: why, for each.
            (
                "ValueSet",
                PINNED,
                json!([coding(old, "a"), local]),
                answer(
                    false,
                    None,
                    Some(format!(
                        "{CODES}|{old}#a: the value set includes version {new} of code system \
                         {CODES}, not version {old}; {LOCAL}#a: code is not in the value set"
                    )),
                ),
            ),
            (
                "CodeSystem",
                CODES,
                json!([coding(new, "gone"), local]),
                answer(
                    false,
                    None,
                    Some(format!(
                        "{CODES}|{new}#gone: code is not in the code system; \
                         {LOCAL}#a: {other_system}"
                    )),
                ),
            ),
            // None is valid, and one or more cannot be judged. The same reason is given once.
            (
                "ValueSet",
                OPEN,
                json!([local, coding("2025-01-01", "a"), coding("2025-01-01", "b")]),
                cannot_say.clone(),
            ),
            (
                "CodeSystem",
                CODES,
                json!([coding("2025-01-01", "a"), local]),
                cannot_say,
            ),
        ] {
            let case = format!("{type_name} {url} {codings}");
            assert_eq!(
                self.check_concept(type_name, url, codings),
                expected,
                "{case}"
            );
        }
        // The same code in another code system is not in this one, as a `coding` or in a concept.
        let coded = self.ask(
            "CodeSystem/$validate-code",
            json!({"url": CODES, "coding": local}),
        );
        let coded = coded.unwrap();
        assert_eq!(coded, answer(false, None, Some(other_system)));
        assert_eq!(
            coded,
            self.check_concept("CodeSystem", CODES, json!([local]))
        );
    }

    /// Write a record with this code, and say what the server says of the code: nothing, a warning,
    /// or the error it was refused for. `$validate` has to say the same.
    fn write(&self, element: &str, version: Option<&str>, code: &str) -> Option<(bool, String)> {
        let mut coding = json!({"system": CODES, "code": code});
        if let Some(version) = version {
            coding["version"] = json!(version);
        }
        let mut record = json!({"resourceType": "Basic"});
        record[element] = coding;
        let args = json!({"resource": record});
        let outcome = self.ask("Basic/$validate", args.clone()).unwrap();
        let said = outcome["issue"]
            .as_array()
            .unwrap()
            .iter()
            .find(|issue| issue["severity"] != "information")
            .map(|issue| {
                assert_eq!(issue["expression"][0], format!("Basic.{element}"));
                let why = issue["diagnostics"].as_str().unwrap().to_string();
                (issue["severity"] == "error", why)
            });
        let refused = said.as_ref().is_some_and(|(refused, _)| *refused);
        let written = self.ask("Basic/create", args);
        assert_eq!(written.is_err(), refused, "{element} {version:?}: {said:?}");
        said
    }

    /// A record is held to the version its code comes with and to the version its type names, and
    /// is not refused for one that is not installed. `both` is whether the older one is.
    fn records_are_held_to_their_versions(&self, both: bool) {
        let old = Some("2026-01-05");
        let new = Some("2026-11-23");
        for (element, version, code, expected) in [
            ("code", None, "b", None),
            ("code", new, "a", None),
            ("code", None, "gone", Some((true, "code gone is not in"))),
            ("code", new, "gone", Some((true, "code gone is not in"))),
            (
                "code",
                Some("2025-01-01"),
                "gone",
                Some((false, "version 2025-01-01 is not loaded; installed: ")),
            ),
            (
                "absent",
                new,
                "a",
                Some((false, "version 2027-01-01 is not loaded; installed: ")),
            ),
        ]
        .into_iter()
        .chain(if both {
            vec![
                // Coded with the version before, which stays right beside the newer one.
                ("code", old, "gone", None),
                ("old", old, "gone", None),
                ("old", None, "gone", None),
                ("old", None, "b", Some((true, "code b is not in"))),
                (
                    "old",
                    new,
                    "a",
                    Some((true, "the value set includes version 2026-01-05 of")),
                ),
            ]
        } else {
            vec![
                ("code", old, "gone", Some((false, "is not loaded"))),
                ("old", old, "gone", Some((false, "is not loaded"))),
            ]
        }) {
            let said = self.write(element, version, code);
            let case = format!("{element} {version:?} {code}: {said:?}");
            match (said, expected) {
                (None, None) => {}
                (Some((refused, why)), Some((refuses, text))) => {
                    assert!(refused == refuses && why.contains(text), "{case}");
                }
                _ => panic!("{case}"),
            }
        }
    }

    /// `valueSetVersion` is the version of the value set, as one in the `url` is, and a version
    /// that is not held is not answered by another.
    fn answers_for_the_version_of_a_value_set(&self) {
        let ask = |operation: &str, url: &str, version: Option<&str>| {
            let mut args = json!({"url": url, "system": CODES, "code": "gone"});
            if let Some(version) = version {
                args["valueSetVersion"] = json!(version);
            }
            self.ask(&format!("ValueSet/{operation}"), args)
        };
        let old = format!("{PINNED}|2026-01-05");
        for (url, version) in [
            (PINNED, Some("2026-01-05")),
            (&old, Some("2026-01-05")),
            (&old, None),
        ] {
            let checked = ask("$validate-code", url, version).unwrap();
            assert_eq!(checked["parameter"][0]["valueBoolean"], true, "{checked}");
            let expanded = ask("$expand", url, version).unwrap();
            assert_eq!(expanded["version"], "2026-01-05");
            assert_eq!(expanded["url"], PINNED);
            assert_eq!(expanded["expansion"]["total"], 2);
        }
        let why = format!(
            "value set {PINNED} version 2027-01-01 is not loaded; installed: 2026-01-05, 2026-11-23"
        );
        let checked = ask("$validate-code", PINNED, Some("2027-01-01")).unwrap();
        assert_eq!(checked["issue"][0]["code"], "not-found");
        assert_eq!(checked["issue"][0]["diagnostics"], why);
        match ask("$expand", PINNED, Some("2027-01-01")) {
            Err(RunError::Fhir(FhirError::Unprocessable(outcome))) => {
                let said = outcome["issue"][0]["diagnostics"].as_str().unwrap();
                assert!(said.ends_with(&why), "{said}");
            }
            other => panic!("{other:?}"),
        }
        for operation in ["$expand", "$validate-code"] {
            assert!(matches!(
                ask(operation, &old, Some("2026-11-23")),
                Err(RunError::Fhir(FhirError::Invalid(_)))
            ));
        }
        // A search by a value set that cannot answer is refused, and says why: `:not-in` would find
        // every record.
        let found = |modifier: &str, value_set: &str| {
            let mut args = json!({});
            args[format!("code:{modifier}")] = json!(value_set);
            self.ask("Basic/search", args)
                .map(|bundle| bundle["total"].as_u64().unwrap())
        };
        assert!(found("in", &old).unwrap() > 0);
        let nowhere = "http://example.org/ValueSet/nowhere";
        for (value_set, reason) in [
            (format!("{PINNED}|2027-01-01"), why.clone()),
            (
                nowhere.to_string(),
                format!("value set {nowhere} is not loaded"),
            ),
            // An alternative that can answer does not speak for one that cannot.
            (
                format!("{OPEN},{nowhere}"),
                format!("value set {nowhere} is not loaded"),
            ),
            (
                BROKEN.to_string(),
                format!(
                    "value set {BROKEN} cannot be expanded: included value set \
                     {PINNED}|2027-01-01 cannot be expanded ({BROKEN} compose.include[1]): {why}"
                ),
            ),
        ] {
            for modifier in ["in", "not-in"] {
                match found(modifier, &value_set) {
                    Err(RunError::Fhir(FhirError::Invalid(said))) => {
                        assert!(said.ends_with(&reason), "{modifier} {value_set}: {said}");
                    }
                    other => panic!("{modifier} {value_set}: {other:?}"),
                }
            }
        }
    }

    /// A search by a value set judges the code of a record at the version it comes with, as
    /// `$validate-code` does. One whose version is not installed is judged as one that comes with
    /// none, so that no record is lost from both searches for it.
    fn searches_by_the_version_of_a_code(&self) {
        let (old, new, absent) = (Some("2026-01-05"), Some("2026-11-23"), Some("2025-01-01"));
        let codes = [
            (None, "a"),
            (new, "a"),
            (old, "a"),
            (old, "gone"),
            (absent, "a"),
            (absent, "gone"),
        ];
        let ids = codes.map(|(version, code)| {
            let mut coding = json!({"system": CODES, "code": code});
            if let Some(version) = version {
                coding["version"] = json!(version);
            }
            let record = json!({"resourceType": "Basic", "code": coding});
            let written = self.ask("Basic/create", json!({"resource": record}));
            said_id(&written.unwrap())
        });
        let old_set = format!("{PINNED}|2026-01-05");
        for (value_set, members) in [
            (OPEN, [true, true, true, true, true, false]),
            (PINNED, [true, true, false, false, true, false]),
            (&old_set, [true, false, true, true, true, true]),
        ] {
            let found = |modifier: &str| {
                let mut args = json!({"_count": "1000"});
                args[format!("code:{modifier}")] = json!(value_set);
                let bundle = self.ask("Basic/search", args).unwrap();
                let entries = bundle["entry"].as_array().unwrap().clone();
                let found: Vec<String> = entries
                    .iter()
                    .map(|entry| said_id(&entry["resource"]))
                    .collect();
                ids.each_ref().map(|id| found.contains(id))
            };
            assert_eq!(found("in"), members, "in {value_set}");
            assert_eq!(
                found("not-in"),
                members.map(|member| !member),
                "{value_set}"
            );
            for ((version, code), member) in codes.into_iter().zip(members) {
                if version != absent {
                    assert_eq!(self.check(value_set, version, code).0, member);
                }
            }
        }
    }

    /// Both versions answer, each for itself, and the newest for a request that names none.
    fn answers_for_both(&self) {
        let found = |display: &str, version: &str| Ok((display.to_string(), version.to_string()));
        for (version, code, expected) in [
            (Some("2026-01-05"), "a", found("Old a", "2026-01-05")),
            (Some("2026-01-05"), "gone", found("Gone", "2026-01-05")),
            (Some("2026-11-23"), "a", found("New a", "2026-11-23")),
            (None, "b", found("New b", "2026-11-23")),
            // Not there: an error, which names the version that was read.
            (
                None,
                "gone",
                Err(format!("code gone is not in {CODES}|2026-11-23")),
            ),
            (
                Some("2026-01-05"),
                "b",
                Err(format!("code b is not in {CODES}|2026-01-05")),
            ),
            (
                Some("2025-01-01"),
                "a",
                Err(format!(
                    "code system {CODES} version 2025-01-01 is not loaded; \
                     installed: 2026-01-05, 2026-11-23"
                )),
            ),
        ] {
            assert_eq!(self.lookup(version, code), expected);
            let mut args = json!({"url": CODES, "code": code});
            if let Some(version) = version {
                args["version"] = json!(version);
            }
            let checked = self.ask("CodeSystem/$validate-code", args).unwrap();
            if version != Some("2025-01-01") {
                assert_eq!(checked["parameter"][0]["valueBoolean"], expected.is_ok());
            }
        }
        // Two codings are compared in the version they come with, and not in two at once.
        let compared = |a: (Option<&str>, &str), b: (Option<&str>, &str)| {
            let coding = |(version, code): (Option<&str>, &str)| {
                let mut coding = json!({"system": CODES, "code": code});
                if let Some(version) = version {
                    coding["version"] = json!(version);
                }
                coding
            };
            let args = json!({"system": CODES, "codingA": coding(a), "codingB": coding(b)});
            self.ask("CodeSystem/$subsumes", args)
        };
        let (old, new) = (Some("2026-01-05"), Some("2026-11-23"));
        for (a, b) in [((old, "a"), (old, "gone")), ((old, "gone"), (None, "a"))] {
            let answer = compared(a, b).unwrap();
            assert_eq!(answer["parameter"][0]["valueCode"], "not-subsumed");
        }
        match compared((None, "a"), (None, "gone")) {
            Err(RunError::Fhir(FhirError::NotFound(why))) => {
                assert_eq!(why, format!("code gone is not in {CODES}|2026-11-23"));
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            compared((old, "a"), (new, "a")),
            Err(RunError::Fhir(FhirError::Invalid(_)))
        ));
        let valid = |display: &str| (true, display.to_string());
        let not_in = |why: &str| (false, why.to_string());
        for (value_set, version, code, expected) in [
            (OPEN, None, "a", valid("New a")),
            (OPEN, Some("2026-11-23"), "a", valid("New a")),
            (OPEN, Some("2026-01-05"), "gone", valid("Gone")),
            (OPEN, None, "gone", not_in("code is not in the value set")),
            (PINNED, None, "a", valid("New a")),
            (PINNED, Some("2026-11-23"), "a", valid("New a")),
            (
                PINNED,
                Some("2026-01-05"),
                "a",
                not_in(&format!(
                    "the value set includes version 2026-11-23 of code system {CODES}, \
                     not version 2026-01-05"
                )),
            ),
            // The other version of the value set, by name.
            (
                &format!("{PINNED}|2026-01-05"),
                Some("2026-01-05"),
                "gone",
                valid("Gone"),
            ),
        ] {
            assert_eq!(
                self.check(value_set, version, code),
                expected,
                "{value_set} {version:?} {code}"
            );
        }
        for (value_set, version, codes) in [
            (OPEN.to_string(), "2026-11-23", ["a", "b"]),
            (format!("{PINNED}|2026-01-05"), "2026-01-05", ["a", "gone"]),
        ] {
            let expanded = self
                .ask("ValueSet/$expand", json!({"url": value_set, "count": 10}))
                .unwrap();
            let listed: Vec<(&str, &str)> = expanded["expansion"]["contains"]
                .as_array()
                .unwrap()
                .iter()
                .map(|entry| {
                    let text = |name: &str| entry[name].as_str().unwrap_or("nothing");
                    (text("code"), text("version"))
                })
                .collect();
            assert_eq!(listed, codes.map(|code| (code, version)), "{value_set}");
            assert_eq!(
                expanded["expansion"]["parameter"],
                json!([
                    {"name": "count", "valueInteger": 10},
                    {"name": "version", "valueUri": format!("{CODES}|{version}")}
                ])
            );
        }
    }
}

fn said_id(resource: &Value) -> String {
    resource["id"].as_str().unwrap().to_string()
}

fn said(answer: &Value, name: &str) -> String {
    answer["parameter"]
        .as_array()
        .and_then(|parts| parts.iter().find(|part| part["name"] == name))
        .and_then(|part| part["valueString"].as_str())
        .unwrap_or_else(|| panic!("no {name} in {answer}"))
        .to_string()
}

/// `store` holds nothing yet. `as_before` makes the rows of the installed package what the release
/// before stored: one row for a code system or value set, whatever its versions, under its URL.
fn exercise<P>(store: P, name: &str, as_before: impl Fn(&P))
where
    P: Persistence + ConformanceStore + Clone + 'static,
{
    let scratch = std::env::temp_dir().join(format!(
        "refhir-code-system-versions-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&scratch);
    let host = Host::new(store);
    host.install(&package(&scratch, "1.0.0", &[]));
    host.answers_for_both();
    host.answers_for_a_concept();
    host.records_are_held_to_their_versions(true);
    host.answers_for_the_version_of_a_value_set();
    host.searches_by_the_version_of_a_code();
    host.restart();
    host.answers_for_both();
    host.records_are_held_to_their_versions(true);

    // A host that an older release gave the package has the version whose file was read first, and
    // starts with it. It says so when it is asked for the other.
    as_before(&host.store);
    host.restart();
    let newest = Ok(("New a".to_string(), "2026-11-23".to_string()));
    assert_eq!(host.lookup(None, "a"), newest);
    assert_eq!(host.lookup(Some("2026-11-23"), "a"), newest);
    assert_eq!(
        host.lookup(Some("2026-01-05"), "a"),
        Err(format!(
            "code system {CODES} version 2026-01-05 is not loaded; installed: 2026-11-23"
        ))
    );
    assert_eq!(host.check(OPEN, None, "b"), (true, "New b".to_string()));
    // The version is judged with old rows too.
    assert!(!host.check(PINNED, Some("2026-01-05"), "a").0);
    host.records_are_held_to_their_versions(false);

    // The next version of the package gives it both, and what the package added.
    let other = json!({
        "resourceType": "CodeSystem", "url": "http://example.org/added", "status": "active",
        "content": "complete", "concept": [{"code": "x"}]
    });
    host.install(&package(&scratch, "1.1.0", &[other]));
    host.answers_for_both();
    host.restart();
    host.answers_for_both();
    let _ = std::fs::remove_dir_all(&scratch);
}

#[test]
fn every_version_in_a_package_answers_on_sqlite() {
    exercise(
        SqlitePersistence::open_in_memory().unwrap(),
        "sqlite",
        |store| {
            let package = store
                .load_packages()
                .unwrap()
                .into_iter()
                .find(|package| package.name == "example.versions")
                .unwrap();
            for version in ["2026-01-05", "2026-11-23"] {
                store
                    .delete_terminology(package.id, &format!("{CODES}|{version}"))
                    .unwrap();
            }
            store
                .delete_terminology(package.id, &format!("{PINNED}|2026-01-05"))
                .unwrap();
            let row = NewTerminology {
                resource_type: "CodeSystem".to_string(),
                url: CODES.to_string(),
                json: second().to_string(),
            };
            store.upsert_terminology(package.id, &row).unwrap();
        },
    );
}

fn admin_url() -> Option<String> {
    match std::env::var("REFHIR_TEST_POSTGRES_URL") {
        Ok(url) => Some(url),
        Err(_) if std::env::var("REFHIR_REQUIRE_POSTGRES").is_ok() => {
            panic!("REFHIR_REQUIRE_POSTGRES is set but REFHIR_TEST_POSTGRES_URL is not")
        }
        Err(_) => {
            eprintln!("REFHIR_TEST_POSTGRES_URL unset, skipping a code system version test");
            None
        }
    }
}

/// Run `test` against a database of its own, given its URL.
fn with_postgres(name: &str, test: impl FnOnce(&str)) {
    let Some(admin_url) = admin_url() else {
        return;
    };
    let database = format!("refhir_code_versions_{name}_{}", std::process::id());
    let mut admin = Client::connect(&admin_url, NoTls).expect("admin connection");
    admin
        .batch_execute(&format!("DROP DATABASE IF EXISTS {database}"))
        .unwrap();
    admin
        .batch_execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    test(&with_database(&admin_url, &database));
    admin
        .batch_execute(&format!("DROP DATABASE {database} WITH (FORCE)"))
        .unwrap();
}

/// Shared rows are for the store alone to change, so this says that it is.
fn as_before(url: &str) {
    Client::connect(url, NoTls)
        .unwrap()
        .batch_execute(&format!(
            "SET refhir.shared_writer = 'on';
             DELETE FROM terminology WHERE url IN ('{CODES}|2026-01-05', '{PINNED}|2026-01-05');
             UPDATE terminology SET url = '{CODES}' WHERE url = '{CODES}|2026-11-23';"
        ))
        .unwrap();
}

#[test]
fn every_version_in_a_package_answers_on_postgres() {
    with_postgres("own", |url| {
        let store = PostgresPersistence::connect(url).unwrap();
        exercise(store, "postgres", |_| as_before(url));
    });
}

#[test]
fn every_version_in_a_package_answers_for_a_tenant_that_shares_it() {
    with_postgres("shared", |url| {
        refhir_postgres::create_tenant(url, "clinic").unwrap();
        let options = SharedOptions {
            pool_size: 4,
            create_schema: false,
        };
        let shared = SharedConnections::connect(url, &options).unwrap();
        let store = PostgresPersistence::open_tenant(&shared, "clinic", 2).unwrap();
        exercise(store, "tenant", |_| as_before(url));
    });
}
