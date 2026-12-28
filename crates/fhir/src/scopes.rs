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

/// A SMART resource scope (`user/Patient.rs`, v1's `user/Patient.read`), taken apart.
///
/// [`scope_allows`] and [`narrow_scopes`] both read a scope through here, so they cannot differ on
/// what one says: a scope this does not read allows nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceScope<'a> {
    /// `patient`, `user` or `system`.
    pub context: &'a str,
    /// A resource type, or `*` for them all.
    pub resource_type: &'a str,
    /// What it allows: some of `cruds`, in that order. Empty when it names no permission there is.
    pub letters: String,
    /// The search that limits it (`category=vital-signs`), without its `?`.
    pub query: Option<&'a str>,
}

impl<'a> ResourceScope<'a> {
    /// `None` for what is not a resource scope, such as `openid`, `launch/patient` or
    /// `deidentified`, and for one with no permission (`user/Patient`), which grants nothing.
    pub fn parse(scope: &'a str) -> Option<Self> {
        let (head, query) = match scope.split_once('?') {
            Some((head, query)) => (head, Some(query)),
            None => (scope, None),
        };
        let (context, rest) = head.split_once('/')?;
        if !matches!(context, "patient" | "user" | "system") || rest.contains('/') {
            return None;
        }
        let (resource_type, permission) = rest.split_once('.')?;
        Some(Self {
            context,
            resource_type,
            letters: v2_letters(permission),
            query,
        })
    }

    /// The part of this scope that `limit` allows too, or `None` when they share nothing. It keeps
    /// this scope's query and its patient, so it never reaches further than this scope does.
    fn within(&self, limit: &ResourceScope<'_>) -> Option<String> {
        // A limit is not known to hold where its query is not looked at, so one with a query
        // allows nothing here.
        if limit.query.is_some() {
            return None;
        }
        let resource_type = match (self.resource_type, limit.resource_type) {
            (held, "*") => held,
            ("*", limit) => limit,
            (held, limit) if held == limit => held,
            _ => return None,
        };
        let letters: String = self
            .letters
            .chars()
            .filter(|letter| limit.letters.contains(*letter))
            .collect();
        if letters.is_empty() {
            return None;
        }
        // `system/` reaches what `user/` does not: the audit trail, the change feed, `$install`.
        let context = match self.context {
            "system" => limit.context,
            context => context,
        };
        let query = self
            .query
            .map(|query| format!("?{query}"))
            .unwrap_or_default();
        Some(format!("{context}/{resource_type}.{letters}{query}"))
    }
}

/// `scopes` cut down to what `limits` allow as well. What is not a resource scope is kept: it
/// allows nothing, and `deidentified` holds its token to a view.
pub fn narrow_scopes(scopes: &[String], limits: &[String]) -> Vec<String> {
    let limits: Vec<ResourceScope<'_>> = limits
        .iter()
        .filter_map(|limit| ResourceScope::parse(limit))
        .collect();
    let mut narrowed = Vec::new();
    for scope in scopes {
        match ResourceScope::parse(scope) {
            None => narrowed.push(scope.clone()),
            Some(held) => narrowed.extend(limits.iter().filter_map(|limit| held.within(limit))),
        }
    }
    narrowed
}

pub fn scope_allows(scope: &str, resource_type: &str, interaction: &str) -> bool {
    let Some(scope) = ResourceScope::parse(scope) else {
        return false;
    };
    if scope.resource_type != "*" && scope.resource_type != resource_type {
        return false;
    }
    if interaction == "install" {
        return resource_type == "ImplementationGuide"
            && scope.context == "system"
            && letters_allow(&scope.letters, "create");
    }
    letters_allow(&scope.letters, interaction)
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
    fn narrowed_scopes_allow_only_what_both_allow() {
        let narrow = |held: &[&str], limits: &[&str]| narrow_scopes(&scopes(held), &scopes(limits));
        for (held, limits, left) in [
            // Reading is what is left of a scope that also writes, in v1's words or v2's.
            (
                &["user/*.cruds"][..],
                &["system/*.rs"][..],
                &["user/*.rs"][..],
            ),
            (
                &["user/Patient.*"],
                &["system/*.read"],
                &["user/Patient.rs"],
            ),
            (&["user/Patient.write"], &["system/*.rs"], &[]),
            // The narrower type wins, whichever side names it.
            (
                &["user/*.rs"],
                &["system/Patient.cruds"],
                &["user/Patient.rs"],
            ),
            (&["user/Patient.rs"], &["system/Observation.rs"], &[]),
            (
                &["user/*.cruds"],
                &["system/Patient.rs", "system/Observation.c"],
                &["user/Patient.rs", "user/Observation.c"],
            ),
            // A patient's scope stays that patient's, and a query stays on the scope it limits.
            (
                &["patient/Observation.cruds?category=vital-signs"],
                &["system/*.rs"],
                &["patient/Observation.rs?category=vital-signs"],
            ),
            // `system/` is given up to a `user/` limit, and never gained from a `system/` one.
            (&["system/*.rs"], &["user/*.rs"], &["user/*.rs"]),
            // What grants nothing is kept: `deidentified` holds the token to a view.
            (
                &["deidentified", "openid", "user/*.cruds"],
                &["system/*.r"],
                &["deidentified", "openid", "user/*.r"],
            ),
            // A limit that is not understood allows nothing.
            (&["user/*.cruds"], &["everything"], &[]),
            (&["user/*.cruds"], &["system/*.rs?_id=p1"], &[]),
        ] {
            assert_eq!(narrow(held, limits), scopes(left), "{held:?} to {limits:?}");
        }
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
