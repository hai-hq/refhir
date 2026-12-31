//! A Questionnaire paired with the response to it, as `$extract` walks them.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::rc::Rc;

use refhir_fhirpath::Value;
use serde_json::Value as Json;

use crate::chart::Chart;
use crate::evalexpr::{eval_at, Focus, Form};
use crate::ext::{
    extensions, first_ext, value_of, ALLOCATE_ID, DEFINITION_EXTRACT, TEMPLATE_EXTRACT,
};
use crate::populate::new_id;

type Ids = BTreeMap<String, Vec<Value<'static>>>;

/// One repetition of a node of a Questionnaire, with what the response has for it and the
/// repetitions of the items inside it. An item that is not answered has none.
///
/// A group repeats as an item of the response for each time, and a question as one item with an
/// answer for each. SDC evaluates a question once, with all its answers, unless something is made
/// for each repetition of it (a resource, or an id): then each answer is a repetition.
pub struct Repetition<'a> {
    questionnaire: &'a Json,
    whole: &'a Json,
    /// The Questionnaire, or the item of it.
    pub form: &'a Json,
    /// The response, or the item of it.
    pub response: Cow<'a, Json>,
    pub items: Vec<Repetition<'a>>,
    /// The ids allocated for this repetition and for those it is in, by variable name.
    ids: Rc<Ids>,
}

impl<'a> Repetition<'a> {
    /// The form and the whole response to it, which is there with no answers too.
    pub fn root(questionnaire: &'a Json, response: &'a Json) -> Self {
        let root = Self {
            questionnaire,
            whole: response,
            form: questionnaire,
            response: Cow::Borrowed(response),
            items: Vec::new(),
            ids: Rc::default(),
        };
        root.with_items(&[response])
    }

    /// Allocates the ids of this repetition, then finds its items in `holders`: the nodes of the
    /// response that hold them, which are the group itself or the answers to the question.
    fn with_items(mut self, holders: &[&'a Json]) -> Self {
        for ext in extensions(self.form, ALLOCATE_ID) {
            if let Some(name) = value_of(ext).and_then(|value| value.as_str()) {
                Rc::make_mut(&mut self.ids).insert(
                    name.trim_start_matches('%').to_string(),
                    vec![Value::String(new_urn())],
                );
            }
        }
        let items = list(self.form, "item")
            .flat_map(|item| self.repetitions_of(item, holders))
            .collect();
        self.items = items;
        self
    }

    fn repetitions_of(&self, form: &'a Json, holders: &[&'a Json]) -> Vec<Repetition<'a>> {
        let Some(link_id) = form.get("linkId").and_then(|value| value.as_str()) else {
            return Vec::new();
        };
        let each_answer = [DEFINITION_EXTRACT, TEMPLATE_EXTRACT, ALLOCATE_ID]
            .iter()
            .any(|url| first_ext(form, url).is_some());
        let repetition = |response: Cow<'a, Json>, holders: &[&'a Json]| {
            Self {
                questionnaire: self.questionnaire,
                whole: self.whole,
                form,
                response,
                items: Vec::new(),
                ids: self.ids.clone(),
            }
            .with_items(holders)
        };
        let mut found = Vec::new();
        for node in holders
            .iter()
            .flat_map(|holder| list(holder, "item"))
            .filter(|node| node.get("linkId").and_then(|value| value.as_str()) == Some(link_id))
            .filter(|node| is_answered(node))
        {
            let answers: Vec<&'a Json> = list(node, "answer").collect();
            if each_answer && answers.len() > 1 {
                for answer in answers.into_iter().filter(|answer| has_answer(answer)) {
                    found.push(repetition(Cow::Owned(with_answer(node, answer)), &[answer]));
                }
            } else {
                let holders: Vec<&'a Json> = std::iter::once(node).chain(answers).collect();
                found.push(repetition(Cow::Borrowed(node), &holders));
            }
        }
        found
    }

    /// The values of the answers to this question.
    pub fn answers(&self) -> impl Iterator<Item = &Json> {
        list(&self.response, "answer").filter_map(value_of)
    }

    /// What an expression of the form gives here (SDC, Using Expressions, `$extract` extensions):
    /// its context is this repetition, `%resource` the whole response, and the ids allocated here
    /// and above are variables. One that fails gives nothing, and extraction goes on without it.
    pub fn evaluate(&self, chart: &mut dyn Chart, language: &str, expression: &str) -> Vec<Json> {
        let within = !std::ptr::eq(self.form, self.questionnaire);
        let focus = Focus {
            node: &self.response,
            path: if within {
                "QuestionnaireResponse.item"
            } else {
                ""
            },
            resource: self.whole,
            form: Some(Form {
                questionnaire: self.questionnaire,
                item: within.then_some(self.form),
            }),
        };
        eval_at(chart, language, expression, focus, &self.ids).unwrap_or_default()
    }

    /// The resource of the Questionnaire that a `#id` names.
    pub fn contained(&self, id: &str) -> Option<&'a Json> {
        list(self.questionnaire, "contained")
            .find(|item| item.get("id").and_then(|value| value.as_str()) == Some(id))
    }
}

/// A new uuid as the `fullUrl` of a Bundle entry has it, which is also how a reference in another
/// entry names that one.
pub fn new_urn() -> String {
    format!("urn:uuid:{}", new_id())
}

fn list<'a>(node: &'a Json, key: &str) -> impl Iterator<Item = &'a Json> {
    node.get(key)
        .and_then(|value| value.as_array())
        .into_iter()
        .flatten()
}

/// Whether an item of a response has an answer, or holds an item that has one.
fn is_answered(item: &Json) -> bool {
    list(item, "answer").any(has_answer) || list(item, "item").any(is_answered)
}

fn has_answer(answer: &Json) -> bool {
    value_of(answer).is_some() || list(answer, "item").any(is_answered)
}

/// `item` with `answer` as its only one.
fn with_answer(item: &Json, answer: &Json) -> Json {
    let mut only: serde_json::Map<String, Json> = item
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(key, _)| *key != "answer")
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    only.insert("answer".into(), Json::Array(vec![answer.clone()]));
    Json::Object(only)
}
