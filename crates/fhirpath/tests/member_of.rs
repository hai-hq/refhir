//! `memberOf()` as R4 defines it: of a code, a Coding and a CodeableConcept.

use refhir_fhirpath::{evaluate, parse, Error, ErrorKind, Host, Model, Value};
use serde_json::json;

/// A terminology where the code `in` is in the value set, and so is `old` at version 1 only. It
/// cannot say of `unknown`.
struct Terms;

impl Host for Terms {
    fn member_of(
        &self,
        system: Option<&str>,
        code: &str,
        _value_set: &str,
    ) -> Result<Option<bool>, Error> {
        Ok(match code {
            "unknown" => None,
            "in" => Some(true),
            "old" => Some(system == Some("http://example.org/s|1")),
            _ => Some(false),
        })
    }
}

#[test]
fn a_concept_is_a_member_when_any_of_its_codings_is() {
    let coding = |code: &str| json!({"system": "http://example.org/s", "code": code});
    let versioned = |code: &str, version: &str| {
        let mut coding = coding(code);
        coding["version"] = json!(version);
        coding
    };
    let concept = |codings: &[serde_json::Value]| json!({"coding": codings, "text": "in"});
    for (value, expected) in [
        (coding("in"), Some(true)),
        (coding("out"), Some(false)),
        (versioned("old", "1"), Some(true)),
        (concept(&[coding("in")]), Some(true)),
        (concept(&[coding("out"), coding("in")]), Some(true)),
        (concept(&[coding("out"), coding("other")]), Some(false)),
        (concept(&[versioned("old", "1")]), Some(true)),
        (concept(&[versioned("old", "2")]), Some(false)),
        // One that is in it settles it. With none, one that cannot be judged leaves it open.
        (concept(&[coding("unknown"), coding("in")]), Some(true)),
        (concept(&[coding("unknown"), coding("out")]), None),
        // The text is no code, and a coding with only a display is none either.
        (json!({"text": "in"}), Some(false)),
        (concept(&[json!({"display": "in"})]), Some(false)),
    ] {
        let resource = json!({"resourceType": "Observation", "code": value});
        let expression = parse("Observation.code.memberOf('http://example.org/vs')").unwrap();
        let answer = evaluate(&expression, &resource, &Model::new(), &Terms);
        match (answer, expected) {
            (Ok(values), Some(expected)) => {
                let rendered: Vec<String> = values.iter().map(Value::render).collect();
                assert_eq!(rendered, [expected.to_string()], "{value}");
            }
            (Err(error), None) => assert!(matches!(error.kind, ErrorKind::Unsupported), "{value}"),
            (answer, expected) => panic!("{value}: {answer:?}, not {expected:?}"),
        }
    }
}
