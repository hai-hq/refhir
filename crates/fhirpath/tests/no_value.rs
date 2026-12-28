//! A primitive with an id or an extension and no value, which FHIR JSON writes only as its `_name`
//! member (R4 json.html, "JSON representation of primitive elements"). It is an element: `exists()`
//! is true of it and `count()` counts it. It has no value: `hasValue()` is false, and an operator
//! that needs the value finds none, as R4 converts the value of a primitive and not the element.

use std::fs;
use std::path::PathBuf;

use refhir_fhirpath::{evaluate, member_values, parse, EmptyHost, Model, Value};
use serde_json::{json, Value as Json};

fn r4() -> Model {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../fhir/fixtures/r4");
    let definitions: Vec<Json> = [
        "Patient",
        "ContactPoint",
        "HumanName",
        "Extension",
        "Period",
    ]
    .into_iter()
    .chain([
        "Observation",
        "date",
        "dateTime",
        "string",
        "code",
        "boolean",
    ])
    .map(|name| {
        let path = dir.join(format!("StructureDefinition-{name}.json"));
        serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
    })
    .collect();
    Model::from_definitions(&definitions)
}

fn unknown(code: &str) -> Json {
    json!({"extension": [{
        "url": "http://hl7.org/fhir/StructureDefinition/data-absent-reason",
        "valueCode": code
    }]})
}

fn patient() -> Json {
    json!({
        "resourceType": "Patient",
        "_active": unknown("unknown"),
        "_birthDate": unknown("masked"),
        "_gender": {"id": "g1"},
        "_deceasedDateTime": unknown("unknown"),
        "telecom": [{"_system": unknown("unknown"), "value": "0803"}],
        "name": [
            {"_family": unknown("masked"),
             "given": [null, "James"], "_given": [unknown("unknown"), null]},
            {"_given": [unknown("unknown"), unknown("masked")]},
            {"period": {"start": "2020-01-01", "_end": unknown("unknown")}}
        ],
        "extension": [{"url": "http://example.org/note", "_valueString": unknown("masked")}]
    })
}

fn answers(expression: &str, resource: &Json, model: &Model) -> Vec<String> {
    let expr = parse(expression).unwrap_or_else(|error| panic!("{expression}: {error}"));
    evaluate(&expr, resource, model, &EmptyHost)
        .unwrap_or_else(|error| panic!("{expression}: {error}"))
        .iter()
        .map(Value::render)
        .collect()
}

#[test]
fn an_element_without_a_value_is_there_and_has_no_value() {
    let models = [("R4", r4()), ("no model", Model::new())];
    let patient = patient();
    let cases: &[(&str, &[&str])] = &[
        // The element is there.
        ("Patient.telecom.system.exists()", &["true"]),
        ("Patient.telecom.system.empty()", &["false"]),
        ("Patient.telecom.system.count()", &["1"]),
        ("Patient.birthDate.exists()", &["true"]),
        ("Patient.gender.exists()", &["true"]),
        ("Patient.telecom.all(value.empty() or system.exists())", &["true"]),
        // One that is not there is still not there.
        ("Patient.telecom.use.exists()", &["false"]),
        ("Patient.telecom.use.count()", &["0"]),
        // It has no value.
        ("Patient.telecom.system.hasValue()", &["false"]),
        ("Patient.telecom.value.hasValue()", &["true"]),
        // Its extension says why, by `extension(url)` and as a member.
        (
            "Patient.telecom.system.extension('http://hl7.org/fhir/StructureDefinition/data-absent-reason').value",
            &["unknown"],
        ),
        ("Patient.birthDate.extension.value", &["masked"]),
        // Arrays pair with `_name` by position, and `_name` alone holds elements of its own.
        ("Patient.name[0].given.count()", &["2"]),
        ("Patient.name[0].given[0].extension.value", &["unknown"]),
        ("Patient.name[0].given[1].extension.exists()", &["false"]),
        ("Patient.name[0].given.select(hasValue())", &["false", "true"]),
        ("Patient.name[1].given.extension.value", &["unknown", "masked"]),
        // Choice elements.
        ("Patient.deceased.exists()", &["true"]),
        ("Patient.deceased.extension.value", &["unknown"]),
        ("(Patient.deceased as dateTime).exists()", &["true"]),
        ("(Patient.deceased as boolean).exists()", &["false"]),
        ("Patient.extension.value.exists()", &["true"]),
        ("Patient.extension.value.hasValue()", &["false"]),
        ("Patient.extension.value.extension.value", &["masked"]),
        // Tree walks find it, and what is in it.
        ("Patient.telecom.children().count()", &["2"]),
        ("Patient.birthDate.children().url", &["http://hl7.org/fhir/StructureDefinition/data-absent-reason"]),
        ("Patient.name.descendants().where($this = 'James').count()", &["1"]),
        ("Patient.name.descendants().where($this = 'masked').count()", &["2"]),
    ];
    for (name, model) in &models {
        for (expression, expected) in cases {
            assert_eq!(
                &answers(expression, &patient, model),
                expected,
                "{expression} ({name})"
            );
        }
    }
}

/// Where a value is needed, an element without one gives what an absent element gives: `{}`, and
/// not a comparison that is false or an operator that fails.
#[test]
fn what_needs_a_value_finds_none_in_an_element_without_one() {
    let model = r4();
    let (present, absent) = (
        patient(),
        json!({"resourceType": "Patient", "telecom": [{"value": "0803"}]}),
    );
    for expression in [
        "Patient.birthDate = @2020-01-01",
        "Patient.birthDate != @2020-01-01",
        "Patient.birthDate = Patient.birthDate",
        "Patient.birthDate ~ @2020-01-01",
        "Patient.birthDate !~ @2020-01-01",
        "Patient.birthDate ~ {}",
        "Patient.birthDate > @2020-01-01",
        "Patient.birthDate <= today()",
        "Patient.birthDate + 1 year",
        "Patient.birthDate in (@2020-01-01 | @2021-01-01)",
        "@2020-01-01 in Patient.birthDate",
        "Patient.birthDate contains @2020-01-01",
        "'born ' & Patient.birthDate",
        "'born ' + Patient.gender",
        "-Patient.multipleBirth",
        "Patient.active and true",
        "Patient.active or true",
        "Patient.active implies false",
        "Patient.active xor true",
        "Patient.active.not()",
        "iif(Patient.active, 'yes', 'no')",
        "Patient.where(active).count()",
        "Patient.where(active.not()).count()",
        "Patient.where(gender).count()",
        "Patient.gender.startsWith('f')",
        "Patient.gender.startsWith('f').not()",
        "Patient.gender.length()",
        "Patient.gender.upper()",
        "'female'.startsWith(Patient.gender)",
        "Patient.gender.toString()",
        "Patient.birthDate.toDate()",
        "Patient.birthDate.lowBoundary()",
        "Patient.birthDate.precision()",
        "Patient.gender.memberOf('http://hl7.org/fhir/ValueSet/administrative-gender')",
        "Patient.birthDate.min()",
        "Patient.birthDate.max()",
        "Patient.telecom.system.sum()",
        "Patient.telecom.system.avg()",
    ] {
        assert_eq!(
            answers(expression, &present, &model),
            answers(expression, &absent, &model),
            "{expression}"
        );
    }
    // Two elements that do not say their value are not known to be the same one.
    let same = json!({"resourceType": "Patient", "name": [
        {"_family": unknown("masked")}, {"_family": unknown("masked")}
    ]});
    assert_eq!(
        answers("Patient.name.select(family).isDistinct()", &same, &model),
        ["true"]
    );
    assert_eq!(
        answers("Patient.name.family.distinct().count()", &same, &model),
        ["2"]
    );
    // A period that has not said when it ended is not one that ended before it began (per-1).
    let period =
        "Patient.name.period.all(start.hasValue().not() or end.hasValue().not() or (start <= end))";
    assert_eq!(answers(period, &present, &model), ["true"]);
}

/// JSON `null` is only a place holder beside `_name`; alone it is no element.
#[test]
fn a_null_with_nothing_beside_it_is_no_element() {
    let model = r4();
    for patient in [
        json!({"resourceType": "Patient", "birthDate": null}),
        json!({"resourceType": "Patient", "birthDate": null, "_birthDate": null}),
        json!({"resourceType": "Patient", "_birthDate": {}}),
        json!({"resourceType": "Patient", "_birthDate": {"extension": []}}),
        json!({"resourceType": "Patient", "_birthDate": [null]}),
    ] {
        for (expression, expected) in [
            ("Patient.birthDate.exists()", "false"),
            ("Patient.birthDate.empty()", "true"),
            ("Patient.birthDate.count()", "0"),
            ("Patient.children().count()", "0"),
        ] {
            assert_eq!(
                answers(expression, &patient, &model),
                [expected],
                "{expression} of {patient}"
            );
        }
    }
}

/// `member_values` reads a plain path without evaluating it, and has to read the same elements.
#[test]
fn a_plain_path_read_from_the_json_finds_the_same_elements() {
    let model = r4();
    let patient = patient();
    for expression in [
        "Patient.birthDate",
        "Patient.gender",
        "Patient.active",
        "Patient.telecom.system",
        "Patient.telecom.value",
        "Patient.telecom.use",
        "Patient.name.family",
        "Patient.name.given",
        "Patient.name.period",
        "Patient.name.period.end",
    ] {
        let expr = parse(expression).unwrap();
        let walked =
            member_values(&expr, &patient, &model).unwrap_or_else(|| panic!("{expression}"));
        let evaluated = evaluate(&expr, &patient, &model, &EmptyHost).unwrap();
        let evaluated: Vec<&Json> = evaluated.iter().filter_map(Value::node_json).collect();
        assert_eq!(walked, evaluated, "{expression}");
    }
}
