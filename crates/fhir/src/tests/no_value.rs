//! Searches over a primitive that is there with an extension and no value.
//!
//! R4 (search.html 3.1.1.4.4): "For simple data type elements, `:missing=true` will match on all
//! elements where either the underlying element is omitted or where the element is present with
//! extensions but no @value is specified". So the element is missing, and no value finds it.

use super::*;

#[test]
fn an_element_with_an_extension_and_no_value_is_missing_and_no_value_finds_it() {
    let unknown = json!({"extension": [{
        "url": "http://hl7.org/fhir/StructureDefinition/data-absent-reason",
        "valueCode": "unknown"
    }]});
    let harness = empty();
    install_package_dir(&harness.store, &harness.db, &harness.catalog, r4_dir()).unwrap();
    for resource in [
        json!({"resourceType": "Patient", "id": "marked",
            "_birthDate": unknown, "_gender": unknown, "_deceasedDateTime": unknown,
            "telecom": [{"_system": unknown, "value": "0803"}],
            "name": [{"_family": unknown, "given": [null, "James"], "_given": [unknown, null]}]}),
        json!({"resourceType": "Patient", "id": "absent",
            "telecom": [{"system": "phone", "value": "0803"}], "name": [{"given": ["James"]}]}),
        json!({"resourceType": "Patient", "id": "said",
            "birthDate": "1980-01-02", "gender": "female", "deceasedBoolean": false,
            "name": [{"family": "Ada", "given": ["Ann"]}]}),
    ] {
        apply(&harness, "Patient/create", json!({"resource": resource}));
    }
    let cases: &[(&str, &str, &[&str])] = &[
        ("birthdate:missing", "true", &["absent", "marked"]),
        ("birthdate:missing", "false", &["said"]),
        ("birthdate", "ge1900", &["said"]),
        ("gender:missing", "true", &["absent", "marked"]),
        ("gender:missing", "false", &["said"]),
        ("gender", "female", &["said"]),
        ("gender", "unknown", &[]),
        ("gender:not", "female", &["absent", "marked"]),
        ("family:missing", "true", &["absent", "marked"]),
        ("family", "unknown", &[]),
        ("given", "james", &["absent", "marked"]),
        ("telecom", "0803", &["absent", "marked"]),
        ("phone", "0803", &["absent"]),
        // R4 reads this parameter with `Patient.deceased.exists() and Patient.deceased != false`:
        // no element is `false`, and one that does not say is neither.
        ("deceased", "false", &["absent", "said"]),
        ("deceased", "true", &[]),
        ("deceased:missing", "true", &["marked"]),
        ("_sort", "birthdate", &["absent", "marked", "said"]),
    ];
    for (name, value, expected) in cases {
        let bundle = apply(&harness, "Patient/search", json!({*name: value}));
        let mut found = matched_ids(&bundle);
        found.sort();
        assert_eq!(&found, expected, "{name}={value}");
    }
}
