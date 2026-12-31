//! The elements of an extracted resource, and values written as their definitions have them.

use std::sync::Arc;

use refhir_fhirpath::{choice_type_name, Model, Value};
use serde_json::{json, Value as Json};

use crate::chart::Chart;
use crate::evalexpr::into_json;

/// A value, and its FHIR type where that is known.
#[derive(Clone, Debug)]
pub struct Typed {
    pub json: Json,
    fhir_type: Option<Arc<str>>,
}

impl Typed {
    /// The `value[x]` of `node`: an answer, or an extension.
    pub fn value_x(node: &Json) -> Option<Self> {
        node.as_object()?.iter().find_map(|(key, value)| {
            let suffix = key.strip_prefix("value").filter(|rest| !rest.is_empty())?;
            Some(Self {
                json: value.clone(),
                fhir_type: Some(choice_type_name(suffix).into()),
            })
        })
    }

    /// This value as one of `types`: itself when it is one, and otherwise the closest form that
    /// is. A question has fewer types than an element, so an answer often needs one (SDC,
    /// definition-based extraction). With no such form it stays as it is. `None` when the element
    /// holds a part that this value does not have, such as the code of a Coding without one.
    pub fn fitting(self, types: &[String]) -> Option<Self> {
        let fits = |name: &str| types.iter().any(|item| item == name);
        let Some(from) = self.fhir_type.as_deref().filter(|from| !fits(from)) else {
            return Some(self);
        };
        let mut forms = forms(&self.json, from);
        forms.retain(|(name, _)| fits(name));
        if forms.is_empty() {
            return Some(self);
        }
        forms.into_iter().find_map(|(name, json)| {
            Some(Self {
                json: json?,
                fhir_type: Some(name.into()),
            })
        })
    }
}

impl From<Value<'_>> for Typed {
    fn from(value: Value) -> Self {
        let name = match &value {
            Value::Node {
                fhir_type, json, ..
            } => {
                return Self {
                    fhir_type: fhir_type.clone().or_else(|| {
                        Some(Arc::from(match json.as_ref() {
                            Json::Bool(_) => "boolean",
                            Json::String(_) => "string",
                            Json::Number(number) if number.is_f64() => "decimal",
                            Json::Number(_) => "integer",
                            _ => return None,
                        }))
                    }),
                    json: into_json(value),
                };
            }
            Value::Boolean { .. } => "boolean",
            Value::Integer(_) => "integer",
            Value::Decimal { .. } => "decimal",
            Value::String(_) | Value::TypeInfo { .. } => "string",
            Value::Date(_) => "date",
            Value::DateTime(_) => "dateTime",
            Value::Time(_) => "time",
            Value::Quantity { .. } => "Quantity",
        };
        Self {
            fhir_type: Some(name.into()),
            json: into_json(value),
        }
    }
}

const TEXTS: &[&str] = &[
    "string",
    "markdown",
    "uri",
    "url",
    "canonical",
    "code",
    "id",
    "oid",
    "uuid",
];
/// The types that take the code of a Coding. Its display is for reading, and is none of them.
const CODES: &[&str] = &["code", "uri", "url", "canonical", "id"];
const INTEGERS: &[&str] = &["integer", "positiveInt", "unsignedInt", "integer64"];
const QUANTITIES: &[&str] = &["Quantity", "Age", "Count", "Distance", "Duration"];

/// What `value`, of the type `from`, is as other types, the closest first. One is `None` when it
/// is a part of the value, and the value does not have it.
fn forms(value: &Json, from: &str) -> Vec<(&'static str, Option<Json>)> {
    let mut forms = Vec::new();
    let mut each = |names: &[&'static str], form: Option<Json>| {
        forms.extend(names.iter().map(|name| (*name, form.clone())));
    };
    let part = |node: &Json, key: &str| node.get(key).cloned();
    let label = |coding: &Json| part(coding, "display").or_else(|| part(coding, "code"));
    let printed = || Some(json!(value.to_string()));
    match from {
        "Coding" => {
            each(&["CodeableConcept"], Some(json!({"coding": [value]})));
            each(CODES, part(value, "code"));
            each(&["string", "markdown"], label(value));
        }
        "CodeableConcept" => {
            let coding = value.pointer("/coding/0");
            each(&["Coding"], coding.cloned());
            each(CODES, coding.and_then(|coding| part(coding, "code")));
            each(
                &["string", "markdown"],
                part(value, "text").or_else(|| coding.and_then(label)),
            );
        }
        "Reference" => each(&["uri", "canonical", "string"], part(value, "reference")),
        "date" => {
            each(&["dateTime"], Some(value.clone()));
            each(&["string"], Some(value.clone()));
        }
        "dateTime" | "instant" => {
            let text = value.as_str().unwrap_or_default();
            let (day, time) = text.split_once('T').unwrap_or((text, ""));
            each(&["dateTime"], Some(value.clone()));
            if time.contains(['Z', '+', '-']) {
                each(&["instant"], Some(value.clone()));
            }
            each(&["date"], Some(json!(day)));
            each(&["string"], Some(value.clone()));
        }
        "time" => each(&["string"], Some(value.clone())),
        "boolean" => each(&["string"], printed()),
        "decimal" => {
            let whole = value
                .as_f64()
                .filter(|number| number.fract() == 0.0 && number.abs() < 1e15);
            each(&["Quantity"], Some(json!({"value": value})));
            if let Some(number) = whole {
                each(INTEGERS, Some(json!(number as i64)));
            }
            each(&["string"], printed());
        }
        from if INTEGERS.contains(&from) => {
            each(INTEGERS, Some(value.clone()));
            each(&["decimal"], Some(value.clone()));
            each(&["Quantity"], Some(json!({"value": value})));
            each(&["string"], printed());
        }
        from if QUANTITIES.contains(&from) => {
            each(QUANTITIES, Some(value.clone()));
            each(&["decimal"], part(value, "value"));
        }
        from if TEXTS.contains(&from) => {
            each(TEXTS, Some(value.clone()));
            let reference = json!({"reference": value});
            // An allocated id names a resource, where free text does not.
            if value.as_str().is_some_and(|text| text.starts_with("urn:")) {
                each(&["Reference"], Some(reference.clone()));
            }
            each(
                &["CodeableConcept", "Annotation", "HumanName", "Address"],
                Some(json!({"text": value})),
            );
            each(&["Reference"], Some(reference));
        }
        _ => {}
    }
    forms
}

/// The element that a segment of a path names, or a member of a template.
enum Named<'s> {
    Plain {
        key: &'s str,
        path: String,
        /// Where its own members are looked up.
        next: String,
    },
    /// One of a choice of types, such as `value[x]`. SDC names its type in the path
    /// (`valueQuantity`, `value[x]:valueQuantity`) or leaves that to the value (`value[x]`,
    /// `value`).
    Choice {
        base: &'s str,
        types: Vec<String>,
        chosen: Option<String>,
    },
}

fn named<'s>(model: &Model, at: &str, segment: &'s str) -> Named<'s> {
    let (name, slice) = match segment.split_once(':') {
        Some((name, slice)) => (name, Some(slice)),
        None => (segment, None),
    };
    let base = name.strip_suffix("[x]").unwrap_or(name);
    let type_after = |text: &str, stem: &str| {
        text.strip_prefix(stem)
            .filter(|rest| rest.starts_with(|ch: char| ch.is_ascii_uppercase()))
            .map(choice_type_name)
    };
    let choice = |stem: &'s str, path: &str, chosen| Named::Choice {
        base: stem,
        types: model.element_types(path).to_vec(),
        chosen,
    };
    let of_slice = slice.and_then(|slice| type_after(slice, base));
    if let Some(path) = model.choice_path(at, base) {
        return choice(base, &path, of_slice);
    }
    let path = if at.is_empty() {
        base.to_string()
    } else {
        format!("{at}.{base}")
    };
    if model.element_types(&path).is_empty() {
        for (index, _) in base.match_indices(|ch: char| ch.is_ascii_uppercase()) {
            let stem = &base[..index];
            if let Some(path) = model.choice_path(at, stem) {
                return choice(stem, &path, type_after(base, stem));
            }
        }
        if name != base {
            return choice(base, "", of_slice);
        }
    }
    let next = if at.is_empty() {
        path.clone()
    } else {
        model.child_path(at, base).to_string()
    };
    Named::Plain {
        key: base,
        path,
        next,
    }
}

fn member_name(base: &str, fhir_type: &str) -> String {
    let mut letters = fhir_type.chars();
    let first = letters.next().map(|ch| ch.to_ascii_uppercase());
    base.chars().chain(first).chain(letters).collect()
}

/// Where the members of the member `key` of a node at `at` are looked up, and the types that
/// `key` can have.
pub fn member(model: &Model, at: &str, key: &str) -> (String, Vec<String>) {
    match named(model, at, key) {
        Named::Plain { path, next, .. } => (next, model.element_types(&path).to_vec()),
        Named::Choice { chosen, .. } => {
            let chosen = chosen.unwrap_or_default();
            (chosen.clone(), vec![chosen])
        }
    }
}

/// Writes the elements of one extracted resource.
pub struct Writer<'a> {
    pub chart: &'a mut dyn Chart,
    pub model: Model,
    pub resource: Json,
}

impl Writer<'_> {
    /// Write `value` at the element `path` (`Patient.name.given`). Elements go where their
    /// definition says (SDC definition-based extraction): one that repeats is an array in JSON,
    /// and each further value for it is added to that array. One that does not repeat takes one
    /// value; a second value for it starts a new instance of the nearest repeating element above
    /// it, so two items naming `Patient.telecom.value` give two ContactPoints. Where the model
    /// does not know an element, a second value turns it into an array.
    pub fn write(&mut self, path: &str, value: Typed) {
        let type_name = self
            .resource
            .get("resourceType")
            .and_then(|item| item.as_str())
            .unwrap_or("")
            .to_string();
        let mut segments = path.split('.').filter(|segment| !segment.is_empty());
        let mut rest = segments.clone();
        if rest.next() == Some(type_name.as_str()) {
            segments = rest;
        }
        let segments: Vec<&str> = segments.collect();
        if !segments.is_empty() {
            write_segments(
                self.chart,
                &self.model,
                &type_name,
                &mut self.resource,
                &segments,
                value,
            );
        }
    }

    /// Start a new instance of the element `path`, which the values that follow go into.
    pub fn open(&mut self, path: &str) {
        let empty = Typed {
            json: json!({}),
            fhir_type: None,
        };
        self.write(path, empty);
    }

    /// The resource, without the instances that nothing was written into.
    pub fn finish(mut self) -> Json {
        prune(&mut self.resource);
        self.resource
    }
}

/// Removes the empty objects and arrays in `node`, and gives whether it is now one.
fn prune(node: &mut Json) -> bool {
    match node {
        Json::Object(members) => {
            members.retain(|_, member| !prune(member));
            members.is_empty()
        }
        Json::Array(items) => {
            items.retain_mut(|item| !prune(item));
            items.is_empty()
        }
        _ => false,
    }
}

/// Write `value` at `segments` below `node`, whose members the model looks up at `at`. False
/// when the element there does not repeat and already holds a value. A value with nothing for the
/// element is done with nothing written.
fn write_segments(
    chart: &mut dyn Chart,
    model: &Model,
    at: &str,
    node: &mut Json,
    segments: &[&str],
    value: Typed,
) -> bool {
    if !node.is_object() {
        *node = json!({});
    }
    let object = node.as_object_mut().expect("object");
    let rest = &segments[1..];
    let (key, repeats, next, value) = match named(model, at, segments[0]) {
        Named::Plain { key, path, next } => {
            let repeats = (!at.is_empty()).then(|| chart.repeats(&path)).flatten();
            let value = if rest.is_empty() {
                match value.fitting(model.element_types(&path)) {
                    Some(value) => value,
                    None => return true,
                }
            } else {
                value
            };
            (key.to_string(), repeats, next, value)
        }
        Named::Choice {
            base,
            types,
            chosen,
        } => {
            let held = object.keys().find_map(|key| {
                let fhir_type = choice_type_name(key.strip_prefix(base)?);
                types.contains(&fhir_type).then_some(fhir_type)
            });
            let (chosen, value) = if let Some(inner) = rest.first() {
                let inner = inner.split([':', '[']).next().unwrap_or(inner);
                let known = |name: &&String| model.known_child(name, inner);
                let chosen = chosen
                    .or_else(|| held.as_ref().filter(known).cloned())
                    .or_else(|| types.iter().find(known).cloned());
                (chosen, value)
            } else {
                let types = chosen
                    .as_ref()
                    .map_or(types.as_slice(), std::slice::from_ref);
                let Some(value) = value.fitting(types) else {
                    return true;
                };
                let given = value.fhir_type.as_deref().map(str::to_string);
                (chosen.or(given), value)
            };
            if held.is_some() && held != chosen {
                return false;
            }
            let key = chosen
                .as_deref()
                .map_or_else(|| base.to_string(), |chosen| member_name(base, chosen));
            (key, Some(false), chosen.unwrap_or_default(), value)
        }
    };
    if rest.is_empty() {
        let value = value.json;
        match (repeats, object.get_mut(&key)) {
            (Some(false), Some(_)) => return false,
            (Some(true), None) => {
                object.insert(key, json!([value]));
            }
            (_, None) => {
                object.insert(key, value);
            }
            (_, Some(Json::Array(items))) => items.push(value),
            (_, Some(existing)) => {
                let prior = existing.take();
                *existing = json!([prior, value]);
            }
        }
        return true;
    }
    let child = object.entry(key).or_insert_with(|| json!({}));
    if repeats == Some(true) && !child.is_array() {
        let prior = child.take();
        *child = if prior.is_object() && prior.as_object().is_some_and(|map| !map.is_empty()) {
            json!([prior])
        } else {
            json!([])
        };
    }
    if !child.is_object() && !child.is_array() {
        *child = json!({});
    }
    let Some(list) = child.as_array_mut() else {
        return write_segments(chart, model, &next, child, rest, value);
    };
    if list.last().is_some_and(|last| last.is_object()) {
        let last = list.last_mut().expect("last");
        if write_segments(chart, model, &next, last, rest, value.clone()) {
            return true;
        }
    }
    list.push(json!({}));
    let last = list.last_mut().expect("last");
    write_segments(chart, model, &next, last, rest, value)
}
