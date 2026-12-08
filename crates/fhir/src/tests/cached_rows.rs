//! What is made once and kept gives the index rows that making it afresh gives.
//!
//! Indexing a resource reads names the catalog keeps from one resource to the next: each search
//! parameter's index, the type's by-id index, and the model's steps (the type and the path of
//! each member read), which a FHIRPath node now shares rather than copies. A write in a bundle
//! reuses all of them, so a mistake in what is kept would give a later entry the rows of an
//! earlier one.

use std::collections::BTreeSet;

use refhir_fhirpath::Model;
use refhir_types::{exact_key, IndexId};
use serde_json::{json, Value};

use crate::catalog::index_keys;
use crate::extract::r4_fixtures;
use crate::resolve::TxHost;

fn resources() -> Vec<Value> {
    let mut resources = vec![
        json!({"resourceType": "Organization", "id": "o1", "name": "Hospital",
               "identifier": [{"system": "http://example.org/org", "value": "H1"}]}),
        json!({"resourceType": "Schedule", "id": "sc1", "active": true,
               "serviceType": [{"coding": [{"system": "http://example.org/service",
                                            "code": "gp"}]}],
               "actor": [{"reference": "Location/l1"}],
               "planningHorizon": {"start": "2026-12-01T00:00:00Z",
                                   "end": "2026-12-31T23:59:59Z"}}),
    ];
    for n in 0..4 {
        resources.push(json!({
            "resourceType": "Patient", "id": format!("p{n}"), "active": n % 2 == 0,
            "identifier": [{"system": "http://example.org/mrn", "value": format!("MRN-{n}")}],
            // Names that are the same but for case: a union (`|`) keeps one of them.
            "name": [{"family": format!("Okafor{n}"), "given": ["Ada"]},
                     {"family": format!("okafor{n}"), "given": ["ada"]}],
            "telecom": [{"system": "phone", "value": format!("+23480000{n}")},
                        {"system": "email", "value": format!("p{n}@example.org")}],
            "gender": if n % 2 == 0 { "female" } else { "male" },
            "birthDate": format!("19{}-01-02", 70 + n),
            "address": [{"city": "Lagos", "country": "NG", "postalCode": format!("10{n}")}],
            "managingOrganization": {"reference": "Organization/o1"}
        }));
        resources.push(json!({
            "resourceType": "Slot", "id": format!("s{n}"), "status": "free",
            "schedule": {"reference": "Schedule/sc1"},
            "serviceType": [{"coding": [{"system": "http://example.org/service", "code": "gp"}]}],
            "start": format!("2026-12-01T0{n}:00:00Z"), "end": format!("2026-12-01T0{n}:30:00Z")
        }));
    }
    resources.push(json!({
        "resourceType": "Observation", "id": "obs1", "status": "final",
        "code": {"coding": [{"system": "http://loinc.org", "code": "8867-4"}]},
        "subject": {"reference": "Patient/p0"},
        "effectivePeriod": {"start": "2026-12-01T09:00:00Z"},
        "valueQuantity": {"value": 72, "unit": "/min", "system": "http://unitsofmeasure.org",
                          "code": "/min"},
        "component": [{"code": {"coding": [{"system": "http://loinc.org", "code": "8480-6"}]},
                       "valueQuantity": {"value": 120, "system": "http://unitsofmeasure.org",
                                         "code": "mm[Hg]"}}]
    }));
    resources
}

/// The keys each once, in the order they first came, as `index_keys` gave them before it
/// stopped copying them to tell.
fn first_of_each(keys: Vec<(IndexId, Vec<u8>)>) -> Vec<(IndexId, Vec<u8>)> {
    let mut seen = BTreeSet::new();
    keys.into_iter()
        .filter(|key| seen.insert(key.clone()))
        .collect()
}

#[test]
fn index_rows_from_what_the_catalog_keeps_are_the_rows_made_afresh() {
    let harness = super::r4_ready();
    let catalog = harness.catalog.read().unwrap();
    let definitions = r4_fixtures("StructureDefinition-");
    let resources = resources();
    let mut tx = harness.db.begin();
    let host = TxHost::new(&mut tx, &catalog);
    // Every resource indexed with what the catalog keeps, in order and then the other way round,
    // so each is indexed again after the others have filled the model's steps.
    let kept = |resource: &Value| {
        let model = catalog
            .get(resource["resourceType"].as_str().unwrap())
            .unwrap();
        index_keys(catalog.path_model(), model, resource, &host).unwrap()
    };
    let first: Vec<_> = resources.iter().map(kept).collect();
    let again: Vec<_> = resources.iter().rev().map(kept).collect();
    let mut rows = 0;
    for (n, resource) in resources.iter().enumerate() {
        let type_name = resource["resourceType"].as_str().unwrap();
        let id = resource["id"].as_str().unwrap();
        let model = catalog.get(type_name).unwrap();
        // Made afresh: a model that has worked out no steps, and index names put together now.
        let fresh_model = Model::from_definitions(&definitions);
        let mut fresh = vec![(IndexId::new(format!("{type_name}/by_id")), exact_key(id))];
        for param in model.writer_params() {
            assert_eq!(param.index, model.search_index(&param.name));
            let index = IndexId::new(format!("{type_name}/{}", param.name));
            fresh.extend(
                param
                    .extractor
                    .keys(resource, id, &index, &fresh_model, &host),
            );
        }
        let fresh = first_of_each(fresh);
        assert_eq!(first[n], fresh, "{type_name}/{id}");
        assert_eq!(
            again[resources.len() - 1 - n],
            fresh,
            "{type_name}/{id} again"
        );
        rows += fresh.len();
    }
    // The comparison means something only if the resources have many rows.
    assert!(rows > 150, "{rows}");
}
