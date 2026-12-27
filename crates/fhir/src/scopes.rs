//! SMART v1 and v2 resource scopes, as the engine applies them.
//!
//! The server puts the scopes of the caller's token on an operation's arguments (`_readScopes`).
//! Where they are there, the engine checks every interaction it performs against them: the one
//! the operation names, each entry of a Bundle, the types a search reaches through `_has`, a
//! chain or an include. So a request is judged by what it does, not by the URL it came in on,
//! and a write-only token cannot read through a batch, GraphQL or a compartment search. Where
//! they are not there (the server's own work, or a server without authorization) nothing is
//! checked here.

use serde_json::Value;

use crate::error::FhirError;

/// The scopes of the caller's token, where the server put them on the arguments.
pub(crate) fn caller_scopes(args: &Value) -> Option<Vec<String>> {
    args.get("_readScopes")
        .and_then(|value| value.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect()
        })
}

/// What a token's scopes let it see of a type for an interaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Reach {
    /// Every resource of the type.
    All,
    /// Only resources that match one of these searches: the token's scopes for the type carry a
    /// query (`patient/Observation.rs?category=vital-signs`) and none is without one.
    Matching(Vec<String>),
}

/// How far `scopes` reach into `resource_type` for `interaction`, or a refusal when they do not
/// reach it at all.
pub(crate) fn reach(
    scopes: &[String],
    resource_type: &str,
    interaction: &str,
) -> Result<Reach, FhirError> {
    let mut queries = Vec::new();
    for scope in scopes {
        if !scope_allows(scope, resource_type, interaction) {
            continue;
        }
        match scope.split_once('?') {
            Some((_, query)) if !query.trim().is_empty() => queries.push(query.to_string()),
            _ => return Ok(Reach::All),
        }
    }
    if queries.is_empty() {
        return Err(refused(resource_type, interaction));
    }
    queries.sort();
    queries.dedup();
    Ok(Reach::Matching(queries))
}

/// Refuse unless `scopes` allow `interaction` on at least some of `resource_type`.
pub(crate) fn require(
    scopes: &[String],
    resource_type: &str,
    interaction: &str,
) -> Result<(), FhirError> {
    reach(scopes, resource_type, interaction).map(|_| ())
}

fn refused(resource_type: &str, interaction: &str) -> FhirError {
    FhirError::Forbidden(format!(
        "scope does not allow {interaction} of {resource_type}, which this request does"
    ))
}

/// The interactions an engine operation performs on its type, as SMART names them. An operation
/// not listed checks its own scopes (the SDC and terminology operations read with `_readScopes`)
/// or is checked by the server before it runs.
pub(crate) fn operation_interactions(
    op: &str,
    args: &Value,
    update_create: bool,
) -> Vec<&'static str> {
    let has = |name: &str| {
        args.get(name)
            .and_then(|value| value.as_str())
            .is_some_and(|text| !text.trim().is_empty())
    };
    match op {
        "create" => vec!["create"],
        // Whether a match exists is an answer to a search.
        "conditional-create" if has("ifNoneExist") => vec!["create", "search"],
        "conditional-create" => vec!["create"],
        "read"
        | "vread"
        | "$meta"
        | "$everything"
        | "$document"
        | "$summary"
        | "$health-cards-issue" => vec!["read"],
        "$validate" if args.get("resource").is_none() => vec!["read"],
        "history" if has("id") => vec!["read"],
        "history" | "search" | "$match" => vec!["search"],
        "update" if update_create => vec!["update", "create"],
        "update" | "patch" | "$meta-add" | "$meta-delete" => vec!["update"],
        "conditional-update" if update_create => vec!["update", "create", "search"],
        "conditional-update" => vec!["update", "search"],
        "delete" => vec!["delete"],
        "conditional-delete" => vec!["delete", "search"],
        _ => Vec::new(),
    }
}

/// The interactions a Bundle entry performs on the type its URL names: the type the entry acts
/// on, whatever its `resource` says it is.
pub(crate) fn entry_interactions(
    method: &str,
    query: Option<&str>,
    if_none_exist: bool,
    has_id: bool,
    update_create: bool,
) -> Vec<&'static str> {
    let conditional = query.is_some_and(|query| !query.trim().is_empty());
    let mut needs = match method {
        "GET" | "HEAD" if has_id && !conditional => vec!["read"],
        "GET" | "HEAD" => vec!["search"],
        "POST" => vec!["create"],
        "PUT" if update_create || conditional => vec!["update", "create"],
        "PUT" | "PATCH" => vec!["update"],
        "DELETE" => vec!["delete"],
        _ => vec!["update"],
    };
    if (conditional && method != "GET" && method != "HEAD") || if_none_exist {
        needs.push("search");
    }
    needs
}

pub fn scope_allows(scope: &str, resource_type: &str, interaction: &str) -> bool {
    if interaction == "install" {
        return install_scope_allows(scope, resource_type);
    }
    let scope = scope.split_once('?').map(|(head, _)| head).unwrap_or(scope);
    let mut parts = scope.split('/');
    let context = parts.next().unwrap_or("");
    if !matches!(context, "patient" | "user" | "system") {
        return false;
    }
    let Some(rest) = parts.next() else {
        return false;
    };
    if parts.next().is_some() {
        return false;
    }
    // A scope with no permission suffix grants nothing.
    let Some((type_name, permission)) = rest.split_once('.') else {
        return false;
    };
    if type_name != "*" && type_name != resource_type {
        return false;
    }
    letters_allow(&v2_letters(permission), interaction)
}

fn install_scope_allows(scope: &str, resource_type: &str) -> bool {
    if resource_type != "ImplementationGuide" {
        return false;
    }
    let scope = scope.split_once('?').map(|(head, _)| head).unwrap_or(scope);
    let mut parts = scope.split('/');
    let context = parts.next().unwrap_or("");
    if context != "system" {
        return false;
    }
    let Some(rest) = parts.next() else {
        return false;
    };
    if parts.next().is_some() {
        return false;
    }
    let Some((type_name, permission)) = rest.split_once('.') else {
        return false;
    };
    if type_name != "*" && type_name != "ImplementationGuide" {
        return false;
    }
    letters_allow(&v2_letters(permission), "create")
}

fn v2_letters(permission: &str) -> String {
    match permission {
        "read" => "rs".into(),
        "write" => "cud".into(),
        "*" => "cruds".into(),
        letters if is_cruds(letters) => letters.to_string(),
        _ => String::new(),
    }
}

fn is_cruds(letters: &str) -> bool {
    if letters.is_empty() {
        return false;
    }
    let mut last = 0usize;
    for ch in letters.chars() {
        let Some(index) = "cruds".find(ch) else {
            return false;
        };
        if index < last {
            return false;
        }
        last = index + 1;
    }
    true
}

fn letters_allow(letters: &str, interaction: &str) -> bool {
    let needed = match interaction {
        "create" => "c",
        "read" | "vread" => "r",
        "update" | "write" | "patch" => "u",
        "delete" => "d",
        "search" => "s",
        "*" => "cruds",
        _ => return false,
    };
    if interaction == "write" {
        return letters.contains('c') || letters.contains('u') || letters.contains('d');
    }
    needed.chars().all(|letter| letters.contains(letter))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scopes(list: &[&str]) -> Vec<String> {
        list.iter().map(|scope| scope.to_string()).collect()
    }

    #[test]
    fn a_query_on_a_scope_limits_what_it_reaches() {
        let only_vitals = scopes(&["patient/Observation.rs?category=vital-signs"]);
        assert_eq!(
            reach(&only_vitals, "Observation", "search").unwrap(),
            Reach::Matching(vec!["category=vital-signs".into()])
        );
        assert!(reach(&only_vitals, "Condition", "search").is_err());
        let both = scopes(&[
            "patient/Observation.rs?category=vital-signs",
            "patient/Observation.rs",
        ]);
        assert_eq!(reach(&both, "Observation", "read").unwrap(), Reach::All);
    }

    #[test]
    fn a_scope_with_no_permission_grants_nothing() {
        for interaction in ["create", "read", "update", "delete", "search"] {
            assert!(!scope_allows("user/Patient", "Patient", interaction));
            assert!(!scope_allows("patient/*", "Observation", interaction));
        }
        assert!(!scope_allows(
            "system/ImplementationGuide",
            "ImplementationGuide",
            "install"
        ));
        assert!(scope_allows("user/Patient.rs", "Patient", "read"));
    }

    #[test]
    fn a_conditional_entry_is_also_a_search() {
        assert_eq!(
            entry_interactions("POST", None, true, false, false),
            ["create", "search"]
        );
        assert_eq!(
            entry_interactions("DELETE", Some("identifier=x"), false, false, false),
            ["delete", "search"]
        );
        assert_eq!(
            entry_interactions("GET", None, false, true, false),
            ["read"]
        );
        assert_eq!(
            entry_interactions("GET", Some("code=x"), false, false, false),
            ["search"]
        );
    }
}
