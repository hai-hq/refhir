//! Commit-time revalidation: a write that rests on what some queries returned is refused when one
//! of them no longer returns it.
//!
//! A client reads, decides, and writes. `If-Match` guards the one resource written; the rest of
//! what the decision rested on is unguarded, and a resource that newly *joins* a result (the
//! allergy recorded while an agent decided to prescribe) has no version to match at all. So a
//! write can carry *assumptions*: each a query (`udfPath` and `args`, as a `/sync` live query
//! names one) and the fingerprint of the result the client relied on.
//!
//! The write's own transaction re-runs each query before the write's handler, and refuses the
//! write if a fingerprint differs. When they match, the query's reads are in the transaction's
//! read set, so a commit that lands in them before this one commits is an OCC conflict: the
//! operation runs again from the start, assumptions included. The check and the write are one
//! step, with nothing new in the committer, and nothing is kept between requests.

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::catalog::Catalog;
use crate::error::FhirError;

/// Where the server puts the assumptions a write carries, once it has checked how many there are.
/// It is a control argument: what a client puts under the name is dropped, so the limit on how
/// many a write may carry cannot be gone around.
pub const ASSUMPTIONS: &str = "_assumptions";

/// The fingerprint of a query result: the SHA-256, as lowercase hex, of a line
/// `{resourceType}/{id}@{meta.versionId}` for each resource in it, sorted and joined with `\n`.
///
/// The resources of a Bundle are its entries' (an `outcome` entry, a search's warning, is not
/// one); any other result is the one resource it is. No result (a read of a resource that is not
/// there) has none, and its fingerprint is the SHA-256 of nothing. A client computes the same thing
/// from the result it was given.
pub fn fingerprint(result: Option<&Value>) -> String {
    let mut lines: Vec<String> = Vec::new();
    match result {
        Some(bundle) if bundle.get("resourceType").and_then(Value::as_str) == Some("Bundle") => {
            for entry in bundle
                .get("entry")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if entry.pointer("/search/mode").and_then(Value::as_str) == Some("outcome") {
                    continue;
                }
                if let Some(resource) = entry.get("resource") {
                    lines.push(line(resource));
                }
            }
        }
        Some(resource) if resource.get("resourceType").is_some() => lines.push(line(resource)),
        _ => {}
    }
    lines.sort();
    let digest = Sha256::digest(lines.join("\n").as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn line(resource: &Value) -> String {
    let text = |pointer: &str| {
        resource
            .pointer(pointer)
            .and_then(Value::as_str)
            .unwrap_or("")
    };
    format!(
        "{}/{}@{}",
        text("/resourceType"),
        text("/id"),
        text("/meta/versionId")
    )
}

/// Refuse the operation if any assumption in `args` no longer holds. Each query runs in `tx`, as
/// the caller: with the caller's scopes and patient compartment, so an assumption can find out
/// nothing a search of the caller's own could not.
pub(crate) fn check(
    tx: &mut refhir_database::Transaction,
    catalog: &Catalog,
    args: &Value,
) -> Result<(), FhirError> {
    let Some(assumptions) = args.get(ASSUMPTIONS) else {
        return Ok(());
    };
    let assumptions = assumptions
        .as_array()
        .ok_or_else(|| FhirError::Invalid("assumptions must be an array".into()))?;
    for (index, assumption) in assumptions.iter().enumerate() {
        let number = index + 1;
        let path = assumption
            .get("udfPath")
            .and_then(Value::as_str)
            .ok_or_else(|| FhirError::Invalid(format!("assumption {number} has no udfPath")))?;
        let (type_name, op) = path
            .split_once('/')
            .filter(|(_, op)| matches!(*op, "search" | "read"))
            .ok_or_else(|| {
                FhirError::Invalid(format!(
                    "assumption {number} is {path}, which is not a search or a read: an \
                     assumption is a {{type}}/search or a {{type}}/read"
                ))
            })?;
        let expected = assumption
            .get("fingerprint")
            .and_then(Value::as_str)
            .filter(|text| text.len() == 64 && text.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .ok_or_else(|| {
                FhirError::Invalid(format!(
                    "assumption {number} needs a fingerprint: the SHA-256 of its result, as 64 \
                     hex digits"
                ))
            })?
            .to_ascii_lowercase();
        let mut query = match assumption.get("args") {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(object)) => object.clone(),
            Some(_) => {
                return Err(FhirError::Invalid(format!(
                    "assumption {number}: args must be an object"
                )))
            }
        };
        // What the client put under a control argument's name is not the server's word; the
        // caller's own scopes and compartment are.
        for name in crate::run::CONTROL_ARGS {
            query.remove(name);
        }
        for name in ["_readScopes", crate::search::PATIENT_COMPARTMENT] {
            if let Some(value) = args.get(name) {
                query.insert(name.into(), value.clone());
            }
        }
        let described = describe(type_name, op, &query);
        let named = |err: FhirError| name_assumption(number, &described, err);
        // A search that names no page reads every match, and a write may carry several: each is
        // held to the largest page a search returns, and one that matches more is refused rather
        // than read whole.
        let capped = op == "search" && !query.contains_key("_count");
        if capped {
            query.insert(
                "_count".into(),
                Value::String(crate::run::MAX_PAGE.to_string()),
            );
        }
        catalog.deny_response_read(type_name).map_err(named)?;
        let result = match crate::run::dispatch(tx, catalog, path, &Value::Object(query)) {
            Ok(value) => Some(value),
            // A resource that is not there is a result too: the one the client relied on, if it
            // read it as missing, and a change if it read it as there.
            Err(FhirError::NotFound(_) | FhirError::Gone(_)) if op == "read" => None,
            Err(err) => return Err(named(err)),
        };
        if capped && result.as_ref().is_some_and(has_next_page) {
            return Err(FhirError::Invalid(format!(
                "assumption {number} ({described}) matches more than {} resources: narrow the \
                 query, or name the _count of the page the write rests on",
                crate::run::MAX_PAGE
            )));
        }
        if fingerprint(result.as_ref()) != expected {
            return Err(FhirError::Precondition(format!(
                "assumption {number} no longer holds: the result of {described} has changed \
                 since it was read"
            )));
        }
    }
    Ok(())
}

fn has_next_page(bundle: &Value) -> bool {
    bundle
        .get("link")
        .and_then(Value::as_array)
        .is_some_and(|links| {
            links
                .iter()
                .any(|link| link.get("relation").and_then(Value::as_str) == Some("next"))
        })
}

/// The query as a person would write it: `AllergyIntolerance?patient=Patient/p1` or
/// `Patient/p1`, without what the server added.
fn describe(type_name: &str, op: &str, query: &Map<String, Value>) -> String {
    if op == "read" {
        let id = query.get("id").and_then(Value::as_str).unwrap_or("");
        return format!("{type_name}/{id}");
    }
    let mut parts = Vec::new();
    for (name, value) in query {
        if crate::run::CONTROL_ARGS.contains(&name.as_str()) {
            continue;
        }
        match value {
            Value::Array(items) => {
                for item in items {
                    parts.push(format!("{name}={}", item.as_str().unwrap_or("")));
                }
            }
            Value::String(text) => parts.push(format!("{name}={text}")),
            other => parts.push(format!("{name}={other}")),
        }
    }
    if parts.is_empty() {
        type_name.to_string()
    } else {
        format!("{type_name}?{}", parts.join("&"))
    }
}

/// Say which assumption a failure came from, keeping the kind of failure (and so its status).
fn name_assumption(number: usize, described: &str, err: FhirError) -> FhirError {
    let prefix = |message: String| format!("assumption {number} ({described}): {message}");
    match err {
        FhirError::NotFound(message) => FhirError::NotFound(prefix(message)),
        FhirError::Gone(message) => FhirError::Gone(prefix(message)),
        FhirError::Conflict(message) => FhirError::Conflict(prefix(message)),
        FhirError::Precondition(message) => FhirError::Precondition(prefix(message)),
        FhirError::Invalid(message) => FhirError::Invalid(prefix(message)),
        FhirError::UnknownResource(message) => FhirError::UnknownResource(prefix(message)),
        FhirError::Unsupported(message) => FhirError::Unsupported(prefix(message)),
        FhirError::Storage(message) => FhirError::Storage(prefix(message)),
        FhirError::Unavailable(message) => FhirError::Unavailable(prefix(message)),
        FhirError::Forbidden(message) => FhirError::Forbidden(prefix(message)),
        FhirError::MethodNotAllowed(message) => FhirError::MethodNotAllowed(prefix(message)),
        other @ (FhirError::Outcome(_) | FhirError::Unprocessable(_)) => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_fingerprint_is_of_the_resources_and_their_versions_in_any_order() {
        let one = json!({"resourceType": "Bundle", "entry": [
            {"resource": {"resourceType": "AllergyIntolerance", "id": "a", "meta": {"versionId": "3"}}},
            {"resource": {"resourceType": "Patient", "id": "p", "meta": {"versionId": "1"}}, "search": {"mode": "include"}},
            {"resource": {"resourceType": "OperationOutcome"}, "search": {"mode": "outcome"}}
        ]});
        let other = json!({"resourceType": "Bundle", "entry": [
            {"resource": {"resourceType": "Patient", "id": "p", "meta": {"versionId": "1"}}},
            {"resource": {"resourceType": "AllergyIntolerance", "id": "a", "meta": {"versionId": "3"}}}
        ]});
        assert_eq!(fingerprint(Some(&one)), fingerprint(Some(&other)));
        // The lines the client hashes, spelled out, so the clients can be checked against it.
        let expected: String = Sha256::digest(b"AllergyIntolerance/a@3\nPatient/p@1")
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        assert_eq!(fingerprint(Some(&one)), expected);
        let newer = json!({"resourceType": "Bundle", "entry": [
            {"resource": {"resourceType": "AllergyIntolerance", "id": "a", "meta": {"versionId": "4"}}},
            {"resource": {"resourceType": "Patient", "id": "p", "meta": {"versionId": "1"}}}
        ]});
        assert_ne!(fingerprint(Some(&one)), fingerprint(Some(&newer)));
    }

    #[test]
    fn nothing_and_an_empty_bundle_are_the_same_result() {
        let empty = json!({"resourceType": "Bundle", "type": "searchset", "total": 0});
        assert_eq!(fingerprint(None), fingerprint(Some(&empty)));
        assert_eq!(
            fingerprint(None),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        let patient = json!({"resourceType": "Patient", "id": "p", "meta": {"versionId": "7"}});
        let digest: String = Sha256::digest(b"Patient/p@7")
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        assert_eq!(fingerprint(Some(&patient)), digest);
    }
}
