//! Stale-safe writes: a write that names what it rested on, and is refused if any of it changed.
//!
//! A read answers with the version of each resource it returned, as a compact token
//! (`AllergyIntolerance/9@3`, [`token`]). A write may carry the tokens of everything its decision
//! rested on (`_basis`), not only the resource it writes. Each is read again inside the write's
//! own transaction, and the write is refused (`409`) when one is at another version now, or gone.
//!
//! The check is part of the transaction, so nothing can slip in between it and the write: the
//! reads it makes are in the transaction's read set, and a write that lands on one of those
//! resources after the snapshot was taken fails the commit, which runs the operation again
//! against the newer snapshot, where the check finds the change.

use serde_json::Value;

use crate::catalog::Catalog;
use crate::error::FhirError;

/// The argument a write carries its basis in: an array of tokens.
pub const BASIS: &str = "_basis";

/// The basis token of `resource`: `Type/id@versionId`, or `None` for a resource with no id or
/// version (an OperationOutcome, or one not stored yet).
pub fn token(resource: &Value) -> Option<String> {
    let type_name = resource.get("resourceType")?.as_str()?;
    let id = resource.get("id")?.as_str()?;
    let version = resource.pointer("/meta/versionId")?.as_str()?;
    Some(format!("{type_name}/{id}@{version}"))
}

/// The basis tokens of what an operation returned: a resource, or each resource of a Bundle
/// (nested Bundles included), each once.
pub fn tokens(value: &Value) -> Vec<String> {
    let mut found = Vec::new();
    collect(value, &mut found);
    found
}

fn collect(value: &Value, found: &mut Vec<String>) {
    if value.get("resourceType").and_then(Value::as_str) == Some("Bundle") {
        for entry in value
            .get("entry")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(resource) = entry.get("resource") {
                collect(resource, found);
            }
        }
        return;
    }
    if let Some(token) = token(value) {
        if !found.contains(&token) {
            found.push(token);
        }
    }
}

/// A token taken apart: `Patient/1@7` and `Patient/1/_history/7` are both `("Patient", "1", "7")`.
fn parse(token: &str) -> Result<(&str, &str, &str), FhirError> {
    let bad = || FhirError::Invalid(format!("basis token `{token}` is not Type/id@versionId"));
    let (reference, version) = match token.split_once('@') {
        Some(parts) => parts,
        None => token.split_once("/_history/").ok_or_else(bad)?,
    };
    let (type_name, id) = reference.split_once('/').ok_or_else(bad)?;
    if type_name.is_empty() || id.is_empty() || version.is_empty() || id.contains('/') {
        return Err(bad());
    }
    Ok((type_name, id, version))
}

/// The tokens a write's `_basis` holds, or `None` when it has none.
pub fn basis_arg(args: &Value) -> Result<Option<Vec<String>>, FhirError> {
    match args.get(BASIS) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| FhirError::Invalid(format!("{BASIS} is an array of strings")))
            })
            .collect::<Result<Vec<_>, _>>()
            .map(Some),
        Some(Value::String(text)) => Ok(Some(
            text.split(',')
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(str::to_string)
                .collect(),
        )),
        Some(_) => Err(FhirError::Invalid(format!(
            "{BASIS} is an array of strings"
        ))),
    }
}

/// Refuse the write `args` describe when a resource its basis names has changed since.
pub(crate) fn check(
    tx: &mut refhir_database::Transaction,
    catalog: &Catalog,
    args: &Value,
) -> Result<(), FhirError> {
    let Some(tokens) = basis_arg(args)? else {
        return Ok(());
    };
    let mut changed = Vec::new();
    for token in &tokens {
        let (type_name, id, version) = parse(token)?;
        let model = catalog.get(type_name)?;
        match crate::ops::read(tx, model, id) {
            Ok(current) => {
                let now = current
                    .pointer("/meta/versionId")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if now != version {
                    changed.push(format!(
                        "{type_name}/{id} is at version {now}, not {version}"
                    ));
                }
            }
            Err(FhirError::NotFound(_) | FhirError::Gone(_)) => {
                changed.push(format!("{type_name}/{id} has been deleted"));
            }
            Err(err) => return Err(err),
        }
    }
    if changed.is_empty() {
        return Ok(());
    }
    Err(FhirError::Conflict(format!(
        "what this write rested on has changed since it was read: {}. Read again and decide \
         on what is there now",
        changed.join("; ")
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_token_names_type_id_and_version() {
        let resource = json!({"resourceType": "Patient", "id": "1", "meta": {"versionId": "7"}});
        assert_eq!(token(&resource).as_deref(), Some("Patient/1@7"));
        assert_eq!(parse("Patient/1@7").unwrap(), ("Patient", "1", "7"));
        assert_eq!(
            parse("Patient/1/_history/7").unwrap(),
            ("Patient", "1", "7")
        );
        assert!(parse("Patient@7").is_err());
        assert!(parse("Patient/1").is_err());
    }

    #[test]
    fn a_bundle_gives_the_token_of_each_resource_once() {
        let bundle = json!({"resourceType": "Bundle", "entry": [
            {"resource": {"resourceType": "Patient", "id": "1", "meta": {"versionId": "7"}}},
            {"resource": {"resourceType": "Patient", "id": "1", "meta": {"versionId": "7"}}},
            {"resource": {"resourceType": "OperationOutcome"}}
        ]});
        assert_eq!(tokens(&bundle), vec!["Patient/1@7".to_string()]);
    }
}
