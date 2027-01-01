//! Structured Data Capture 4.0.0 operations.
//!
//! Handlers borrow a [`Chart`] for the duration of one transaction. The FHIR
//! server supplies that chart from the open `Transaction`. Nothing here opens
//! a database or keeps a SQL transaction.

mod adaptive;
mod assemble;
mod behavior;
mod chart;
mod element;
mod evalexpr;
mod ext;
mod extract;
mod items;
mod populate;
mod repetition;
mod template;
mod validate;

use serde_json::{json, Value as Json};

pub use adaptive::next_question;
pub use assemble::assemble;
pub use behavior::apply_behavior;
pub use chart::{scope_allows, Chart, MemoryChart, NullChart};
pub use evalexpr::find_canonical;
pub use ext::client_extensions;
pub use extract::extract;
pub use populate::populate;
pub use validate::{has_errors, validate_response};

/// Drop disabled answers and validate a completed response.
/// `Ok` is the response to store. `Err` is an OperationOutcome.
pub fn prepare_completed(chart: &mut dyn Chart, response: &Json) -> Result<Json, Json> {
    if response.get("status").and_then(|value| value.as_str()) != Some("completed") {
        return Ok(response.clone());
    }
    let questionnaire = match questionnaire_of(chart, response) {
        Ok(value) => value,
        Err(message) => return Err(invalid_outcome(&message)),
    };
    let view =
        apply_behavior(chart, &questionnaire, response).map_err(|err| invalid_outcome(&err))?;
    let enabled = behavior::enabled_map(&view);
    let mut cleaned = response.clone();
    for (link_id, on) in &enabled {
        if !on {
            items::strip_link(&mut cleaned, link_id);
        }
    }
    let outcome =
        validate_response(chart, &questionnaire, &cleaned).map_err(|err| invalid_outcome(&err))?;
    if has_errors(&outcome) {
        return Err(outcome);
    }
    Ok(cleaned)
}

pub fn behavior_document(
    chart: &mut dyn Chart,
    questionnaire: &Json,
    response: &Json,
) -> Result<Json, String> {
    apply_behavior(chart, questionnaire, response)
}

fn questionnaire_of(chart: &mut dyn Chart, response: &Json) -> Result<Json, String> {
    let canonical = response
        .get("questionnaire")
        .and_then(|value| value.as_str())
        .ok_or_else(|| "QuestionnaireResponse.questionnaire is required".to_string())?;
    if let Some(id) = canonical.strip_prefix('#') {
        return response
            .get("contained")
            .and_then(|value| value.as_array())
            .and_then(|items| {
                items
                    .iter()
                    .find(|item| item.get("id").and_then(|value| value.as_str()) == Some(id))
            })
            .cloned()
            .ok_or_else(|| format!("contained questionnaire {canonical} was not found"));
    }
    evalexpr::find_canonical(chart, "Questionnaire", canonical)?
        .ok_or_else(|| format!("questionnaire {canonical} was not found"))
}

fn invalid_outcome(message: &str) -> Json {
    json!({
        "resourceType": "OperationOutcome",
        "issue": [{
            "severity": "error",
            "code": "invalid",
            "diagnostics": message
        }]
    })
}

/// Declare SDC roles, operations, and expression languages on a CapabilityStatement.
pub fn annotate_capability(statement: &mut Json) {
    statement["instantiates"] = json!([
        "http://hl7.org/fhir/uv/sdc/CapabilityStatement/sdc-form-fill-manager",
        "http://hl7.org/fhir/uv/sdc/CapabilityStatement/sdc-form-manager",
        "http://hl7.org/fhir/uv/sdc/CapabilityStatement/sdc-form-response-manager",
        "http://hl7.org/fhir/uv/sdc/CapabilityStatement/sdc-form-receiver",
        "http://hl7.org/fhir/uv/sdc/CapabilityStatement/sdc-form-archiver"
    ]);
    let Some(resources) = statement
        .pointer_mut("/rest/0/resource")
        .and_then(|value| value.as_array_mut())
    else {
        return;
    };
    for resource in resources {
        let type_name = resource
            .get("type")
            .and_then(|value| value.as_str())
            .unwrap_or("");
        match type_name {
            "Questionnaire" => {
                resource["operation"] = json!([
                    {"name": "assemble", "definition": "http://hl7.org/fhir/uv/sdc/OperationDefinition/Questionnaire-assemble"},
                    {"name": "populate", "definition": "http://hl7.org/fhir/uv/sdc/OperationDefinition/Questionnaire-populate"},
                    {"name": "next-question", "definition": "http://hl7.org/fhir/uv/sdc/OperationDefinition/Questionnaire-next-question"},
                    {"name": "behavior", "definition": "http://hl7.org/fhir/uv/sdc/OperationDefinition/Questionnaire-behavior"}
                ]);
                add_languages(resource);
            }
            "QuestionnaireResponse" => {
                resource["operation"] = json!([
                    {"name": "extract", "definition": "http://hl7.org/fhir/uv/sdc/OperationDefinition/QuestionnaireResponse-extract"}
                ]);
            }
            "Library" => add_languages(resource),
            _ => {}
        }
    }
}

fn add_languages(resource: &mut Json) {
    let languages = [
        "text/fhirpath",
        "text/cql-expression",
        "text/cql-identifier",
    ];
    let contexts = [
        "behaviorExpressionLanguage",
        "populationExpressionLanguage",
        "extractionExpressionLanguage",
    ];
    let mut extensions = Vec::new();
    for context in contexts {
        for language in languages {
            extensions.push(json!({
                "url": "http://hl7.org/fhir/uv/application-feature/StructureDefinition/feature",
                "extension": [
                    {
                        "url": "code",
                        "valueCodeableConcept": {
                            "coding": [{
                                "system": "http://hl7.org/fhir/uv/sdc/CodeSystem/temp",
                                "code": context
                            }]
                        }
                    },
                    {
                        "url": "value",
                        "valueCodeableConcept": {
                            "coding": [{
                                "system": "urn:ietf:bcp:13",
                                "code": language
                            }]
                        }
                    }
                ]
            }));
        }
    }
    resource["extension"] = json!(extensions);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn patient() -> Json {
        json!({"resourceType": "Patient", "id": "p1", "birthDate": "1980-01-02", "gender": "female"})
    }

    #[test]
    fn an_inline_cql_expression_cannot_be_elm() {
        let elm = r#"{"library": {"statements": {"def": [
            {"name": "A", "expression": {"type": "ExpressionRef", "name": "A"}}
        ]}}}"#;
        let error = crate::evalexpr::eval_text(
            &mut NullChart,
            "text/cql-expression",
            elm,
            &patient(),
            &std::collections::BTreeMap::new(),
        )
        .unwrap_err();
        assert!(error.contains("not ELM"), "{error}");
        let sum = crate::evalexpr::eval_text(
            &mut NullChart,
            "text/cql-expression",
            "1 + 2",
            &patient(),
            &std::collections::BTreeMap::new(),
        )
        .unwrap();
        assert_eq!(sum, vec![json!(3)]);
    }

    /// A number is compared by its value and written with its digits.
    #[test]
    fn a_decimal_answer_is_compared_by_value_and_keeps_its_digits() {
        let read = |text: &str| serde_json::from_str::<Json>(text).unwrap();
        let expression =
            "http://hl7.org/fhir/uv/sdc/StructureDefinition/sdc-questionnaire-calculatedExpression";
        let questionnaire = read(&format!(
            r#"{{"resourceType": "Questionnaire", "status": "active", "item": [
                {{"linkId": "temperature", "type": "decimal"}},
                {{"linkId": "dose", "type": "quantity"}},
                {{"linkId": "by-temperature", "type": "string", "enableWhen": [
                    {{"question": "temperature", "operator": "=", "answerDecimal": 38.6}}]}},
                {{"linkId": "by-dose", "type": "string", "enableWhen": [
                    {{"question": "dose", "operator": "=", "answerQuantity": {{"value": 5, "unit": "mg"}}}}]}},
                {{"linkId": "not-dose", "type": "string", "enableWhen": [
                    {{"question": "dose", "operator": "!=", "answerQuantity": {{"value": 5, "unit": "mg"}}}}]}},
                {{"linkId": "again", "type": "decimal", "extension": [{{"url": "{expression}",
                    "valueExpression": {{"language": "text/fhirpath",
                        "expression": "%resource.item.where(linkId='temperature').answer.value"}}}}]}},
                {{"linkId": "typed", "type": "decimal", "extension": [{{"url": "{expression}",
                    "valueExpression": {{"language": "text/fhirpath", "expression": "'0.010'.toDecimal()"}}}}]}}
            ]}}"#
        ));
        let response = read(
            r#"{"resourceType": "QuestionnaireResponse", "status": "in-progress", "item": [
                {"linkId": "temperature", "answer": [{"valueDecimal": 38.60}]},
                {"linkId": "dose", "answer": [{"valueQuantity": {"value": 5.00, "unit": "mg"}}]}]}"#,
        );
        let view = apply_behavior(&mut NullChart, &questionnaire, &response).unwrap();
        assert_eq!(view["enabled"]["by-temperature"], true, "{view}");
        assert_eq!(view["enabled"]["by-dose"], true, "{view}");
        assert_eq!(view["enabled"]["not-dose"], false, "{view}");
        let digits = |link_id: &str| {
            let items = view["response"]["item"].as_array().unwrap();
            let item = items.iter().find(|item| item["linkId"] == link_id);
            item.unwrap()["answer"][0]["valueDecimal"].to_string()
        };
        assert_eq!(digits("temperature"), "38.60");
        assert_eq!(digits("again"), "38.60");
        assert_eq!(digits("typed"), "0.010");

        // An option of a `choice` is a value too.
        let form = read(
            r#"{"resourceType": "Questionnaire", "id": "q", "status": "active", "item": [
                {"linkId": "dose", "type": "open-choice", "answerOption": [
                    {"valueQuantity": {"value": 5, "unit": "mg"}}]}]}"#,
        );
        let mut answered = read(
            r##"{"resourceType": "QuestionnaireResponse", "status": "completed",
                "questionnaire": "#q", "item": [{"linkId": "dose", "answer": [
                    {"valueQuantity": {"value": 5.0, "unit": "mg"}}]}]}"##,
        );
        answered["contained"] = json!([form]);
        let checked = prepare_completed(&mut MemoryChart::new(vec![]), &answered);
        assert!(checked.is_ok(), "{checked:?}");
    }

    #[test]
    fn enable_when_and_calculated_expression() {
        let questionnaire = json!({
            "resourceType": "Questionnaire",
            "status": "active",
            "item": [
                {"linkId": "gate", "type": "boolean", "text": "Continue"},
                {
                    "linkId": "detail",
                    "type": "string",
                    "text": "Detail",
                    "enableWhen": [{"question": "gate", "operator": "=", "answerBoolean": true}]
                },
                {
                    "linkId": "double",
                    "type": "integer",
                    "text": "Double",
                    "extension": [{
                        "url": "http://hl7.org/fhir/uv/sdc/StructureDefinition/sdc-questionnaire-calculatedExpression",
                        "valueExpression": {"language": "text/fhirpath", "expression": "1 + 2"}
                    }]
                }
            ]
        });
        let response = json!({
            "resourceType": "QuestionnaireResponse",
            "status": "in-progress",
            "item": [{"linkId": "gate", "answer": [{"valueBoolean": true}]}]
        });
        let view = apply_behavior(&mut NullChart, &questionnaire, &response).unwrap();
        assert_eq!(view["enabled"]["detail"], true);
        let double = view["response"]["item"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["linkId"] == "double")
            .unwrap();
        assert_eq!(double["answer"][0]["valueInteger"], 3);
        let hidden = json!({
            "resourceType": "QuestionnaireResponse",
            "status": "in-progress",
            "item": [{"linkId": "gate", "answer": [{"valueBoolean": false}]}]
        });
        let view = apply_behavior(&mut NullChart, &questionnaire, &hidden).unwrap();
        assert_eq!(view["enabled"]["detail"], false);
    }

    #[test]
    fn completed_response_requires_enabled_answers() {
        let questionnaire = json!({
            "resourceType": "Questionnaire",
            "url": "http://example.org/Questionnaire/required",
            "status": "active",
            "item": [{"linkId": "name", "type": "string", "required": true, "text": "Name"}]
        });
        let mut chart = MemoryChart::new(vec![questionnaire]);
        let missing = json!({
            "resourceType": "QuestionnaireResponse",
            "questionnaire": "http://example.org/Questionnaire/required",
            "status": "completed"
        });
        let err = prepare_completed(&mut chart, &missing).unwrap_err();
        assert_eq!(err["issue"][0]["severity"], "error");
        let present = json!({
            "resourceType": "QuestionnaireResponse",
            "questionnaire": "http://example.org/Questionnaire/required",
            "status": "completed",
            "item": [{"linkId": "name", "answer": [{"valueString": "Ada"}]}]
        });
        assert!(prepare_completed(&mut chart, &present).is_ok());
    }

    /// A sheet like a pre-visit history: `plain` is an optional group, `gated` shows when `any` is
    /// yes, `ne` when `any` is not no, and `both` (repeating) when `any` is yes and `flag` is true.
    /// Each group has a required name and an optional note.
    fn gated_sheet() -> Json {
        let group = |id: &str, extra: Json| {
            let mut item = json!({
                "linkId": id,
                "type": "group",
                "item": [
                    {"linkId": format!("{id}-name"), "type": "string", "required": true},
                    {"linkId": format!("{id}-note"), "type": "string"}
                ]
            });
            for (key, value) in extra.as_object().unwrap() {
                item[key] = value.clone();
            }
            item
        };
        let any = |operator: &str, code: &str| json!({"question": "any", "operator": operator, "answerCoding": {"system": "urn:t", "code": code}});
        json!({
            "resourceType": "Questionnaire",
            "url": "urn:probe:q",
            "version": "1",
            "status": "active",
            "item": [
                {"linkId": "any", "type": "choice", "answerOption": [
                    {"valueCoding": {"system": "urn:t", "code": "yes"}},
                    {"valueCoding": {"system": "urn:t", "code": "no"}}
                ]},
                {"linkId": "flag", "type": "boolean"},
                group("plain", json!({})),
                group("gated", json!({"enableWhen": [any("=", "yes")]})),
                group("ne", json!({"enableWhen": [any("!=", "no")]})),
                group("both", json!({
                    "repeats": true,
                    "enableBehavior": "all",
                    "enableWhen": [
                        any("=", "yes"),
                        {"question": "flag", "operator": "=", "answerBoolean": true}
                    ]
                }))
            ]
        })
    }

    /// The linkIds a completed response with `items` is refused as missing a required answer.
    fn missing_required(items: Json) -> Vec<String> {
        let mut chart = MemoryChart::new(vec![gated_sheet()]);
        let response = json!({
            "resourceType": "QuestionnaireResponse",
            "questionnaire": "urn:probe:q|1",
            "status": "completed",
            "item": items
        });
        let Err(outcome) = prepare_completed(&mut chart, &response) else {
            return Vec::new();
        };
        outcome["issue"]
            .as_array()
            .unwrap()
            .iter()
            .map(|issue| {
                assert_eq!(
                    issue["diagnostics"], "required item is missing an answer",
                    "{issue}"
                );
                let expression = issue["expression"][0].as_str().unwrap();
                expression
                    .trim_start_matches("item.where(linkId='")
                    .trim_end_matches("')")
                    .to_string()
            })
            .collect()
    }

    fn any_is(code: &str) -> Json {
        json!({"linkId": "any", "answer": [{"valueCoding": {"system": "urn:t", "code": code}}]})
    }

    fn flag_is(on: bool) -> Json {
        json!({"linkId": "flag", "answer": [{"valueBoolean": on}]})
    }

    fn note_only(group: &str) -> Json {
        json!({"linkId": group, "item": [
            {"linkId": format!("{group}-note"), "answer": [{"valueString": "n"}]}
        ]})
    }

    fn named(group: &str) -> Json {
        json!({"linkId": group, "item": [
            {"linkId": format!("{group}-name"), "answer": [{"valueString": "x"}]}
        ]})
    }

    /// R4: a required item nested in a group is asked for only when the group is present, and
    /// never when the group, or an item that contains it, is disabled by `enableWhen`.
    #[test]
    fn a_required_item_in_an_absent_or_disabled_group_is_not_required() {
        let none: Vec<String> = Vec::new();
        // An optional group left out, and every gate closed: `any` unanswered, `!=` unanswered.
        assert_eq!(missing_required(json!([])), none);
        // `any` is no: `gated` and `both` are off, and `ne` is off because `any` equals no.
        assert_eq!(missing_required(json!([any_is("no")])), none);
        // `both` needs `any` yes and `flag` true; with `flag` false it is off.
        assert_eq!(
            missing_required(json!([any_is("yes"), flag_is(false)])),
            none
        );
        // Enabled groups that are not required may still be left out.
        assert_eq!(
            missing_required(json!([any_is("yes"), flag_is(true)])),
            none
        );
        // A disabled group's answers are dropped, so a half-filled one does not count.
        assert_eq!(
            missing_required(json!([any_is("no"), note_only("gated"), note_only("ne")])),
            none
        );
        let mut chart = MemoryChart::new(vec![]);
        let view =
            apply_behavior(&mut chart, &gated_sheet(), &json!({"item": [any_is("no")]})).unwrap();
        assert_eq!(view["enabled"]["gated"], false);
        assert_eq!(
            view["enabled"]["gated-name"], false,
            "descendants of a disabled item"
        );
        assert_eq!(view["enabled"]["plain-name"], true);
    }

    #[test]
    fn a_required_item_in_a_present_and_enabled_group_is_still_required() {
        assert_eq!(
            missing_required(json!([note_only("plain")])),
            ["plain-name"]
        );
        assert_eq!(
            missing_required(json!([any_is("yes"), note_only("gated"), note_only("ne")])),
            ["gated-name", "ne-name"]
        );
        assert_eq!(
            missing_required(json!([any_is("yes"), flag_is(true), note_only("both")])),
            ["both-name"]
        );
        // Every instance of a repeating group needs its own required answer.
        assert_eq!(
            missing_required(json!([
                any_is("yes"),
                flag_is(true),
                named("both"),
                note_only("both")
            ])),
            ["both-name"]
        );
        assert_eq!(
            missing_required(json!([
                any_is("yes"),
                flag_is(true),
                named("plain"),
                named("gated"),
                named("ne"),
                named("both"),
                named("both")
            ])),
            Vec::<String>::new()
        );
    }

    /// A canonical names a Questionnaire wherever the server holds it: a package's is found by
    /// `url|version` and by `url` alone (the latest), and a stored one with the same
    /// `url|version` wins.
    #[test]
    fn a_canonical_finds_a_package_questionnaire() {
        let form = |version: &str, origin: &str| json!({"resourceType": "Questionnaire", "url": "urn:forms:history", "version": version, "title": origin});
        let mut chart = MemoryChart::new(vec![form("1.0.0", "stored")])
            .with_packages(vec![form("1.0.0", "package"), form("2.0.0", "package")]);
        let title = |chart: &mut MemoryChart, canonical: &str| {
            find_canonical(chart, "Questionnaire", canonical)
                .unwrap()
                .map(|found| {
                    format!(
                        "{} {}",
                        found["version"].as_str().unwrap(),
                        found["title"].as_str().unwrap()
                    )
                })
        };
        assert_eq!(
            title(&mut chart, "urn:forms:history|1.0.0").as_deref(),
            Some("1.0.0 stored")
        );
        assert_eq!(
            title(&mut chart, "urn:forms:history|2.0.0").as_deref(),
            Some("2.0.0 package")
        );
        assert_eq!(
            title(&mut chart, "urn:forms:history").as_deref(),
            Some("2.0.0 package")
        );
        assert_eq!(title(&mut chart, "urn:forms:history|3.0.0"), None);
        chart.scopes = Some(vec!["user/Patient.read".into()]);
        assert_eq!(
            title(&mut chart, "urn:forms:history|2.0.0"),
            None,
            "scopes apply to packages too"
        );
    }

    /// R4 `open-choice`: a Coding from the options, or free text in `valueString`. `choice`
    /// takes only its options. The same whether the Questionnaire is contained or canonical.
    #[test]
    fn open_choice_takes_free_text_and_choice_takes_only_its_options() {
        let url = "http://example.org/Questionnaire/asked";
        let asked = |kind: &str| {
            json!({
                "resourceType": "Questionnaire",
                "id": "asked",
                "url": url,
                "status": "active",
                "item": [{
                    "linkId": "followup.1", "type": kind, "text": "How often?",
                    "answerOption": [
                        {"valueString": "All the time"},
                        {"valueString": "Comes and goes"},
                        {"valueCoding": {
                            "system": "http://example.org/often", "code": "daily", "display": "Daily"
                        }}
                    ]
                }]
            })
        };
        let response = |canonical: &str, contained: Option<Json>, answer: Json| {
            let mut resource = json!({
                "resourceType": "QuestionnaireResponse",
                "questionnaire": canonical,
                "status": "completed",
                "item": [{"linkId": "followup.1", "text": "How often?", "answer": [answer]}]
            });
            if let Some(questionnaire) = contained {
                resource["contained"] = json!([questionnaire]);
            }
            resource
        };
        let free_text = json!({"valueString": "No — not all the time (comes and goes)"});
        let option_text = json!({"valueString": "Comes and goes"});
        let option_coding =
            json!({"valueCoding": {"system": "http://example.org/often", "code": "daily"}});
        // The option is identified by system and code; a display written differently is that option.
        let option_said_otherwise = json!({"valueCoding": {
            "system": "http://example.org/often", "code": "daily", "display": "Every day"
        }});
        let other_coding =
            json!({"valueCoding": {"system": "http://example.org/often", "code": "weekly"}});
        let other_system =
            json!({"valueCoding": {"system": "http://example.org/other", "code": "daily"}});
        for (kind, answer, accepted) in [
            ("open-choice", &free_text, true),
            ("open-choice", &option_text, true),
            ("open-choice", &option_coding, true),
            ("open-choice", &option_said_otherwise, true),
            ("open-choice", &other_coding, false),
            ("choice", &free_text, false),
            ("choice", &option_text, true),
            ("choice", &option_coding, true),
            ("choice", &option_said_otherwise, true),
            ("choice", &other_system, false),
        ] {
            let contained = response("#asked", Some(asked(kind)), answer.clone());
            let canonical = response(url, None, answer.clone());
            let mut chart = MemoryChart::new(vec![asked(kind)]);
            for (how, resource) in [("contained", contained), ("canonical", canonical)] {
                let outcome = prepare_completed(&mut chart, &resource);
                assert_eq!(
                    outcome.is_ok(),
                    accepted,
                    "{kind} {how} {answer}: {outcome:?}"
                );
                if let Err(outcome) = outcome {
                    assert_eq!(
                        outcome["issue"][0]["diagnostics"],
                        "answer is not an allowed option"
                    );
                }
            }
        }
    }

    /// R4 `answerOption.value[x]` is integer, date, time, string, Coding or Reference, and a
    /// `choice` item is answered with one of its options whichever type they are.
    #[test]
    fn a_choice_item_takes_options_of_every_r4_type() {
        for (option, other) in [
            (json!({"valueInteger": 5}), json!({"valueInteger": 11})),
            (
                json!({"valueDate": "2026-11-27"}),
                json!({"valueDate": "2026-11-28"}),
            ),
            (
                json!({"valueTime": "09:00:00"}),
                json!({"valueTime": "10:00:00"}),
            ),
            (
                json!({"valueReference": {"reference": "Practitioner/a"}}),
                json!({"valueReference": {"reference": "Practitioner/b"}}),
            ),
        ] {
            let questionnaire = json!({
                "resourceType": "Questionnaire",
                "id": "scale",
                "status": "active",
                "item": [{"linkId": "q", "type": "choice", "answerOption": [option.clone()]}]
            });
            for (answer, accepted) in [(&option, true), (&other, false)] {
                let response = json!({
                    "resourceType": "QuestionnaireResponse",
                    "questionnaire": "#scale",
                    "contained": [questionnaire.clone()],
                    "status": "completed",
                    "item": [{"linkId": "q", "answer": [answer]}]
                });
                let outcome = prepare_completed(&mut NullChart, &response);
                assert_eq!(outcome.is_ok(), accepted, "{answer}: {outcome:?}");
                if let Err(outcome) = outcome {
                    assert_eq!(
                        outcome["issue"][0]["diagnostics"], "answer is not an allowed option",
                        "{answer}"
                    );
                }
            }
        }
    }

    #[test]
    fn assembles_a_subquestionnaire_and_prefixes_link_ids() {
        let child = json!({
            "resourceType": "Questionnaire",
            "id": "child",
            "url": "http://example.org/Questionnaire/child",
            "status": "active",
            "item": [{"linkId": "city", "type": "string", "text": "City"}]
        });
        let parent = json!({
            "resourceType": "Questionnaire",
            "url": "http://example.org/Questionnaire/parent",
            "status": "active",
            "item": [{
                "linkId": "slot",
                "type": "display",
                "text": "Module",
                "extension": [
                    {"url": "http://hl7.org/fhir/uv/sdc/StructureDefinition/sdc-questionnaire-subQuestionnaire", "valueCanonical": "http://example.org/Questionnaire/child"},
                    {"url": "http://hl7.org/fhir/uv/sdc/StructureDefinition/sdc-questionnaire-linkIdPrefix", "valueString": "addr."}
                ]
            }]
        });
        let assembled = assemble(&mut MemoryChart::new(vec![child]), &parent).unwrap();
        assert_eq!(assembled["item"][0]["linkId"], "addr.city");
        assert_eq!(
            assembled["extension"][0]["valueCanonical"],
            "http://example.org/Questionnaire/child"
        );
    }

    #[test]
    fn populates_an_observation_and_records_provenance() {
        let questionnaire = json!({
            "resourceType": "Questionnaire",
            "url": "http://example.org/Questionnaire/weight",
            "status": "active",
            "item": [{
                "linkId": "weight",
                "type": "decimal",
                "text": "Weight",
                "code": [{"system": "http://loinc.org", "code": "29463-7"}],
                "extension": [{
                    "url": "http://hl7.org/fhir/uv/sdc/StructureDefinition/sdc-questionnaire-observationLinkPeriod",
                    "valueDuration": {"value": 1, "unit": "year", "system": "http://unitsofmeasure.org", "code": "a"}
                }]
            }]
        });
        let observation = json!({
            "resourceType": "Observation",
            "id": "w1",
            "status": "final",
            "code": {"coding": [{"system": "http://loinc.org", "code": "29463-7"}]},
            "subject": {"reference": "Patient/p1"},
            "effectiveDateTime": "2099-01-01",
            "valueQuantity": {"value": 70, "unit": "kg", "system": "http://unitsofmeasure.org", "code": "kg"}
        });
        let response = populate(
            &mut MemoryChart::new(vec![observation]),
            &questionnaire,
            &json!({"subject": "Patient/p1"}),
        )
        .unwrap();
        assert_eq!(response["item"][0]["answer"][0]["valueDecimal"], 70.0);
        assert_eq!(response["contained"][0]["entity"][0]["role"], "source");
        assert_eq!(
            response["contained"][0]["entity"][0]["what"]["reference"],
            "Observation/w1"
        );
    }

    #[test]
    fn populate_hides_observations_the_caller_cannot_read() {
        let questionnaire = json!({
            "resourceType": "Questionnaire",
            "status": "active",
            "item": [{
                "linkId": "weight",
                "type": "decimal",
                "code": [{"code": "29463-7"}],
                "extension": [{
                    "url": "http://hl7.org/fhir/uv/sdc/StructureDefinition/sdc-questionnaire-observationLinkPeriod",
                    "valueDuration": {"value": 200, "code": "a"}
                }]
            }]
        });
        let observation = json!({
            "resourceType": "Observation",
            "id": "w1",
            "code": {"coding": [{"code": "29463-7"}]},
            "subject": {"reference": "Patient/p1"},
            "effectiveDateTime": "2099-01-01",
            "valueQuantity": {"value": 70}
        });
        let mut chart = MemoryChart::new(vec![observation.clone()]);
        chart.scopes = Some(vec!["user/Patient.read".into()]);
        let response = populate(
            &mut chart,
            &questionnaire,
            &json!({"subject": "Patient/p1"}),
        )
        .unwrap();
        assert!(response.get("item").is_none());

        let mut allowed = MemoryChart::new(vec![observation]);
        allowed.scopes = Some(vec!["user/Observation.rs".into()]);
        let shown = populate(
            &mut allowed,
            &questionnaire,
            &json!({"subject": "Patient/p1"}),
        )
        .unwrap();
        assert!(shown.get("item").is_some(), "{shown}");
    }

    #[test]
    fn extracts_a_patient_name_from_a_definition() {
        let questionnaire = json!({
            "resourceType": "Questionnaire",
            "url": "http://example.org/Questionnaire/demo",
            "status": "active",
            "extension": [{
                "url": "http://hl7.org/fhir/uv/sdc/StructureDefinition/sdc-questionnaire-definitionExtract",
                "extension": [{"url": "definition", "valueCanonical": "http://hl7.org/fhir/StructureDefinition/Patient"}]
            }],
            "item": [{
                "linkId": "family",
                "type": "string",
                "definition": "http://hl7.org/fhir/StructureDefinition/Patient#Patient.name.family"
            }]
        });
        let response = json!({
            "resourceType": "QuestionnaireResponse",
            "questionnaire": "http://example.org/Questionnaire/demo",
            "status": "completed",
            "item": [{"linkId": "family", "answer": [{"valueString": "Lovelace"}]}]
        });
        let bundle = extract(&mut MemoryChart::new(vec![questionnaire]), &response).unwrap();
        assert_eq!(bundle["type"], "transaction");
        assert_eq!(bundle["entry"][0]["resource"]["name"]["family"], "Lovelace");
        assert_eq!(bundle["entry"][0]["request"]["method"], "POST");
    }

    #[test]
    fn a_versioned_canonical_names_that_version_and_a_bare_one_the_latest() {
        let url = "http://example.org/Questionnaire/versions";
        let version = |version: &str| {
            json!({"resourceType": "Questionnaire", "id": format!("v{version}"), "url": url,
                   "version": version, "status": "active"})
        };
        let other = json!({"resourceType": "Questionnaire", "id": "other",
                           "url": format!("{url}-other"), "version": "99", "status": "active"});
        let mut chart = MemoryChart::new(vec![version("2"), version("10"), version("1"), other]);
        let found = |chart: &mut MemoryChart, canonical: &str| {
            find_canonical(chart, "Questionnaire", canonical)
                .unwrap()
                .map(|row| row["id"].as_str().unwrap().to_string())
        };
        assert_eq!(
            found(&mut chart, &format!("{url}|2")).as_deref(),
            Some("v2")
        );
        assert_eq!(
            found(&mut chart, &format!("{url}|1")).as_deref(),
            Some("v1")
        );
        assert_eq!(
            found(&mut chart, url).as_deref(),
            Some("v10"),
            "10 is after 2"
        );
        assert_eq!(found(&mut chart, &format!("{url}|3")), None);

        let response = json!({
            "resourceType": "QuestionnaireResponse",
            "questionnaire": format!("{url}|3"),
            "status": "completed"
        });
        let error = extract(&mut chart, &response).unwrap_err();
        assert!(error.contains("was not found"), "{error}");
    }

    fn patient_model() -> refhir_fhirpath::Model {
        let element = |path: &str, code: &str| json!({"path": path, "type": [{"code": code}]});
        refhir_fhirpath::Model::from_definitions(&[
            json!({"name": "Patient", "snapshot": {"element": [
                {"path": "Patient"},
                element("Patient.name", "HumanName"),
                element("Patient.telecom", "ContactPoint"),
                element("Patient.birthDate", "date"),
            ]}}),
            json!({"name": "HumanName", "snapshot": {"element": [
                element("HumanName.family", "string"),
                element("HumanName.given", "string"),
            ]}}),
            json!({"name": "ContactPoint", "snapshot": {"element": [
                element("ContactPoint.system", "code"),
                element("ContactPoint.value", "string"),
            ]}}),
        ])
    }

    #[test]
    fn definition_extraction_writes_repeating_elements_as_arrays() {
        let patient = "http://hl7.org/fhir/StructureDefinition/Patient";
        let system = |code: &str| {
            json!([{
                "url": "http://hl7.org/fhir/uv/sdc/StructureDefinition/sdc-questionnaire-definitionExtractValue",
                "extension": [
                    {"url": "definition", "valueCanonical": format!("{patient}#Patient.telecom.system")},
                    {"url": "expression", "valueExpression": {"language": "text/fhirpath", "expression": format!("'{code}'")}}
                ]
            }])
        };
        let questionnaire = json!({
            "resourceType": "Questionnaire",
            "url": "http://example.org/Questionnaire/registration",
            "version": "1",
            "status": "active",
            "item": [{
                "linkId": "who",
                "type": "group",
                "extension": [{
                    "url": "http://hl7.org/fhir/uv/sdc/StructureDefinition/sdc-questionnaire-definitionExtract",
                    "extension": [{"url": "definition", "valueCanonical": patient}]
                }],
                "item": [
                    {"linkId": "first", "type": "string", "definition": format!("{patient}#Patient.name.given")},
                    {"linkId": "middle", "type": "string", "definition": format!("{patient}#Patient.name.given")},
                    {"linkId": "family", "type": "string", "definition": format!("{patient}#Patient.name.family")},
                    {"linkId": "born", "type": "date", "definition": format!("{patient}#Patient.birthDate")},
                    {"linkId": "phone", "type": "string", "definition": format!("{patient}#Patient.telecom.value"),
                     "extension": system("phone")},
                    {"linkId": "email", "type": "string", "definition": format!("{patient}#Patient.telecom.value"),
                     "extension": system("email")}
                ]
            }]
        });
        let response = json!({
            "resourceType": "QuestionnaireResponse",
            "questionnaire": "http://example.org/Questionnaire/registration|1",
            "status": "completed",
            "item": [{"linkId": "who", "item": [
                {"linkId": "first", "answer": [{"valueString": "Ada"}]},
                {"linkId": "middle", "answer": [{"valueString": "King"}]},
                {"linkId": "family", "answer": [{"valueString": "Lovelace"}]},
                {"linkId": "born", "answer": [{"valueDate": "1815-12-10"}]},
                {"linkId": "phone", "answer": [{"valueString": "+44 20 0000 0000"}]},
                {"linkId": "email", "answer": [{"valueString": "ada@example.org"}]}
            ]}]
        });
        let mut chart = MemoryChart::new(vec![questionnaire]).with_model(
            patient_model(),
            &["Patient.name", "Patient.telecom", "HumanName.given"],
        );
        let bundle = extract(&mut chart, &response).unwrap();
        assert_eq!(bundle["entry"].as_array().unwrap().len(), 1, "{bundle}");
        assert_eq!(
            bundle["entry"][0]["resource"],
            json!({
                "resourceType": "Patient",
                "name": [{"given": ["Ada", "King"], "family": "Lovelace"}],
                "birthDate": "1815-12-10",
                "telecom": [
                    {"value": "+44 20 0000 0000", "system": "phone"},
                    {"value": "ada@example.org", "system": "email"}
                ]
            })
        );
    }

    fn response_model() -> refhir_fhirpath::Model {
        let element = |path: &str, codes: &[&str]| json!({"path": path, "type": codes.iter().map(|code| json!({"code": code})).collect::<Vec<_>>()});
        refhir_fhirpath::Model::from_definitions(&[json!({
            "name": "QuestionnaireResponse",
            "snapshot": {"element": [
                {"path": "QuestionnaireResponse"},
                element("QuestionnaireResponse.item", &["BackboneElement"]),
                element("QuestionnaireResponse.item.linkId", &["string"]),
                element("QuestionnaireResponse.item.answer", &["BackboneElement"]),
                element(
                    "QuestionnaireResponse.item.answer.value[x]",
                    &["boolean", "decimal", "integer", "string", "Coding"]
                ),
                {"path": "QuestionnaireResponse.item.item", "contentReference": "#QuestionnaireResponse.item"}
            ]}
        })])
    }

    /// A PHQ-9-like total: choice answers coded "0" to "3", added up by calculatedExpression.
    /// `answer.value` is the choice element `value[x]` (FHIRPath on FHIR), on `%resource` as on
    /// the response itself, with the model and without it (the WebAssembly export has none).
    #[test]
    fn calculated_totals_read_answer_value_and_weight() {
        let option = |code: &str, weight: i64| {
            json!({
                "valueCoding": {"system": "http://example.org/phq", "code": code},
                "extension": [{"url": "http://hl7.org/fhir/StructureDefinition/ordinalValue", "valueDecimal": weight}]
            })
        };
        let options = json!([
            option("0", 0),
            option("1", 10),
            option("2", 20),
            option("3", 30)
        ]);
        let calculated = |link_id: &str, expression: &str| {
            json!({
                "linkId": link_id,
                "type": "integer",
                "extension": [{
                    "url": "http://hl7.org/fhir/uv/sdc/StructureDefinition/sdc-questionnaire-calculatedExpression",
                    "valueExpression": {"language": "text/fhirpath", "expression": expression}
                }]
            })
        };
        let questionnaire = json!({
            "resourceType": "Questionnaire",
            "status": "active",
            "item": [
                {"linkId": "q1", "type": "choice", "answerOption": options},
                {"linkId": "q2", "type": "choice", "answerOption": options},
                calculated("count", "%resource.item.where(linkId.startsWith('q')).answer.value.code.count()"),
                calculated("plus", "%resource.item.where(linkId='q1').answer.value.code.toInteger() + %resource.item.where(linkId='q2').answer.value.code.toInteger()"),
                calculated("aggregate", "%resource.item.where(linkId.startsWith('q')).answer.value.select(code.toInteger()).aggregate($this + $total, 0)"),
                calculated("focus", "item.where(linkId.startsWith('q')).answer.value.select(code.toInteger()).sum()"),
                calculated("weight", "%resource.item.where(linkId.startsWith('q')).answer.value.weight().sum()"),
                calculated("ordinal", "%resource.item.answer.value.where(code = '3').ordinal()")
            ]
        });
        let response = json!({
            "resourceType": "QuestionnaireResponse",
            "status": "in-progress",
            "item": [
                {"linkId": "q1", "answer": [{"valueCoding": {"system": "http://example.org/phq", "code": "2"}}]},
                {"linkId": "q2", "answer": [{"valueCoding": {"system": "http://example.org/phq", "code": "3"}}]}
            ]
        });
        for (label, model) in [("typed", response_model()), ("untyped", Default::default())] {
            let mut chart = MemoryChart::new(Vec::new()).with_model(model, &[]);
            let view = behavior_document(&mut chart, &questionnaire, &response).unwrap();
            let answer = |link_id: &str| {
                crate::items::answer_values(&view["response"], link_id)
                    .first()
                    .cloned()
                    .unwrap_or(Json::Null)
            };
            assert_eq!(answer("count"), json!(2), "{label}");
            assert_eq!(answer("plus"), json!(5), "{label}");
            assert_eq!(answer("aggregate"), json!(5), "{label}");
            assert_eq!(answer("focus"), json!(5), "{label}");
            assert_eq!(answer("weight"), json!(50), "{label}");
            assert_eq!(answer("ordinal"), json!(30), "{label}");
        }
    }

    #[test]
    fn structure_map_population_ignores_observation_items() {
        let map = json!({
            "resourceType": "StructureMap",
            "id": "pop",
            "url": "http://example.org/StructureMap/pop",
            "status": "active",
            "group": [{
                "name": "main",
                "input": [
                    {"name": "src", "mode": "source"},
                    {"name": "out", "type": "QuestionnaireResponse", "mode": "target"}
                ],
                "rule": [{
                    "name": "status",
                    "source": [{"context": "src", "variable": "s"}],
                    "target": [{
                        "context": "out",
                        "element": "status",
                        "transform": "copy",
                        "parameter": [{"valueString": "in-progress"}]
                    }]
                }]
            }]
        });
        let questionnaire = json!({
            "resourceType": "Questionnaire",
            "status": "active",
            "contained": [map],
            "extension": [{
                "url": "http://hl7.org/fhir/uv/sdc/StructureDefinition/sdc-questionnaire-sourceStructureMap",
                "valueCanonical": "#pop"
            }],
            "item": [{
                "linkId": "weight",
                "type": "decimal",
                "code": [{"code": "29463-7"}],
                "extension": [{
                    "url": "http://hl7.org/fhir/uv/sdc/StructureDefinition/sdc-questionnaire-observationLinkPeriod",
                    "valueDuration": {"value": 1, "code": "a"}
                }]
            }]
        });
        let observation = json!({
            "resourceType": "Observation",
            "id": "w1",
            "code": {"coding": [{"code": "29463-7"}]},
            "subject": {"reference": "Patient/p1"},
            "effectiveDateTime": "2099-01-01",
            "valueQuantity": {"value": 70}
        });
        let response = populate(
            &mut MemoryChart::new(vec![observation]),
            &questionnaire,
            &json!({"subject": "Patient/p1"}),
        )
        .unwrap();
        assert!(response.get("item").is_none());
        assert_eq!(response["status"], "in-progress");
    }

    #[test]
    fn adaptive_form_reveals_one_item_at_a_time() {
        let bank = json!({
            "resourceType": "Questionnaire",
            "id": "bank",
            "url": "http://example.org/Questionnaire/phq",
            "status": "active",
            "extension": [{
                "url": "http://hl7.org/fhir/uv/sdc/StructureDefinition/sdc-questionnaire-questionnaireAdaptive",
                "valueBoolean": true
            }],
            "item": [
                {"linkId": "q1", "type": "string", "text": "One"},
                {"linkId": "q2", "type": "string", "text": "Two"}
            ]
        });
        let mut chart = MemoryChart::new(vec![bank]);
        let start = json!({
            "resourceType": "QuestionnaireResponse",
            "questionnaire": "http://example.org/Questionnaire/phq",
            "status": "in-progress"
        });
        let first = next_question(&mut chart, &start).unwrap();
        assert_eq!(first["contained"][0]["item"][0]["linkId"], "q1");
        assert_eq!(first["status"], "in-progress");
        let mut second_input = first.clone();
        second_input["item"] = json!([{"linkId": "q1", "answer": [{"valueString": "a"}]}]);
        let second = next_question(&mut chart, &second_input).unwrap();
        assert_eq!(second["contained"][0]["item"][1]["linkId"], "q2");
        let mut done = second.clone();
        done["item"] = json!([
            {"linkId": "q1", "answer": [{"valueString": "a"}]},
            {"linkId": "q2", "answer": [{"valueString": "b"}]}
        ]);
        let finished = next_question(&mut chart, &done).unwrap();
        assert_eq!(finished["status"], "completed");
    }

    #[test]
    fn expression_population_uses_launch_context() {
        let questionnaire = json!({
            "resourceType": "Questionnaire",
            "status": "active",
            "extension": [{
                "url": "http://hl7.org/fhir/uv/sdc/StructureDefinition/sdc-questionnaire-launchContext",
                "extension": [
                    {"url": "name", "valueCoding": {"code": "patient"}},
                    {"url": "type", "valueCode": "Patient"}
                ]
            }],
            "item": [{
                "linkId": "born",
                "type": "date",
                "extension": [{
                    "url": "http://hl7.org/fhir/uv/sdc/StructureDefinition/sdc-questionnaire-initialExpression",
                    "valueExpression": {"language": "text/fhirpath", "expression": "%patient.birthDate"}
                }]
            }]
        });
        let response = populate(
            &mut MemoryChart::new(vec![patient()]),
            &questionnaire,
            &json!({"subject": "Patient/p1", "content": [patient()]}),
        )
        .unwrap();
        assert_eq!(response["item"][0]["answer"][0]["valueDate"], "1980-01-02");
        // A date that is there without a value is no answer, as one that is not there.
        let filled = |patient: Json| {
            let content = json!({"subject": "Patient/p1", "content": [patient.clone()]});
            let response = populate(
                &mut MemoryChart::new(vec![patient]),
                &questionnaire,
                &content,
            );
            response.unwrap()["item"].clone()
        };
        assert_eq!(
            filled(
                json!({"resourceType": "Patient", "id": "p1", "_birthDate": {"extension": [{
                    "url": "http://hl7.org/fhir/StructureDefinition/data-absent-reason",
                    "valueCode": "masked"
                }]}})
            ),
            filled(json!({"resourceType": "Patient", "id": "p1"}))
        );
    }

    #[test]
    fn observation_and_expression_on_one_item_is_an_error() {
        let questionnaire = json!({
            "resourceType": "Questionnaire",
            "status": "active",
            "item": [{
                "linkId": "weight",
                "type": "string",
                "code": [{"system": "http://loinc.org", "code": "29463-7"}],
                "extension": [
                    {
                        "url": "http://hl7.org/fhir/uv/sdc/StructureDefinition/sdc-questionnaire-observationLinkPeriod",
                        "valueDuration": {"value": 1, "code": "a"}
                    },
                    {
                        "url": "http://hl7.org/fhir/uv/sdc/StructureDefinition/sdc-questionnaire-initialExpression",
                        "valueExpression": {"language": "text/fhirpath", "expression": "'70'"}
                    }
                ]
            }]
        });
        let err = populate(&mut MemoryChart::new(vec![]), &questionnaire, &json!({})).unwrap_err();
        assert!(err.contains("both observation-based and expression-based"));
    }

    #[test]
    fn structure_map_translate_uses_the_chart() {
        let map = json!({
            "resourceType": "StructureMap",
            "id": "gender",
            "status": "active",
            "group": [{
                "name": "main",
                "input": [
                    {"name": "src", "mode": "source"},
                    {"name": "out", "type": "QuestionnaireResponse", "mode": "target"}
                ],
                "rule": [{
                    "name": "gender",
                    "source": [{"context": "src", "element": "entry.resource.gender", "variable": "g"}],
                    "target": [{
                        "context": "out",
                        "element": "status",
                        "transform": "translate",
                        "parameter": [
                            {"valueId": "g"},
                            {"valueString": "http://example.org/ConceptMap/gender"}
                        ]
                    }]
                }]
            }]
        });
        let questionnaire = json!({
            "resourceType": "Questionnaire",
            "status": "active",
            "contained": [map],
            "extension": [{
                "url": "http://hl7.org/fhir/uv/sdc/StructureDefinition/sdc-questionnaire-sourceStructureMap",
                "valueCanonical": "#gender"
            }]
        });
        let mut chart = MemoryChart::new(vec![]).translate_as(
            "http://example.org/ConceptMap/gender",
            "M",
            json!("completed"),
        );
        let response = populate(
            &mut chart,
            &questionnaire,
            &json!({"content": [{"resourceType": "Patient", "gender": "M"}]}),
        )
        .unwrap();
        assert_eq!(response["status"], "completed");
    }
}
