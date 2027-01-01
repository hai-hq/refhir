//! What FHIRPath does with the digits of a decimal: it keeps them where it gives a value on, and
//! does not count them where it compares two (FHIRPath 6.1.1 and 6.1.2; R4, "decimal").

use std::fs;
use std::path::PathBuf;

use refhir_fhirpath::{evaluate, parse, same_json, EmptyHost, Model};
use serde_json::Value as Json;

fn model() -> Model {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../fhir/fixtures/r4");
    let definitions: Vec<Json> = ["Observation", "Quantity", "Extension", "decimal"]
        .into_iter()
        .map(|name| {
            let path = dir.join(format!("StructureDefinition-{name}.json"));
            serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
        })
        .collect();
    Model::from_definitions(&definitions)
}

/// What each expression gives, as text and with its values split by a space.
#[track_caller]
fn give(cases: &[(&str, &str)]) {
    let observation: Json = serde_json::from_str(
        r#"{"resourceType": "Observation", "status": "final", "code": {"text": "t"},
            "valueQuantity": {"value": 38.60, "code": "kg", "system": "http://unitsofmeasure.org"},
            "extension": [
                {"url": "a", "valueDecimal": 38.60}, {"url": "b", "valueDecimal": 38.6},
                {"url": "c", "valueDecimal": 38.64}, {"url": "e", "valueDecimal": 1.5e3}]}"#,
    )
    .unwrap();
    let model = model();
    for (expression, expected) in cases {
        let mut text = expression.to_string();
        for name in ["a", "b", "c", "e"] {
            text = text.replace(
                &format!("%{name}"),
                &format!("extension.where(url = '{name}').value"),
            );
        }
        let parsed = parse(&text).unwrap();
        let values = evaluate(&parsed, &observation, &model, &EmptyHost).unwrap();
        let shown: Vec<String> = values.iter().map(|value| value.render()).collect();
        assert_eq!(shown.join(" "), *expected, "{expression}");
    }
}

#[test]
fn a_decimal_that_is_given_on_has_its_digits() {
    give(&[
        ("%a", "38.60"),
        ("%a.toString()", "38.60"),
        ("%a.toDecimal()", "38.60"),
        ("'38.60'.toDecimal()", "38.60"),
        ("'92'.toDecimal()", "92"),
        ("38.60.toString()", "38.60"),
        ("'it is ' & %a.toString()", "it is 38.60"),
        // A number with an exponent is given as the number it is.
        ("%e.toString()", "1500"),
        ("%a.abs()", "38.60"),
        ("(-38.60).abs()", "38.60"),
    ]);
}

#[test]
fn arithmetic_has_the_digits_of_its_operands() {
    give(&[
        ("%a + 1", "39.60"),
        ("%a + %c", "77.24"),
        ("%a - 0.6", "38.00"),
        ("%a * 2", "77.20"),
        ("1 / 8", "0.125"),
        ("2.5.round()", "3"),
        ("(-2.5).round()", "-3"),
        ("38.605.round(2)", "38.61"),
        ("%a.floor()", "38"),
        ("%a.ceiling()", "39"),
        ("2.power(3)", "8"),
    ]);
}

#[test]
fn two_decimals_are_compared_by_value() {
    give(&[
        ("%a = %b", "true"),
        ("%a = 38.6", "true"),
        ("%a = 38.600", "true"),
        ("38.60 = 38.6", "true"),
        ("%a != %b", "false"),
        ("%a = %c", "false"),
        ("%a <= %b and %a >= %b", "true"),
        ("(%a | %b).count()", "1"),
        ("(%a | %c).count()", "2"),
        ("%a in (%b)", "true"),
        // Equivalent to the digits of the less precise of the two, zeros at the end not counted.
        ("%b ~ %c", "true"),
        ("%a ~ %c", "true"),
        ("38.61 ~ 38.64", "false"),
        ("%a ~ 38.7", "false"),
    ]);
}

#[test]
fn json_is_the_same_where_its_numbers_are() {
    let same = |left: &str, right: &str| {
        let parse = |text: &str| serde_json::from_str::<Json>(text).unwrap();
        same_json(&parse(left), &parse(right))
    };
    for (left, right) in [
        ("38.6", "38.60"),
        ("100", "1e2"),
        ("0", "-0.0"),
        (r#"{"a": [1.0, "x"]}"#, r#"{"a": [1.00, "x"]}"#),
        // More digits than a decimal holds here.
        ("1.00000000000000000000000000000000", "1"),
    ] {
        assert!(same(left, right), "{left} {right}");
    }
    for (left, right) in [
        ("38.6", "38.61"),
        ("1", "\"1\""),
        // These are one double.
        ("0.1", "0.1000000000000000055"),
        (r#"{"a": 1.0}"#, r#"{"b": 1.0}"#),
        (r#"{"a": 1.0}"#, r#"{"a": 1.0, "b": 1}"#),
        ("[1.0, 2]", "[2, 1.0]"),
    ] {
        assert!(!same(left, right), "{left} {right}");
    }
}
