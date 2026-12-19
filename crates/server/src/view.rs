//! The de-identified view, as the server asks the engine for it.
//!
//! The engine does the work (`refhir_fhir::DeidentifyPolicy`): it de-identifies what an operation
//! returns when the operation's arguments ask for it (`_deidentify`) or the caller's scopes hold
//! them to it (`deidentified`). What the server adds is the key the pseudonyms are made with,
//! which is never the client's: one per REST request, so a value has one pseudonym everywhere in
//! the answer (a GraphQL query's fields, a batch's entries), and one per live query or MCP
//! subscription, for as long as it is watched.

use std::sync::{Arc, OnceLock};

use axum::body::Body;
use axum::http::Request;
use axum::middleware::Next;
use axum::response::Response;
use serde_json::{json, Value};

/// What a request asked of the view, and the key its pseudonyms are made with.
pub(crate) struct RequestView {
    /// `_deidentify` as the request's query gave it, for the operations whose arguments are not
    /// read from the query (a read, `$everything`, GraphQL).
    deidentify: Option<String>,
    key: OnceLock<String>,
}

impl RequestView {
    pub(crate) fn new(deidentify: Option<String>) -> Arc<Self> {
        Arc::new(Self {
            deidentify,
            key: OnceLock::new(),
        })
    }

    /// A view with a key of its own, kept by whoever watches a query.
    pub(crate) fn with_key(deidentify: Option<String>, key: String) -> Arc<Self> {
        let view = Self::new(deidentify);
        let _ = view.key.set(key);
        view
    }

    fn key(&self) -> String {
        self.key.get_or_init(refhir_fhir::new_pseudonym_key).clone()
    }
}

tokio::task_local! {
    /// The view of the request being handled.
    pub(crate) static REQUEST_VIEW: Arc<RequestView>;
}

/// The value of `_deidentify` in a raw query, when it is there.
pub(crate) fn query_flag(query: Option<&str>) -> Option<String> {
    query?.split('&').find_map(|pair| {
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        (name == refhir_fhir::DEIDENTIFY).then(|| value.to_string())
    })
}

/// Whether `scopes` hold their holder to the de-identified view.
pub(crate) fn is_deidentified(scopes: &[String]) -> bool {
    scopes
        .iter()
        .any(|scope| scope == refhir_fhir::DEIDENTIFIED_SCOPE)
}

/// Put the view on an operation's arguments: drop a key the client sent, carry over the
/// request's `_deidentify`, and give a key wherever the answer will be de-identified.
pub(crate) fn stamp(args: &mut Value) {
    let Some(object) = args.as_object_mut() else {
        return;
    };
    object.remove(refhir_fhir::PSEUDONYM_KEY);
    let view = REQUEST_VIEW.try_with(Arc::clone).ok();
    if let Some(flag) = view.as_ref().and_then(|view| view.deidentify.clone()) {
        object
            .entry(refhir_fhir::DEIDENTIFY)
            .or_insert_with(|| json!(flag));
    }
    let limited = object
        .get("_readScopes")
        .and_then(Value::as_array)
        .is_some_and(|scopes| {
            scopes
                .iter()
                .any(|scope| scope.as_str() == Some(refhir_fhir::DEIDENTIFIED_SCOPE))
        });
    if limited || object.contains_key(refhir_fhir::DEIDENTIFY) {
        let key = view
            .map(|view| view.key())
            .unwrap_or_else(refhir_fhir::new_pseudonym_key);
        object.insert(refhir_fhir::PSEUDONYM_KEY.into(), json!(key));
    }
}

/// Every request runs in a view of its own.
pub(crate) async fn view_layer(request: Request<Body>, next: Next) -> Response {
    let view = RequestView::new(query_flag(request.uri().query()));
    REQUEST_VIEW.scope(view, next.run(request)).await
}

/// Why a token held to the de-identified view may not use `path`, where the answer is not made by
/// the engine and so not de-identified: an export, the server's records of its callers, a
/// Subscription's socket, a signed card.
pub(crate) fn refused_path(path: &str) -> Option<&'static str> {
    let segments: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    let first = segments.first().copied().unwrap_or("");
    if segments.contains(&"$export") || first == "export" {
        return Some("an export is written as resources are stored");
    }
    if matches!(first, "_audit" | "_usage" | "_requests") {
        return Some("the server's records of its callers are not de-identified");
    }
    if segments.contains(&"$websocket") {
        return Some("a Subscription sends resources as they are stored");
    }
    if segments.contains(&"$health-cards-issue") || first == "health-cards" {
        return Some("a health card carries the record as it is stored");
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_flag_is_read_from_the_query() {
        assert_eq!(
            query_flag(Some("a=1&_deidentify=true")).as_deref(),
            Some("true")
        );
        assert_eq!(query_flag(Some("_deidentify")).as_deref(), Some(""));
        assert_eq!(query_flag(Some("a=1")), None);
        assert_eq!(query_flag(None), None);
    }

    #[test]
    fn a_client_key_is_dropped_and_a_view_gets_one() {
        let mut args = json!({"_pseudonymKey": "mine", "id": "1"});
        stamp(&mut args);
        assert!(args.get("_pseudonymKey").is_none());
        let mut args = json!({"_deidentify": "true", "_pseudonymKey": "mine"});
        stamp(&mut args);
        let key = args["_pseudonymKey"].as_str().unwrap();
        assert_ne!(key, "mine");
        assert_eq!(key.len(), 64);
    }

    #[test]
    fn exports_and_records_of_callers_are_refused() {
        assert!(refused_path("/$export").is_some());
        assert!(refused_path("/Patient/$export").is_some());
        assert!(refused_path("/export/abc/file").is_some());
        assert!(refused_path("/_audit").is_some());
        assert!(refused_path("/Subscription/1/$websocket").is_some());
        assert!(refused_path("/Patient/1").is_none());
        assert!(refused_path("/Patient").is_none());
    }
}
