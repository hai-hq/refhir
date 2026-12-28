//! A search parameter shared by many types (`patient`, `date`, `code`, `identifier`) is compiled
//! for each type with only the operands of its `|` that start from that type. These tests hold
//! what it writes and reads to what the whole expression gives.

use std::collections::HashSet;

use super::*;
use crate::extract::{compile_parameter, Extractor};

/// Resolves `Type/id` to a bare resource of that type, so `where(resolve() is Patient)` reads.
struct Resolver;

impl refhir_fhirpath::Host for Resolver {
    fn resolve(&self, reference: &str) -> Result<Option<Value>, refhir_fhirpath::Error> {
        Ok(reference
            .split_once('/')
            .map(|(type_name, id)| json!({"resourceType": type_name, "id": id})))
    }
}

fn identifier() -> Value {
    json!([
        {"system": "urn:x", "value": "1"},
        {"system": "urn:x", "value": "1"},
        {"value": "2"}
    ])
}

fn code() -> Value {
    json!({"coding": [{"system": "http://loinc.org", "code": "8480-6", "display": "Systolic"}], "text": "BP"})
}

fn resources() -> Vec<Value> {
    vec![
        json!({"resourceType": "AllergyIntolerance", "id": "a1", "identifier": identifier(),
            "patient": {"reference": "Patient/p1"}, "encounter": {"reference": "Encounter/e1"},
            "code": code(), "recordedDate": "2020-01-02", "onsetDateTime": "2019-05"}),
        json!({"resourceType": "Observation", "id": "o1", "identifier": identifier(),
            "status": "final", "code": code(), "subject": {"reference": "Patient/p1"},
            "encounter": {"reference": "Encounter/e1"},
            "effectivePeriod": {"start": "2021-03-04T10:00:00Z"},
            "valueQuantity": {"value": 120, "system": "http://unitsofmeasure.org", "code": "mm[Hg]"},
            "component": [{"code": code(), "valueQuantity": {"value": 80, "code": "mm[Hg]"}}]}),
        json!({"resourceType": "Observation", "id": "o2", "status": "final", "code": code(),
            "subject": {"reference": "Group/g1"}, "effectiveDateTime": "2021-03-04"}),
        json!({"resourceType": "Condition", "id": "c1", "identifier": identifier(), "code": code(),
            "subject": {"reference": "Patient/p1"}, "encounter": {"reference": "Encounter/e1"},
            "onsetPeriod": {"end": "2020-06-01"}, "recordedDate": "2020-01-01"}),
        json!({"resourceType": "Encounter", "id": "e1", "identifier": identifier(),
            "status": "finished", "class": {"code": "AMB"}, "type": [code()],
            "subject": {"reference": "Patient/p1"},
            "period": {"start": "2020-01-01", "end": "2020-01-02"}}),
        json!({"resourceType": "Procedure", "id": "pr1", "identifier": identifier(),
            "status": "completed", "code": code(), "subject": {"reference": "Patient/p1"},
            "encounter": {"reference": "Encounter/e1"}, "performedDateTime": "2020-02-02"}),
        json!({"resourceType": "MedicationRequest", "id": "m1", "identifier": identifier(),
            "status": "active", "intent": "order", "medicationCodeableConcept": code(),
            "subject": {"reference": "Patient/p1"}, "encounter": {"reference": "Encounter/e1"},
            "authoredOn": "2020-03-03"}),
        json!({"resourceType": "DiagnosticReport", "id": "d1", "identifier": identifier(),
            "status": "final", "code": code(), "subject": {"reference": "Patient/p1"},
            "encounter": {"reference": "Encounter/e1"}, "effectiveDateTime": "2020-04-04",
            "result": [{"reference": "Observation/o1"}]}),
        json!({"resourceType": "Immunization", "id": "i1", "identifier": identifier(),
            "status": "completed", "vaccineCode": code(), "patient": {"reference": "Patient/p1"},
            "occurrenceDateTime": "2020-05-05"}),
        json!({"resourceType": "CarePlan", "id": "cp1", "identifier": identifier(),
            "status": "active", "intent": "plan", "subject": {"reference": "Patient/p1"},
            "encounter": {"reference": "Encounter/e1"}, "period": {"start": "2020-01-01"}}),
        json!({"resourceType": "Patient", "id": "p1", "identifier": identifier(),
            "name": [{"family": "Smith", "given": ["Ann"]}], "birthDate": "1970-01-01",
            "telecom": [{"system": "phone", "value": "555"}], "address": [{"city": "Leeds"}]}),
    ]
}

fn first_seen<T: Clone + std::hash::Hash + Eq>(items: Vec<T>) -> Vec<T> {
    let mut seen = HashSet::new();
    items
        .into_iter()
        .filter(|item| seen.insert(item.clone()))
        .collect()
}

#[test]
fn a_parameter_compiled_for_one_type_writes_and_reads_what_the_whole_expression_does() {
    let harness = r4();
    let catalog = harness.catalog.read().unwrap();
    let stored = harness.store.load_search_parameters().unwrap();
    let mut component_types = BTreeMap::new();
    for parameter in &stored {
        component_types
            .entry(parameter.url.clone())
            .or_insert_with(|| parameter.param_type.clone());
    }
    let model_paths = catalog.path_model();
    let mut compared = 0;
    let mut narrowed = Vec::new();
    for resource in resources() {
        let type_name = resource["resourceType"].as_str().unwrap();
        let id = resource["id"].as_str().unwrap();
        let model = catalog.get(type_name).unwrap();
        for param in &model.params {
            let definition = stored
                .iter()
                .find(|item| item.base == type_name && item.code == param.name)
                .unwrap();
            let json: Value = serde_json::from_str(&definition.json).unwrap();
            let whole = compile_parameter(&json, &component_types).unwrap();
            let name = format!("{type_name}.{}", param.name);
            let keys = |extractor: &Extractor| {
                first_seen(extractor.keys(&resource, id, &param.index, model_paths, &Resolver))
            };
            assert_eq!(keys(&param.extractor), keys(&whole), "{name}");
            let values = |extractor: &Extractor| {
                let values = extractor.indexed(&resource, model_paths, &Resolver);
                (values.first().cloned(), first_seen(values))
            };
            assert_eq!(values(&param.extractor), values(&whole), "{name}");
            assert_eq!(param.extractor.reads_world(), whole.reads_world(), "{name}");
            assert_eq!(
                param.extractor.read_paths(type_name),
                whole.read_paths(type_name),
                "{name}"
            );
            if param.extractor.union_operands() < whole.union_operands() {
                narrowed.push(name);
            }
            compared += 1;
        }
    }
    assert!(compared > 200, "{compared}");
    for name in [
        "AllergyIntolerance.patient",
        "AllergyIntolerance.date",
        "AllergyIntolerance.code",
        "AllergyIntolerance.identifier",
        "Observation.patient",
        "Observation.code",
        "Procedure.encounter",
        "Encounter.date",
        "MedicationRequest.code",
        "CarePlan.date",
        "Patient.phone",
    ] {
        assert!(narrowed.contains(&name.to_string()), "{name}: {narrowed:?}");
    }
}

#[test]
fn a_parameter_compiled_for_one_type_keeps_only_operands_that_read_from_it() {
    let harness = r4();
    let catalog = harness.catalog.read().unwrap();
    let model = catalog.get("AllergyIntolerance").unwrap();
    let patient = model.params.iter().find(|p| p.name == "patient").unwrap();
    assert_eq!(patient.extractor.union_operands(), 1);
    // The whole `patient` expression reads a referenced resource for other types.
    assert!(patient.extractor.reads_world());
    let observation = catalog.get("Observation").unwrap();
    let code = observation
        .params
        .iter()
        .find(|p| p.name == "code")
        .unwrap();
    assert_eq!(code.extractor.union_operands(), 1);
}
