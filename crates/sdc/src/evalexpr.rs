//! FHIRPath and CQL evaluation in a questionnaire variable scope.

use std::borrow::Cow;
use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::BTreeMap;

use refhir_cql::{run, DataSource};
use refhir_fhirpath::{evaluate_from, number_of_decimal, parse, EmptyHost, Error, Host, Value};
use serde_json::{json, Value as Json};

use crate::chart::Chart;
use crate::ext::{expression_name, expression_of, value_of, LIBRARY};

/// The values `%variables` have, by name.
pub type Vars = BTreeMap<String, Vec<Value<'static>>>;

/// Where an expression is evaluated.
pub struct Focus<'a> {
    /// The value it starts from, `%context`.
    pub context: Value<'a>,
    /// `%resource`: the resource it starts from, or the one that is in.
    pub resource: &'a Json,
    /// The form the expression is in, when no variable names it.
    pub form: Option<Form<'a>>,
}

impl<'a> Focus<'a> {
    pub fn resource(resource: &'a Json) -> Self {
        Self {
            context: resource_node(resource),
            resource,
            form: None,
        }
    }
}

/// `%questionnaire`, and `%qitem` for an expression on an item. They are copied only when an
/// expression reads them.
#[derive(Clone, Copy)]
pub struct Form<'a> {
    pub questionnaire: &'a Json,
    pub item: Option<&'a Json>,
}

pub struct ChartHost<'a> {
    pub chart: RefCell<&'a mut dyn Chart>,
    pub vars: &'a Vars,
    pub form: Option<Form<'a>>,
}

impl Host for ChartHost<'_> {
    fn resolve(&self, reference: &str) -> Result<Option<Json>, Error> {
        let Some((type_name, id)) = reference.rsplit_once('/') else {
            return Ok(None);
        };
        if type_name.is_empty()
            || id.is_empty()
            || !type_name.chars().next().unwrap().is_ascii_uppercase()
        {
            return Ok(None);
        }
        self.chart
            .borrow_mut()
            .read_type(type_name, id)
            .map_err(Error::eval)
    }

    fn lookup_variable(&self, name: &str) -> Result<Option<Vec<Value<'static>>>, Error> {
        if let Some(values) = self.vars.get(name) {
            return Ok(Some(values.clone()));
        }
        let Some(form) = self.form else {
            return Ok(None);
        };
        Ok(match name {
            "questionnaire" => Some(vec![json_value(form.questionnaire)]),
            "qitem" => form.item.map(|item| {
                vec![Value::Node {
                    json: Cow::Owned(item.clone()),
                    path: "Questionnaire.item".into(),
                    fhir_type: Some("BackboneElement".into()),
                    extensions: Vec::new(),
                }]
            }),
            _ => None,
        })
    }

    fn now(&self) -> refhir_fhirpath::Temporal {
        EmptyHost.now()
    }
}

struct ChartSource<'a> {
    chart: &'a RefCell<&'a mut dyn Chart>,
}

impl DataSource for ChartSource<'_> {
    fn retrieve(&mut self, type_name: &str, code: Option<&str>) -> Result<Vec<Json>, String> {
        let params = match code {
            Some(code) => vec![("code", code.to_string())],
            None => Vec::new(),
        };
        self.chart.borrow_mut().search_type(type_name, &params)
    }
}

/// A resource as the evaluator types the one it starts from: its path is its resource type, so
/// `item.answer.value` is read through the model and finds the choice element `value[x]`.
pub fn resource_node(resource: &Json) -> Value<'_> {
    let fhir_type: Option<std::sync::Arc<str>> = resource
        .get("resourceType")
        .and_then(|item| item.as_str())
        .map(std::sync::Arc::from);
    Value::Node {
        json: Cow::Borrowed(resource),
        path: fhir_type.clone().unwrap_or_else(|| "".into()),
        fhir_type,
        extensions: Vec::new(),
    }
}

/// A resource bound to a `%variable` (`%resource`, `%questionnaire`).
pub fn json_value(value: &Json) -> Value<'static> {
    resource_node(value).into_owned()
}

pub fn value_json(value: &Value) -> Json {
    match value {
        Value::Boolean { value, .. } => json!(value),
        Value::Integer(value) => json!(value),
        Value::Decimal { value, scale } => Json::Number(number_of_decimal(*value, *scale)),
        Value::String(value) => json!(value),
        Value::Date(_) | Value::DateTime(_) | Value::Time(_) => {
            json!(value
                .render()
                .trim_start_matches('@')
                .trim_start_matches('T'))
        }
        Value::Quantity { value, scale, unit } => json!({
            "value": number_of_decimal(*value, *scale),
            "unit": unit,
            "system": "http://unitsofmeasure.org",
            "code": unit
        }),
        Value::Node { json, .. } => json.clone().into_owned(),
        Value::TypeInfo { name, .. } => json!(name),
    }
}

pub fn eval_text(
    chart: &mut dyn Chart,
    language: &str,
    expression: &str,
    root: &Json,
    vars: &Vars,
) -> Result<Vec<Json>, String> {
    let values = eval_at(chart, language, expression, &Focus::resource(root), vars)?;
    Ok(values.into_iter().map(into_json).collect())
}

/// The JSON of `value`, which is not copied when it holds its own.
pub fn into_json(value: Value) -> Json {
    match value {
        Value::Node { json, .. } => json.into_owned(),
        other => value_json(&other),
    }
}

/// Like [`eval_text`], from any value as the context, and giving values with their types.
pub fn eval_at(
    chart: &mut dyn Chart,
    language: &str,
    expression: &str,
    focus: &Focus,
    vars: &Vars,
) -> Result<Vec<Value<'static>>, String> {
    let expression = substitute(chart, expression, focus, vars)?;
    let owned = |rows: Vec<Json>| rows.iter().map(json_value).collect();
    if is_query(&expression) {
        return run_query(chart, &expression).map(owned);
    }
    if language.contains("cql") {
        // ELM comes from a Library, not from the text of an expression.
        if expression.trim_start().starts_with('{') {
            return Err("an inline CQL expression must be CQL text, not ELM".into());
        }
        let mut params = BTreeMap::new();
        for (name, values) in vars {
            if let Some(first) = values.first() {
                params.insert(name.clone(), value_json(first));
            }
        }
        let mut source = ChartSource {
            chart: &RefCell::new(chart),
        };
        // The RefCell above borrows chart for the whole call. `run` only uses data.
        let context = focus.context.node_json().unwrap_or(focus.resource);
        return run(&expression, "", context, &params, &mut source).map(owned);
    }
    let model = chart.path_model();
    let host = ChartHost {
        chart: RefCell::new(chart),
        vars,
        form: focus.form,
    };
    let expr = parse(&expression).map_err(|err| err.to_string())?;
    let context = focus.context.borrowed();
    let values = evaluate_from(&expr, context, focus.resource, &model, &host)
        .map_err(|err| err.to_string())?;
    // An answer is a value: an element that is there without one gives none.
    Ok(values
        .into_iter()
        .filter(|value| !value.lacks_value())
        .map(Value::into_owned)
        .collect())
}

pub fn bind_variables(
    chart: &mut dyn Chart,
    node: &Json,
    root: &Json,
    vars: &mut Vars,
) -> Result<(), String> {
    for ext in crate::ext::extensions(node, crate::ext::VARIABLE) {
        let Some(name) = expression_name(ext).or_else(|| {
            crate::ext::nested(ext, "name")
                .and_then(value_of)
                .and_then(|value| value.as_str())
                .map(|value| value.to_string())
        }) else {
            continue;
        };
        let Some((language, expression)) = expression_of(ext) else {
            continue;
        };
        let values = eval_text(chart, language, expression, root, vars)?;
        vars.insert(name, values.iter().map(json_value).collect());
    }
    Ok(())
}

pub fn library_expression(
    chart: &mut dyn Chart,
    questionnaire: &Json,
    name: &str,
    root: &Json,
    vars: &Vars,
) -> Result<Option<Vec<Json>>, String> {
    for ext in crate::ext::extensions(questionnaire, LIBRARY) {
        let Some(canonical) = value_of(ext).and_then(|value| value.as_str()) else {
            continue;
        };
        let Some(library) = find_canonical(chart, "Library", canonical)? else {
            continue;
        };
        for content in library
            .get("content")
            .and_then(|value| value.as_array())
            .into_iter()
            .flatten()
        {
            let mime = content
                .get("contentType")
                .and_then(|value| value.as_str())
                .unwrap_or("");
            if !mime.contains("cql") && !mime.contains("elm") {
                continue;
            }
            let Some(text) = decode_attachment(content) else {
                continue;
            };
            let mut params = BTreeMap::new();
            for (key, values) in vars {
                if let Some(first) = values.first() {
                    params.insert(key.clone(), value_json(first));
                }
            }
            let mut source = ChartSource {
                chart: &RefCell::new(chart),
            };
            let values = run(&text, name, root, &params, &mut source)?;
            if !values.is_empty() {
                return Ok(Some(values));
            }
        }
    }
    Ok(None)
}

pub fn find_canonical(
    chart: &mut dyn Chart,
    type_name: &str,
    canonical: &str,
) -> Result<Option<Json>, String> {
    if let Some(_id) = canonical.strip_prefix('#') {
        return Ok(None);
    }
    if let Some((type_name, id)) = canonical.split_once('/') {
        if !canonical.contains(':')
            && type_name
                .chars()
                .next()
                .is_some_and(|ch| ch.is_ascii_uppercase())
        {
            return chart.read_type(type_name, id);
        }
    }
    // A canonical may name a version: `url|version` is the resource with that url and that
    // version (FHIR R4 2.24.0.4.1). The url search matches the url alone, so the version is
    // chosen here; with none named, the latest version is the one meant.
    let (url, version) = match canonical.split_once('|') {
        Some((url, version)) => (url, Some(version)),
        None => (canonical, None),
    };
    let version_of = |row: &Json| {
        row.get("version")
            .and_then(|value| value.as_str())
            .map(str::to_string)
    };
    let mut rows: Vec<Json> = chart
        .search_type(type_name, &[("url", url.to_string())])?
        .into_iter()
        .filter(|row| row.get("url").and_then(|value| value.as_str()) == Some(url))
        .collect();
    // A canonical names the resource wherever the server holds it, so the installed packages
    // are asked too. A stored resource wins over a package's with the same url and version.
    let stored: Vec<Option<String>> = rows.iter().map(version_of).collect();
    rows.extend(
        chart
            .package_resources(type_name, url)
            .into_iter()
            .filter(|row| !stored.contains(&version_of(row))),
    );
    let mut rows = rows.into_iter();
    Ok(match version {
        Some(version) => {
            rows.find(|row| row.get("version").and_then(|value| value.as_str()) == Some(version))
        }
        None => rows.max_by(newer),
    })
}

/// Order two versions of one canonical resource, older first. Versions that are all numbers
/// (`1`, `1.2`, `2.0.1`) order by number; otherwise the one written last is the newer, then the
/// version text decides.
fn newer(left: &Json, right: &Json) -> Ordering {
    let version = |row: &Json| {
        row.get("version")
            .and_then(|value| value.as_str())
            .map(str::to_string)
    };
    let numbers = |version: &Option<String>| -> Option<Vec<u64>> {
        version
            .as_deref()?
            .split('.')
            .map(|part| part.parse().ok())
            .collect()
    };
    let updated = |row: &Json| {
        row.pointer("/meta/lastUpdated")
            .and_then(|value| value.as_str())
            .map(str::to_string)
    };
    let (left_version, right_version) = (version(left), version(right));
    let by_number = match (numbers(&left_version), numbers(&right_version)) {
        (Some(mut a), Some(mut b)) => {
            let len = a.len().max(b.len());
            a.resize(len, 0);
            b.resize(len, 0);
            a.cmp(&b)
        }
        _ => Ordering::Equal,
    };
    by_number
        .then_with(|| updated(left).cmp(&updated(right)))
        .then_with(|| left_version.cmp(&right_version))
}

fn substitute(
    chart: &mut dyn Chart,
    expression: &str,
    focus: &Focus,
    vars: &Vars,
) -> Result<String, String> {
    let mut out = String::new();
    let mut rest = expression;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let Some(end) = rest[start + 2..].find("}}") else {
            return Err("unclosed {{ in expression".into());
        };
        let inner = &rest[start + 2..start + 2 + end];
        let model = chart.path_model();
        let host = ChartHost {
            chart: RefCell::new(chart),
            vars,
            form: focus.form,
        };
        let expr = parse(inner).map_err(|err| err.to_string())?;
        let context = focus.context.borrowed();
        let values =
            evaluate_from(&expr, context, focus.resource, &model, &host).unwrap_or_default();
        if let Some(first) = values.iter().find(|value| !value.lacks_value()) {
            out.push_str(
                &value_json(first)
                    .as_str()
                    .unwrap_or(&first.render())
                    .replace('"', ""),
            );
        }
        rest = &rest[start + 2 + end + 2..];
    }
    out.push_str(rest);
    Ok(out)
}

fn is_query(expression: &str) -> bool {
    let expression = expression.trim();
    let Some((type_name, rest)) = expression.split_once('?') else {
        return false;
    };
    !type_name.is_empty()
        && !type_name.contains(' ')
        && type_name
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_uppercase())
        && !rest.contains('\n')
}

fn run_query(chart: &mut dyn Chart, expression: &str) -> Result<Vec<Json>, String> {
    let (type_name, query) = expression.split_once('?').unwrap();
    let mut params = Vec::new();
    if !query.is_empty() {
        for pair in query.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            params.push((name, value.to_string()));
        }
    }
    let owned: Vec<(&str, String)> = params
        .iter()
        .map(|(name, value)| (*name, value.clone()))
        .collect();
    chart.search_type(type_name, &owned)
}

fn decode_attachment(content: &Json) -> Option<String> {
    let data = content.get("data").and_then(|value| value.as_str())?;
    if data.trim_start().starts_with('{') || data.contains("define") || data.contains(' ') {
        return Some(data.to_string());
    }
    let bytes = base64_decode(data).ok()?;
    String::from_utf8(bytes).ok()
}

fn base64_decode(text: &str) -> Result<Vec<u8>, String> {
    let text: String = text.chars().filter(|ch| !ch.is_whitespace()).collect();
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut buffer = 0u32;
    let mut bits = 0;
    for byte in bytes {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            _ => return Err("bad base64".into()),
        };
        buffer = (buffer << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
            buffer &= (1 << bits) - 1;
        }
    }
    Ok(out)
}
