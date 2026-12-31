//! Terminology operations read the in-memory index. They do not write the document log.

use std::collections::HashSet;

use serde_json::{json, Value};

use refhir_types::rfc3339;
use refhir_validate::{ExpansionFailure, MemoryTerminology};

use crate::catalog::Catalog;
use crate::conform::canonical_url;
use crate::error::FhirError;

pub fn operation(
    catalog: &Catalog,
    type_name: &str,
    op: &str,
    args: &Value,
) -> Result<Value, FhirError> {
    let terms = catalog.terms();
    match (type_name, op) {
        ("ValueSet", "$expand") => {
            let url = &value_set_named(args)?;
            let filter = optional(args, &["filter"]);
            let offset = optional_usize(args, &["offset"]);
            let count = optional_usize(args, &["count"]);
            let active_only = optional_bool(args, &["activeOnly"]);
            let mut expanded = terms
                .expand_page_with(
                    url,
                    filter,
                    active_only.unwrap_or(false),
                    offset.unwrap_or(0),
                    count,
                )
                .ok_or_else(|| not_expandable(terms, url))?;
            if let Some(expansion) = expanded
                .get_mut("expansion")
                .and_then(|value| value.as_object_mut())
            {
                // What the caller asked that shaped it, which R4 says an expansion should list
                // (and must, for the offset and count of a page).
                let mut parameters = Vec::new();
                if let Some(filter) = filter {
                    parameters.push(json!({"name": "filter", "valueString": filter}));
                }
                if let Some(active_only) = active_only {
                    parameters.push(json!({"name": "activeOnly", "valueBoolean": active_only}));
                }
                if let Some(count) = count {
                    parameters.push(json!({"name": "count", "valueInteger": count}));
                }
                if let Some(offset) = offset {
                    parameters.push(json!({"name": "offset", "valueInteger": offset}));
                }
                if !parameters.is_empty() {
                    if let Some(Value::Array(own)) = expansion.remove("parameter") {
                        parameters.extend(own);
                    }
                    expansion.insert("parameter".into(), Value::Array(parameters));
                }
            }
            // The identifier names what the expansion says, as R4 has it, so two answers that say
            // the same are the same expansion; the timestamp, which differs, is not part of it.
            let identifier = expansion_identifier(&expanded);
            if let Some(expansion) = expanded
                .get_mut("expansion")
                .and_then(|value| value.as_object_mut())
            {
                // R4 requires a timestamp: the time the expanding system produced the expansion,
                // which is when this one was read out of what the server holds and filtered and
                // paged for the caller.
                expansion.insert("timestamp".into(), json!(rfc3339_now()));
                expansion.insert("identifier".into(), json!(identifier));
            }
            Ok(expanded)
        }
        ("ValueSet", "$expandability") => Ok(expandability(terms, &all_urls(args))),
        ("ValueSet", "$validate-code") => {
            let url = &value_set_named(args)?;
            let of_code = ["system", "systemVersion", "system-version", "display"];
            let codings = codings_given(args, &of_code)?;
            let system = optional(args, &["system"]);
            let version = optional(args, &["systemVersion", "system-version"]);
            let display = optional(args, &["display"]);
            let abstract_allowed = optional_bool(args, &["abstract"]);
            Ok(one_is_valid(&codings, |coding| {
                terms.validate_code_as(
                    Some(url),
                    system.or(coding.system.as_deref()),
                    version.or(coding.version.as_deref()),
                    &coding.code,
                    display.or(coding.display.as_deref()),
                    abstract_allowed,
                )
            }))
        }
        ("CodeSystem", "$validate-code") => {
            let codings = codings_given(args, &["display"])?;
            // One coding says which code system it is from. Several can each say another.
            let system = optional(args, &["system", "url"])
                .or(match codings.as_slice() {
                    [only] => only.system.as_deref(),
                    _ => None,
                })
                .ok_or_else(|| FhirError::Invalid("system is required".into()))?;
            let version = optional(args, &["version"]);
            let display = optional(args, &["display"]);
            let abstract_allowed = optional_bool(args, &["abstract"]);
            Ok(one_is_valid(&codings, |coding| {
                // R4: "The system must match the specified code system".
                if let Some(own) = &coding.system {
                    if canonical_url(own) != canonical_url(system) {
                        return json!({"resourceType": "Parameters", "parameter": [
                            {"name": "result", "valueBoolean": false},
                            {"name": "message", "valueString": format!(
                                "the coding is from code system {own}, not {system}"
                            )}
                        ]});
                    }
                }
                terms.validate_code_as(
                    None,
                    Some(system),
                    version.or(coding.version.as_deref()),
                    &coding.code,
                    display.or(coding.display.as_deref()),
                    abstract_allowed,
                )
            }))
        }
        ("CodeSystem", "$lookup") => {
            let (system, code, _) = code_parts(args)?;
            let system = optional(args, &["system"])
                .or_else(|| optional(args, &["url"]))
                .map(str::to_string)
                .or(system)
                .ok_or_else(|| FhirError::Invalid("system is required".into()))?;
            let version = code_system_version(args);
            let version = version.as_deref();
            // A code that is not there is a failed request, as any other thing asked for and not
            // found is: a client that reads only the status must not take it for a concept.
            terms
                .lookup(&system, version, &code)
                .ok_or_else(|| FhirError::NotFound(terms.lookup_problem(&system, version, &code)))
        }
        ("CodeSystem", "$subsumes") => {
            let system = optional(args, &["system", "url"])
                .ok_or_else(|| FhirError::Invalid("system is required".into()))?;
            let (system, suffix) = match system.split_once('|') {
                Some((system, version)) => (system, Some(version)),
                None => (system, None),
            };
            let a = code_to_compare(args, system, &["codeA", "code"], "codingA")?;
            let b = code_to_compare(args, system, &["codeB"], "codingB")?;
            let suffix = suffix.filter(|version| !version.is_empty());
            let named = optional(args, &["version"]).or(suffix);
            let version = match (named, a.version.as_deref(), b.version.as_deref()) {
                (Some(version), ..) => Some(version),
                (None, Some(a), Some(b)) if a != b => {
                    return Err(FhirError::Invalid(format!(
                        "codingA is from version {a} of {system} and codingB from version {b}: \
                         say in `version` which to compare them in"
                    )));
                }
                (None, a, b) => a.or(b),
            };
            let (code_a, code_b) = (a.code.as_str(), b.code.as_str());
            // R4: an error when the relationship cannot be determined, as for a code that is not
            // in the code system, or a version that is not here. "Not subsumed" would be an answer.
            for code in [code_a, code_b] {
                if terms.lookup(system, version, code).is_none() {
                    let why = terms.lookup_problem(system, version, code);
                    return Err(FhirError::NotFound(why));
                }
            }
            let outcome = if terms.subsumes(system, version, code_a, code_b)
                && terms.subsumes(system, version, code_b, code_a)
            {
                "equivalent"
            } else if terms.subsumes(system, version, code_a, code_b) {
                "subsumes"
            } else if terms.subsumes(system, version, code_b, code_a) {
                "subsumed-by"
            } else {
                "not-subsumed"
            };
            Ok(json!({
                "resourceType": "Parameters",
                "parameter": [{"name": "outcome", "valueCode": outcome}]
            }))
        }
        ("ConceptMap", "$translate") => {
            let codings = codings_given(args, &["system", "version"])?;
            let system = optional(args, &["system"]);
            let codes: Vec<(&str, &str)> = codings
                .iter()
                .filter_map(|coding| {
                    Some((system.or(coding.system.as_deref())?, coding.code.as_str()))
                })
                .collect();
            // A map is asked for a code of a system. A concept may have a coding that names none,
            // which is then not translated.
            if codes.is_empty() && concept_param(args).is_none() {
                return Err(FhirError::Invalid("system is required".into()));
            }
            let map = optional(args, &["url"]);
            let target = optional(args, &["targetsystem", "targetSystem"]);
            Ok(every_translation(&codes, |system, code| {
                terms.translate(map, system, code, target)
            }))
        }
        (
            _,
            "$expand" | "$expandability" | "$validate-code" | "$lookup" | "$translate"
            | "$subsumes",
        ) => Err(FhirError::Unsupported(format!(
            "unsupported operation {type_name}/{op}"
        ))),
        _ => Err(FhirError::Unsupported(format!(
            "unsupported operation {type_name}/{op}"
        ))),
    }
}

/// The value set an operation is asked of, as `url` or `url|version`: R4 has the version in the
/// canonical `url`, or beside it as `valueSetVersion`. Two that differ name no value set.
fn value_set_named(args: &Value) -> Result<String, FhirError> {
    let url = required(args, &["url"])?;
    let Some(version) = optional(args, &["valueSetVersion"]) else {
        return Ok(url.to_string());
    };
    match url.split_once('|') {
        Some((_, named)) if named != version && !named.is_empty() => Err(FhirError::Invalid(
            format!("url names version {named} of the value set, and valueSetVersion is {version}"),
        )),
        Some((url, _)) => Ok(format!("{url}|{version}")),
        None => Ok(format!("{url}|{version}")),
    }
}

/// The key a terminology operation sent to an instance (`ValueSet/[id]/$expand`) carries the id
/// under. It is not `id`, which a Parameters resource has of its own.
pub const INSTANCE: &str = "_instance";

/// Whether R4 defines `op` on `type_name` at the instance level: `CodeSystem/$lookup` is only
/// defined on the type.
fn at_instance(type_name: &str, op: &str) -> bool {
    matches!(
        (type_name, op),
        ("ValueSet", "$expand" | "$validate-code")
            | ("CodeSystem", "$validate-code" | "$subsumes")
            | ("ConceptMap", "$translate")
    )
}

/// The arguments of an operation sent to an instance, as the operation takes them at the type
/// level: the instance is a resource the server stores, and what is asked of it is asked of the
/// value set, code system or concept map that its `url` names (and, for a code system, its
/// `version`). Arguments that are not for an instance are returned as they are.
pub fn resolve_instance(
    tx: &mut refhir_database::Transaction,
    catalog: &Catalog,
    type_name: &str,
    op: &str,
    args: &Value,
) -> Result<Value, FhirError> {
    let Some(id) = args.get(INSTANCE).and_then(|value| value.as_str()) else {
        return Ok(args.clone());
    };
    if !at_instance(type_name, op) {
        return Err(FhirError::Unsupported(format!(
            "{op} is not an operation of {type_name}/[id]"
        )));
    }
    catalog.deny_response_read(type_name)?;
    let resource = crate::ops::read(tx, catalog.get(type_name)?, id)?;
    let url = resource
        .get("url")
        .and_then(|value| value.as_str())
        .filter(|url| !url.is_empty())
        .ok_or_else(|| {
            FhirError::Invalid(format!(
                "{type_name}/{id} has no url, which is what its terminology is known by"
            ))
        })?;
    let mut resolved = args.clone();
    if let Some(object) = resolved.as_object_mut() {
        object.remove(INSTANCE);
        object.insert("url".into(), json!(url));
        // A code system is kept in each of its versions, and this is the one asked of. Its
        // operations name it as `system` before `url`, so a `system` the caller sent is replaced.
        if type_name == "CodeSystem" {
            object.insert("system".into(), json!(url));
            if let Some(version) = resource.get("version").and_then(|value| value.as_str()) {
                object.insert("version".into(), json!(version));
            }
        }
    }
    Ok(resolved)
}

/// A `urn:uuid` made from the content of an expansion (a name-based UUID, version 5 in form):
/// the same for the same value set, status, codes, flags and parameters, another when any differs.
fn expansion_identifier(expanded: &Value) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    // The bytes `to_string` gives, without building the string. A hasher never fails a write.
    let _ = serde_json::to_writer(&mut hasher, expanded);
    let digest = hasher.finalize();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x50;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format!("urn:uuid:{}", uuid::Uuid::from_bytes(bytes))
}

/// The current time as an RFC 3339 UTC instant, to the millisecond.
fn rfc3339_now() -> String {
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64);
    rfc3339(ms)
}

/// A value set that cannot be expanded is a failed request, not an empty answer: HTTP 422, with
/// one issue per cause and the part of the value set each one comes from. Returning only the
/// codes that could be expanded would look like a complete answer.
fn not_expandable(terms: &MemoryTerminology, url: &str) -> FhirError {
    let failures = terms.why_not_expanded(url).unwrap_or_else(|| {
        vec![ExpansionFailure::NotExpanded {
            value_set: url.to_string(),
        }]
    });
    let headline = format!("value set {url} expansion is not supported");
    let issues: Vec<Value> = failures
        .iter()
        .enumerate()
        .map(|(position, failure)| {
            let diagnostics = if position == 0 {
                format!("{headline}: {}", failure.message())
            } else {
                failure.message()
            };
            let mut issue = json!({
                "severity": "error",
                "code": "not-supported",
                "diagnostics": diagnostics
            });
            if let Some(expression) = failure.expression() {
                issue["expression"] = json!([expression]);
            }
            issue
        })
        .collect();
    FhirError::Unprocessable(json!({
        "resourceType": "OperationOutcome",
        "issue": issues
    }))
}

/// A report, not an expansion: for each value set asked about (or, with none named, every loaded
/// value set that cannot be expanded), whether it expands and, when it does not, why. It lets a
/// deployment check the value sets a UI depends on before the UI asks for them.
fn expandability(terms: &MemoryTerminology, urls: &[String]) -> Value {
    let entries: Vec<(String, Option<Vec<ExpansionFailure>>)> = if urls.is_empty() {
        terms
            .unexpandable()
            .into_iter()
            .map(|(url, failures)| (url, Some(failures)))
            .collect()
    } else {
        urls.iter()
            .map(|url| (url.clone(), terms.why_not_expanded(url)))
            .collect()
    };
    let parameters: Vec<Value> = entries
        .into_iter()
        .map(|(url, failures)| {
            let mut part = vec![
                json!({"name": "url", "valueUri": url}),
                json!({"name": "expandable", "valueBoolean": failures.is_none()}),
            ];
            for failure in failures.iter().flatten() {
                part.push(json!({"name": "reason", "valueCode": failure.reason()}));
                part.push(json!({"name": "diagnostics", "valueString": failure.message()}));
            }
            json!({"name": "valueSet", "part": part})
        })
        .collect();
    json!({"resourceType": "Parameters", "parameter": parameters})
}

/// Every `url` the request names: a string or array in a plain body, or each `url` parameter of
/// a Parameters resource.
fn all_urls(args: &Value) -> Vec<String> {
    let mut urls = Vec::new();
    match args.get("url") {
        Some(Value::String(url)) if !url.is_empty() => urls.push(url.clone()),
        Some(Value::Array(items)) => {
            urls.extend(
                items
                    .iter()
                    .filter_map(|item| item.as_str())
                    .map(str::to_string),
            );
        }
        _ => {}
    }
    for parameter in parameters(args).into_iter().flatten() {
        if parameter.get("name").and_then(|value| value.as_str()) != Some("url") {
            continue;
        }
        for key in ["valueUri", "valueUrl", "valueCanonical", "valueString"] {
            if let Some(url) = parameter.get(key).and_then(|value| value.as_str()) {
                urls.push(url.to_string());
            }
        }
    }
    urls
}

/// A code that an operation is asked of, with what its coding says of it.
struct Coded {
    system: Option<String>,
    version: Option<String>,
    code: String,
    display: Option<String>,
}

impl Coded {
    /// A `code` parameter. What describes it is in parameters of their own.
    fn plain(code: &str) -> Self {
        Self {
            system: None,
            version: None,
            code: code.to_string(),
            display: None,
        }
    }

    /// None for a coding without a code, which there is nothing to ask of.
    fn read(coding: &Value) -> Option<Self> {
        Some(Self {
            system: text(coding, "system"),
            version: text(coding, "version"),
            code: text(coding, "code")?,
            display: text(coding, "display"),
        })
    }

    /// `system|version#code`: which of several codings a message is about.
    fn name(&self) -> String {
        let code = &self.code;
        match (&self.system, &self.version) {
            (Some(system), Some(version)) => format!("{system}|{version}#{code}"),
            (Some(system), None) => format!("{system}#{code}"),
            (None, _) => code.clone(),
        }
    }
}

/// What `$validate-code` or `$translate` is asked of: the `code`, the `coding`, or the codings of
/// the `codeableConcept` that have a code. R4 has a request give one of the three, and only one.
/// Two are two questions, and the answer would not say which it is to.
///
/// `of_code` names the parameters that describe a `code`. A concept says those things in each of
/// its codings, so one beside it is refused and not left out: with it, another answer is expected.
fn codings_given(args: &Value, of_code: &[&str]) -> Result<Vec<Coded>, FhirError> {
    let invalid = |why: String| Err(FhirError::Invalid(why));
    let code = optional(args, &["code"]);
    let coding = coding_param(args);
    match (code, coding, concept_param(args)) {
        (Some(code), None, None) => Ok(vec![Coded::plain(code)]),
        (None, Some(coding), None) => match Coded::read(coding) {
            Some(coding) => Ok(vec![coding]),
            None => invalid("code is required".into()),
        },
        (None, None, Some(concept)) => {
            if let Some(name) = of_code
                .iter()
                .find(|name| optional(args, &[**name]).is_some())
            {
                return invalid(format!(
                    "{name} describes a code: a codeableConcept says it in each coding"
                ));
            }
            let codings = concept.get("coding");
            if !concept.is_object() || codings.is_some_and(|codings| !codings.is_array()) {
                return invalid(
                    "codeableConcept must be a CodeableConcept, in the body of a POST".into(),
                );
            }
            let codings = codings.and_then(Value::as_array).into_iter().flatten();
            Ok(codings.filter_map(Coded::read).collect())
        }
        (None, None, None) => invalid("one of code, coding and codeableConcept is required".into()),
        _ => invalid("only one of code, coding and codeableConcept can be given".into()),
    }
}

/// One of the two codes that `$subsumes` compares in `system`: a code, or a coding of that code
/// system. R4 lets a coding be of another one where "the relationships between the code systems"
/// are "well established", and this server knows of none.
fn code_to_compare(
    args: &Value,
    system: &str,
    code: &[&str],
    coding: &str,
) -> Result<Coded, FhirError> {
    let given = whole_param(args, coding, "valueCoding");
    let read = match (optional(args, code), given) {
        (Some(code), None) => return Ok(Coded::plain(code)),
        (None, Some(given)) => {
            Coded::read(given).ok_or_else(|| FhirError::Invalid(format!("{coding} has no code")))?
        }
        (None, None) => {
            let code = code[0];
            return Err(FhirError::Invalid(format!(
                "{code} or {coding} is required"
            )));
        }
        (Some(_), Some(_)) => {
            let code = code[0];
            let why = format!("only one of {code} and {coding} can be given");
            return Err(FhirError::Invalid(why));
        }
    };
    match &read.system {
        Some(own) if canonical_url(own) != system => Err(FhirError::Unsupported(format!(
            "{coding} is from code system {own}, and no relationship is known between that and \
             {system}"
        ))),
        _ => Ok(read),
    }
}

/// The answer of `$translate` for these codes, each with its system: every match of each, once.
/// R4 lets a server translate the codings of a `codeableConcept` "as it chooses", and all that is
/// known is more use than a choice the client cannot see.
fn every_translation(codes: &[(&str, &str)], translate: impl Fn(&str, &str) -> Value) -> Value {
    if let [(system, code)] = codes {
        return translate(system, code);
    }
    let mut translated = false;
    let mut matches = Vec::new();
    let mut seen = HashSet::new();
    for (system, code) in codes {
        let answer = translate(system, code);
        translated |= optional_bool(&answer, &["result"]) == Some(true);
        for part in parameters(&answer).into_iter().flatten() {
            if part["name"] == "match" && seen.insert(part.to_string()) {
                matches.push(part.clone());
            }
        }
    }
    let mut parameter = vec![json!({"name": "result", "valueBoolean": translated})];
    if codes.is_empty() {
        let why = "the codeableConcept has no coding with a system and a code";
        parameter.push(json!({"name": "message", "valueString": why}));
    }
    parameter.extend(matches);
    json!({"resourceType": "Parameters", "parameter": parameter})
}

/// The answer of `$validate-code` for these codings: true when one of them is valid, as R4 has it
/// for a `codeableConcept`. `check` answers for one, and its answer for the only one is the answer.
///
/// The `display` is that of the first valid coding that has one. The `message` says why each is not
/// valid, when none is. When one is, it holds the hints: what is said of the valid ones, and why
/// another could not be judged. Nothing is said of one that is not valid, which may stand there.
///
/// When none is valid and one cannot be judged, that may be the valid one. So there is no result,
/// and the answer is the outcome that says why, as it is for that coding by itself.
fn one_is_valid(codings: &[Coded], check: impl Fn(&Coded) -> Value) -> Value {
    if let [only] = codings {
        return check(only);
    }
    let mut valid = false;
    let mut display = None;
    let mut hints = Vec::new();
    let mut reasons = Vec::new();
    let mut unjudged = Vec::new();
    let mut seen = HashSet::new();
    for coding in codings {
        let answer = check(coding);
        let about = |said: &str| format!("{}: {said}", coding.name());
        if let Some(issues) = answer.get("issue").and_then(Value::as_array) {
            for issue in issues {
                hints.extend(text(issue, "diagnostics").map(|why| about(&why)));
                // Codings of one version that is not installed cannot be judged for one reason.
                if seen.insert(issue.to_string()) {
                    unjudged.push(issue.clone());
                }
            }
            continue;
        }
        let message = optional(&answer, &["message"]).map(about);
        if optional_bool(&answer, &["result"]) == Some(true) {
            valid = true;
            display = display.or_else(|| optional(&answer, &["display"]).map(str::to_string));
            hints.extend(message);
        } else {
            reasons.extend(message);
        }
    }
    if !valid && !unjudged.is_empty() {
        return json!({"resourceType": "OperationOutcome", "issue": unjudged});
    }
    if codings.is_empty() {
        reasons.push("the codeableConcept has no coding with a code".into());
    }
    let mut parameter = vec![json!({"name": "result", "valueBoolean": valid})];
    if let Some(display) = display {
        parameter.push(json!({"name": "display", "valueString": display}));
    }
    let said = if valid { hints } else { reasons };
    if !said.is_empty() {
        parameter.push(json!({"name": "message", "valueString": said.join("; ")}));
    }
    json!({"resourceType": "Parameters", "parameter": parameter})
}

/// The version of the code system a CodeSystem operation is asked of, which this server keeps side
/// by side: its `version`, or that of the `coding`.
fn code_system_version(args: &Value) -> Option<String> {
    optional(args, &["version"])
        .map(str::to_string)
        .or_else(|| coding_param(args).and_then(|coding| text(coding, "version")))
}

fn code_parts(args: &Value) -> Result<(Option<String>, String, Option<String>), FhirError> {
    let coding = |name: &str| coding_param(args).and_then(|coding| text(coding, name));
    let system = optional(args, &["system"])
        .map(str::to_string)
        .or_else(|| coding("system"));
    let code = optional(args, &["code"])
        .map(str::to_string)
        .or_else(|| coding("code"))
        .ok_or_else(|| FhirError::Invalid("code is required".into()))?;
    let display = optional(args, &["display"])
        .map(str::to_string)
        .or_else(|| coding("display"));
    Ok((system, code, display))
}

fn coding_param(args: &Value) -> Option<&Value> {
    whole_param(args, "coding", "valueCoding")
}

fn concept_param(args: &Value) -> Option<&Value> {
    whole_param(args, "codeableConcept", "valueCodeableConcept")
}

/// An argument that is not a plain value: `name` in a plain body, or what the parameter of that
/// name in a Parameters resource has under `key`.
fn whole_param<'a>(args: &'a Value, name: &str, key: &str) -> Option<&'a Value> {
    let plain = args.get(name).filter(|value| !value.is_null());
    plain.or_else(|| {
        parameters(args)
            .and_then(|items| {
                items.iter().find(|parameter| {
                    parameter.get("name").and_then(|value| value.as_str()) == Some(name)
                })
            })
            .and_then(|parameter| parameter.get(key))
    })
}

fn text(value: &Value, name: &str) -> Option<String> {
    value
        .get(name)
        .and_then(|item| item.as_str())
        .filter(|item| !item.is_empty())
        .map(str::to_string)
}

fn optional<'a>(args: &'a Value, names: &[&str]) -> Option<&'a str> {
    for name in names {
        if let Some(text) = args.get(*name).and_then(|value| value.as_str()) {
            if !text.is_empty() {
                return Some(text);
            }
        }
    }
    let parameters = parameters(args)?;
    for name in names {
        for parameter in parameters {
            if parameter.get("name").and_then(|value| value.as_str()) != Some(*name) {
                continue;
            }
            for key in [
                "valueUri",
                "valueUrl",
                "valueCanonical",
                "valueString",
                "valueCode",
            ] {
                if let Some(text) = parameter.get(key).and_then(|value| value.as_str()) {
                    if !text.is_empty() {
                        return Some(text);
                    }
                }
            }
        }
    }
    None
}

/// A boolean argument: a JSON boolean, `true` or `false` as text (a query string), or a
/// `valueBoolean` parameter.
fn optional_bool(args: &Value, names: &[&str]) -> Option<bool> {
    let read = |value: &Value| match value {
        Value::Bool(flag) => Some(*flag),
        Value::String(text) => match text.as_str() {
            "true" => Some(true),
            "false" => Some(false),
            _ => None,
        },
        _ => None,
    };
    for name in names {
        if let Some(flag) = args.get(*name).and_then(read) {
            return Some(flag);
        }
    }
    let parameters = parameters(args)?;
    for name in names {
        for parameter in parameters {
            if parameter.get("name").and_then(|value| value.as_str()) != Some(*name) {
                continue;
            }
            if let Some(flag) = parameter.get("valueBoolean").and_then(read) {
                return Some(flag);
            }
        }
    }
    None
}

fn parameters(args: &Value) -> Option<&Vec<Value>> {
    args.get("parameter")
        .and_then(|value| value.as_array())
        .or_else(|| {
            args.pointer("/resource/parameter")
                .and_then(|value| value.as_array())
        })
}

fn optional_usize(args: &Value, names: &[&str]) -> Option<usize> {
    for name in names {
        if let Some(value) = args.get(*name).and_then(|item| item.as_u64()) {
            return Some(value as usize);
        }
        if let Some(text) = args.get(*name).and_then(|item| item.as_str()) {
            if let Ok(value) = text.parse::<usize>() {
                return Some(value);
            }
        }
    }
    let parameters = parameters(args)?;
    for name in names {
        for parameter in parameters {
            if parameter.get("name").and_then(|value| value.as_str()) != Some(*name) {
                continue;
            }
            if let Some(value) = parameter.get("valueInteger").and_then(|item| item.as_u64()) {
                return Some(value as usize);
            }
        }
    }
    None
}

fn required<'a>(args: &'a Value, names: &[&str]) -> Result<&'a str, FhirError> {
    optional(args, names).ok_or_else(|| FhirError::Invalid(format!("{} is required", names[0])))
}
