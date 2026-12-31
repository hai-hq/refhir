//! $extract returns a transaction Bundle and does not write it.

use refhir_map::apply;
use serde_json::{json, Value as Json};

use crate::chart::Chart;
use crate::element::{Typed, Writer};
use crate::evalexpr::{find_canonical, into_json};
use crate::ext::{
    value_of, DEFINITION_EXTRACT, DEFINITION_VALUE, IS_SUBJECT, OBS_CATEGORY, OBS_ENTRY,
    OBS_EXTRACT, TARGET_MAP, TEMPLATE_EXTRACT, UNIT,
};
use crate::items::{answer_values, each_item};
use crate::repetition::{new_urn, Repetition};
use crate::template;

pub fn extract(chart: &mut dyn Chart, response: &Json) -> Result<Json, String> {
    let questionnaire = questionnaire_for(chart, response)?;
    if crate::ext::first_ext(&questionnaire, TARGET_MAP).is_some() {
        return extract_map(chart, &questionnaire, response);
    }
    let mut entries = Vec::new();
    extract_observation(&questionnaire, response, &mut entries);
    let root = Repetition::root(&questionnaire, response);
    extract_definition(chart, &root, &mut entries);
    let mut budget = template::MAX_ELEMENTS;
    extract_template(chart, &root, &mut entries, &mut budget)?;
    if entries.len() == 1 && entries[0].get("request").is_none() {
        if let Some(resource) = entries[0].get("resource") {
            return Ok(resource.clone());
        }
    }
    Ok(json!({
        "resourceType": "Bundle",
        "type": "transaction",
        "entry": entries
    }))
}

fn questionnaire_for(chart: &mut dyn Chart, response: &Json) -> Result<Json, String> {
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
    find_canonical(chart, "Questionnaire", canonical)?
        .ok_or_else(|| format!("questionnaire {canonical} was not found"))
}

fn extract_map(
    chart: &mut dyn Chart,
    questionnaire: &Json,
    response: &Json,
) -> Result<Json, String> {
    let canonical = crate::ext::ext_text(questionnaire, TARGET_MAP).unwrap_or_default();
    let map = if let Some(id) = canonical.strip_prefix('#') {
        questionnaire
            .get("contained")
            .and_then(|value| value.as_array())
            .and_then(|items| {
                items
                    .iter()
                    .find(|item| item.get("id").and_then(|value| value.as_str()) == Some(id))
            })
            .cloned()
            .ok_or_else(|| format!("contained map {canonical} was not found"))?
    } else {
        find_canonical(chart, "StructureMap", &canonical)?
            .ok_or_else(|| format!("StructureMap {canonical} was not found"))?
    };
    let mut result = apply(&map, response, &mut |map_url, system, code| {
        chart.translate(map_url, system, code)
    })?;
    if result.get("resourceType").and_then(|value| value.as_str()) == Some("Bundle") {
        return Ok(result);
    }
    if result.get("resourceType").is_none() {
        result["resourceType"] = json!("Bundle");
        result["type"] = json!("transaction");
    }
    Ok(result)
}

fn extract_observation(questionnaire: &Json, response: &Json, entries: &mut Vec<Json>) {
    let root = crate::ext::ext_bool(questionnaire, OBS_EXTRACT) == Some(true)
        || crate::ext::ext_text(questionnaire, OBS_EXTRACT).is_some();
    let mut subject = response
        .pointer("/subject/reference")
        .and_then(|value| value.as_str())
        .map(|value| value.to_string());
    let mut items = Vec::new();
    each_item(questionnaire, &mut |item| items.push(item.clone()));
    for item in items {
        if crate::ext::ext_bool(&item, IS_SUBJECT) == Some(true) {
            if let Some(link_id) = item.get("linkId").and_then(|value| value.as_str()) {
                if let Some(reference) = answer_values(response, link_id)
                    .first()
                    .and_then(|value| value.get("reference"))
                    .and_then(|value| value.as_str())
                {
                    subject = Some(reference.to_string());
                }
            }
        }
        let marked = crate::ext::ext_bool(&item, OBS_EXTRACT) == Some(true)
            || crate::ext::ext_text(&item, OBS_EXTRACT).is_some()
            || root;
        if !marked {
            continue;
        }
        let Some(link_id) = item.get("linkId").and_then(|value| value.as_str()) else {
            continue;
        };
        let values = answer_values(response, link_id);
        if values.is_empty() {
            continue;
        }
        let relationship = crate::ext::ext_text(&item, OBS_EXTRACT).unwrap_or_default();
        for value in values {
            let mut observation = json!({
                "resourceType": "Observation",
                "status": "final",
                "code": {"coding": item.get("code").cloned().unwrap_or(json!([]))},
                "derivedFrom": [{"reference": response_reference(response)}]
            });
            if let Some(subject) = &subject {
                observation["subject"] = json!({"reference": subject});
            }
            if let Some(encounter) = response.pointer("/encounter/reference") {
                observation["encounter"] = json!({"reference": encounter});
            }
            if let Some(authored) = response.get("authored") {
                observation["effectiveDateTime"] = authored.clone();
                observation["issued"] = authored.clone();
            }
            if let Some(author) = response.get("author") {
                observation["performer"] = json!([author]);
            }
            if let Some(based_on) = response.get("basedOn") {
                observation["basedOn"] = based_on.clone();
            }
            if let Some(part_of) = response.get("partOf") {
                observation["partOf"] = part_of.clone();
            }
            if let Some(category) = crate::ext::first_ext(&item, OBS_CATEGORY).and_then(value_of) {
                observation["category"] = json!([category]);
            }
            let item_type = item
                .get("type")
                .and_then(|kind| kind.as_str())
                .unwrap_or("string");
            observation[value_key(item_type, &item)] = quantity_or(item_type, &item, value);
            let mut entry = json!({"resource": observation, "request": {"method": "POST", "url": "Observation"}});
            if let Some(entry_ext) = crate::ext::first_ext(&item, OBS_ENTRY) {
                if let Some(full_url) = crate::ext::nested(entry_ext, "fullUrl").and_then(value_of)
                {
                    entry["fullUrl"] = full_url.clone();
                }
                if let Some(resource_id) = crate::ext::nested(entry_ext, "resourceId")
                    .and_then(value_of)
                    .and_then(|v| v.as_str())
                {
                    entry["resource"]["id"] = json!(resource_id);
                    entry["request"] =
                        json!({"method": "PUT", "url": format!("Observation/{resource_id}")});
                }
            }
            if relationship == "component" && attach_component(entries, &entry) {
                continue;
            }
            entries.push(entry);
            if relationship == "hasMember" {
                attach_member(entries);
            }
        }
    }
}

fn attach_component(entries: &mut [Json], entry: &Json) -> bool {
    let Some(parent) = entries.last_mut().and_then(|item| item.get_mut("resource")) else {
        return false;
    };
    let Some(resource) = entry.get("resource") else {
        return false;
    };
    let mut component = json!({"code": resource.get("code").cloned().unwrap_or(json!({}))});
    for (key, value) in resource.as_object().into_iter().flatten() {
        if key.starts_with("value") {
            component[key] = value.clone();
        }
    }
    if !parent
        .get("component")
        .map(|value| value.is_array())
        .unwrap_or(false)
    {
        parent["component"] = json!([]);
    }
    parent["component"].as_array_mut().unwrap().push(component);
    true
}

fn attach_member(entries: &mut [Json]) {
    if entries.len() < 2 {
        return;
    }
    let reference = entries
        .last()
        .and_then(|entry| entry.get("fullUrl").cloned())
        .or_else(|| {
            entries
                .last()
                .and_then(|entry| entry.pointer("/resource/id"))
                .and_then(|id| id.as_str())
                .map(|id| json!(format!("Observation/{id}")))
        });
    let Some(reference) = reference else {
        return;
    };
    let parent = entries.len() - 2;
    let resource = &mut entries[parent]["resource"];
    if !resource
        .get("hasMember")
        .map(|value| value.is_array())
        .unwrap_or(false)
    {
        resource["hasMember"] = json!([]);
    }
    resource["hasMember"]
        .as_array_mut()
        .unwrap()
        .push(json!({"reference": reference}));
}

fn value_key(item_type: &str, item: &Json) -> &'static str {
    if (item_type == "decimal" || item_type == "integer")
        && crate::ext::first_ext(item, UNIT).is_some()
    {
        return "valueQuantity";
    }
    match item_type {
        "boolean" => "valueBoolean",
        "decimal" => "valueDecimal",
        "integer" => "valueInteger",
        "date" => "valueDate",
        "dateTime" => "valueDateTime",
        "time" => "valueTime",
        "quantity" => "valueQuantity",
        "coding" | "choice" => "valueCodeableConcept",
        _ => "valueString",
    }
}

fn quantity_or(item_type: &str, item: &Json, value: Json) -> Json {
    if let Some(unit) = crate::ext::first_ext(item, UNIT).and_then(value_of) {
        if item_type == "decimal" || item_type == "integer" || item_type == "quantity" {
            return json!({
                "value": value.as_f64().or_else(|| value.as_i64().map(|n| n as f64)).unwrap_or(0.0),
                "unit": unit.get("display").or_else(|| unit.get("code")).cloned().unwrap_or(json!("")),
                "system": unit.get("system").cloned().unwrap_or(json!("http://unitsofmeasure.org")),
                "code": unit.get("code").cloned().unwrap_or(json!(""))
            });
        }
    }
    value
}

/// Definition-based extraction (SDC, Form Data Extraction): each repetition of an item with a
/// `definitionExtract` gives a resource, filled from that repetition alone.
fn extract_definition(chart: &mut dyn Chart, at: &Repetition, entries: &mut Vec<Json>) {
    for ext in crate::ext::extensions(at.form, DEFINITION_EXTRACT) {
        let Some(canonical) = extracted_definition(ext) else {
            continue;
        };
        let type_name = resource_type_from(canonical);
        let mut resource = json!({"resourceType": type_name});
        let profile = canonical.split('#').next().unwrap_or(canonical);
        if profile.contains("/StructureDefinition/") && !profile.ends_with(&format!("/{type_name}"))
        {
            resource["meta"] = json!({"profile": [profile]});
        }
        let mut writer = Writer {
            model: chart.path_model(),
            chart: &mut *chart,
            resource,
        };
        fill_definition(&mut writer, at, canonical);
        let resource = writer.finish();
        let entry = entry_of(chart, at, ext, resource);
        entries.push(entry);
    }
    for item in &at.items {
        extract_definition(chart, item, entries);
    }
}

fn extracted_definition(ext: &Json) -> Option<&str> {
    crate::ext::nested(ext, "definition")
        .and_then(value_of)
        .and_then(|value| value.as_str())
        .filter(|canonical| !canonical.is_empty())
}

/// Write what `at` and the items in it have for the resource that `canonical` extracts.
fn fill_definition(writer: &mut Writer, at: &Repetition, canonical: &str) {
    let definition = at.form.get("definition").and_then(|value| value.as_str());
    if let Some(path) = definition.and_then(|definition| path_in(definition, canonical)) {
        if at.form.get("type").and_then(|value| value.as_str()) == Some("group") {
            writer.open(path);
        }
        for value in at.answers() {
            writer.write(path, value);
        }
    }
    for ext in crate::ext::extensions(at.form, DEFINITION_VALUE) {
        let Some(path) =
            extracted_definition(ext).and_then(|definition| path_in(definition, canonical))
        else {
            continue;
        };
        if let Some(value) = crate::ext::nested(ext, "fixed-value").and_then(Typed::value_x) {
            writer.write(path, value);
        } else if let Some((language, expression)) = crate::ext::expression_of(ext) {
            for value in at.evaluate(writer.chart, language, expression) {
                writer.write(path, value.into());
            }
        }
    }
    for item in &at.items {
        // What is inside an item that extracts this definition again is for that resource.
        let again = crate::ext::extensions(item.form, DEFINITION_EXTRACT)
            .into_iter()
            .filter_map(extracted_definition)
            .any(|inner| same_profile(inner, canonical));
        if !again {
            fill_definition(writer, item, canonical);
        }
    }
}

/// The element path of `definition` (`.../Patient#Patient.name`), when it is of the resource that
/// `canonical` extracts.
fn path_in<'a>(definition: &'a str, canonical: &str) -> Option<&'a str> {
    let path = definition.split('#').nth(1)?;
    (!path.is_empty() && same_profile(definition, canonical)).then_some(path)
}

/// The parts of an extraction that are expressions for the same field of `Bundle.entry.request`.
const REQUEST_FIELDS: &[&str] = &["ifNoneMatch", "ifModifiedSince", "ifMatch", "ifNoneExist"];

/// The Bundle entry of a `resource` that `ext`, a `definitionExtract` or a `templateExtract`, gave
/// at `at`. Its `fullUrl` is what the extension's expression gives, or else a new uuid.
fn entry_of(chart: &mut dyn Chart, at: &Repetition, ext: &Json, mut resource: Json) -> Json {
    let mut text_of = |part: &str| {
        let (language, expression) =
            crate::ext::nested(ext, part).and_then(crate::ext::fhirpath_of)?;
        let results = at.evaluate(chart, language, expression);
        let first = results.into_iter().next().map(into_json)?;
        first
            .as_str()
            .filter(|text| !text.is_empty())
            .map(str::to_string)
    };
    if let Some(id) = text_of("resourceId") {
        resource["id"] = json!(id);
    }
    let text = |key: &str| resource.get(key).and_then(|value| value.as_str());
    let type_name = text("resourceType").unwrap_or("Resource");
    let mut request = match text("id") {
        Some(id) => json!({"method": "PUT", "url": format!("{type_name}/{id}")}),
        None => json!({"method": "POST", "url": type_name}),
    };
    for field in REQUEST_FIELDS {
        if let Some(value) = text_of(field) {
            request[*field] = json!(value);
        }
    }
    let full_url = text_of("fullUrl").unwrap_or_else(new_urn);
    json!({"fullUrl": full_url, "resource": resource, "request": request})
}

/// Template-based extraction: each repetition of an item with a `templateExtract` gives a copy of
/// the contained resource it names, filled from that repetition.
fn extract_template(
    chart: &mut dyn Chart,
    at: &Repetition,
    entries: &mut Vec<Json>,
    budget: &mut usize,
) -> Result<(), String> {
    for ext in crate::ext::extensions(at.form, TEMPLATE_EXTRACT) {
        let Some(template) = crate::ext::nested(ext, "template")
            .and_then(value_of)
            .and_then(|value| value.get("reference").or(Some(value)))
            .and_then(|value| value.as_str())
            .and_then(|reference| reference.strip_prefix('#'))
            .and_then(|id| at.contained(id))
        else {
            continue;
        };
        let mut template = template.clone();
        template.as_object_mut().map(|object| object.remove("id"));
        for resource in template::fill(chart, &template, at, budget)? {
            let entry = entry_of(chart, at, ext, resource);
            entries.push(entry);
        }
    }
    for item in &at.items {
        extract_template(chart, item, entries, budget)?;
    }
    Ok(())
}

fn resource_type_from(canonical: &str) -> String {
    let without_version = canonical.split('|').next().unwrap_or(canonical);
    let without_hash = without_version.split('#').next().unwrap_or(without_version);
    without_hash
        .rsplit('/')
        .next()
        .unwrap_or("Resource")
        .to_string()
}

fn same_profile(definition: &str, canonical: &str) -> bool {
    let left = definition.split('#').next().unwrap_or(definition);
    let right = canonical.split('#').next().unwrap_or(canonical);
    left == right || resource_type_from(left) == resource_type_from(right)
}

fn response_reference(response: &Json) -> String {
    match response.get("id").and_then(|value| value.as_str()) {
        Some(id) => format!("QuestionnaireResponse/{id}"),
        None => "QuestionnaireResponse".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chart::MemoryChart;
    use crate::ext::{ALLOCATE_ID, TEMPLATE_CONTEXT, TEMPLATE_VALUE};

    const FORM: &str = "http://example.org/Questionnaire/paper";

    fn core(type_name: &str) -> String {
        format!("http://hl7.org/fhir/StructureDefinition/{type_name}")
    }

    /// `http://hl7.org/fhir/StructureDefinition/Patient#Patient.name`, from `Patient.name`.
    fn element(path: &str) -> String {
        let type_name = path.split('.').next().unwrap();
        format!("{}#{path}", core(type_name))
    }

    fn extracts(type_name: &str) -> Json {
        json!({"url": DEFINITION_EXTRACT, "extension": [
            {"url": "definition", "valueCanonical": core(type_name)}
        ]})
    }

    fn extracts_as(type_name: &str, full_url: &str) -> Json {
        json!({"url": DEFINITION_EXTRACT, "extension": [
            {"url": "definition", "valueCanonical": core(type_name)},
            {"url": "fullUrl", "valueString": full_url}
        ]})
    }

    fn sets(path: &str, expression: &str) -> Json {
        json!({"url": DEFINITION_VALUE, "extension": [
            {"url": "definition", "valueUri": element(path)},
            {"url": "expression", "valueExpression": {"language": "text/fhirpath", "expression": expression}}
        ]})
    }

    fn allocates(name: &str) -> Json {
        json!({"url": ALLOCATE_ID, "valueString": name})
    }

    fn medicine_item() -> Json {
        json!({"linkId": "medicine", "type": "string",
               "definition": element("MedicationStatement.medicationCodeableConcept.text")})
    }

    /// A repeating group with one medicine in each entry.
    fn medicines(extension: Json) -> Json {
        json!({"linkId": "medicines", "type": "group", "repeats": true, "extension": extension,
               "item": [medicine_item()]})
    }

    fn medicine(name: &str) -> Json {
        json!({"linkId": "medicines", "item": [
            {"linkId": "medicine", "answer": [{"valueString": name}]}
        ]})
    }

    fn form(extension: Json, items: Json) -> Json {
        json!({"resourceType": "Questionnaire", "url": FORM, "status": "active",
               "title": "Paper records", "extension": extension, "item": items})
    }

    fn entries_of(questionnaire: Json, items: Json) -> Vec<Json> {
        let response = json!({
            "resourceType": "QuestionnaireResponse",
            "questionnaire": FORM,
            "status": "completed",
            "authored": "2026-12-30",
            "item": items
        });
        let bundle = extract(&mut MemoryChart::new(vec![questionnaire]), &response).unwrap();
        assert_eq!(bundle["type"], "transaction", "{bundle}");
        bundle["entry"].as_array().unwrap().clone()
    }

    fn texts(entries: &[Json]) -> Vec<&Json> {
        entries
            .iter()
            .map(|entry| &entry["resource"]["medicationCodeableConcept"]["text"])
            .collect()
    }

    /// The `fullUrl`s, which must be `urn:uuid:` and must differ.
    fn full_urls(entries: &[Json]) -> Vec<String> {
        let urls: Vec<String> = entries
            .iter()
            .map(|entry| entry["fullUrl"].as_str().expect("fullUrl").to_string())
            .collect();
        for url in &urls {
            let uuid = url.strip_prefix("urn:uuid:").expect(url);
            uuid::Uuid::parse_str(uuid).expect(url);
        }
        let unique: std::collections::BTreeSet<&String> = urls.iter().collect();
        assert_eq!(unique.len(), urls.len(), "{urls:?}");
        urls
    }

    #[test]
    fn each_repetition_of_a_group_gives_its_own_resource() {
        let entries = entries_of(
            form(
                json!([]),
                json!([medicines(json!([extracts("MedicationStatement")]))]),
            ),
            json!([medicine("Ferrous sulfate"), medicine("Amlodipine")]),
        );
        let resources: Vec<&Json> = entries.iter().map(|entry| &entry["resource"]).collect();
        assert_eq!(
            resources,
            [
                &json!({"resourceType": "MedicationStatement",
                        "medicationCodeableConcept": {"text": "Ferrous sulfate"}}),
                &json!({"resourceType": "MedicationStatement",
                        "medicationCodeableConcept": {"text": "Amlodipine"}}),
            ]
        );
        for entry in &entries {
            assert_eq!(
                entry["request"],
                json!({"method": "POST", "url": "MedicationStatement"})
            );
        }
        full_urls(&entries);
    }

    #[test]
    fn a_group_with_no_answers_gives_no_resource() {
        let questionnaire = form(
            json!([]),
            json!([medicines(json!([
                extracts("MedicationStatement"),
                sets("MedicationStatement.status", "'active'")
            ]))]),
        );
        for items in [
            json!([]),
            json!([{"linkId": "medicines"}]),
            json!([{"linkId": "medicines", "item": [{"linkId": "medicine"}]}]),
            json!([{"linkId": "medicines", "item": [{"linkId": "medicine", "answer": []}]}]),
        ] {
            let entries = entries_of(questionnaire.clone(), items.clone());
            assert!(entries.is_empty(), "{items}: {entries:?}");
        }
        let entries = entries_of(
            questionnaire,
            json!([{"linkId": "medicines"}, medicine("Amlodipine")]),
        );
        assert_eq!(texts(&entries), ["Amlodipine"]);
        assert_eq!(entries[0]["resource"]["status"], "active");
    }

    /// At the root there is always a resource, with the values the root gives it.
    #[test]
    fn the_root_gives_a_resource_with_no_answers() {
        let entries = entries_of(
            form(
                json!([extracts("Patient"), sets("Patient.active", "true")]),
                json!([{"linkId": "born", "type": "date", "definition": element("Patient.birthDate")}]),
            ),
            json!([]),
        );
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0]["resource"],
            json!({"resourceType": "Patient", "active": true})
        );
    }

    #[test]
    fn groups_of_one_type_do_not_mix() {
        let reading = |link_id: &str, code: &str| {
            json!({"linkId": link_id, "type": "group", "repeats": true, "extension": [
                       extracts("Observation"),
                       sets("Observation.code.text", &format!("'{code}'"))
                   ],
                   "item": [{"linkId": format!("{link_id}-value"), "type": "string",
                             "definition": element("Observation.valueString")}]})
        };
        let read = |link_id: &str, value: &str| {
            json!({"linkId": link_id, "item": [
                {"linkId": format!("{link_id}-value"), "answer": [{"valueString": value}]}
            ]})
        };
        let entries = entries_of(
            form(
                json!([]),
                json!([
                    reading("pressure", "Blood pressure"),
                    reading("weight", "Weight"),
                    medicines(json!([extracts("MedicationStatement")]))
                ]),
            ),
            json!([
                read("pressure", "120/80"),
                read("pressure", "118/76"),
                read("weight", "64"),
                medicine("Amlodipine")
            ]),
        );
        let resources: Vec<Json> = entries
            .iter()
            .map(|entry| entry["resource"].clone())
            .collect();
        let observation = |code: &str, value: &str| json!({"resourceType": "Observation", "code": {"text": code}, "valueString": value});
        assert_eq!(
            resources,
            [
                observation("Blood pressure", "120/80"),
                observation("Blood pressure", "118/76"),
                observation("Weight", "64"),
                json!({"resourceType": "MedicationStatement",
                       "medicationCodeableConcept": {"text": "Amlodipine"}}),
            ]
        );
    }

    /// A value named for one type is not written into another extracted around it.
    #[test]
    fn an_extracting_group_inside_another_gives_each_its_own_values() {
        let entries = entries_of(
            form(
                json!([extracts("Patient")]),
                json!([
                    {"linkId": "born", "type": "date", "definition": element("Patient.birthDate")},
                    medicines(json!([
                        extracts("MedicationStatement"),
                        sets("MedicationStatement.status", "'active'")
                    ]))
                ]),
            ),
            json!([
                {"linkId": "born", "answer": [{"valueDate": "1990-01-02"}]},
                medicine("Amlodipine")
            ]),
        );
        assert_eq!(entries.len(), 2, "{entries:?}");
        assert_eq!(
            entries[0]["resource"],
            json!({"resourceType": "Patient", "birthDate": "1990-01-02"})
        );
        assert_eq!(
            entries[1]["resource"],
            json!({"resourceType": "MedicationStatement", "status": "active",
                   "medicationCodeableConcept": {"text": "Amlodipine"}})
        );
    }

    /// SDC allows a definition once in a scope. Where a form has it twice, the inner one takes what
    /// is inside it.
    #[test]
    fn an_extracting_group_inside_one_of_the_same_type_keeps_its_values() {
        let observation = |link_id: &str, item: Json| {
            json!({"linkId": link_id, "type": "group", "extension": [extracts("Observation")],
                   "item": [{"linkId": format!("{link_id}-value"), "type": "string",
                             "definition": element("Observation.valueString")}, item]})
        };
        let entries = entries_of(
            form(
                json!([]),
                json!([observation("outer", observation("inner", json!({})))]),
            ),
            json!([{"linkId": "outer", "item": [
                {"linkId": "outer-value", "answer": [{"valueString": "a"}]},
                {"linkId": "inner", "item": [
                    {"linkId": "inner-value", "answer": [{"valueString": "b"}]}
                ]}
            ]}]),
        );
        let values: Vec<&Json> = entries
            .iter()
            .map(|entry| &entry["resource"]["valueString"])
            .collect();
        assert_eq!(values, ["a", "b"]);
    }

    /// The names SDC gives an expression of `$extract`: it is evaluated on the entry, which is
    /// `%context`, and reads the rest of the page through `%resource`.
    #[test]
    fn an_expression_reads_its_own_entry_and_the_page_through_resource() {
        let entries = entries_of(
            form(
                json!([]),
                json!([
                    {"linkId": "page-date", "type": "date"},
                    medicines(json!([
                        extracts("MedicationStatement"),
                        sets("MedicationStatement.note.text",
                             "item.where(linkId='medicine').answer.value & ' as written'"),
                        sets("MedicationStatement.dosage.text",
                             "%context.item.where(linkId='medicine').answer.value"),
                        sets("MedicationStatement.dateAsserted",
                             "%resource.item.where(linkId='page-date').answer.value"),
                        sets("MedicationStatement.category.text", "%qitem.linkId"),
                        sets("MedicationStatement.informationSource.display", "%questionnaire.title")
                    ]))
                ]),
            ),
            json!([
                {"linkId": "page-date", "answer": [{"valueDate": "2026-11-05"}]},
                medicine("Ferrous sulfate"),
                medicine("Amlodipine")
            ]),
        );
        assert_eq!(entries.len(), 2, "{entries:?}");
        for (entry, name) in entries.iter().zip(["Ferrous sulfate", "Amlodipine"]) {
            let resource = &entry["resource"];
            assert_eq!(resource["note"]["text"], format!("{name} as written"));
            assert_eq!(resource["dosage"]["text"], name);
            assert_eq!(resource["dateAsserted"], "2026-11-05");
            assert_eq!(resource["category"]["text"], "medicines");
            assert_eq!(resource["informationSource"]["display"], "Paper records");
        }
    }

    #[test]
    fn every_entry_refers_to_the_patient_through_an_id_allocated_at_the_root() {
        let entries = entries_of(
            form(
                json!([allocates("patientId")]),
                json!([
                    {"linkId": "who", "type": "group",
                     "extension": [extracts_as("Patient", "%patientId")],
                     "item": [{"linkId": "name", "type": "string",
                               "definition": element("Patient.name.text")}]},
                    medicines(json!([
                        extracts("MedicationStatement"),
                        sets("MedicationStatement.subject.reference", "%patientId")
                    ]))
                ]),
            ),
            json!([
                {"linkId": "who", "item": [{"linkId": "name", "answer": [{"valueString": "Ada"}]}]},
                medicine("Ferrous sulfate"),
                medicine("Amlodipine")
            ]),
        );
        let urls = full_urls(&entries);
        assert_eq!(urls.len(), 3);
        assert_eq!(entries[0]["resource"]["resourceType"], "Patient");
        for entry in &entries[1..] {
            assert_eq!(entry["resource"]["subject"]["reference"], urls[0]);
        }
    }

    /// An id allocated on a repeating group is new for each entry, and one id for all that the
    /// entry holds: the resources of the entry, and one around it that lists them.
    #[test]
    fn an_id_allocated_on_a_repeating_group_is_new_for_each_entry() {
        let entries = entries_of(
            form(
                json!([
                    allocates("%listId"),
                    allocates("unused"),
                    extracts_as("List", "%listId")
                ]),
                json!([medicines(json!([
                    allocates("%medicineId"),
                    allocates("%reasonId"),
                    extracts_as("MedicationStatement", "%medicineId"),
                    extracts_as("Condition", "%reasonId"),
                    sets("MedicationStatement.reasonReference.reference", "%reasonId"),
                    sets("List.entry.item.reference", "%medicineId")
                ]))]),
            ),
            json!([medicine("Ferrous sulfate"), medicine("Amlodipine")]),
        );
        let urls = full_urls(&entries);
        let types: Vec<&Json> = entries
            .iter()
            .map(|entry| &entry["resource"]["resourceType"])
            .collect();
        assert_eq!(
            types,
            [
                "List",
                "MedicationStatement",
                "Condition",
                "MedicationStatement",
                "Condition"
            ]
        );
        for (medicine, reason) in [(1, 2), (3, 4)] {
            assert_eq!(
                entries[medicine]["resource"]["reasonReference"]["reference"],
                urls[reason]
            );
        }
        assert_eq!(
            entries[0]["resource"]["entry"]["item"]["reference"],
            json!([urls[1], urls[3]])
        );
    }

    /// An expression that names nothing leaves the entry a `fullUrl` of its own, as none does.
    #[test]
    fn an_empty_full_url_is_a_new_one() {
        let entries = entries_of(
            form(
                json!([allocates("patientId")]),
                json!([medicines(json!([extracts_as(
                    "MedicationStatement",
                    "item.where(linkId='none').answer.value"
                )]))]),
            ),
            json!([medicine("Ferrous sulfate"), medicine("Amlodipine")]),
        );
        assert_eq!(full_urls(&entries).len(), 2);
    }

    /// Each answer to a repeating question that extracts is a repetition of it; the answers to
    /// one that does not are values of the resource it is in.
    #[test]
    fn each_answer_to_a_repeating_question_gives_a_resource() {
        let mut question = medicine_item();
        question["repeats"] = json!(true);
        question["extension"] = json!([
            extracts("MedicationStatement"),
            sets(
                "MedicationStatement.note.text",
                "'of ' & answer.count().toString()"
            )
        ]);
        let answers = json!([{"linkId": "medicine", "answer": [
            {"valueString": "Ferrous sulfate"}, {"valueString": "Amlodipine"}
        ]}]);
        let entries = entries_of(form(json!([]), json!([question])), answers.clone());
        assert_eq!(texts(&entries), ["Ferrous sulfate", "Amlodipine"]);
        assert_eq!(
            entries[1]["resource"]["note"]["text"], "of 1",
            "{entries:?}"
        );

        question["extension"] = json!([sets(
            "MedicationStatement.note.text",
            "'of ' & answer.count().toString()"
        )]);
        let entries = entries_of(
            form(json!([extracts("MedicationStatement")]), json!([question])),
            answers,
        );
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0]["resource"]["note"]["text"], "of 2",
            "a question is evaluated once, with all its answers"
        );
    }

    /// R4 holds the items under a question in its answer.
    #[test]
    fn items_under_an_answer_belong_to_it() {
        let mut group = medicines(json!([extracts("MedicationStatement")]));
        group["item"][0]["item"] = json!([
            {"linkId": "dose", "type": "string", "definition": element("MedicationStatement.dosage.text")}
        ]);
        let entry = |name: &str, dose: &str| {
            json!({"linkId": "medicines", "item": [{"linkId": "medicine", "answer": [
                {"valueString": name, "item": [{"linkId": "dose", "answer": [{"valueString": dose}]}]}
            ]}]})
        };
        let entries = entries_of(
            form(json!([]), json!([group])),
            json!([
                entry("Ferrous sulfate", "200 mg"),
                entry("Amlodipine", "5 mg")
            ]),
        );
        assert_eq!(texts(&entries), ["Ferrous sulfate", "Amlodipine"]);
        assert_eq!(entries[0]["resource"]["dosage"]["text"], "200 mg");
        assert_eq!(entries[1]["resource"]["dosage"]["text"], "5 mg");
    }

    #[test]
    fn a_template_gives_a_resource_for_each_entry() {
        let from = |expression: &str| {
            json!({"extension": [{"url": TEMPLATE_VALUE, "valueExpression": {
                "language": "text/fhirpath", "expression": expression
            }}]})
        };
        let template = |full_url: Option<&str>| {
            let mut parts =
                vec![json!({"url": "template", "valueReference": {"reference": "#medicine"}})];
            parts.extend(full_url.map(|text| json!({"url": "fullUrl", "valueString": text})));
            json!({"url": TEMPLATE_EXTRACT, "extension": parts})
        };
        let questionnaire = |extension: Json| {
            let mut questionnaire = form(
                json!([allocates("patientId")]),
                json!([
                    {"linkId": "patient", "type": "reference"},
                    {"linkId": "medicines", "type": "group", "repeats": true, "extension": extension,
                     "item": [{"linkId": "code", "type": "choice"}]}
                ]),
            );
            questionnaire["contained"] = json!([{
                "resourceType": "MedicationStatement",
                "id": "medicine",
                "status": "active",
                "medicationCodeableConcept": {
                    "coding": [from("item.where(linkId='code').answer.value")]
                },
                "subject": from("%resource.item.where(linkId='patient').answer.value")
            }]);
            questionnaire
        };
        let coded = |code: &str| {
            json!({"linkId": "medicines", "item": [
                {"linkId": "code", "answer": [{"valueCoding": {"code": code}}]}
            ]})
        };
        let patient = json!({"linkId": "patient",
                             "answer": [{"valueReference": {"reference": "Patient/p1"}}]});
        let entries = entries_of(
            questionnaire(json!([template(None)])),
            json!([patient, coded("iron"), coded("amlodipine")]),
        );
        let resources: Vec<&Json> = entries.iter().map(|entry| &entry["resource"]).collect();
        let statement = |code: &str| {
            json!({"resourceType": "MedicationStatement", "status": "active",
                   "medicationCodeableConcept": {"coding": [{"code": code}]},
                   "subject": {"reference": "Patient/p1"}})
        };
        assert_eq!(resources, [&statement("iron"), &statement("amlodipine")]);
        full_urls(&entries);

        // An id allocated on the group is the entry's own.
        let entries = entries_of(
            questionnaire(json!([
                allocates("medicineId"),
                template(Some("%medicineId"))
            ])),
            json!([patient, coded("iron"), coded("amlodipine")]),
        );
        assert_eq!(full_urls(&entries).len(), 2);

        let entries = entries_of(questionnaire(json!([template(None)])), json!([patient]));
        assert!(entries.is_empty(), "{entries:?}");
    }

    fn fixed(path: &str, key: &str, value: Json) -> Json {
        json!({"url": DEFINITION_VALUE, "extension": [
            {"url": "definition", "valueUri": element(path)},
            {"url": "fixed-value", key: value}
        ]})
    }

    /// The definitions these forms write to, and what repeats in them.
    fn typed_chart(questionnaire: Json) -> MemoryChart {
        let definition = |name: &str, elements: &[(&str, &[&str])]| {
            let mut snapshot = vec![json!({"path": name})];
            for (path, types) in elements {
                let types: Vec<Json> = types.iter().map(|code| json!({"code": code})).collect();
                snapshot.push(json!({"path": format!("{name}.{path}"), "type": types}));
            }
            json!({"name": name, "snapshot": {"element": snapshot}})
        };
        let model = refhir_fhirpath::Model::from_definitions(&[
            definition(
                "Patient",
                &[
                    ("name", &["HumanName"]),
                    ("identifier", &["Identifier"]),
                    ("telecom", &["ContactPoint"]),
                    ("contact", &["BackboneElement"]),
                    ("contact.gender", &["code"]),
                    ("gender", &["code"]),
                    ("birthDate", &["date"]),
                    ("maritalStatus", &["CodeableConcept"]),
                    ("managingOrganization", &["Reference"]),
                ],
            ),
            definition(
                "Observation",
                &[
                    ("status", &["code"]),
                    ("code", &["CodeableConcept"]),
                    ("subject", &["Reference"]),
                    ("effective[x]", &["dateTime", "Period"]),
                    (
                        "value[x]",
                        &[
                            "Quantity",
                            "CodeableConcept",
                            "string",
                            "boolean",
                            "dateTime",
                        ],
                    ),
                    ("derivedFrom", &["Reference"]),
                ],
            ),
            definition(
                "MedicationStatement",
                &[
                    ("status", &["code"]),
                    ("medication[x]", &["CodeableConcept", "Reference"]),
                    ("subject", &["Reference"]),
                ],
            ),
            definition(
                "HumanName",
                &[
                    ("text", &["string"]),
                    ("family", &["string"]),
                    ("given", &["string"]),
                ],
            ),
            definition(
                "Identifier",
                &[
                    ("type", &["CodeableConcept"]),
                    ("system", &["uri"]),
                    ("value", &["string"]),
                ],
            ),
            definition(
                "ContactPoint",
                &[("system", &["code"]), ("value", &["string"])],
            ),
            definition(
                "CodeableConcept",
                &[("coding", &["Coding"]), ("text", &["string"])],
            ),
            definition(
                "Coding",
                &[
                    ("system", &["uri"]),
                    ("code", &["code"]),
                    ("display", &["string"]),
                ],
            ),
            definition(
                "Quantity",
                &[("value", &["decimal"]), ("unit", &["string"])],
            ),
            definition("Reference", &[("reference", &["string"])]),
        ]);
        MemoryChart::new(vec![questionnaire]).with_model(
            model,
            &[
                "Patient.name",
                "Patient.identifier",
                "Patient.telecom",
                "Patient.contact",
                "Observation.derivedFrom",
                "HumanName.given",
                "CodeableConcept.coding",
            ],
        )
    }

    fn typed_entries(questionnaire: Json, items: Json) -> Vec<Json> {
        let response = json!({
            "resourceType": "QuestionnaireResponse",
            "id": "page-1",
            "questionnaire": FORM,
            "status": "completed",
            "authored": "2026-12-30T10:00:00Z",
            "item": items
        });
        let bundle = extract(&mut typed_chart(questionnaire), &response).unwrap();
        bundle["entry"].as_array().unwrap().clone()
    }

    fn answered(link_id: &str, key: &str, value: Json) -> Json {
        json!({"linkId": link_id, "answer": [{key: value}]})
    }

    #[test]
    fn fixed_values_go_with_the_answer_they_are_on() {
        let questionnaire = form(
            json!([extracts("Patient")]),
            json!([
                {"linkId": "hospital", "type": "string",
                 "definition": element("Patient.identifier.value"),
                 "extension": [
                     fixed("Patient.identifier.type", "valueCodeableConcept", json!({"text": "Hospital number"})),
                     fixed("Patient.identifier.system", "valueUri", json!("http://example.org/hospital"))
                 ]},
                {"linkId": "clinic", "type": "string",
                 "definition": element("Patient.identifier.value"),
                 "extension": [
                     fixed("Patient.identifier.system", "valueUri", json!("http://example.org/clinic"))
                 ]}
            ]),
        );
        let entries = typed_entries(
            questionnaire.clone(),
            json!([
                answered("hospital", "valueString", json!("H1")),
                answered("clinic", "valueString", json!("C1"))
            ]),
        );
        assert_eq!(
            entries[0]["resource"],
            json!({"resourceType": "Patient", "identifier": [
                {"value": "H1", "type": {"text": "Hospital number"}, "system": "http://example.org/hospital"},
                {"value": "C1", "system": "http://example.org/clinic"}
            ]})
        );
        let entries = typed_entries(questionnaire, json!([]));
        assert_eq!(entries[0]["resource"], json!({"resourceType": "Patient"}));
    }

    /// Nothing in one name is written again for the next, so only the group tells them apart.
    #[test]
    fn a_group_with_a_definition_keeps_its_repetitions_apart() {
        let questionnaire = form(
            json!([extracts("Patient")]),
            json!([{
                "linkId": "name", "type": "group", "repeats": true,
                "definition": element("Patient.name"),
                "item": [
                    {"linkId": "given", "type": "string", "definition": element("Patient.name.given")},
                    {"linkId": "family", "type": "string", "definition": element("Patient.name.family")}
                ]
            }]),
        );
        let entries = typed_entries(
            questionnaire,
            json!([
                {"linkId": "name", "item": [answered("given", "valueString", json!("Ada"))]},
                {"linkId": "name", "item": [answered("family", "valueString", json!("Byron"))]},
                {"linkId": "name", "item": [answered("given", "valueString", json!("Augusta"))]}
            ]),
        );
        assert_eq!(
            entries[0]["resource"]["name"],
            json!([{"given": ["Ada"]}, {"family": "Byron"}, {"given": ["Augusta"]}])
        );
    }

    /// The `name` group of the guide's Complex Definition Extract.
    #[test]
    fn a_group_with_a_definition_is_a_new_element_for_each_repetition() {
        let questionnaire = form(
            json!([extracts("Patient")]),
            json!([{
                "linkId": "name", "type": "group", "repeats": true,
                "definition": element("Patient.name"),
                "extension": [sets(
                    "Patient.name.text",
                    "item.where(linkId='given' or linkId='family').answer.value.join(' ')"
                )],
                "item": [
                    {"linkId": "given", "type": "string", "repeats": true,
                     "definition": element("Patient.name.given")},
                    {"linkId": "family", "type": "string", "definition": element("Patient.name.family")},
                    {"linkId": "remark", "type": "string"}
                ]
            }]),
        );
        let given = |names: &[&str]| {
            let answers: Vec<Json> = names
                .iter()
                .map(|name| json!({"valueString": name}))
                .collect();
            json!({"linkId": "given", "answer": answers})
        };
        let entries = typed_entries(
            questionnaire,
            json!([
                {"linkId": "name", "item": [
                    given(&["Ada", "Augusta"]), answered("family", "valueString", json!("Lovelace"))
                ]},
                {"linkId": "name", "item": [answered("remark", "valueString", json!("illegible"))]},
                {"linkId": "name", "item": [given(&["Ada"])]}
            ]),
        );
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0]["resource"]["name"],
            json!([
                {"text": "Ada Augusta Lovelace", "given": ["Ada", "Augusta"], "family": "Lovelace"},
                {"text": "Ada", "given": ["Ada"]}
            ]),
            "an entry with nothing for the name leaves no empty one"
        );
    }

    /// A question has fewer types than an element, so an answer is written as the element has it.
    #[test]
    fn an_answer_is_written_as_the_type_of_its_element() {
        let coding = json!({"system": "http://example.org", "code": "female", "display": "Female"});
        let concept = json!({"coding": [coding]});
        for (path, key, value, member, expected) in [
            (
                "Patient.gender",
                "valueCoding",
                &coding,
                "gender",
                json!("female"),
            ),
            // The same inside a data type and a backbone element.
            (
                "Patient.telecom.system",
                "valueCoding",
                &coding,
                "telecom",
                json!([{"system": "female"}]),
            ),
            (
                "Patient.contact.gender",
                "valueCoding",
                &coding,
                "contact",
                json!([{"gender": "female"}]),
            ),
            (
                "Patient.identifier.system",
                "valueCoding",
                &coding,
                "identifier",
                json!([{"system": "female"}]),
            ),
            (
                "Patient.maritalStatus",
                "valueCoding",
                &coding,
                "maritalStatus",
                concept.clone(),
            ),
            (
                "Patient.maritalStatus.coding",
                "valueCoding",
                &coding,
                "maritalStatus",
                concept.clone(),
            ),
            (
                "Patient.maritalStatus.text",
                "valueCoding",
                &coding,
                "maritalStatus",
                json!({"text": "Female"}),
            ),
            (
                "Patient.maritalStatus",
                "valueString",
                &json!("Married"),
                "maritalStatus",
                json!({"text": "Married"}),
            ),
            (
                "Patient.birthDate",
                "valueDateTime",
                &json!("1990-01-02T10:00:00Z"),
                "birthDate",
                json!("1990-01-02"),
            ),
            (
                "Patient.managingOrganization",
                "valueString",
                &json!("Organization/1"),
                "managingOrganization",
                json!({"reference": "Organization/1"}),
            ),
            // A choice element takes the type of the answer, or one it can be written as.
            (
                "Observation.value",
                "valueBoolean",
                &json!(true),
                "valueBoolean",
                json!(true),
            ),
            (
                "Observation.value[x]",
                "valueString",
                &json!("clear"),
                "valueString",
                json!("clear"),
            ),
            (
                "Observation.value[x]",
                "valueCoding",
                &coding,
                "valueCodeableConcept",
                concept.clone(),
            ),
            (
                "Observation.value",
                "valueDecimal",
                &json!(64.5),
                "valueQuantity",
                json!({"value": 64.5}),
            ),
            (
                "Observation.effective[x]",
                "valueDate",
                &json!("2026-11-05"),
                "effectiveDateTime",
                json!("2026-11-05"),
            ),
            (
                "MedicationStatement.medication",
                "valueString",
                &json!("Iron"),
                "medicationCodeableConcept",
                json!({"text": "Iron"}),
            ),
            // An allocated id is a reference to the entry that has it.
            (
                "MedicationStatement.medication",
                "valueString",
                &json!("urn:uuid:0d6b1a5e-5c0b-4c39-8a10-6a3f3f0c7d11"),
                "medicationReference",
                json!({"reference": "urn:uuid:0d6b1a5e-5c0b-4c39-8a10-6a3f3f0c7d11"}),
            ),
            // A type named in the path, both ways SDC writes it.
            (
                "Observation.value[x]:valueQuantity.value",
                "valueDecimal",
                &json!(64.5),
                "valueQuantity",
                json!({"value": 64.5}),
            ),
            (
                "Observation.valueQuantity.value",
                "valueInteger",
                &json!(64),
                "valueQuantity",
                json!({"value": 64}),
            ),
            (
                "Observation.valueCodeableConcept.coding",
                "valueCoding",
                &coding,
                "valueCodeableConcept",
                concept.clone(),
            ),
            // Only one of the types of `medication[x]` has a `text`.
            (
                "MedicationStatement.medication.text",
                "valueString",
                &json!("Iron"),
                "medicationCodeableConcept",
                json!({"text": "Iron"}),
            ),
            // A slice is an element of the same name.
            (
                "Patient.identifier:hospital.value",
                "valueString",
                &json!("H1"),
                "identifier",
                json!([{"value": "H1"}]),
            ),
            // With no way to write it, the answer stays as it is, for the validator to refuse.
            (
                "Observation.valueQuantity.value",
                "valueString",
                &json!("sixty"),
                "valueQuantity",
                json!({"value": "sixty"}),
            ),
        ] {
            let resource =
                json!({"resourceType": path.split('.').next().unwrap(), member: expected});
            let [answer, computed] = written(path, key, value);
            assert_eq!(answer, resource, "{path} from {key}");
            assert_eq!(computed, resource, "{path} from an expression, {key}");
        }
    }

    /// The resource that one answer gives, written by the `definition` of its question and by an
    /// expression.
    fn written(path: &str, key: &str, value: &Json) -> [Json; 2] {
        let extraction = extracts(path.split('.').next().unwrap());
        [
            json!({"linkId": "q", "type": "string", "definition": element(path),
                   "extension": [extraction]}),
            json!({"linkId": "q", "type": "string",
                   "extension": [extraction, sets(path, "answer.value")]}),
        ]
        .map(|item| {
            let entries = typed_entries(
                form(json!([]), json!([item])),
                json!([answered("q", key, value.clone())]),
            );
            entries[0]["resource"].clone()
        })
    }

    /// The display of an option is not a code, so an option without a code gives none.
    #[test]
    fn a_coding_without_a_code_writes_no_code() {
        let coding = json!({"system": "http://example.org", "display": "Not on the list"});
        for (path, expected) in [
            ("Patient.gender", json!({"resourceType": "Patient"})),
            ("Patient.telecom.system", json!({"resourceType": "Patient"})),
            ("Patient.contact.gender", json!({"resourceType": "Patient"})),
            (
                "Patient.identifier.system",
                json!({"resourceType": "Patient"}),
            ),
            (
                "Patient.maritalStatus",
                json!({"resourceType": "Patient", "maritalStatus": {"coding": [coding]}}),
            ),
            (
                "Patient.maritalStatus.text",
                json!({"resourceType": "Patient", "maritalStatus": {"text": "Not on the list"}}),
            ),
        ] {
            assert_eq!(
                written(path, "valueCoding", &coding),
                [expected.clone(), expected],
                "{path}"
            );
        }
    }

    /// A phone number whose kind has no code is still one ContactPoint, with what it does have.
    #[test]
    fn a_missing_code_leaves_the_rest_of_its_element() {
        let entries = typed_entries(
            form(
                json!([extracts("Patient")]),
                json!([
                    {"linkId": "kind", "type": "choice", "definition": element("Patient.telecom.system")},
                    {"linkId": "number", "type": "string", "definition": element("Patient.telecom.value")}
                ]),
            ),
            json!([
                answered("kind", "valueCoding", json!({"display": "Pigeon"})),
                answered("number", "valueString", json!("555"))
            ]),
        );
        assert_eq!(
            entries[0]["resource"],
            json!({"resourceType": "Patient", "telecom": [{"value": "555"}]})
        );
    }

    #[test]
    fn a_choice_element_holds_one_value() {
        let entries = typed_entries(
            form(
                json!([extracts("Observation")]),
                json!([
                    {"linkId": "a", "type": "decimal", "definition": element("Observation.value")},
                    {"linkId": "b", "type": "string", "definition": element("Observation.value")}
                ]),
            ),
            json!([
                answered("a", "valueDecimal", json!(1.5)),
                answered("b", "valueString", json!("x"))
            ]),
        );
        assert_eq!(
            entries[0]["resource"],
            json!({"resourceType": "Observation", "valueQuantity": {"value": 1.5}})
        );
    }

    #[test]
    fn the_request_has_what_the_extension_gives() {
        let mut extraction = extracts("Patient");
        for (part, expression) in [
            (
                "ifNoneExist",
                "'identifier=' & item.where(linkId='number').answer.value",
            ),
            ("ifNoneMatch", "item.where(linkId='none').answer.value"),
            ("ifMatch", "'W/\"3\"'"),
            ("ifModifiedSince", "%resource.authored"),
        ] {
            extraction["extension"]
                .as_array_mut()
                .unwrap()
                .push(json!({"url": part, "valueString": expression}));
        }
        let entries = typed_entries(
            form(
                json!([extraction]),
                json!([{"linkId": "number", "type": "string"}]),
            ),
            json!([answered("number", "valueString", json!("H1"))]),
        );
        assert_eq!(
            entries[0]["request"],
            json!({"method": "POST", "url": "Patient", "ifNoneExist": "identifier=H1",
                   "ifMatch": "W/\"3\"", "ifModifiedSince": "2026-12-30T10:00:00Z"})
        );
    }

    fn from(expression: &str) -> Json {
        json!({"extension": [{"url": TEMPLATE_VALUE, "valueString": expression}]})
    }

    fn within(expression: &str) -> Json {
        json!({"url": TEMPLATE_CONTEXT, "valueString": expression})
    }

    fn template(id: &str, parts: &[(&str, &str)]) -> Json {
        let mut extension =
            vec![json!({"url": "template", "valueReference": {"reference": format!("#{id}")}})];
        extension.extend(
            parts
                .iter()
                .map(|(part, expression)| json!({"url": part, "valueString": expression})),
        );
        json!({"url": TEMPLATE_EXTRACT, "extension": extension})
    }

    /// The shapes of the guide's Complex Template Extract: a context that repeats an element and
    /// one that removes it, primitives filled beside their value, and an allocated id.
    #[test]
    fn a_template_is_filled_as_the_guide_shows() {
        let mut questionnaire = form(
            json!([allocates("NewPatientId")]),
            json!([
                {"linkId": "patient", "type": "group",
                 "extension": [template("patTemplate", &[("fullUrl", "%NewPatientId")])],
                 "item": [
                     {"linkId": "name", "type": "group", "repeats": true, "item": [
                         {"linkId": "given", "type": "string", "repeats": true},
                         {"linkId": "family", "type": "string"}
                     ]},
                     {"linkId": "gender", "type": "choice"},
                     {"linkId": "ihi", "type": "string"},
                     {"linkId": "phone", "type": "string"}
                 ]},
                {"linkId": "weight", "type": "decimal", "extension": [template("obsTemplate", &[])]}
            ]),
        );
        questionnaire["contained"] = json!([
            {
                "resourceType": "Patient",
                "id": "patTemplate",
                "identifier": [{
                    "extension": [within("item.where(linkId = 'ihi').answer.value")],
                    "type": {"text": "National Identifier (IHI)"},
                    "system": "http://example.org/nhio",
                    "_value": from("first()")
                }],
                "name": [{
                    "extension": [within("item.where(linkId = 'name')")],
                    "_text": from("item.where(linkId='given' or linkId='family').answer.value.join(' ')"),
                    "_family": from("item.where(linkId = 'family').answer.value.first()"),
                    "_given": [from("item.where(linkId = 'given').answer.value")]
                }],
                "telecom": [
                    {
                        "extension": [within("item.where(linkId = 'phone').answer.value")],
                        "system": "phone",
                        "_value": from("$this")
                    },
                    {"system": "url", "value": "https://example.org"}
                ],
                "gender": "unknown",
                "_gender": from("item.where(linkId = 'gender').answer.value.first().code")
            },
            {
                "resourceType": "Observation",
                "id": "obsTemplate",
                "status": "final",
                "code": {"coding": [{"system": "http://loinc.org", "code": "29463-7"}]},
                "subject": from("%NewPatientId"),
                "effectiveDateTime": "1900-01-01",
                "_effectiveDateTime": from("%resource.authored"),
                "valueQuantity": {"_value": from("answer.value"), "unit": "kg"},
                "derivedFrom": [{
                    "extension": [within("%resource.id")],
                    "_reference": from("'QuestionnaireResponse/' + %resource.id")
                }]
            }
        ]);
        let name = |given: &[&str], family: &str| {
            let answers: Vec<Json> = given
                .iter()
                .map(|name| json!({"valueString": name}))
                .collect();
            json!({"linkId": "name", "item": [
                {"linkId": "given", "answer": answers}, answered("family", "valueString", json!(family))
            ]})
        };
        let entries = typed_entries(
            questionnaire.clone(),
            json!([
                {"linkId": "patient", "item": [
                    name(&["Ada", "Augusta"], "Lovelace"),
                    name(&["Ada"], "Byron"),
                    answered("gender", "valueCoding", json!({"code": "female"})),
                    answered("phone", "valueString", json!("555"))
                ]},
                answered("weight", "valueDecimal", json!(64.5))
            ]),
        );
        let urls = full_urls(&entries);
        assert_eq!(
            entries[0]["resource"],
            json!({
                "resourceType": "Patient",
                "name": [
                    {"text": "Ada Augusta Lovelace", "family": "Lovelace", "given": ["Ada", "Augusta"]},
                    {"text": "Ada Byron", "family": "Byron", "given": ["Ada"]}
                ],
                "telecom": [
                    {"system": "phone", "value": "555"},
                    {"system": "url", "value": "https://example.org"}
                ],
                "gender": "female"
            })
        );
        assert_eq!(
            entries[1]["resource"],
            json!({
                "resourceType": "Observation",
                "status": "final",
                "code": {"coding": [{"system": "http://loinc.org", "code": "29463-7"}]},
                "subject": {"reference": urls[0]},
                "effectiveDateTime": "2026-12-30T10:00:00Z",
                "valueQuantity": {"value": 64.5, "unit": "kg"},
                "derivedFrom": [{"reference": "QuestionnaireResponse/page-1"}]
            })
        );

        // With no answer, what was to be filled is gone and the rest stays.
        let entries = typed_entries(
            questionnaire,
            json!([{"linkId": "patient", "item": [answered("ihi", "valueString", json!("8003"))]}]),
        );
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0]["resource"],
            json!({
                "resourceType": "Patient",
                "identifier": [{"type": {"text": "National Identifier (IHI)"},
                                "system": "http://example.org/nhio", "value": "8003"}],
                "telecom": [{"system": "url", "value": "https://example.org"}]
            })
        );
    }

    #[test]
    fn a_template_takes_a_resource_id_a_named_context_and_keeps_other_extensions() {
        let mut questionnaire = form(
            json!([template(
                "t",
                &[("resourceId", "item.where(linkId='id').answer.value")]
            )]),
            json!([{"linkId": "id", "type": "string"}, {"linkId": "phone", "type": "string"}]),
        );
        let absent = json!({"url": "http://hl7.org/fhir/StructureDefinition/data-absent-reason",
                            "valueCode": "unknown"});
        questionnaire["contained"] = json!([{
            "resourceType": "Patient",
            "id": "t",
            "_birthDate": {"extension": [absent]},
            "gender": "unknown",
            "_gender": {"extension": [
                {"url": TEMPLATE_VALUE, "valueString": "'female'"},
                {"url": "http://example.org/checked", "valueBoolean": true}
            ]},
            "name": [{
                "_family": from("'Lovelace' | 'King'"),
                "_given": [from("'Ada'"), {"extension": [absent]}]
            }],
            "telecom": [{
                "extension": [
                    {"url": TEMPLATE_CONTEXT, "valueExpression": {
                        "name": "phone", "language": "text/fhirpath",
                        "expression": "item.where(linkId='phone')"
                    }},
                    {"url": "http://example.org/checked", "_valueString": from("%phone.linkId")}
                ],
                "_value": from("%phone.answer.value & ' or ' & answer.value")
            }]
        }]);
        let entries = typed_entries(
            questionnaire,
            json!([
                answered("id", "valueString", json!("p1")),
                answered("phone", "valueString", json!("555"))
            ]),
        );
        assert_eq!(
            entries[0]["request"],
            json!({"method": "PUT", "url": "Patient/p1"})
        );
        assert_eq!(
            entries[0]["resource"],
            json!({
                "resourceType": "Patient",
                "id": "p1",
                "_birthDate": {"extension": [absent]},
                "gender": "female",
                "_gender": {"extension": [
                    {"url": "http://example.org/checked", "valueBoolean": true}
                ]},
                "name": [{
                    "family": "Lovelace",
                    "given": ["Ada", null],
                    "_given": [null, {"extension": [absent]}]
                }],
                "telecom": [{
                    "extension": [{"url": "http://example.org/checked", "valueString": "phone"}],
                    "value": "555 or 555"
                }]
            })
        );
    }

    /// Contexts inside contexts multiply, so what one `$extract` makes is limited.
    #[test]
    fn templates_make_a_limited_number_of_elements() {
        let ten = "1 | 2 | 3 | 4 | 5 | 6 | 7 | 8 | 9 | 10";
        for (depth, innermost) in [
            (7, json!({"text": "x"})),
            // The results of a value count as well.
            (4, json!({"_given": [from(ten)]})),
        ] {
            let mut nested = innermost;
            for _ in 0..depth {
                nested = json!({"extension": [within(ten)], "contact": [nested]});
            }
            let mut questionnaire = form(json!([template("t", &[])]), json!([]));
            questionnaire["contained"] =
                json!([{"resourceType": "Patient", "id": "t", "contact": [nested]}]);
            let response = json!({"resourceType": "QuestionnaireResponse", "questionnaire": FORM});
            let error = extract(&mut typed_chart(questionnaire), &response).unwrap_err();
            assert!(error.contains("more than 100000 elements"), "{error}");
        }
    }
}
