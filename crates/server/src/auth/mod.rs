//! SMART scope checks in front of dispatch. Handlers do not see tokens.

mod access;
mod interact;
mod oauth;
mod oidc;
mod scopes;
mod signing;
mod store;
mod trust;

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};

use refhir_database::Database;
use refhir_fhir::{narrow_scopes, resource_in_compartment, Catalog, FhirError};

use crate::http::AppState;

use scopes::{interaction_for, scope_allows};
use store::normalize_patient_id;

pub use access::ACCESS_HEADER;
pub use oidc::{FhirUserLookup, Oidc, OidcConfig};
pub use store::SmartStore;
pub use trust::SmartTrust;
pub(crate) use trust::TrustCell;

#[cfg(test)]
pub(crate) use interact::patient_exists;
pub(crate) use interact::{interact_get, interact_post, oidc_callback};
pub(crate) use oauth::{
    authorize, configuration, ehr_launch, introspect, issue, issuer, jwks, manage,
    parse_authorize_form, register, revoke, security_extension, style,
};
pub(crate) use scopes::http_interaction;

tokio::task_local! {
    /// The scopes of the token a REST request came with, while that request is handled. The
    /// engine is handed them with every operation the request runs (`_readScopes`), and checks
    /// what each one does against them: the entries of a Bundle, the fields of a GraphQL query,
    /// the type a compartment search reads, what a search includes.
    pub(crate) static CALLER_SCOPES: std::sync::Arc<Vec<String>>;
    /// The caller of the request being handled, as the guard resolved it once.
    pub(crate) static REQUEST_CALLER: Arc<RequestCaller>;
}

/// The caller of one request, resolved once by the guard and read by everything after it.
pub(crate) struct RequestCaller {
    pub(crate) caller: Caller,
    /// `Patient/{id}` when the token is patient-scoped.
    pub(crate) patient: Option<String>,
}

impl RequestCaller {
    pub(crate) fn new(caller: Caller) -> Self {
        let patient = match &caller {
            Caller::Known { patient, .. } => patient.clone(),
            _ => None,
        };
        Self { caller, patient }
    }
}

/// The request caller's compartment, when the guard resolved one for this request.
pub(crate) fn request_patient() -> Option<Option<String>> {
    REQUEST_CALLER
        .try_with(|resolved| resolved.patient.clone())
        .ok()
}

/// Whether `record` has a scope that is for one patient.
fn is_patient_scoped(record: &Token) -> bool {
    record
        .scopes
        .iter()
        .any(|scope| scope.starts_with("patient/"))
}

/// `Patient/{id}` when `record` is patient-scoped and names a patient.
fn patient_of(record: &Token) -> Option<String> {
    if !is_patient_scoped(record) {
        return None;
    }
    record
        .patient
        .as_ref()
        .map(|id| format!("Patient/{}", normalize_patient_id(id)))
}
pub(crate) use store::origin_allowed;

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct Token {
    pub scopes: Vec<String>,
    pub patient: Option<String>,
    pub encounter: Option<String>,
    pub fhir_user: Option<String>,
    pub client_id: String,
    pub exp: u64,
    pub sub: Option<String>,
    pub iss: Option<String>,
    pub need_patient_banner: Option<bool>,
    pub smart_style_url: Option<String>,
}

/// Identity for an authenticated `/sync` socket. Resource scopes are checked per message, and the
/// token itself is checked again while the socket is open (see [`SyncSession::is_live`]).
#[derive(Clone, Debug, Default)]
pub struct SyncSession {
    scopes: Vec<String>,
    /// `Patient/{id}` when the token is patient-scoped.
    patient: Option<String>,
    /// The server lets a `PUT` create the resource it names, so an update is also a create.
    update_create: bool,
    /// The token that opened the socket, to look at it again. `None` where SMART is off.
    credential: Option<Credential>,
    /// How often an open socket looks at its token again, besides when it receives a message.
    recheck: std::time::Duration,
}

/// The bearer token a socket was opened with, and where to ask whether it still stands.
#[derive(Clone)]
struct Credential {
    /// Where the server's own tokens are revoked. `None` for a trusted issuer's token, which
    /// stands until it expires.
    smart: Option<std::sync::Arc<SmartStore>>,
    token: Arc<str>,
    /// When the token expires, in seconds since the epoch.
    expires_at: u64,
}

impl std::fmt::Debug for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The token is a secret: it is never printed.
        f.debug_struct("Credential")
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub fn check(
    app: &AppState,
    headers: &HeaderMap,
    query: Option<&str>,
    method: &str,
    resource_type: &str,
    path: &str,
    _patient: Option<&str>,
) -> Option<Response> {
    check_caller(
        app,
        &caller(app, headers, query),
        method,
        resource_type,
        path,
    )
}

/// [`check`] for a caller already resolved.
pub(crate) fn check_caller(
    app: &AppState,
    caller: &Caller,
    method: &str,
    resource_type: &str,
    path: &str,
) -> Option<Response> {
    let scopes = match caller.scopes() {
        Ok(Some(scopes)) => scopes,
        Ok(None) => return None,
        Err(refusal) => return Some(refusal),
    };
    let interaction = http_interaction(method, path);
    // Where a PUT may create what it names, the scope that lets it update must let it create too:
    // the request cannot be told apart beforehand from one that only updates.
    let creates = method == "PUT" && app.catalog.read().expect("catalog").update_create();
    let allowed = |interaction: &str| {
        scopes
            .iter()
            .any(|scope| scope_allows(scope, resource_type, interaction))
    };
    // An export holds only what the token may read (see `jobs::write_export`), and is polled and
    // fetched only by whoever started it (see `jobs::export_job`), so any scope that reads some
    // type lets one be started, polled and fetched.
    let exports =
        path.split('/').any(|segment| segment == "$export") || path.starts_with("/export/");
    let reads_something = || {
        scopes.iter().any(|scope| {
            let head = scope.split('?').next().unwrap_or(scope);
            let type_name = head
                .split('/')
                .nth(1)
                .and_then(|rest| rest.split('.').next())
                .unwrap_or("");
            let type_name = if type_name == "*" {
                "Patient"
            } else {
                type_name
            };
            scope_allows(scope, type_name, "read")
        })
    };
    let allowed_here = if exports {
        reads_something()
    } else if path == "/$changes" {
        crate::feed::reads_some_type(scopes)
    } else {
        allowed(interaction) && (!creates || allowed("create"))
    };
    if !allowed_here {
        return Some(
            (
                StatusCode::FORBIDDEN,
                Json(json!({
                    "resourceType": "OperationOutcome",
                    "issue": [{"severity": "error", "code": "forbidden", "diagnostics": "scope does not allow this request"}]
                })),
            )
                .into_response(),
        );
    }
    None
}

/// Refuse the request unless the token may do each of `needs` (a resource type and an
/// interaction), for an operation that reads or writes more than the type in its path. Nothing is
/// refused when authorization is off. The token itself was checked by [`check`] before the handler
/// ran, so one that is missing or unknown is refused here as well, and not allowed through.
pub(crate) fn require_scopes(
    app: &AppState,
    headers: &HeaderMap,
    query: Option<&str>,
    needs: &[(String, &str)],
) -> Option<Response> {
    let scopes = match caller(app, headers, query).scopes() {
        Ok(Some(scopes)) => scopes.to_vec(),
        // The guard checked this request's token already; its scopes hold here too.
        Ok(None) => match CALLER_SCOPES.try_with(|scopes| scopes.to_vec()) {
            Ok(scopes) => scopes,
            Err(_) => return None,
        },
        Err(refusal) => return Some(refusal),
    };
    for (resource_type, interaction) in needs {
        if !scopes
            .iter()
            .any(|scope| scope_allows(scope, resource_type, interaction))
        {
            return Some(
                (
                    StatusCode::FORBIDDEN,
                    Json(json!({
                        "resourceType": "OperationOutcome",
                        "issue": [{
                            "severity": "error", "code": "forbidden",
                            "diagnostics": format!(
                                "scope does not allow {interaction} of {resource_type}, which this request does"
                            )
                        }]
                    })),
                )
                    .into_response(),
            );
        }
    }
    None
}

pub fn patient_compartment(
    app: &AppState,
    headers: &HeaderMap,
    query: Option<&str>,
) -> Option<String> {
    if let Some(patient) = request_patient() {
        return patient;
    }
    match caller(app, headers, query) {
        Caller::Known { patient, .. } => patient,
        _ => None,
    }
}

/// A known token may open `/sync`, and so may a caller a gateway holds to some scopes. Each later
/// operation is checked with [`SyncSession::prepare`].
pub fn open_sync_session(
    app: &AppState,
    headers: &HeaderMap,
    query: Option<&str>,
) -> Result<SyncSession, Response> {
    open_sync_session_for(app, headers, caller(app, headers, query))
}

/// [`open_sync_session`] for a caller already resolved.
pub(crate) fn open_sync_session_for(
    app: &AppState,
    headers: &HeaderMap,
    caller: Caller,
) -> Result<SyncSession, Response> {
    let update_create = app.catalog.read().expect("catalog").update_create();
    let without_token = |scopes| SyncSession {
        scopes,
        update_create,
        ..SyncSession::default()
    };
    let (token, record, trusted, patient) = match caller {
        // Where SMART is off any caller with no token may do anything, as over REST.
        Caller::Open => return Ok(without_token(vec!["system/*.cruds".into()])),
        Caller::Limited(scopes) => return Ok(without_token(scopes)),
        Caller::Known {
            token,
            record,
            trusted,
            patient,
        } => (token, record, trusted, patient),
        refused => return Err(refused.refusal()),
    };
    // A token whose every scope the header took away is a good token: it opens a connection that
    // is refused each operation, and is not told to sign in again.
    if record.scopes.is_empty() && !headers.contains_key(ACCESS_HEADER) {
        return Err(unauthorized("token has no scopes"));
    }
    Ok(SyncSession {
        update_create,
        credential: Some(Credential {
            smart: (!trusted).then(|| app.smart.clone()),
            token,
            expires_at: record.exp,
        }),
        recheck: app.config.sync_token_recheck,
        scopes: record.scopes.clone(),
        patient,
    })
}

impl SyncSession {
    pub fn patient(&self) -> Option<&str> {
        self.patient.as_deref()
    }

    /// Whether a token that was checked opened the session, and not only what a gateway says of
    /// its caller.
    pub(crate) fn authenticated(&self) -> bool {
        self.credential.is_some()
    }

    /// The scopes the session is held to.
    pub(crate) fn scopes(&self) -> &[String] {
        &self.scopes
    }

    /// Whether the token may perform `interaction` on some of `resource_type`.
    pub(crate) fn may(&self, resource_type: &str, interaction: &str) -> bool {
        self.allows(resource_type, interaction)
    }

    /// How often an open socket looks at its token again, and when the token runs out of its own
    /// accord. Both are `None` for a socket that has no token (SMART is off).
    pub fn token_checks(&self) -> Option<(std::time::Duration, std::time::Duration)> {
        let credential = self.credential.as_ref()?;
        let remaining = credential.expires_at.saturating_sub(now());
        Some((self.recheck, std::time::Duration::from_secs(remaining)))
    }

    /// Whether the token that opened this socket still stands: not expired, and not revoked. A
    /// socket is checked when it is opened and no other time otherwise, so without this a token
    /// that was revoked, or ran out, would keep its socket for as long as the client held it.
    /// Where there is no token to check it is `true`.
    pub async fn is_live(&self) -> bool {
        let Some(credential) = &self.credential else {
            return true;
        };
        if credential.expires_at <= now() {
            return false;
        }
        let Some(smart) = credential.smart.clone() else {
            return true;
        };
        let token = credential.token.clone();
        let cached = smart.token_is_cached(&token);
        let lookup = move || smart.token(&token).is_some_and(|record| record.exp > now());
        if cached {
            lookup()
        } else {
            // Not in the cache, so this reads the database: off the async worker threads. A
            // lookup that could not finish is a token that could not be vouched for.
            tokio::task::spawn_blocking(lookup).await.unwrap_or(false)
        }
    }

    /// Check scopes for one operation. Subscriptions must be reads.
    /// The args come back with the controls that say who is asking, among them the compartment a
    /// patient-scoped token is limited to; whatever the client sent under those names is gone.
    /// Args with nowhere to put them are refused: the engine takes an operation that says nothing
    /// of its caller for the server's own.
    pub fn prepare(&self, path: &str, args: &Value, subscribe: bool) -> Result<Value, String> {
        if !args.is_object() {
            return Err(format!("the args of {path} must be an object"));
        }
        if path == "Bundle/transaction" || path == "Bundle/batch" {
            if subscribe {
                return Err("bundle cannot be subscribed".into());
            }
            let bundle = args.get("resource").unwrap_or(args);
            authorize_bundle(&self.scopes, self.update_create, bundle)?;
            let mut args = args.clone();
            self.stamp_controls(&mut args);
            return Ok(args);
        }
        let (resource, op) = path
            .split_once('/')
            .ok_or_else(|| format!("bad operation {path}"))?;
        let interaction = interaction_for(op, subscribe)?;
        let resource_type = if resource == "system" { "*" } else { resource };
        if !self.allows(resource_type, interaction) {
            return Err(format!("scope does not allow {path}"));
        }
        if op == "update" && self.update_create && !self.allows(resource_type, "create") {
            return Err(format!(
                "scope does not allow {path}: an update may create here, which needs create"
            ));
        }
        if let Some(patient) = &self.patient {
            if resource == "Patient" && !patient_args_match(patient, args) {
                return Err("token is limited to a different patient".into());
            }
        }
        let mut args = args.clone();
        self.stamp_controls(&mut args);
        Ok(args)
    }

    /// Who asks, as far as what a live query can show: the scopes and the patient. Two sockets
    /// share a result only when this is the same.
    pub fn share_owner(&self) -> String {
        let mut scopes = self.scopes.clone();
        scopes.sort();
        format!(
            "{}|{}",
            scopes.join(" "),
            self.patient.as_deref().unwrap_or_default()
        )
    }

    fn stamp_controls(&self, args: &mut Value) {
        let object = args.as_object_mut().expect("prepare refuses other args");
        // Whatever a client sent under these names is not the server's word about the caller.
        for name in refhir_fhir::CONTROL_ARGS {
            object.remove(name);
        }
        object.insert("_readScopes".into(), json!(self.scopes));
        // Every search, a search inside a Bundle included, learns from this which compartment it
        // is limited to. It is separate from `_compartment`, which the client may set.
        if let Some(patient) = &self.patient {
            object.insert(refhir_fhir::PATIENT_COMPARTMENT.into(), json!(patient));
        }
    }

    fn allows(&self, resource_type: &str, interaction: &str) -> bool {
        allows(&self.scopes, resource_type, interaction)
    }
}

fn allows(scopes: &[String], resource_type: &str, interaction: &str) -> bool {
    scopes
        .iter()
        .any(|scope| scope_allows(scope, resource_type, interaction))
}

/// Refuse a Bundle unless `scopes` allow what each of its entries asks for, by its method and its
/// type. One entry they do not allow refuses the Bundle, so none of it runs.
///
/// `bundle` is the Bundle the engine will run, found as the engine finds it. The engine judges
/// each entry again as it runs it, by all that this does not look at: the query of a scope, what a
/// search reaches, whose a resource is.
pub(crate) fn authorize_bundle(
    scopes: &[String],
    update_create: bool,
    bundle: &Value,
) -> Result<(), String> {
    let Some(entries) = bundle.get("entry").and_then(|value| value.as_array()) else {
        return Ok(());
    };
    for entry in entries {
        let resource_type = entry_resource_type(entry)?;
        let method = entry_method(entry);
        let url = entry
            .pointer("/request/url")
            .and_then(|value| value.as_str())
            .unwrap_or("");
        // An operation is named in the path. The same text in a query is what a search looks for.
        let path = url.split('?').next().unwrap_or(url);
        let interaction = http_interaction(method, path);
        let creates = method == "PUT" && update_create;
        if !allows(scopes, resource_type, interaction)
            || (creates && !allows(scopes, resource_type, "create"))
        {
            return Err(format!(
                "scope does not allow {method} {resource_type} in bundle"
            ));
        }
    }
    Ok(())
}

/// The method of a Bundle entry. One that names none is judged as a write.
fn entry_method(entry: &Value) -> &str {
    entry
        .pointer("/request/method")
        .and_then(|value| value.as_str())
        .unwrap_or("POST")
}

fn patient_args_match(patient: &str, args: &Value) -> bool {
    let expected = patient.trim_start_matches("Patient/");
    for id in [
        args.get("id").and_then(|value| value.as_str()),
        args.pointer("/resource/id")
            .and_then(|value| value.as_str()),
    ]
    .into_iter()
    .flatten()
    {
        if !id.is_empty() && id != expected {
            return false;
        }
    }
    true
}

const OUTSIDE: &str = "token is limited to a different patient";

/// Whether a patient-scoped token may send this REST request, by its method and path alone.
/// The engine holds what the request reads and writes to the patient (`_patientCompartment`).
/// `Ok(true)` is a Bundle, whose entries [`guard_patient_operation`] checks.
pub fn patient_http_shape(
    method: &str,
    path: &str,
    patient: &str,
    if_none_exist: bool,
) -> Result<bool, String> {
    let trimmed = path.trim_start_matches('/');
    if trimmed.is_empty() {
        return if method == "POST" {
            Ok(true)
        } else {
            Err(OUTSIDE.into())
        };
    }
    let mut parts = trimmed.split('/');
    let resource = parts.next().unwrap_or("");
    if resource.is_empty()
        || resource.starts_with('$')
        || resource.starts_with('_')
        || matches!(resource, "graphql" | "sync" | "export")
    {
        return Err(OUTSIDE.into());
    }
    let (id, tail, rest) = (parts.next(), parts.next(), parts.next());
    match (method, id, tail) {
        ("GET" | "HEAD", None, _) => Ok(false),
        // A conditional create hands back a match it finds, which may be another patient's.
        ("POST", None, _) if !if_none_exist => Ok(false),
        (_, None, _) => Err(OUTSIDE.into()),
        (_, Some(id), _) if !is_instance_id(id) => Err(OUTSIDE.into()),
        ("PATCH", _, _) => Err(OUTSIDE.into()),
        // Another Patient is refused without reading it, so a refusal does not say it exists.
        (_, Some(id), tail)
            if resource == "Patient"
                && id != patient.trim_start_matches("Patient/")
                && !tail.is_some_and(|tail| !tail.starts_with('$') && tail != "_history") =>
        {
            Err(OUTSIDE.into())
        }
        (_, Some(_), None) => Ok(false),
        (_, Some(_), Some("_history")) => Ok(false),
        (_, Some(id), Some(op)) if op.starts_with('$') => {
            let own_patient = resource == "Patient" && id == patient.trim_start_matches("Patient/");
            if rest.is_none()
                && (PATIENT_INSTANCE_OPERATIONS.contains(&op) || (op == "$export" && own_patient))
            {
                Ok(false)
            } else {
                Err(OUTSIDE.into())
            }
        }
        // A compartment search, which the engine limits to the patient as any search.
        ("GET" | "HEAD", Some(_), Some(_)) if rest.is_none() => Ok(false),
        _ => Err(OUTSIDE.into()),
    }
}

/// The instance operations a patient-scoped token may send. The engine holds each to the patient.
const PATIENT_INSTANCE_OPERATIONS: [&str; 11] = [
    "$everything",
    "$document",
    "$meta",
    "$summary",
    "$health-cards-issue",
    "$validate",
    "$populate",
    "$assemble",
    "$next-question",
    "$behavior",
    "$extract",
];

/// The operations a patient-scoped token may run over `/sync`, besides the interactions. The
/// engine holds each to the patient; any other is refused.
const PATIENT_OPERATIONS: [&str; 19] = [
    "$everything",
    "$document",
    "$meta",
    "$meta-add",
    "$meta-delete",
    "$summary",
    "$health-cards-issue",
    "$validate",
    "$populate",
    "$assemble",
    "$next-question",
    "$behavior",
    "$extract",
    "$expand",
    "$expandability",
    "$validate-code",
    "$lookup",
    "$translate",
    "$subsumes",
];

fn is_instance_id(id: &str) -> bool {
    !id.is_empty() && !id.starts_with('$') && !id.starts_with('_')
}

/// Refuse a `/sync` operation a patient-scoped token may not run. The engine holds every resource
/// an operation reads or writes to the patient; this refuses what reaches across patients, and
/// checks the entries of a Bundle, which a transaction runs outside the engine's checks.
pub fn guard_patient_operation(
    db: &Database,
    catalog: &Catalog,
    patient: &str,
    path: &str,
    args: &Value,
) -> Result<(), String> {
    let patient_id = patient.trim_start_matches("Patient/");
    if path == "Bundle/transaction" || path == "Bundle/batch" {
        return guard_bundle(db, catalog, patient_id, args);
    }
    let (resource, op) = path
        .split_once('/')
        .ok_or_else(|| format!("bad operation {path}"))?;
    if op == "search" {
        return Ok(());
    }
    if resource == "system"
        || matches!(
            op,
            "conditional-create" | "conditional-update" | "conditional-delete" | "patch"
        )
    {
        return Err(OUTSIDE.into());
    }
    if op.starts_with('$') && !PATIENT_OPERATIONS.contains(&op) {
        return Err(OUTSIDE.into());
    }
    if resource == "Patient" && !patient_args_match(&format!("Patient/{patient_id}"), args) {
        return Err(OUTSIDE.into());
    }
    let named = args
        .get("id")
        .and_then(|value| value.as_str())
        .is_some_and(|id| !id.is_empty());
    if matches!(op, "history" | "$health-cards-issue" | "$summary") && !named {
        return Err(OUTSIDE.into());
    }
    Ok(())
}

/// Whether a live query's new result may be pushed to a patient-scoped socket. A Bundle other than
/// a search's page is checked entry by entry; a search is limited by the engine.
pub fn delivered_in_patient(
    db: &Database,
    catalog: &Catalog,
    patient: &str,
    value: &Value,
) -> Result<bool, String> {
    let Some(resource_type) = value.get("resourceType").and_then(|item| item.as_str()) else {
        return Ok(true);
    };
    let patient_id = patient.trim_start_matches("Patient/");
    if resource_type == "Bundle" {
        if value.get("type").and_then(Value::as_str) == Some("searchset") {
            return Ok(true);
        }
        let mut tx = db.begin();
        for resource in value
            .get("entry")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|entry| entry.get("resource"))
        {
            let belongs = resource
                .get("resourceType")
                .and_then(Value::as_str)
                .is_some_and(|kind| belongs_to_patient(catalog, kind));
            if belongs && !in_patient(catalog, &mut tx, resource, patient_id) {
                return Ok(false);
            }
        }
        return Ok(true);
    }
    body_in_patient(db, catalog, value, patient_id)
}

/// Whether a resource of `type_name` belongs to the Patient compartment at all.
fn belongs_to_patient(catalog: &Catalog, type_name: &str) -> bool {
    type_name == "Patient"
        || catalog
            .compartment("Patient")
            .is_some_and(|compartment| compartment.params_for(type_name).is_some())
}

fn guard_bundle(
    db: &Database,
    catalog: &Catalog,
    patient_id: &str,
    args: &Value,
) -> Result<(), String> {
    let bundle = args.get("resource").unwrap_or(args);
    let Some(entries) = bundle.get("entry").and_then(|value| value.as_array()) else {
        return Ok(());
    };
    for entry in entries {
        if let Some(resource) = entry.get("resource") {
            if !body_in_patient(db, catalog, resource, patient_id)? {
                return Err(OUTSIDE.into());
            }
        }
        let method = entry_method(entry);
        // Refused as a PATCH by itself is over HTTP (see [`patient_http_shape`]).
        if method == "PATCH" {
            return Err(OUTSIDE.into());
        }
        let reads = matches!(method, "GET" | "HEAD");
        // A request that finds its targets by query (a conditional create, update or delete) can
        // match what belongs to another patient, and the entry's own resource says nothing about
        // that. The direct routes refuse these for a patient-scoped token, and so does a Bundle.
        if entry.pointer("/request/ifNoneExist").is_some() {
            return Err(OUTSIDE.into());
        }
        let Some(url) = entry
            .pointer("/request/url")
            .and_then(|value| value.as_str())
        else {
            if entry.get("resource").is_none() {
                return Err("bundle entry is missing a resource type".into());
            }
            continue;
        };
        if !reads && url.contains('?') {
            return Err(OUTSIDE.into());
        }
        if let Some((type_name, id, _)) = refhir_fhir::version_url(url).filter(|_| reads) {
            // Another Patient is refused without reading it, as the read by itself is.
            if type_name == "Patient" && id != patient_id {
                return Err(OUTSIDE.into());
            }
            // Whose the resource is now says nothing of whose a version was. The engine reads the
            // version as it does for a request of its own, and holds that version to the patient.
            continue;
        }
        let (type_name, id) = split_request_url(url);
        if method == "POST" && id.is_none() && entry.get("resource").is_none() {
            return Err("bundle entry is missing a resource".into());
        }
        if let Some(id) = id {
            // Another Patient is refused without reading it, as the request by itself is, so a
            // refusal does not say it exists.
            if type_name == "Patient" && id != patient_id {
                return Err(OUTSIDE.into());
            }
            match stored_in_patient(db, catalog, type_name, id, patient_id)? {
                Some(true) => {}
                Some(false) => return Err(OUTSIDE.into()),
                None => {}
            }
        }
    }
    Ok(())
}

fn split_request_url(url: &str) -> (&str, Option<&str>) {
    let url = url.split('?').next().unwrap_or(url).trim_start_matches('/');
    let mut parts = url.split('/');
    let type_name = parts.next().unwrap_or("");
    let id = parts.next().filter(|id| is_instance_id(id));
    (type_name, id)
}

fn stored_in_patient(
    db: &Database,
    catalog: &Catalog,
    resource_type: &str,
    id: &str,
    patient_id: &str,
) -> Result<Option<bool>, String> {
    let mut tx = db.begin();
    let resource = match refhir_fhir::dispatch(
        &mut tx,
        catalog,
        &format!("{resource_type}/read"),
        &json!({"id": id}),
    ) {
        Ok(resource) => resource,
        Err(FhirError::NotFound(_)) => return Ok(None),
        Err(err) => return Err(err.to_string()),
    };
    Ok(Some(in_patient(catalog, &mut tx, &resource, patient_id)))
}

fn body_in_patient(
    db: &Database,
    catalog: &Catalog,
    resource: &Value,
    patient_id: &str,
) -> Result<bool, String> {
    let mut tx = db.begin();
    Ok(in_patient(catalog, &mut tx, resource, patient_id))
}

/// Whether `resource` is the patient's: in their compartment, or, for a Binary with a
/// `securityContext`, when the resource that names is (R4 binary.html#security). A Binary
/// without one is in no patient's compartment, as before.
fn in_patient(
    catalog: &Catalog,
    tx: &mut refhir_database::Transaction,
    resource: &Value,
    patient_id: &str,
) -> bool {
    if resource.get("resourceType").and_then(Value::as_str) == Some("Binary") {
        let Some((type_name, id)) = resource
            .pointer("/securityContext/reference")
            .and_then(Value::as_str)
            .and_then(|reference| {
                let mut parts = reference.split('/');
                Some((parts.next()?, parts.next()?))
            })
        else {
            return false;
        };
        // A Binary's context is never another Binary: that would chain without end.
        if type_name == "Binary" {
            return false;
        }
        return match refhir_fhir::dispatch(
            tx,
            catalog,
            &format!("{type_name}/read"),
            &json!({"id": id}),
        ) {
            Ok(context) => resource_in_compartment(catalog, tx, &context, "Patient", patient_id),
            Err(_) => false,
        };
    }
    resource_in_compartment(catalog, tx, resource, "Patient", patient_id)
}

/// The type a Bundle entry acts on: the one its URL names. A `resource` of another type does not
/// change what the URL does, so it is refused rather than believed. That of a `PATCH` is the patch,
/// whose type is not the one it changes.
fn entry_resource_type(entry: &Value) -> Result<&str, String> {
    let url = entry
        .pointer("/request/url")
        .and_then(|value| value.as_str())
        .unwrap_or("");
    let from_url = url
        .trim_start_matches('/')
        .split(['/', '?'])
        .next()
        .unwrap_or("");
    let from_resource = entry
        .pointer("/resource/resourceType")
        .and_then(|value| value.as_str())
        .filter(|_| entry_method(entry) != "PATCH")
        .unwrap_or("");
    match (from_url.is_empty(), from_resource.is_empty()) {
        (true, true) => Err("bundle entry is missing a resource type".into()),
        // A transaction entry may leave the URL to the resource it creates.
        (true, false) => Ok(from_resource),
        (false, false) if from_url != from_resource => Err(format!(
            "bundle entry url names {from_url} but its resource is a {from_resource}"
        )),
        _ => Ok(from_url),
    }
}

/// A live query is run again whenever a write overlaps it, so it has to be a read. With SMART on
/// that is part of the scope check; this is the same refusal for a socket with no token, which has
/// no scopes to check. It runs before the operation does: a write that was found out afterwards
/// would already have been committed. A name this server does not know is left to the operation,
/// which says so.
pub(crate) fn refuse_subscribed_write(path: &str) -> Result<(), String> {
    if path == "Bundle/transaction" || path == "Bundle/batch" {
        return Err("bundle cannot be subscribed".into());
    }
    let Some((_, op)) = path.split_once('/') else {
        return Ok(());
    };
    match interaction_for(op, true) {
        Err(reason) if reason.ends_with("cannot be subscribed") => Err(reason),
        _ => Ok(()),
    }
}

pub(crate) fn strip_sdc_controls(args: &mut Value) {
    if let Some(object) = args.as_object_mut() {
        for name in refhir_fhir::CONTROL_ARGS {
            object.remove(name);
        }
    }
}

pub fn resolve_token(headers: &HeaderMap, query: Option<&str>) -> Option<String> {
    if let Some(value) = bearer(headers) {
        return Some(value.to_string());
    }
    if let Some(value) = protocol_token(headers) {
        return Some(value.to_string());
    }
    query_token(query)
}

/// The WebSocket subprotocol a `/sync` client offers its token in.
pub(crate) const SYNC_PROTOCOL: &str = "refhir.sync";
const BEARER_PROTOCOL: &str = "refhir.bearer.";

/// A token offered as the subprotocol `refhir.bearer.<token>`.
fn protocol_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get_all(header::SEC_WEBSOCKET_PROTOCOL)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .find_map(|protocol| protocol.trim().strip_prefix(BEARER_PROTOCOL))
        .filter(|token| !token.is_empty())
}

/// True when checking this request needs no database read: there is no token to look up, or
/// it is cached.
pub fn lookup_is_cheap(app: &AppState, headers: &HeaderMap, query: Option<&str>) -> bool {
    if REQUEST_CALLER.try_with(|_| ()).is_ok() {
        return true;
    }
    let Some(token) = resolve_token(headers, query) else {
        return true;
    };
    if let Some(issuer) = app.trust.get() {
        if trust::looks_like_jwt(&token) {
            let audience = issuer.audience(app.public_url().as_deref());
            return issuer.is_cached(&token, audience.as_deref());
        }
    }
    app.smart.token_is_cached(&token)
}

/// Who a request comes from, by the token it carries.
#[derive(Clone)]
pub(crate) enum Caller {
    /// SMART is off and the request carries no credential: it may do anything.
    Open,
    /// As [`Caller::Open`], but a gateway holds the request to these scopes
    /// ([`ACCESS_HEADER`]).
    Limited(Vec<String>),
    /// A token that checks out: one the server issued, or one its trusted issuer did (`trusted`).
    /// The scopes of its record are what the request may do: the token's, less what a gateway
    /// takes away.
    Known {
        token: Arc<str>,
        record: Arc<Token>,
        trusted: bool,
        /// `Patient/{id}` when the token is patient-scoped, whichever of its scopes are left.
        patient: Option<String>,
    },
    /// A credential that does not check out, or none where one is needed.
    Refused(String),
    /// An [`ACCESS_HEADER`] that is not understood. The request is not served without it.
    Unreadable(String),
}

impl Caller {
    fn known(token: &str, record: Arc<Token>, trusted: bool) -> Self {
        Self::Known {
            token: Arc::from(token),
            patient: patient_of(&record),
            record,
            trusted,
        }
    }

    /// The scopes the request is held to, or `None` when it may do anything.
    pub(crate) fn scopes(&self) -> Result<Option<&[String]>, Response> {
        match self {
            Self::Open => Ok(None),
            Self::Limited(scopes) => Ok(Some(scopes)),
            Self::Known { record, .. } => Ok(Some(&record.scopes)),
            refused => Err(refused.refusal()),
        }
    }

    /// The answer to a request that is not served.
    fn refusal(&self) -> Response {
        match self {
            Self::Refused(why) => unauthorized(why),
            Self::Unreadable(why) => {
                crate::http::outcome_response(StatusCode::BAD_REQUEST, "invalid", why)
            }
            // Nothing asks for the refusal of a caller that is served.
            Self::Open | Self::Limited(_) | Self::Known { .. } => unauthorized("not authorized"),
        }
    }
}

/// The caller of a request. A request that carries a credential is never [`Caller::Open`]: where
/// SMART is off but an issuer is trusted, its token is checked, and refused if it fails. What the
/// request may do is settled here, a gateway's word included, so nothing that asks who is calling
/// has to look for that itself.
pub(crate) fn caller(app: &AppState, headers: &HeaderMap, query: Option<&str>) -> Caller {
    if let Ok(resolved) = REQUEST_CALLER.try_with(|resolved| resolved.caller.clone()) {
        return resolved;
    }
    resolve_caller(app, headers, query)
}

/// [`caller`], read from the request without what the guard resolved.
pub(crate) fn resolve_caller(app: &AppState, headers: &HeaderMap, query: Option<&str>) -> Caller {
    let limits = match access::limits(headers) {
        Ok(limits) => limits,
        Err(why) => return Caller::Unreadable(why),
    };
    let found = token_caller(app, headers, query);
    let Some(limits) = limits else {
        return found;
    };
    match found {
        Caller::Open => Caller::Limited(limits),
        Caller::Known {
            token,
            mut record,
            trusted,
            patient,
        } => {
            // A `patient/` scope with no patient has its token refused everything. Cutting that
            // scope away must not leave the token's other scopes to work.
            let scopes = if patient.is_none() && is_patient_scoped(&record) {
                Vec::new()
            } else {
                narrow_scopes(&record.scopes, &limits)
            };
            Arc::make_mut(&mut record).scopes = scopes;
            Caller::Known {
                token,
                record,
                trusted,
                patient,
            }
        }
        refused => refused,
    }
}

/// The caller by their token alone.
fn token_caller(app: &AppState, headers: &HeaderMap, query: Option<&str>) -> Caller {
    let presented = resolve_token(headers, query);
    if let Some(issuer) = app.trust.get() {
        match &presented {
            None if headers.contains_key(header::AUTHORIZATION) => {
                return Caller::Refused("the Authorization header is not a bearer token".into());
            }
            Some(token) if trust::looks_like_jwt(token) => {
                let audience = issuer.audience(app.public_url().as_deref());
                return match issuer.verify(token, audience.as_deref()) {
                    Ok(record) => Caller::known(token, Arc::new(record), true),
                    Err(why) => Caller::Refused(why),
                };
            }
            Some(_) if !app.config.auth => {
                return Caller::Refused("the token is not one of the trusted issuer's".into());
            }
            _ => {}
        }
    }
    if !app.config.auth {
        return Caller::Open;
    }
    let Some(token) = presented else {
        return Caller::Refused("a bearer token is required".into());
    };
    match app.smart.token(&token) {
        None => Caller::Refused("unknown token".into()),
        Some(record) if record.exp <= now() => Caller::Refused("token expired".into()),
        Some(record) => Caller::known(&token, record, false),
    }
}

/// Whether a `Host` header names this server: its public URL's host, a loopback name, or an
/// address. Any other name may be one an attacker pointed here (DNS rebinding).
pub(crate) fn host_is_ours(app: &AppState, host: &str) -> bool {
    let Some(parsed) = store::parse_http_uri(&format!("http://{host}")) else {
        return false;
    };
    store::is_loopback_host(&parsed.host)
        || parsed.host.parse::<std::net::IpAddr>().is_ok()
        || app
            .public_url()
            .and_then(|url| store::parse_http_uri(&url))
            .is_some_and(|public| public.host == parsed.host)
}

/// Whether an `Origin` is this server's own, without asking which clients are registered: a
/// loopback page, the public URL, or the address the request was sent to when that is ours.
pub(crate) fn origin_is_ours(app: &AppState, origin: &str, host: Option<&str>) -> bool {
    let Some(parsed) = store::parse_http_uri(origin) else {
        return false;
    };
    if store::is_loopback_host(&parsed.host) {
        return true;
    }
    let public = app.public_url().and_then(|url| store::parse_http_uri(&url));
    if public.is_some_and(|public| {
        public.scheme == parsed.scheme && public.host == parsed.host && public.port == parsed.port
    }) {
        return true;
    }
    let authority = origin.split_once("://").map_or(origin, |(_, rest)| rest);
    host.is_some_and(|host| host.eq_ignore_ascii_case(authority) && host_is_ours(app, host))
}

/// Whether the server names an authorization server: SMART is on, or an issuer is trusted. Where
/// neither is, OAuth and SMART discovery answer `404`.
pub(crate) fn advertised(app: &AppState) -> bool {
    app.config.auth || app.trust.get().is_some()
}

/// Whether this request is held to scopes: its token's, or those a gateway names
/// ([`ACCESS_HEADER`]).
pub(crate) fn enforced(app: &AppState, headers: &HeaderMap, query: Option<&str>) -> bool {
    headers.contains_key(ACCESS_HEADER) || checks_token(app, headers, query)
}

/// Whether this request's token is checked: SMART is on, or an issuer is trusted and the request
/// carries a credential.
pub(crate) fn checks_token(app: &AppState, headers: &HeaderMap, query: Option<&str>) -> bool {
    app.config.auth
        || (app.trust.get().is_some()
            && (headers.contains_key(header::AUTHORIZATION)
                || protocol_token(headers).is_some()
                || query_token(query).is_some()))
}

/// Whether these scopes may read what the server recorded about its callers: a `system/` scope
/// that covers `AuditEvent`. A user's wildcard read (`user/*.read`) does not, although it covers
/// every resource type: it is the data a clinician may see, and the audit trail is the record of
/// every clinician's access to it.
pub(crate) fn can_read_audit(scopes: &[String]) -> bool {
    scopes
        .iter()
        .any(|scope| scope.starts_with("system/") && scope_allows(scope, "AuditEvent", "read"))
}

/// Who the token on this request belongs to, for attributing what it does. `None` where SMART
/// is off or there is no live token. Call it after the token has been checked: it is then in
/// the cache, and this is no database read.
pub(crate) fn identity(
    app: &AppState,
    headers: &HeaderMap,
    query: Option<&str>,
) -> Option<crate::governance::Identity> {
    let Caller::Known { record, .. } = caller(app, headers, query) else {
        return None;
    };
    Some(identity_of(&record))
}

/// Who `record` belongs to, for attributing what it does.
pub(crate) fn identity_of(record: &Token) -> crate::governance::Identity {
    crate::governance::Identity {
        client_id: record.client_id.clone(),
        user: record.sub.clone(),
        fhir_user: record.fhir_user.clone(),
    }
}

/// The scopes this request is held to. `None` for one that may do anything, and for one that is
/// refused: ask only where the request was let in, or where it is [`enforced`].
pub fn token_scopes(
    app: &AppState,
    headers: &HeaderMap,
    query: Option<&str>,
) -> Option<Vec<String>> {
    caller(app, headers, query)
        .scopes()
        .ok()
        .flatten()
        .map(<[String]>::to_vec)
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
}

fn query_token(query: Option<&str>) -> Option<String> {
    let query = query?;
    for pair in query.split('&') {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        if key == "access_token" && !value.is_empty() {
            return Some(percent_decode(value));
        }
    }
    None
}

pub(crate) fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            b'%' if index + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).unwrap_or("");
                if let Ok(value) = u8::from_str_radix(hex, 16) {
                    out.push(value);
                    index += 3;
                } else {
                    out.push(b'%');
                    index += 1;
                }
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub(crate) fn unauthorized(message: &str) -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [(
            header::WWW_AUTHENTICATE,
            "Bearer realm=\"refhir\", error=\"invalid_token\"",
        )],
        Json(json!({
            "resourceType": "OperationOutcome",
            "issue": [{"severity": "error", "code": "login", "diagnostics": message}]
        })),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn star_routes_require_a_wildcard_resource_type() {
        assert!(!scope_allows("user/Patient.read", "*", "read"));
        assert!(!scope_allows("user/Patient.write", "*", "write"));
        assert!(scope_allows("user/*.read", "*", "read"));
        assert!(scope_allows("user/Patient.read", "Patient", "read"));
        assert!(!scope_allows("user/Patient.read", "Patient", "write"));
        assert!(!scope_allows("user/Patient.read", "Observation", "read"));
    }

    #[test]
    fn access_token_query_is_percent_decoded() {
        assert_eq!(
            query_token(Some("access_token=tok%2B1%2F2%3D")).as_deref(),
            Some("tok+1/2=")
        );
        assert_eq!(
            query_token(Some("access_token=plain")).as_deref(),
            Some("plain")
        );
    }

    #[test]
    fn an_update_that_may_create_needs_the_create_scope_too() {
        let session = |scopes: &[&str], update_create: bool| SyncSession {
            update_create,
            scopes: scopes.iter().map(|scope| scope.to_string()).collect(),
            ..SyncSession::default()
        };
        let update = json!({"id": "p1"});
        let bundle = json!({"resource": {"resourceType": "Bundle", "type": "transaction", "entry": [
            {"request": {"method": "PUT", "url": "Patient/p1"}, "resource": {"resourceType": "Patient"}}
        ]}});
        // Where a PUT only updates, update permission is enough.
        let plain = session(&["user/Patient.u"], false);
        assert!(plain.prepare("Patient/update", &update, false).is_ok());
        assert!(plain.prepare("Bundle/transaction", &bundle, false).is_ok());
        // Where it may create, update permission alone is not.
        let update_only = session(&["user/Patient.u"], true);
        assert!(update_only
            .prepare("Patient/update", &update, false)
            .is_err());
        assert!(update_only
            .prepare("Bundle/transaction", &bundle, false)
            .is_err());
        // Create and update held separately together are enough.
        let both = session(&["user/Patient.u", "user/Patient.c"], true);
        assert!(both.prepare("Patient/update", &update, false).is_ok());
        assert!(both.prepare("Bundle/transaction", &bundle, false).is_ok());
    }

    /// Whatever a session prepares for a read has to be something the engine runs: the server's
    /// additions to the arguments ride beside the caller's, and a search used to refuse them.
    #[test]
    fn what_a_session_prepares_for_a_read_is_what_the_engine_runs() {
        let (db, catalog, _store) = crate::tests::memory();
        let catalog = catalog.read().unwrap();
        for id in ["p1", "p2"] {
            refhir_fhir::import_resource(
                &db,
                &catalog,
                &json!({"resourceType": "Patient", "id": id, "active": true}),
            )
            .unwrap();
        }
        let run = |session: &SyncSession, path: &str, args: Value| {
            let prepared = session.prepare(path, &args, true).unwrap();
            assert!(
                prepared["_readScopes"].is_array(),
                "the server's word is on it"
            );
            refhir_fhir::run(&db, &catalog, path, &prepared)
                .unwrap_or_else(|err| panic!("{path} with {prepared}: {err}"))
        };
        let user = SyncSession {
            update_create: false,
            scopes: vec!["user/*.read".into()],
            patient: None,
            ..SyncSession::default()
        };
        assert_eq!(
            run(&user, "Patient/search", json!({"active": "true"})).value["total"],
            2
        );
        assert_eq!(run(&user, "Patient/search", json!({})).value["total"], 2);
        for (path, args) in [
            ("Patient/read", json!({"id": "p1"})),
            ("Patient/history", json!({"id": "p1"})),
            ("Patient/history", json!({})),
            ("Patient/$meta", json!({"id": "p1"})),
            ("Patient/$everything", json!({"id": "p1"})),
            ("system/history", json!({})),
        ] {
            run(&user, path, args);
        }
        // A token confined to one patient has the compartment stamped beside the scopes, and
        // the search stays inside it.
        let confined = SyncSession {
            update_create: false,
            scopes: vec!["patient/Patient.read".into()],
            patient: Some("Patient/p1".into()),
            ..SyncSession::default()
        };
        let found = run(&confined, "Patient/search", json!({"active": "true"}));
        assert_eq!(found.value["total"], 1);
        assert_eq!(found.value["entry"][0]["resource"]["id"], "p1");
    }

    #[test]
    fn sync_session_checks_each_operation() {
        let session = SyncSession {
            update_create: false,
            scopes: vec!["user/Patient.read".into()],
            patient: None,
            ..SyncSession::default()
        };
        assert!(session.prepare("Patient/search", &json!({}), true).is_ok());
        // Leniency is the server's to give a `GET`, never a live query's: whatever a client sent
        // under that name is dropped.
        let prepared = session
            .prepare(
                "Patient/search",
                &json!({"active": "true", "_handling": "lenient"}),
                true,
            )
            .unwrap();
        assert!(prepared.get("_handling").is_none(), "{prepared}");
        assert_eq!(prepared["active"], "true");
        assert!(session
            .prepare("Patient/update", &json!({"id": "p1"}), false)
            .is_err());
        assert!(session
            .prepare("Organization/search", &json!({}), true)
            .is_err());
        assert!(session.prepare("system/history", &json!({}), true).is_err());

        let writer = SyncSession {
            update_create: false,
            scopes: vec!["user/Patient.write".into()],
            patient: None,
            ..SyncSession::default()
        };
        assert!(writer
            .prepare(
                "Bundle/transaction",
                &json!({"resource": {"entry": [{
                    "resource": {"resourceType": "Patient"},
                    "request": {"method": "POST"}
                }]}}),
                false,
            )
            .is_ok());
        assert!(writer
            .prepare(
                "Bundle/transaction",
                &json!({"resource": {"entry": [{
                    "resource": {"resourceType": "Organization"},
                    "request": {"method": "POST"}
                }]}}),
                false,
            )
            .is_err());

        let patient = SyncSession {
            update_create: false,
            scopes: vec!["patient/Patient.read".into()],
            patient: Some("Patient/p1".into()),
            ..SyncSession::default()
        };
        let search = patient
            .prepare("Patient/search", &json!({"active": "true"}), true)
            .unwrap();
        assert_eq!(search["_patientCompartment"], "Patient/p1");
        // What the client sends under the server's name is replaced, not kept, and its own
        // `_compartment` is left alone: the engine combines the two.
        let spoofed = patient
            .prepare(
                "Patient/search",
                &json!({"_patientCompartment": "Patient/p2", "_compartment": "Patient/p2"}),
                true,
            )
            .unwrap();
        assert_eq!(spoofed["_patientCompartment"], "Patient/p1");
        assert_eq!(spoofed["_compartment"], "Patient/p2");
        // A Bundle carries the limit too, so the searches inside it are limited.
        let bundle = patient
            .prepare(
                "Bundle/batch",
                &json!({"resource": {"resourceType": "Bundle", "type": "batch", "entry": []},
                        "_patientCompartment": "Patient/p2"}),
                false,
            )
            .unwrap();
        assert_eq!(bundle["_patientCompartment"], "Patient/p1");
        // A token that is not patient-scoped has no limit, and cannot be given one.
        let writer = SyncSession {
            update_create: false,
            scopes: vec!["user/Patient.read".into()],
            patient: None,
            ..SyncSession::default()
        };
        let open = writer
            .prepare(
                "Patient/search",
                &json!({"_patientCompartment": "Patient/p2"}),
                true,
            )
            .unwrap();
        assert!(open.get("_patientCompartment").is_none());
        assert!(patient
            .prepare("Patient/read", &json!({"id": "p2"}), true)
            .is_err());
        assert!(patient
            .prepare("Patient/read", &json!({"id": "p1"}), true)
            .is_ok());

        let reader = SyncSession {
            update_create: false,
            scopes: vec!["user/Questionnaire.read".into()],
            patient: None,
            ..SyncSession::default()
        };
        let prepared = reader
            .prepare(
                "Questionnaire/$populate",
                &json!({"_readScopes": ["user/*.*"], "_sdcArchiver": true, "subject": "Patient/p1"}),
                false,
            )
            .unwrap();
        assert_eq!(prepared["_readScopes"], json!(["user/Questionnaire.read"]));
        assert!(prepared.get("_sdcArchiver").is_none());
        assert_eq!(prepared["subject"], "Patient/p1");
        assert_eq!(http_interaction("POST", "/Questionnaire/$populate"), "read");
        assert_eq!(http_interaction("POST", "/Patient"), "create");
        assert_eq!(
            http_interaction("POST", "/ImplementationGuide/$install"),
            "install"
        );
        // The terminology operations change nothing, so a GET and a POST are both reads, and a
        // client with only `read` can use them.
        for (method, path) in [
            ("GET", "/ValueSet/$expand"),
            ("POST", "/ValueSet/$expand"),
            ("POST", "/ValueSet/$expandability"),
            ("GET", "/ValueSet/$validate-code"),
            ("POST", "/ValueSet/$validate-code"),
            ("POST", "/CodeSystem/$validate-code"),
            ("GET", "/CodeSystem/$lookup"),
            ("POST", "/CodeSystem/$lookup"),
            ("GET", "/CodeSystem/$subsumes"),
            ("POST", "/CodeSystem/$subsumes"),
            ("GET", "/ConceptMap/$translate"),
            ("POST", "/ConceptMap/$translate"),
            ("GET", "/ValueSet/vs1/$expand"),
            ("POST", "/ValueSet/vs1/$expand"),
            ("GET", "/ValueSet/vs1/$validate-code"),
            ("POST", "/CodeSystem/cs1/$validate-code"),
            ("GET", "/CodeSystem/cs1/$subsumes"),
            ("POST", "/ConceptMap/cm1/$translate"),
        ] {
            assert_eq!(http_interaction(method, path), "read", "{method} {path}");
        }
        // Writing a terminology resource is still not a read.
        assert_eq!(http_interaction("POST", "/ValueSet"), "create");
    }
}
