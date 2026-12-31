mod cache;
mod failure;
mod outcome;
mod primitive;
mod schema;
mod slice;
mod terminology;
mod walk;

pub use failure::{note_read_failure, watching_reads};
pub use outcome::{Issue, Outcome, Severity};
pub use primitive::{fhir_type, is_primitive, type_suffix};
pub use schema::{Cardinality, DefinitionSource, ElementDef, Schema, SchemaBuilder, Structure};
pub use terminology::{
    code_system_key, code_system_row_key, is_other_value_set, newest_version, other_value_set_key,
    winning_scopes, ExpansionFailure, ExpansionUpdate, IncludeAt, Judgement, MemoryTerminology,
    Resident, Scope, TermAnswer, TermSource, Terminology, TerminologyBuilder, TerminologyChange,
};
pub use walk::validate;

use refhir_fhirpath::Host;

pub fn validate_resource(
    instance: &serde_json::Value,
    schema: &Schema,
    terms: &dyn Terminology,
    host: &dyn Host,
) -> Outcome {
    validate(instance, &[], schema, terms, host)
}

#[cfg(test)]
mod tests {
    use refhir_fhirpath::Host;
    use serde_json::json;

    use super::*;

    struct NoHost;
    impl Host for NoHost {}

    fn patient_schema() -> Schema {
        Schema::from_definitions(&[json!({
            "resourceType": "StructureDefinition",
            "url": "http://hl7.org/fhir/StructureDefinition/Patient",
            "name": "Patient",
            "type": "Patient",
            "kind": "resource",
            "derivation": "specialization",
            "snapshot": { "element": [
                {"path": "Patient", "min": 0, "max": "*"},
                {"path": "Patient.active", "min": 0, "max": "1", "type": [{"code": "boolean"}]},
                {"path": "Patient.birthDate", "min": 0, "max": "1", "type": [{"code": "date"}]},
                {"path": "Patient.gender", "min": 0, "max": "1", "type": [{"code": "code"}], "binding": {"strength": "required", "valueSet": "http://hl7.org/fhir/ValueSet/administrative-gender"}},
                {"path": "Patient.deceased[x]", "min": 0, "max": "1", "type": [{"code": "boolean"}, {"code": "dateTime"}]},
                {"path": "Patient.contact", "min": 0, "max": "*", "type": [{"code": "BackboneElement"}], "constraint": [{"key": "pat-1", "severity": "error", "human": "contact needs a name or organization", "expression": "name.exists() or organization.exists()"}]},
                {"path": "Patient.contact.name", "min": 0, "max": "1", "type": [{"code": "HumanName"}]},
                {"path": "Patient.contact.organization", "min": 0, "max": "1", "type": [{"code": "Reference", "targetProfile": ["http://hl7.org/fhir/StructureDefinition/Organization"]}]},
                {"path": "Patient.generalPractitioner", "min": 1, "max": "1", "type": [{"code": "Reference", "targetProfile": ["http://hl7.org/fhir/StructureDefinition/Organization"]}]}
            ]}
        })])
    }

    fn gender_terms() -> MemoryTerminology {
        MemoryTerminology::from_resources(&[json!({
            "resourceType": "ValueSet",
            "url": "http://hl7.org/fhir/ValueSet/administrative-gender",
            "compose": {"include": [{"system": "http://hl7.org/fhir/administrative-gender", "concept": [{"code": "male"}, {"code": "female"}, {"code": "other"}, {"code": "unknown"}]}]}
        })])
    }

    fn check(instance: serde_json::Value, terms: &MemoryTerminology) -> Outcome {
        validate_resource(&instance, &patient_schema(), terms, &NoHost)
    }

    #[test]
    fn a_profile_that_redefines_an_inherited_key_is_still_checked() {
        let profile = "http://example.org/StructureDefinition/strict-patient";
        let definition = |url: &str, derivation: &str, severity: &str, human: &str| {
            json!({
                "resourceType": "StructureDefinition", "url": url, "name": "Patient",
                "type": "Patient", "kind": "resource", "derivation": derivation,
                "snapshot": {"element": [
                    {"path": "Patient", "min": 0, "max": "*", "constraint": [
                        {"key": "pat-w", "severity": severity, "human": human, "expression": "name.exists()"}
                    ]},
                    {"path": "Patient.name", "min": 0, "max": "*", "type": [{"code": "HumanName"}]}
                ]}
            })
        };
        let schema = Schema::from_definitions(&[
            definition(
                "http://hl7.org/fhir/StructureDefinition/Patient",
                "specialization",
                "warning",
                "should have a name",
            ),
            definition(profile, "constraint", "error", "must have a name"),
        ]);
        let outcome = validate_resource(
            &json!({"resourceType": "Patient", "meta": {"profile": [profile]}}),
            &schema,
            &MemoryTerminology::default(),
            &NoHost,
        );
        // The base states the rule as a warning; the profile states it again as an error, and
        // both are reported rather than the second being taken for a repeat of the first.
        assert!(
            outcome
                .issues
                .iter()
                .any(|issue| issue.severity == Severity::Error
                    && issue.diagnostics.contains("must have a name")),
            "{:?}",
            outcome.issues
        );
    }

    #[test]
    fn rejects_bad_primitive_choice_and_unknown_element() {
        let outcome = check(
            json!({
                "resourceType": "Patient",
                "birthDate": "yesterday",
                "deceasedBoolean": true,
                "deceasedDateTime": "2020-01-01T00:00:00Z",
                "notAField": 1,
                "generalPractitioner": {"reference": "Organization/1"}
            }),
            &MemoryTerminology::default(),
        );
        let messages: Vec<_> = outcome
            .issues
            .iter()
            .map(|issue| issue.diagnostics.clone())
            .collect();
        assert!(
            messages
                .iter()
                .any(|message| message.contains("invalid date")),
            "{messages:?}"
        );
        assert!(
            messages.iter().any(|message| message.contains("choice")),
            "{messages:?}"
        );
        assert!(
            messages
                .iter()
                .any(|message| message.contains("unknown element")),
            "{messages:?}"
        );
        assert!(outcome.has_errors());
    }

    #[test]
    fn enforces_cardinality_reference_and_contact_invariant() {
        let outcome = check(
            json!({
                "resourceType": "Patient",
                "contact": [{}],
                "generalPractitioner": {"reference": "Patient/1"}
            }),
            &MemoryTerminology::default(),
        );
        let messages: Vec<_> = outcome
            .issues
            .iter()
            .map(|issue| issue.diagnostics.clone())
            .collect();
        assert!(
            messages.iter().any(|message| message.contains("pat-1")),
            "{messages:?}"
        );
        assert!(
            messages
                .iter()
                .any(|message| message.contains("generalPractitioner")),
            "{messages:?}"
        );
        assert!(outcome.has_errors());
    }

    #[test]
    fn required_binding_accepts_known_code_and_rejects_unknown() {
        let terms = gender_terms();
        let bad = check(
            json!({
                "resourceType": "Patient",
                "gender": "otherish",
                "generalPractitioner": {"reference": "Organization/1"}
            }),
            &terms,
        );
        assert!(bad.issues.iter().any(|issue| issue.code == "code-invalid"));
        let good = check(
            json!({
                "resourceType": "Patient",
                "gender": "female",
                "generalPractitioner": {"reference": "Organization/1"}
            }),
            &terms,
        );
        assert!(!good.has_errors(), "{:?}", good.issues);
    }

    #[test]
    fn a_binding_to_a_value_set_that_cannot_expand_warns_with_the_reason() {
        let terms = MemoryTerminology::from_resources(&[
            json!({"resourceType": "CodeSystem", "url": "http://hl7.org/fhir/administrative-gender",
                   "content": "fragment", "concept": [{"code": "male"}]}),
            json!({"resourceType": "ValueSet", "url": "http://hl7.org/fhir/ValueSet/administrative-gender",
                   "compose": {"include": [{"system": "http://hl7.org/fhir/administrative-gender"}]}}),
        ]);
        let outcome = check(
            json!({"resourceType": "Patient", "gender": "male", "generalPractitioner": {"reference": "Organization/1"}}),
            &terms,
        );
        assert!(!outcome.has_errors(), "{:?}", outcome.issues);
        let warning = outcome
            .issues
            .iter()
            .find(|issue| issue.code == "not-supported")
            .expect("a warning");
        assert!(
            warning.diagnostics.contains("cannot be expanded"),
            "{warning:?}"
        );
        assert!(warning.diagnostics.contains("'fragment'"), "{warning:?}");
        assert_eq!(warning.expression, "Patient.gender");
    }

    #[test]
    fn a_required_binding_to_a_sample_does_not_reject_a_code_the_sample_lacks() {
        // The value set is a whole `example` system: it lists the concepts installed, and a
        // code outside them may still be in the system. `required` would turn that into an error.
        let terms = MemoryTerminology::from_resources(&[
            json!({"resourceType": "CodeSystem", "url": "http://hl7.org/fhir/administrative-gender",
                   "content": "example", "concept": [{"code": "male"}, {"code": "female"}]}),
            json!({"resourceType": "ValueSet", "url": "http://hl7.org/fhir/ValueSet/administrative-gender",
                   "compose": {"include": [{"system": "http://hl7.org/fhir/administrative-gender"}]}}),
        ]);
        let validate = |gender: &str| {
            check(
                json!({"resourceType": "Patient", "gender": gender,
                       "generalPractitioner": {"reference": "Organization/1"}}),
                &terms,
            )
        };
        let listed = validate("male");
        assert!(listed.issues.is_empty(), "{:?}", listed.issues);
        let unlisted = validate("otherish");
        assert!(!unlisted.has_errors(), "{:?}", unlisted.issues);
        let warning = unlisted
            .issues
            .iter()
            .find(|issue| issue.code == "not-supported")
            .expect("a warning that the code cannot be checked");
        assert!(
            warning.diagnostics.contains("only some of the concepts"),
            "{warning:?}"
        );
        assert_eq!(warning.expression, "Patient.gender");
    }

    #[test]
    fn missing_value_set_warns_without_rejecting_the_instance() {
        let outcome = check(
            json!({
                "resourceType": "Patient",
                "gender": "female",
                "generalPractitioner": {"reference": "Organization/1"}
            }),
            &MemoryTerminology::default(),
        );
        assert!(!outcome.has_errors(), "{:?}", outcome.issues);
        assert!(outcome.issues.iter().any(|issue| {
            issue.severity == Severity::Warning
                && issue.diagnostics.contains("administrative-gender")
        }));
    }

    #[test]
    fn closed_slice_rejects_unmatched_repetition() {
        let schema = Schema::from_definitions(&[json!({
            "resourceType": "StructureDefinition",
            "url": "http://example.org/StructureDefinition/Obs",
            "name": "Obs",
            "type": "Observation",
            "kind": "resource",
            "derivation": "specialization",
            "snapshot": { "element": [
                {"path": "Observation", "min": 0, "max": "*"},
                {"path": "Observation.component", "min": 0, "max": "*", "type": [{"code": "BackboneElement"}], "slicing": {"discriminator": [{"type": "value", "path": "code"}], "rules": "closed"}},
                {"path": "Observation.component", "id": "Observation.component:sys", "sliceName": "sys", "min": 0, "max": "1", "type": [{"code": "BackboneElement"}]},
                {"path": "Observation.component.code", "id": "Observation.component:sys.code", "min": 1, "max": "1", "fixedCode": "sys"}
            ]}
        })]);
        let outcome = validate_resource(
            &json!({
                "resourceType": "Observation",
                "component": [{"code": "other"}]
            }),
            &schema,
            &MemoryTerminology::default(),
            &NoHost,
        );
        assert!(
            outcome
                .issues
                .iter()
                .any(|issue| issue.diagnostics.contains("closed slice")),
            "{:?}",
            outcome.issues
        );

        let matched = validate_resource(
            &json!({
                "resourceType": "Observation",
                "component": [{"code": "sys"}]
            }),
            &schema,
            &MemoryTerminology::default(),
            &NoHost,
        );
        assert!(
            !matched
                .issues
                .iter()
                .any(|issue| issue.diagnostics.contains("closed slice")),
            "{:?}",
            matched.issues
        );
    }

    #[test]
    fn backbone_and_content_reference_validate_nested_children() {
        let schema = Schema::from_definitions(&[
            json!({
                "resourceType": "StructureDefinition",
                "url": "http://hl7.org/fhir/StructureDefinition/BackboneElement",
                "name": "BackboneElement",
                "type": "BackboneElement",
                "kind": "complex-type",
                "derivation": "specialization",
                "snapshot": { "element": [
                    {"path": "BackboneElement", "min": 0, "max": "*"},
                    {"path": "BackboneElement.modifierExtension", "min": 0, "max": "*", "type": [{"code": "Extension"}]}
                ]}
            }),
            json!({
                "resourceType": "StructureDefinition",
                "url": "http://hl7.org/fhir/StructureDefinition/Questionnaire",
                "name": "Questionnaire",
                "type": "Questionnaire",
                "kind": "resource",
                "derivation": "specialization",
                "snapshot": { "element": [
                    {"path": "Questionnaire", "min": 0, "max": "*"},
                    {"path": "Questionnaire.item", "min": 0, "max": "*", "type": [{"code": "BackboneElement"}], "constraint": [{"key": "que-1", "severity": "error", "human": "item needs a linkId", "expression": "linkId.exists()"}]},
                    {"path": "Questionnaire.item.linkId", "min": 1, "max": "1", "type": [{"code": "string"}]},
                    {"path": "Questionnaire.item.item", "min": 0, "max": "*", "contentReference": "#Questionnaire.item", "constraint": [{"key": "ele-1", "severity": "error", "human": "element", "expression": "true"}]}
                ]}
            }),
        ]);
        let missing = validate_resource(
            &json!({
                "resourceType": "Questionnaire",
                "item": [{"item": [{}]}]
            }),
            &schema,
            &MemoryTerminology::default(),
            &NoHost,
        );
        let messages: Vec<_> = missing
            .issues
            .iter()
            .map(|issue| issue.diagnostics.clone())
            .collect();
        assert!(
            messages.iter().any(|message| message.contains("linkId")),
            "{messages:?}"
        );
        assert!(
            messages.iter().any(|message| message.contains("que-1")),
            "{messages:?}"
        );
        assert!(
            !messages
                .iter()
                .any(|message| message.contains("unknown element")),
            "{messages:?}"
        );

        let ok = validate_resource(
            &json!({
                "resourceType": "Questionnaire",
                "item": [{"linkId": "1", "item": [{"linkId": "1.1"}]}]
            }),
            &schema,
            &MemoryTerminology::default(),
            &NoHost,
        );
        assert!(!ok.has_errors(), "{:?}", ok.issues);
    }

    #[test]
    fn primitive_null_with_extension_satisfies_element_invariant() {
        let schema = Schema::from_definitions(&[json!({
            "resourceType": "StructureDefinition",
            "url": "http://hl7.org/fhir/StructureDefinition/Patient",
            "name": "Patient",
            "type": "Patient",
            "kind": "resource",
            "derivation": "specialization",
            "snapshot": { "element": [
                {"path": "Patient", "min": 0, "max": "*"},
                {"path": "Patient.name", "min": 0, "max": "*", "type": [{"code": "HumanName"}]},
                {"path": "Patient.name.given", "min": 0, "max": "*", "type": [{"code": "string"}], "constraint": [{"key": "ele-1", "severity": "error", "human": "element must have a value or children", "expression": "hasValue() or (children().count() > id.count())"}]}
            ]}
        })]);
        let outcome = validate_resource(
            &json!({
                "resourceType": "Patient",
                "name": [{
                    "given": [null, "James"],
                    "_given": [{"extension": [{"url": "https://example.org/syllable-count", "valueString": "five"}]}]
                }]
            }),
            &schema,
            &MemoryTerminology::default(),
            &NoHost,
        );
        assert!(!outcome.has_errors(), "{:?}", outcome.issues);
    }

    #[test]
    fn r4_patient_passes_base_structure_validation() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../fhir/fixtures/r4");
        let mut definitions = Vec::new();
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("");
            if !name.starts_with("StructureDefinition-") {
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap();
            definitions.push(serde_json::from_str(&text).unwrap());
        }
        let schema = Schema::from_definitions(&definitions);
        let outcome = validate_resource(
            &json!({
                "resourceType": "Patient",
                "name": [{"family": "Ann", "given": ["Ann"]}]
            }),
            &schema,
            &MemoryTerminology::default(),
            &NoHost,
        );
        let errors: Vec<_> = outcome
            .issues
            .iter()
            .filter(|issue| issue.severity.fails())
            .collect();
        assert!(errors.is_empty(), "{errors:#?}");

        let terms = MemoryTerminology::from_resources(&[json!({
            "resourceType": "ValueSet",
            "url": "http://hl7.org/fhir/ValueSet/name-use",
            "compose": {"include": [{"system": "http://hl7.org/fhir/name-use", "concept": [
                {"code": "usual"}, {"code": "official"}, {"code": "temp"}, {"code": "nickname"},
                {"code": "anonymous"}, {"code": "old"}, {"code": "maiden"}
            ]}]}
        })]);
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../fhirpath/tests/hl7/input/patient-name-extensions.json");
        let instance: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let outcome = validate_resource(&instance, &schema, &terms, &NoHost);
        let errors: Vec<_> = outcome
            .issues
            .iter()
            .filter(|issue| issue.severity.fails())
            .collect();
        assert!(errors.is_empty(), "{errors:#?}");

        let contained = validate_resource(
            &json!({
                "resourceType": "Patient",
                "contained": [{"resourceType": "Organization", "id": "1", "name": "Gastro"}],
                "managingOrganization": {"reference": "#1"}
            }),
            &schema,
            &MemoryTerminology::default(),
            &NoHost,
        );
        let errors: Vec<_> = contained
            .issues
            .iter()
            .filter(|issue| issue.severity.fails())
            .collect();
        assert!(errors.is_empty(), "{errors:#?}");

        let unmatched = validate_resource(
            &json!({
                "resourceType": "Patient",
                "contained": [{"resourceType": "Organization", "id": "1", "name": "Gastro"}]
            }),
            &schema,
            &MemoryTerminology::default(),
            &NoHost,
        );
        assert!(
            unmatched
                .issues
                .iter()
                .any(|issue| issue.diagnostics.contains("dom-3")),
            "{:#?}",
            unmatched.issues
        );
    }

    #[test]
    fn inactive_required_code_is_an_error_and_display_mismatch_warns() {
        let schema = Schema::from_definitions(&[json!({
            "resourceType": "StructureDefinition",
            "url": "http://example.org/StructureDefinition/Widget",
            "name": "Widget",
            "type": "Widget",
            "kind": "resource",
            "derivation": "specialization",
            "snapshot": {"element": [
                {"path": "Widget", "min": 0, "max": "*"},
                {"path": "Widget.status", "min": 0, "max": "1", "type": [{"code": "Coding"}], "binding": {
                    "strength": "required",
                    "valueSet": "http://example.org/ValueSet/status"
                }}
            ]}
        })]);
        let terms = MemoryTerminology::from_resources(&[
            json!({
                "resourceType": "CodeSystem",
                "url": "http://example.org/status",
                "content": "complete",
                "concept": [
                    {"code": "active", "display": "Active"},
                    {"code": "retired", "display": "Retired", "inactive": true}
                ]
            }),
            json!({
                "resourceType": "ValueSet",
                "url": "http://example.org/ValueSet/status",
                "compose": {"include": [{"system": "http://example.org/status"}]}
            }),
        ]);
        let retired = validate_resource(
            &json!({
                "resourceType": "Widget",
                "status": {"system": "http://example.org/status", "code": "retired", "display": "Retired"}
            }),
            &schema,
            &terms,
            &NoHost,
        );
        assert!(
            retired
                .issues
                .iter()
                .any(|issue| issue.severity.fails() && issue.diagnostics.contains("inactive")),
            "{:#?}",
            retired.issues
        );
        let mismatched = validate_resource(
            &json!({
                "resourceType": "Widget",
                "status": {"system": "http://example.org/status", "code": "active", "display": "Nope"}
            }),
            &schema,
            &terms,
            &NoHost,
        );
        assert!(!mismatched.has_errors(), "{:#?}", mismatched.issues);
        assert!(
            mismatched
                .issues
                .iter()
                .any(|issue| issue.diagnostics.contains("does not match")),
            "{:#?}",
            mismatched.issues
        );
    }

    #[test]
    fn a_bound_code_is_checked_at_its_version_against_the_version_the_binding_names() {
        let codes = "http://example.org/codes";
        let set = "http://example.org/ValueSet/codes";
        let system = |version: &str, codes_of: &[&str]| {
            let concept: Vec<_> = codes_of
                .iter()
                .map(|code| json!({"code": code, "inactive": *code == "retired"}))
                .collect();
            json!({"resourceType": "CodeSystem", "url": codes, "version": version,
                   "content": "complete", "concept": concept})
        };
        let value_set = |url: &str, version: &str, include: serde_json::Value| {
            json!({"resourceType": "ValueSet", "url": url, "version": version,
                   "compose": {"include": [include]}})
        };
        let open = value_set(set, "2", json!({"system": codes}));
        let pinned = value_set(
            "http://example.org/ValueSet/pinned",
            "2",
            json!({"system": codes, "version": "2"}),
        );
        let terms = MemoryTerminology::from_resources(&[
            system("1", &["both", "old"]),
            system("2", &["both", "new", "retired"]),
            open,
            pinned,
        ]);
        // What is said of `value` under a binding of this strength: the severity and the text.
        let said = |strength: &str, binding: &str, value: serde_json::Value| {
            let mut element = json!({
                "path": "Widget.code", "min": 0, "max": "1",
                "binding": {"strength": strength, "valueSet": binding}
            });
            let concept = value.get("code").is_none();
            let code = if concept { "CodeableConcept" } else { "Coding" };
            element["type"] = json!([{"code": code}]);
            element["constraint"] = json!([{
                "key": "in", "severity": "error", "human": "in the set",
                "expression": format!("memberOf('{binding}')")
            }]);
            let schema = Schema::from_definitions(&[json!({
                "resourceType": "StructureDefinition",
                "url": "http://example.org/StructureDefinition/Widget",
                "name": "Widget", "type": "Widget", "kind": "resource",
                "derivation": "specialization",
                "snapshot": {"element": [{"path": "Widget", "min": 0, "max": "*"}, element]}
            })]);
            let widget = json!({"resourceType": "Widget", "code": value});
            let outcome = validate_resource(&widget, &schema, &terms, &NoHost);
            let issues = outcome.issues.into_iter();
            issues
                .map(|issue| (issue.severity.as_str(), issue.diagnostics))
                .collect::<Vec<_>>()
        };
        let coding = |version: Option<&str>, code: &str| {
            let mut coding = json!({"system": codes, "code": code});
            if let Some(version) = version {
                coding["version"] = json!(version);
            }
            coding
        };
        let pinned = "http://example.org/ValueSet/pinned";
        let at_2 = format!("{set}|2");
        let at_3 = format!("{set}|3");
        // A `memberOf` of the same value set says the same: a second error where it is out, and a
        // second warning where it cannot be told.
        for (binding, version, code, expected) in [
            (set, None, "new", None),
            (set, None, "old", Some(("error", "code old is not in"))),
            // A record coded with the version before stays valid beside a newer one.
            (set, Some("1"), "old", None),
            (&at_2, Some("1"), "old", None),
            (set, Some("1"), "new", Some(("error", "code new is not in"))),
            (pinned, Some("2"), "both", None),
            (
                pinned,
                Some("1"),
                "both",
                Some(("error", "includes version 2 of code system")),
            ),
            // Nothing is refused for a version, of either, that is not installed.
            (set, Some("9"), "old", Some(("warning", "installed: 1, 2"))),
            (
                pinned,
                Some("9"),
                "both",
                Some(("warning", "not version 9, which is not loaded")),
            ),
            (&at_3, None, "zz", Some(("warning", "installed: 2"))),
            (
                pinned,
                Some("9"),
                "zz",
                Some(("error", "code zz is not in")),
            ),
        ] {
            let issues = said("required", binding, coding(version, code));
            let case = format!("{binding} {version:?} {code}: {issues:?}");
            match expected {
                None => assert!(issues.is_empty(), "{case}"),
                Some((severity, text)) => {
                    assert_eq!(issues.len(), 2, "{case}");
                    assert!(issues.iter().all(|issue| issue.0 == severity), "{case}");
                    assert!(issues.iter().any(|issue| issue.1.contains(text)), "{case}");
                }
            }
        }
        // A CodeableConcept needs one coding from the value set, and others may stand beside it.
        let local = |code: &str| json!({"system": "http://example.org/local", "code": code});
        let (at_1, at_2) = (coding(Some("1"), "both"), coding(Some("2"), "both"));
        let at_9 = coding(Some("9"), "both");
        let retired = coding(None, "retired");
        let coded = |codings: &[&serde_json::Value]| json!({"coding": codings, "text": "both"});
        let text = json!({"text": "both"});
        let out_a = "code a is not in";
        for (strength, binding, concept, expected) in [
            // One in and one out, by its system or by its version, in either order.
            ("required", pinned, coded(&[&at_2, &local("a")]), vec![]),
            ("required", pinned, coded(&[&local("a"), &at_2]), vec![]),
            ("required", pinned, coded(&[&at_1, &at_2]), vec![]),
            ("extensible", pinned, coded(&[&at_2, &local("a")]), vec![]),
            // All out.
            (
                "required",
                pinned,
                coded(&[&at_1, &local("a")]),
                vec![("error", "includes version 2"), ("error", out_a)],
            ),
            (
                "extensible",
                pinned,
                coded(&[&local("a")]),
                vec![("warning", out_a)],
            ),
            // One that cannot be judged may be the one in the value set, so nothing is refused.
            (
                "required",
                pinned,
                coded(&[&local("a"), &at_9]),
                vec![("warning", out_a), ("warning", "which is not loaded")],
            ),
            (
                "required",
                pinned,
                coded(&[&at_2, &at_9]),
                vec![("warning", "which is not loaded")],
            ),
            (
                "required",
                at_3.as_str(),
                coded(&[&at_2, &local("a")]),
                vec![("warning", "installed: 2")],
            ),
            // An inactive code does not meet a required binding, and refuses no concept that
            // another one meets it for.
            (
                "required",
                set,
                coded(&[&retired, &local("a")]),
                vec![("error", "code retired is inactive"), ("error", out_a)],
            ),
            (
                "required",
                set,
                coded(&[&retired, &at_2]),
                vec![("warning", "code retired is inactive")],
            ),
            // Text does not stand in for a required code, and may stand alone for an extensible one.
            (
                "required",
                pinned,
                text.clone(),
                vec![("error", "requires a code from")],
            ),
            (
                "required",
                pinned,
                coded(&[&json!({"display": "Both"})]),
                vec![("error", "requires a code from")],
            ),
            ("extensible", pinned, text, vec![]),
        ] {
            let issues = said(strength, binding, concept.clone());
            let case = format!("{strength} {binding} {concept}: {issues:?}");
            // `memberOf` has the concept in the value set too, where one of its codings is.
            let (constraint, issues): (Vec<_>, Vec<_>) = issues
                .into_iter()
                .partition(|issue| issue.1.starts_with("in: "));
            let codings = concept["coding"].as_array();
            let member = binding != at_3 && codings.is_some_and(|all| all.contains(&at_2));
            assert!(!member || constraint.is_empty(), "{case}");
            assert_eq!(issues.len(), expected.len(), "{case}");
            for (issue, (severity, text)) in issues.iter().zip(expected) {
                assert!(issue.0 == severity && issue.1.contains(text), "{case}");
            }
        }
    }

    #[test]
    fn missing_must_support_is_a_warning() {
        let schema = Schema::from_definitions(&[json!({
            "resourceType": "StructureDefinition",
            "url": "http://example.org/StructureDefinition/Note",
            "name": "Note",
            "kind": "resource",
            "derivation": "specialization",
            "type": "Note",
            "abstract": false,
            "snapshot": {"element": [
                {"path": "Note", "min": 0, "max": "*"},
                {"path": "Note.text", "min": 0, "max": "1", "mustSupport": true, "type": [{"code": "string"}]}
            ]}
        })]);
        let outcome = validate_resource(
            &json!({"resourceType": "Note"}),
            &schema,
            &MemoryTerminology::default(),
            &NoHost,
        );
        assert!(!outcome.has_errors(), "{:#?}", outcome.issues);
        assert!(
            outcome
                .issues
                .iter()
                .any(|issue| issue.diagnostics.contains("must-support")),
            "{:#?}",
            outcome.issues
        );
    }
}
