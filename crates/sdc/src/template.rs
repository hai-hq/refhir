//! Templates of `$extract` filled in (SDC, Form Data Extraction, template-based extraction).

use refhir_fhirpath::Model;
use serde_json::{Map, Value as Json};

use crate::chart::Chart;
use crate::element::{member, Typed};
use crate::ext::{expression_name, fhirpath_of, first_ext, TEMPLATE_CONTEXT, TEMPLATE_VALUE};
use crate::repetition::{Repetition, Scope};

/// Most elements one `$extract` makes from templates. A context inside another multiplies them.
pub const MAX_ELEMENTS: usize = 100_000;

/// What `template` gives for the repetition `at`: a resource, or as many as a context on the
/// template itself has results. The elements it makes are taken from `budget`.
pub fn fill(
    chart: &mut dyn Chart,
    template: &Json,
    at: &Repetition,
    budget: &mut usize,
) -> Result<Vec<Json>, String> {
    let model = chart.path_model();
    let mut filler = Filler {
        chart,
        model,
        at,
        budget,
    };
    let made = filler.element(Some(template), None, "", &[], &at.scope())?;
    Ok(made.into_iter().map(|element| element.value).collect())
}

struct Filler<'f, 'q> {
    chart: &'f mut dyn Chart,
    model: Model,
    at: &'f Repetition<'q>,
    budget: &'f mut usize,
}

/// An element as JSON has it. `beside` is the `_name` object of a primitive; either is null where
/// it is not there.
struct Element {
    value: Json,
    beside: Json,
}

impl Filler<'_, '_> {
    /// What an element of the template gives: itself in each result of its context, or in the
    /// scope it is in when it has none, and then the results of its value in place of its own.
    fn element(
        &mut self,
        value: Option<&Json>,
        beside: Option<&Json>,
        path: &str,
        types: &[String],
        scope: &Scope,
    ) -> Result<Vec<Element>, String> {
        let extended = value.filter(|value| value.is_object()).or(beside);
        let extension = |url: &str| extended.and_then(|node| first_ext(node, url));
        let context = extension(TEMPLATE_CONTEXT)
            .and_then(|context| Some((expression_name(context), fhirpath_of(context)?)));
        let within: Vec<Scope>;
        let scopes = match context {
            None => std::slice::from_ref(scope),
            Some((name, (language, expression))) => {
                within = self
                    .at
                    .evaluate_in(scope, self.chart, language, expression)
                    .into_iter()
                    .map(|result| scope.within(result, name.as_deref()))
                    .collect();
                within.as_slice()
            }
        };
        let filled = extension(TEMPLATE_VALUE).and_then(fhirpath_of);
        let mut made = Vec::new();
        for scope in scopes {
            let beside = self.node(beside, "Element", scope)?;
            let Some((language, expression)) = filled else {
                let value = self.node(value, path, scope)?;
                if !value.is_null() || !beside.is_null() {
                    made.push(Element { value, beside });
                }
                continue;
            };
            let results = self.at.evaluate_in(scope, self.chart, language, expression);
            for result in results {
                let Some(value) = Typed::from(result).fitting(types) else {
                    continue;
                };
                self.spend(&value.json)?;
                made.push(Element {
                    value: value.json,
                    beside: beside.clone(),
                });
            }
        }
        Ok(made)
    }

    /// An object of the template with its members filled in, or a primitive as it is. Null when
    /// nothing is left of it.
    fn node(&mut self, node: Option<&Json>, path: &str, scope: &Scope) -> Result<Json, String> {
        let Some(node) = node else {
            return Ok(Json::Null);
        };
        *self.budget = self.budget.checked_sub(1).ok_or_else(too_many)?;
        let Some(members) = node.as_object() else {
            return Ok(node.clone());
        };
        let type_name = members.get("resourceType").and_then(|value| value.as_str());
        let path = type_name.unwrap_or(path);
        let mut made = Map::new();
        for key in members.keys() {
            let name = key.strip_prefix('_').unwrap_or(key);
            if name != key && members.contains_key(name) {
                // Read with the value it is beside.
                continue;
            }
            let value = members.get(name);
            let beside_name = format!("_{name}");
            let beside = members.get(&beside_name);
            let (child, types) = member(&self.model, path, name);
            let listed = [value, beside].into_iter().flatten().any(Json::is_array);
            let count = value.map_or(0, count).max(beside.map_or(0, count));
            let mut elements = Vec::new();
            for index in 0..count {
                let value = value.and_then(|value| at(value, index));
                if name == "extension" && value.is_some_and(fills) {
                    continue;
                }
                let beside = beside.and_then(|beside| at(beside, index));
                elements.extend(self.element(value, beside, &child, &types, scope)?);
            }
            if !listed {
                elements.truncate(1);
            }
            let (values, besides): (Vec<Json>, Vec<Json>) = elements
                .into_iter()
                .map(|element| (element.value, element.beside))
                .unzip();
            for (name, items) in [(name.to_string(), values), (beside_name, besides)] {
                if items.iter().all(Json::is_null) {
                    continue;
                }
                let whole = if listed {
                    Json::Array(items)
                } else {
                    items.into_iter().next().unwrap_or_default()
                };
                made.insert(name, whole);
            }
        }
        let empty = made.is_empty();
        Ok(if empty { Json::Null } else { made.into() })
    }

    fn spend(&mut self, made: &Json) -> Result<(), String> {
        *self.budget = self.budget.checked_sub(1).ok_or_else(too_many)?;
        match made {
            Json::Array(items) => items.iter().try_for_each(|item| self.spend(item)),
            Json::Object(members) => members.values().try_for_each(|item| self.spend(item)),
            _ => Ok(()),
        }
    }
}

fn too_many() -> String {
    format!("the templates make more than {MAX_ELEMENTS} elements")
}

/// Whether an extension is one of those that fill a template.
fn fills(extension: &Json) -> bool {
    let url = extension.get("url").and_then(|value| value.as_str());
    url.is_some_and(|url| [TEMPLATE_CONTEXT, TEMPLATE_VALUE].contains(&url))
}

/// How many items an array has; anything else is one.
fn count(member: &Json) -> usize {
    member.as_array().map_or(1, Vec::len)
}

/// The item of an array at `index`; anything else is its own first.
fn at(member: &Json, index: usize) -> Option<&Json> {
    match member {
        Json::Array(items) => items.get(index),
        single => Some(single).filter(|_| index == 0),
    }
}
