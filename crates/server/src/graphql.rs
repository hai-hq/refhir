//! A small FHIR GraphQL surface. Queries and mutations lower to `dispatch`.

use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use std::collections::{BTreeMap, BTreeSet};
use std::iter::Peekable;

use refhir_fhir::{FhirError, RunError, MAX_BATCH_RESPONSE};
use serde_json::{json, Map, Value};

use crate::auth::SyncSession;
use crate::http::{execute, fhir_json_public, forbidden_response, AppState};
use crate::tenancy::StorageLimit;

enum GqlErr {
    Bad(String),
    Forbidden(String),
    /// The tenant stores as much as it may.
    Full(String),
    Overloaded,
}

impl GqlErr {
    fn message(&self) -> String {
        match self {
            GqlErr::Bad(message) | GqlErr::Forbidden(message) | GqlErr::Full(message) => {
                message.clone()
            }
            GqlErr::Overloaded => crate::http::OCC_EXHAUSTED.to_string(),
        }
    }
}

fn from_run(err: RunError) -> GqlErr {
    match err {
        RunError::Fhir(FhirError::Forbidden(message)) => GqlErr::Forbidden(message),
        RunError::Commit(refhir_database::CommitError::Occ(_)) => GqlErr::Overloaded,
        other => GqlErr::Bad(other.to_string()),
    }
}

/// Answer a request. `session` is its caller, for one that is held to scopes: the guard does not
/// judge a GraphQL request, since its path says nothing of what it does, so it is judged here.
pub async fn handle(
    app: &AppState,
    headers: &HeaderMap,
    session: Option<&SyncSession>,
    body: &[u8],
) -> Response {
    let request = match serde_json::from_slice::<Value>(body) {
        Ok(request) => request,
        // The document on its own.
        Err(_) => json!({"query": String::from_utf8_lossy(body)}),
    };
    let query = request.get("query").and_then(Value::as_str).unwrap_or("");
    // One that asks for nothing has no fields to be judged by, and needs the scope for them all.
    if query.trim().is_empty() && session.is_some_and(|session| !session.may("*", "create")) {
        return forbidden_response("scope does not allow this request");
    }
    // All of the request is read before any of it runs, so one that is refused writes nothing.
    let mut steps = match plan(app, &request) {
        Ok(steps) => steps,
        Err(message) => return refuse(&GqlErr::Bad(message.clone()), message),
    };
    if let Some(session) = session {
        if let Err(refusal) = judge(app, session, &mut steps) {
            return refusal;
        }
    }
    let paths: Vec<&str> = steps.iter().map(|step| step.path.as_str()).collect();
    if let Err(err) = crate::governance::admit_fields(&paths) {
        let err = from_run(err);
        return refuse(&err, err.message());
    }
    let mut data = Map::new();
    let mut errors = Vec::new();
    let mut failed = None;
    let several = steps.len() > 1;
    let mut size = 0;
    // In order, as GraphQL asks of a mutation.
    for step in steps {
        let key = step.key.clone();
        // The answer is held in memory until the last field is done, as a batch's is.
        let answer = if size > MAX_BATCH_RESPONSE {
            Err(GqlErr::Bad(format!(
                "not run: the response is past {MAX_BATCH_RESPONSE} bytes"
            )))
        } else {
            run(app, headers, step).await
        };
        let answer = answer.unwrap_or_else(|err| {
            errors.push(json!({"message": err.message(), "path": [key]}));
            failed.get_or_insert(err);
            Value::Null
        });
        if several {
            size += crate::governance::json_len(&answer);
        }
        data.insert(key, answer);
    }
    match failed {
        None => fhir_json_public(StatusCode::OK, json!({"data": data})),
        Some(err) if errors.len() == data.len() => refuse_with(&err, errors),
        // What the other fields read or wrote is still their answer.
        Some(_) => fhir_json_public(StatusCode::OK, json!({"data": data, "errors": errors})),
    }
}

fn refuse(err: &GqlErr, message: String) -> Response {
    refuse_with(err, vec![json!({"message": message})])
}

/// The response to a request that `err` left with no answer.
fn refuse_with(err: &GqlErr, errors: Vec<Value>) -> Response {
    let status = match err {
        GqlErr::Bad(_) => StatusCode::BAD_REQUEST,
        GqlErr::Forbidden(_) => StatusCode::FORBIDDEN,
        GqlErr::Full(_) => StatusCode::INSUFFICIENT_STORAGE,
        GqlErr::Overloaded => StatusCode::SERVICE_UNAVAILABLE,
    };
    let mut response = fhir_json_public(status, json!({"errors": errors}));
    if matches!(err, GqlErr::Overloaded) {
        response.headers_mut().insert(
            axum::http::header::RETRY_AFTER,
            axum::http::HeaderValue::from(crate::http::OCC_RETRY_AFTER_SECS),
        );
    }
    response
}

/// What one field of a request runs, and what of the result it answers with.
struct Step {
    /// The name of its answer.
    key: String,
    path: String,
    args: Value,
    writes: bool,
    selection: Vec<String>,
}

/// Judge each step as `/sync` judges an operation: by the caller's scopes, and by the patient they
/// are limited to. The first one they do not allow refuses the request, before any of it runs. The
/// engine judges each again as it runs it, by what it reads and writes.
fn judge(app: &AppState, session: &SyncSession, steps: &mut [Step]) -> Result<(), Response> {
    for step in steps {
        let Step { path, args, .. } = &*step;
        let judged =
            crate::sync::authorize(Some(session), &app.db, &app.catalog, path, args, false);
        match judged {
            Ok(args) => step.args = args,
            Err(why) => {
                if let Some(scope) = crate::governance::current() {
                    crate::governance::audit_denied(&scope, path, args, 403, &why);
                }
                let errors = vec![json!({"message": why, "path": [step.key]})];
                return Err(refuse_with(&GqlErr::Forbidden(why), errors));
            }
        }
    }
    Ok(())
}

/// The steps of the operation that a request asks for.
fn plan(app: &AppState, request: &Value) -> Result<Vec<Step>, String> {
    let text = |name: &str| request.get(name).and_then(Value::as_str).unwrap_or("");
    let mut operations = operations(text("query"))?;
    let operation = match text("operationName") {
        "" if operations.len() > 1 => {
            return Err("operationName must say which operation to run".into())
        }
        "" => operations.pop().ok_or("query needs a selection")?,
        name => operations
            .into_iter()
            .find(|operation| operation.name == name)
            .ok_or_else(|| format!("there is no operation {name}"))?,
    };
    let variables = read_variables(operation.declared, request.get("variables"))?;
    let mut keys = BTreeSet::new();
    let mut steps = Vec::new();
    for field in operation.fields {
        if !keys.insert(field.key) {
            return Err(format!(
                "two fields are answered as {}: give one another alias",
                field.key
            ));
        }
        steps.push(step(app, operation.mutation, field, &variables)?);
    }
    Ok(steps)
}

fn step(
    app: &AppState,
    mutation: bool,
    field: Field,
    variables: &BTreeMap<String, Value>,
) -> Result<Step, String> {
    let (type_name, list, action) = split_field(field.name);
    let args = Values(resolve(field.args, variables)?);
    let writes = mutation || action.is_some();
    let (op, args) = if writes {
        match action {
            Some("Delete") => ("delete", json!({"id": args.id()?})),
            Some("Update") => (
                "update",
                json!({"id": args.id()?, "resource": args.json("resource")?}),
            ),
            Some("Patch") => (
                "patch",
                json!({"id": args.id()?, "patch": args.json("patch")?}),
            ),
            _ => ("create", json!({"resource": args.json("resource")?})),
        }
    } else if list {
        ("search", search_args(app, args)?)
    } else {
        ("read", json!({"id": args.id()?}))
    };
    Ok(Step {
        key: field.key.to_string(),
        path: format!("{type_name}/{op}"),
        args,
        writes,
        selection: field.selection,
    })
}

fn search_args(app: &AppState, values: Values) -> Result<Value, String> {
    let mut args = Map::new();
    for (key, value) in values.0 {
        let value = one_value(&key, &value)?;
        args.insert(key, Value::String(value));
    }
    // How to treat an unreadable value is asked for with a `Prefer` header, which GraphQL does
    // not read, so a field argument of that name is not the server's word.
    args.remove(refhir_fhir::HANDLING);
    args.remove(refhir_fhir::DEFAULT_COUNT);
    // A list holds a page, as a search does: the server's page unless `_count` asks for
    // another (and the engine holds that to its largest page). GraphQL has no next link, so
    // more is asked for with `_count` and `_offset`.
    if !args.contains_key("_count") && app.config.default_page_size > 0 {
        args.insert(
            "_count".into(),
            Value::String(app.config.default_page_size.to_string()),
        );
    }
    Ok(Value::Object(args))
}

async fn run(app: &AppState, headers: &HeaderMap, step: Step) -> Result<Value, GqlErr> {
    let mut args = step.args;
    if step.writes {
        if let Some(why) = StorageLimit::current().and_then(|limit| limit.refuse(&step.path)) {
            return Err(GqlErr::Full(why));
        }
        crate::http::stamp_sdc(app, headers, &mut args);
    }
    let id = args.get("id").cloned();
    let result = execute(&app.db, &app.catalog, &app.store, &step.path, args)
        .await
        .map_err(from_run)?;
    Ok(if step.path.ends_with("/search") {
        project_list(&result.value, &step.selection)
    } else if result.value.is_null() {
        json!({"id": id})
    } else {
        project(&result.value, &step.selection)
    })
}

/// The text of an argument that is one value.
fn one_value(name: &str, value: &Value) -> Result<String, String> {
    match value {
        Value::String(text) => Ok(text.clone()),
        Value::Number(_) | Value::Bool(_) => Ok(value.to_string()),
        _ => Err(format!("{name} takes one value")),
    }
}

fn split_field(name: &str) -> (String, bool, Option<&str>) {
    if let Some(type_name) = name.strip_suffix("List") {
        return (type_name.to_string(), true, None);
    }
    for action in ["Create", "Update", "Delete", "Patch"] {
        if let Some(type_name) = name.strip_suffix(action) {
            return (type_name.to_string(), false, Some(action));
        }
    }
    (name.to_string(), false, None)
}

/// The arguments of a field, with the values of its variables.
struct Values(BTreeMap<String, Value>);

impl Values {
    fn id(&self) -> Result<String, String> {
        let id = self.0.get("id").ok_or("id is required")?;
        one_value("id", id)
    }

    /// An argument that is JSON: the text of it, or from a variable the JSON itself.
    fn json(&self, name: &str) -> Result<Value, String> {
        match self.0.get(name) {
            Some(Value::String(text)) => serde_json::from_str(text).map_err(|err| err.to_string()),
            Some(value) => Ok(value.clone()),
            None => Err(format!("{name} is required")),
        }
    }
}

/// An argument as the document has it.
enum Arg {
    Text(String),
    /// `$name`, its value to be found in the request.
    Variable(String),
}

type Args = BTreeMap<String, Arg>;

/// The values of the variables a query declares (`$name: Type = default`), given what the request
/// sent. One with no value is `null`.
fn read_variables(declared: Args, sent: Option<&Value>) -> Result<BTreeMap<String, Value>, String> {
    let none = Map::new();
    let sent = match sent {
        None | Some(Value::Null) => &none,
        Some(Value::Object(sent)) => sent,
        Some(_) => return Err("variables must be an object".into()),
    };
    let mut values = BTreeMap::new();
    for (name, declared) in declared {
        let Arg::Text(declared) = declared else {
            return Err(format!("{name} is declared with no type"));
        };
        let (kind, default) = declared.split_once('=').unwrap_or((&declared, "null"));
        let value = match sent.get(name.trim_start_matches('$')) {
            Some(value) => value.clone(),
            None => default_value(&name, default.trim())?,
        };
        if value.is_null() && kind.trim_end().ends_with('!') {
            return Err(format!("variable {name} is required"));
        }
        values.insert(name, value);
    }
    Ok(values)
}

fn default_value(name: &str, text: &str) -> Result<Value, String> {
    if text == "null" {
        return Ok(Value::Null);
    }
    if !text.starts_with('"') {
        return Ok(Value::String(text.to_string()));
    }
    if string_len(text) != Ok(text.len()) {
        return Err(format!("the default of {name} cannot be read"));
    }
    Ok(Value::String(unquote(text)))
}

/// Arguments with the values of their variables. One whose variable is `null` is left out, as
/// GraphQL says.
fn resolve(
    args: Args,
    variables: &BTreeMap<String, Value>,
) -> Result<BTreeMap<String, Value>, String> {
    let mut resolved = BTreeMap::new();
    for (name, arg) in args {
        let value = match arg {
            Arg::Text(text) => Value::String(text),
            Arg::Variable(variable) => variables
                .get(&variable)
                .cloned()
                .ok_or_else(|| format!("the query does not declare {variable}"))?,
        };
        if !value.is_null() {
            resolved.insert(name, value);
        }
    }
    Ok(resolved)
}

/// One operation of a document: `query Name($key: Type) { … }`, or only its braces.
struct Operation<'a> {
    name: &'a str,
    mutation: bool,
    declared: Args,
    fields: Vec<Field<'a>>,
}

/// `alias: Name(key: value) { id active }`
struct Field<'a> {
    /// The alias, or the name when it has none.
    key: &'a str,
    name: &'a str,
    args: Args,
    selection: Vec<String>,
}

const OPEN_SELECTION: &str = "a selection is not closed";

/// The operations of a document.
///
/// Read here and not by a GraphQL parser, because this surface takes more than GraphQL does, and
/// clients send it: a value in single quotes (`resource: '{"resourceType": …}'`), a value with no
/// quotes (`date: 2024-01-01`) and a resource as bare JSON.
fn operations(document: &str) -> Result<Vec<Operation<'_>>, String> {
    let mut words = words(document)?.into_iter().peekable();
    let mut operations = Vec::new();
    while let Some(first) = words.peek() {
        let kind = first.name;
        let mut names = Vec::new();
        let mut declared = Args::new();
        loop {
            let word = words.next().ok_or("query needs a selection")?;
            match word.name {
                "{" => break,
                "}" => return Err("a brace closes nothing".into()),
                // A directive
                name if name.starts_with('@') => {}
                name => {
                    names.push(name);
                    declared = word.args.unwrap_or(declared);
                }
            }
        }
        if kind == "fragment" {
            selection(&mut words)?;
            continue;
        }
        operations.push(Operation {
            name: names.get(1).copied().unwrap_or(""),
            mutation: kind == "mutation",
            declared,
            fields: fields(&mut words)?,
        });
    }
    Ok(operations)
}

/// The fields of an operation, from after its `{` to after its `}`.
fn fields<'a>(
    words: &mut Peekable<impl Iterator<Item = Word<'a>>>,
) -> Result<Vec<Field<'a>>, String> {
    let mut fields = Vec::new();
    loop {
        let mut word = words.next().ok_or(OPEN_SELECTION)?;
        if word.name == "}" {
            break;
        }
        let key = word.name;
        if word.args.is_none() && words.next_if(|word| word.name == ":").is_some() {
            word = words.next().ok_or(OPEN_SELECTION)?;
        }
        if matches!(key, "" | "{" | ":") || matches!(word.name, "" | "{" | "}" | ":") {
            return Err("a field has no name".into());
        }
        let args = match word.args {
            Some(args) => args,
            // `Name (key: value)`
            None => words
                .next_if(|word| word.name.is_empty())
                .and_then(|word| word.args)
                .unwrap_or_default(),
        };
        if words.peek().is_some_and(|word| word.name.starts_with('@')) {
            return Err("a directive on a field is not supported".into());
        }
        let selection = match words.next_if(|word| word.name == "{") {
            Some(_) => selection(words)?,
            None => Vec::new(),
        };
        fields.push(Field {
            key,
            name: word.name,
            args,
            selection,
        });
    }
    if fields.is_empty() {
        return Err("empty selection".into());
    }
    Ok(fields)
}

/// The names in a selection, from after its `{` to after its `}`.
fn selection<'a>(
    words: &mut Peekable<impl Iterator<Item = Word<'a>>>,
) -> Result<Vec<String>, String> {
    let mut names = Vec::new();
    let mut depth = 1;
    while let Some(word) = words.next() {
        match word.name {
            "{" => depth += 1,
            "}" if depth == 1 => return Ok(names),
            "}" => depth -= 1,
            ":" => {}
            name => {
                // A field with arguments is left out, since nothing here applies them, and an alias
                // is not a field.
                let alias = words.peek().is_some_and(|word| word.name == ":");
                if word.args.is_none() && !alias {
                    names.push(name.to_string());
                }
            }
        }
    }
    Err(OPEN_SELECTION.into())
}

/// A brace, a colon, or a name with the arguments written right after it.
struct Word<'a> {
    name: &'a str,
    args: Option<Args>,
}

/// The words of a document. Nothing else splits one, so a brace, a parenthesis or a comma inside a
/// quoted value never ends anything.
fn words(document: &str) -> Result<Vec<Word<'_>>, String> {
    let mut words = Vec::new();
    let mut start = 0;
    let mut at = 0;
    while let Some(ch) = document[at..].chars().next() {
        let next = at + ch.len_utf8();
        let name = &document[start..at];
        match ch {
            '(' => {
                let (args, rest) = parse_args(&document[next..])?;
                let args = Some(args);
                words.push(Word { name, args });
                at = document.len() - rest.len();
                start = at;
            }
            '"' => at += string_len(&document[at..])?,
            _ if matches!(ch, '{' | '}' | ':' | ',' | '#') || ch.is_whitespace() => {
                if !name.is_empty() {
                    words.push(Word { name, args: None });
                }
                if matches!(ch, '{' | '}' | ':') {
                    let name = &document[at..next];
                    words.push(Word { name, args: None });
                }
                at = match ch {
                    // A comment goes to the end of its line.
                    '#' => document[at..]
                        .find('\n')
                        .map_or(document.len(), |len| at + len),
                    _ => next,
                };
                start = at;
            }
            _ => at = next,
        }
    }
    if start < document.len() {
        let name = &document[start..];
        words.push(Word { name, args: None });
    }
    Ok(words)
}

const NOT_CLOSED: &str = "a quoted value or a parenthesis is not closed";

/// Reads arguments from after their `(`: the values by name, and the text after their `)`.
fn parse_args(text: &str) -> Result<(Args, &str), String> {
    let mut args = Args::new();
    let mut rest = text;
    loop {
        let at = find_outside(rest, |ch| matches!(ch, ':' | ',' | ')'))?;
        let key = &rest[..at];
        rest = &rest[at..];
        if let Some(value) = rest.strip_prefix(':') {
            let value = value.trim_start();
            let quoted = value.starts_with(['"', '\'']);
            let len = if quoted {
                quoted_len(value)?
            } else {
                bare_len(value)?
            };
            let text = value[..len].trim_end();
            let arg = if quoted {
                Arg::Text(unquote(text))
            } else if text.starts_with('$') {
                Arg::Variable(text.to_string())
            } else {
                Arg::Text(text.to_string())
            };
            args.insert(key.trim().to_string(), arg);
            rest = value[len..].trim_start();
        }
        if let Some(rest) = rest.strip_prefix(')') {
            return Ok((args, rest));
        }
        // GraphQL needs no comma between arguments.
        rest = rest.strip_prefix(',').unwrap_or(rest);
    }
}

/// How long the value with no quotes at the start of `text` is. It ends at the comma or the
/// parenthesis after it, or with no comma after its first word, when a new argument comes next. A
/// value of several words (`name: Ann Bee`) is not GraphQL's, and only a comma ends it.
fn bare_len(text: &str) -> Result<usize, String> {
    let ends = |ch| matches!(ch, ',' | ')');
    let word = find_outside(text, |ch| ends(ch) || ch.is_whitespace())?;
    if starts_argument(&text[word..]) {
        return Ok(word);
    }
    find_outside(text, ends)
}

/// Where `text` first has a character that `stop` names, outside double quotes and brackets.
fn find_outside(text: &str, stop: impl Fn(char) -> bool) -> Result<usize, String> {
    let mut depth = 0usize;
    let mut at = 0;
    while let Some(ch) = text[at..].chars().next() {
        if depth == 0 && stop(ch) {
            return Ok(at);
        }
        match ch {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth = depth.saturating_sub(1),
            _ => {}
        }
        at += match ch {
            '"' => string_len(&text[at..])?,
            _ => ch.len_utf8(),
        };
    }
    Err(NOT_CLOSED.into())
}

/// The quotes of a GraphQL block string.
const BLOCK: &str = "\"\"\"";

/// How long the GraphQL string at the start of `text` is, with its quotes.
fn string_len(text: &str) -> Result<usize, String> {
    if let Some(block) = text.strip_prefix(BLOCK) {
        return block
            .match_indices(BLOCK)
            .find(|(at, _)| !block[..*at].ends_with('\\'))
            .map(|(at, _)| at + 2 * BLOCK.len())
            .ok_or_else(|| NOT_CLOSED.into());
    }
    let mut chars = text.char_indices().skip(1);
    while let Some((at, ch)) = chars.next() {
        match ch {
            '\\' => drop(chars.next()),
            '"' => return Ok(at + 1),
            _ => {}
        }
    }
    Err(NOT_CLOSED.into())
}

/// How long the quoted value at the start of `text` is, with its quotes. It is a GraphQL string, or
/// text in single quotes, and the quotes inside it may not be escaped: clients put JSON between
/// quotes as it is (`"{"active":true}"`, `'{"text":"O'Brien"}'`). So a quote ends the value where
/// the argument can end, and any other must be one of a pair or, in single quotes, an apostrophe.
fn quoted_len(text: &str) -> Result<usize, String> {
    let ends = |after: &str| after.trim_start().starts_with([',', ')']);
    if text.starts_with('"') {
        let len = string_len(text)?;
        if ends(&text[len..]) || starts_argument(&text[len..]) {
            return Ok(len);
        }
        if text.starts_with(BLOCK) {
            return Err(NOT_CLOSED.into());
        }
    }
    let mut chars = text.char_indices();
    let (_, mark) = chars.next().ok_or(NOT_CLOSED)?;
    let mut in_pair = false;
    let mut before = mark;
    while let Some((at, ch)) = chars.next() {
        let after = &text[at + ch.len_utf8()..];
        let after_letter = mark == '\'' && before.is_alphanumeric();
        if ch == '\\' {
            chars.next();
        } else if ch != mark || (after_letter && after.starts_with(char::is_alphanumeric)) {
            // Text, `O'Brien` too.
        } else if in_pair {
            in_pair = false;
        } else if ends(after) {
            return Ok(at + 1);
        } else {
            // `the boys' home` opens no pair.
            in_pair = !after_letter;
        }
        before = ch;
    }
    Err(NOT_CLOSED.into())
}

/// Whether white space and then a new argument (`key:`) come next.
fn starts_argument(text: &str) -> bool {
    let key = text.trim_start();
    let after = key.trim_start_matches(|ch: char| ch.is_alphanumeric() || "_-.$".contains(ch));
    key.len() < text.len() && after.len() < key.len() && after.trim_start().starts_with(':')
}

/// What a quoted value says: its text without the quotes around it, and with its escapes read.
fn unquote(value: &str) -> String {
    let text = &value[1..value.len() - 1];
    if value.starts_with('\'') {
        // Not GraphQL, and most often JSON, which has escapes of its own.
        return text.replace("\\'", "'");
    }
    if string_len(value) != Ok(value.len()) {
        // JSON whose quotes are not escaped, so what it escapes is its own.
        return text.to_string();
    }
    match value.strip_prefix(BLOCK) {
        Some(block) => block[..block.len() - BLOCK.len()].replace("\\\"\"\"", BLOCK),
        None => unescape(text),
    }
}

/// Reads the escapes of a GraphQL string, which are JSON's. What is no escape stays as it is
/// written: a search value has its own (`\,`).
fn unescape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('\\') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        // `\n`, `\u00e9`, or two `\u` for one character outside the first plane.
        let escape = [2, 6, 12].into_iter().find_map(|len| {
            let escape = rest.get(..len)?;
            let ch: char = serde_json::from_str(&format!("\"{escape}\"")).ok()?;
            Some((ch, len))
        });
        let (ch, len) = escape.unwrap_or(('\\', 1));
        out.push(ch);
        rest = &rest[len..];
    }
    out.push_str(rest);
    out
}

fn project(resource: &Value, selection: &[String]) -> Value {
    if selection.is_empty() {
        return resource.clone();
    }
    let Some(object) = resource.as_object() else {
        return resource.clone();
    };
    let mut copy = Map::new();
    for name in selection {
        if let Some(value) = object.get(name) {
            copy.insert(name.clone(), value.clone());
        }
    }
    Value::Object(copy)
}

fn project_list(bundle: &Value, selection: &[String]) -> Value {
    let entries = bundle
        .get("entry")
        .and_then(|value| value.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|entry| entry.get("resource"))
                .map(|resource| project(resource, selection))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    json!(entries)
}
