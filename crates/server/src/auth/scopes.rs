//! SMART v1 and v2 resource scopes.

pub(crate) fn http_interaction(method: &str, path: &str) -> &'static str {
    if let Some(op) = path.split('/').find(|segment| segment.starts_with('$')) {
        if op == "$install" {
            return "install";
        }
        // It looks for Patients (or RelatedPersons), whatever it is sent with: a token that may search
        // them may match.
        // Only a POST is the operation; any other method on the path is not one, and is judged as
        // what the method is.
        if op == "$match" && method == "POST" {
            return "search";
        }
        // Operations that read, whichever way they are sent: the SDC ones, the summary and health
        // card ones, and the terminology ones, which R4 defines as having no side effects (so a
        // `POST` is only a way to send what does not fit in a URL).
        if matches!(
            op,
            "$populate"
                | "$assemble"
                | "$extract"
                | "$next-question"
                | "$behavior"
                | "$summary"
                | "$health-cards-issue"
                | "$expand"
                | "$expandability"
                | "$validate-code"
                | "$lookup"
                | "$subsumes"
                | "$translate"
        ) {
            return "read";
        }
        // An export writes what is already stored: it reads, and holds only what the token may
        // read, whatever starts it.
        if op == "$export" {
            return "read";
        }
        // Adding or removing tags and security labels changes a resource that exists: an update,
        // however it is sent.
        if matches!(op, "$meta-add" | "$meta-delete") || (op == "$meta" && method == "POST") {
            return "update";
        }
        // `$apply` works out a price and stores nothing. Only a POST is the operation; any other
        // method on the path is not one, and is judged as what the method is.
        if op == "$apply" && method == "POST" {
            return "read";
        }
    }
    match method {
        "GET" | "HEAD" => {
            if is_search_path(path) {
                "search"
            } else {
                "read"
            }
        }
        "POST" => "create",
        "PUT" | "PATCH" => "update",
        "DELETE" => "delete",
        _ => "update",
    }
}

fn is_search_path(path: &str) -> bool {
    let trimmed = path.trim_start_matches('/');
    if trimmed.is_empty() || trimmed.starts_with('_') || trimmed.starts_with('$') {
        return true;
    }
    let mut parts = trimmed.split('/');
    let resource = parts.next().unwrap_or("");
    if resource.is_empty() || matches!(resource, "graphql" | "sync" | "export") {
        return true;
    }
    match (parts.next(), parts.next()) {
        (None, _) => true,
        (Some("_history"), None) => true,
        (Some(id), None) if !id.is_empty() && !id.starts_with('$') && !id.starts_with('_') => false,
        (Some(id), Some("_history"))
            if !id.is_empty() && !id.starts_with('$') && !id.starts_with('_') =>
        {
            false
        }
        _ => false,
    }
}

pub(crate) fn interaction_for(op: &str, subscribe: bool) -> Result<&'static str, String> {
    const READ_OPS: &[&str] = &[
        "read",
        "vread",
        "history",
        "$validate",
        "$meta",
        "$everything",
        "$document",
        "$expand",
        "$expandability",
        "$lookup",
        "$validate-code",
        "$translate",
        "$subsumes",
        "$populate",
        "$assemble",
        "$next-question",
        "$behavior",
        "$extract",
        // It reads the patient's record and stores nothing, as over REST. It is never subscribed:
        // `/sync` refuses that before it asks here.
        "$health-cards-issue",
    ];
    const SEARCH_OPS: &[&str] = &["search"];
    const CREATE_OPS: &[&str] = &["create", "conditional-create"];
    const INSTALL_OPS: &[&str] = &["$install"];
    const UPDATE_OPS: &[&str] = &[
        "update",
        "patch",
        "conditional-update",
        "$meta-add",
        "$meta-delete",
    ];
    const DELETE_OPS: &[&str] = &["delete", "conditional-delete"];
    let interaction = if SEARCH_OPS.contains(&op) {
        "search"
    } else if READ_OPS.contains(&op) {
        "read"
    } else if CREATE_OPS.contains(&op) {
        "create"
    } else if UPDATE_OPS.contains(&op) {
        "update"
    } else if DELETE_OPS.contains(&op) {
        "delete"
    } else if INSTALL_OPS.contains(&op) {
        "install"
    } else {
        return Err(format!("unsupported operation {op}"));
    };
    if subscribe && !matches!(interaction, "read" | "search") {
        return Err(format!("{op} writes and cannot be subscribed"));
    }
    Ok(interaction)
}

/// One copy of the rules, which the engine applies to each interaction it performs.
pub(crate) use refhir_fhir::scope_allows;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_apply_is_a_read_only_as_a_post() {
        assert_eq!(
            http_interaction("POST", "/ChargeItemDefinition/d/$apply"),
            "read"
        );
        // Any other method on the path is not the operation, and is judged as what it is.
        assert_eq!(http_interaction("PUT", "/Patient/$apply"), "update");
        assert_eq!(http_interaction("PATCH", "/Patient/$apply"), "update");
        assert_eq!(http_interaction("DELETE", "/Patient/$apply"), "delete");
        assert_eq!(http_interaction("GET", "/Patient/p/$apply"), "read");
    }

    #[test]
    fn a_submit_and_an_apply_are_not_operations_a_live_query_can_run() {
        assert!(interaction_for("$submit", false).is_err());
        assert!(interaction_for("$apply", false).is_err());
    }

    #[test]
    fn changing_meta_is_an_update() {
        assert_eq!(http_interaction("POST", "/Patient/p/$meta"), "update");
        assert_eq!(http_interaction("POST", "/Patient/p/$meta-add"), "update");
        assert_eq!(
            http_interaction("POST", "/Patient/p/$meta-delete"),
            "update"
        );
        assert_eq!(http_interaction("GET", "/Patient/p/$meta"), "read");
    }

    #[test]
    fn a_match_is_a_search_only_as_a_post() {
        assert_eq!(http_interaction("POST", "/Patient/$match"), "search");
        // Any other method on the path is judged as what it is.
        assert_eq!(http_interaction("PUT", "/Patient/$match"), "update");
        assert_eq!(http_interaction("PATCH", "/Patient/$match"), "update");
        assert_eq!(http_interaction("DELETE", "/Patient/$match"), "delete");
        assert_eq!(http_interaction("GET", "/Patient/$match"), "read");
    }

    #[test]
    fn v1_read_covers_search() {
        assert!(scope_allows("user/Patient.read", "Patient", "search"));
        assert!(scope_allows("user/Patient.read", "Patient", "read"));
        assert!(!scope_allows("user/Patient.read", "Patient", "create"));
        assert!(!scope_allows("user/Patient.read", "Observation", "read"));
        assert!(!scope_allows("user/Patient.read", "*", "read"));
        assert!(scope_allows("user/*.read", "*", "search"));
    }

    #[test]
    fn v2_letters_distinguish_search_and_create() {
        assert!(scope_allows(
            "patient/Observation.rs",
            "Observation",
            "read"
        ));
        assert!(scope_allows(
            "patient/Observation.rs",
            "Observation",
            "search"
        ));
        assert!(!scope_allows(
            "patient/Observation.rs",
            "Observation",
            "create"
        ));
        assert!(scope_allows("user/*.cruds", "Patient", "delete"));
        assert!(scope_allows(
            "patient/Observation.rs?category=vital-signs",
            "Observation",
            "read"
        ));
        assert!(!scope_allows("launch/patient", "Patient", "read"));
        assert!(!scope_allows("openid", "Patient", "read"));
    }

    #[test]
    fn install_requires_system_write_on_implementation_guide() {
        assert!(scope_allows(
            "system/*.write",
            "ImplementationGuide",
            "install"
        ));
        assert!(scope_allows(
            "system/ImplementationGuide.write",
            "ImplementationGuide",
            "install"
        ));
        assert!(scope_allows(
            "system/*.cruds",
            "ImplementationGuide",
            "install"
        ));
        assert!(!scope_allows(
            "user/*.cruds",
            "ImplementationGuide",
            "install"
        ));
        assert!(!scope_allows(
            "patient/*.write",
            "ImplementationGuide",
            "install"
        ));
        assert!(!scope_allows("system/*.write", "Patient", "install"));
        assert!(!scope_allows(
            "system/Patient.write",
            "ImplementationGuide",
            "install"
        ));
        assert!(!scope_allows(
            "system/*.read",
            "ImplementationGuide",
            "install"
        ));
        assert_eq!(
            http_interaction("POST", "/ImplementationGuide/$install"),
            "install"
        );
    }
}
