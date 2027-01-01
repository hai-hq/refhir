//! The admin API: creating, listing and deleting the tenants of a process that serves many.
//!
//! It is authenticated apart from FHIR: by a bearer token of its own (`[tenants] admin_token`),
//! which no SMART token can stand in for, and it can be given a listener of its own so that only
//! the network that manages tenants reaches it (put a proxy that checks client certificates in
//! front of that listener for mutual TLS). Without a token it refuses everything.
//!
//! What it does to a tenant it asks [`TenantAdmin`] to do: the process knows how to open a tenant
//! and where the registry is, and this module only speaks HTTP. On a replica, a request that
//! changes a tenant is sent on to the primary, as a FHIR write is.

mod archive;

use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub use archive::WriteArchive;

use super::{TenantHost, TenantLimits, TenantState};

/// What a tenant is created with. Kept in the registry, so every process that serves the tenant
/// serves it the same way, and a restart serves it as it was.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TenantSettings {
    /// FHIR packages installed for the tenant beyond the release's own, as `--package` takes
    /// them: `name@version` from the registry, or a directory or `.tgz` the process can read.
    #[serde(default)]
    pub packages: Vec<String>,
    /// Lets `PUT [type]/[id]` create a resource under an id the client names.
    #[serde(default)]
    pub update_as_create: bool,
    /// SMART App Launch on the tenant. Needs the process to have a login configured.
    #[serde(default)]
    pub smart: bool,
    /// SMART Health Cards: whether the tenant issues them, signed with a key of its own, and the
    /// `iss` they name. Written as `true` or `false` when there is no issuer to name, as
    /// releases that only had the flag read it.
    #[serde(default)]
    pub health_cards: HealthCardsSettings,
    #[serde(default)]
    pub limits: TenantLimits,
    /// The address the tenant is reached at from outside, when it is not the one the host's
    /// `public_url` template makes: where a proxy in front of the host serves it. SMART
    /// discovery, token audiences, the Health Cards issuer and the links the tenant's server
    /// writes are made from it. Checked by [`validate_public_url`](super::validate_public_url).
    /// Left out when there is none, so releases without it still read the tenant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_url: Option<String>,
    /// An authorization server whose access tokens the tenant accepts and enforces as its own.
    /// Left out when there is none, so releases without it still read the tenant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub smart_trust: Option<crate::auth::SmartTrust>,
    /// The tenant can be read, and every write to it is refused with `403`. Left out when it is
    /// not so, so releases without it still read the tenant.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub read_only: bool,
}

/// A tenant's SMART Health Cards settings.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HealthCardsSettings {
    pub enabled: bool,
    /// What `iss` says, with no trailing slash. `None`: the tenant's own address plus
    /// `/health-cards`.
    pub issuer: Option<String>,
}

impl HealthCardsSettings {
    pub fn on() -> Self {
        Self {
            enabled: true,
            issuer: None,
        }
    }

    /// The settings as the admin API reports them: always an object.
    pub fn report(&self) -> Value {
        json!({"enabled": self.enabled, "issuer": self.issuer})
    }
}

impl Serialize for HealthCardsSettings {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match &self.issuer {
            None => serializer.serialize_bool(self.enabled),
            Some(_) => self.report().serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for HealthCardsSettings {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let change = HealthCardsChange::deserialize(deserializer)?;
        change
            .resolve(&Self::default(), true)
            .map_err(serde::de::Error::custom)
    }
}

/// What a request says of a tenant's Health Cards: `true`, `false`, or `{"enabled": bool,
/// "issuer": string | null}`, any member of which may be left out to say nothing about it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HealthCardsChange {
    pub enabled: Option<bool>,
    /// `Some(None)` takes the issuer away.
    pub issuer: Option<Option<String>>,
}

impl<'de> Deserialize<'de> for HealthCardsChange {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        const SHAPE: &str = "`health_cards` is true, false, or an object like \
                             {\"enabled\": true, \"issuer\": \"https://cards.example.com\"}";
        match Value::deserialize(deserializer)? {
            Value::Bool(enabled) => Ok(Self {
                enabled: Some(enabled),
                issuer: None,
            }),
            Value::Object(members) => {
                let mut change = Self::default();
                for (name, value) in members {
                    match (name.as_str(), value) {
                        ("enabled", Value::Bool(enabled)) => change.enabled = Some(enabled),
                        ("issuer", Value::Null) => change.issuer = Some(None),
                        ("issuer", Value::String(issuer)) => change.issuer = Some(Some(issuer)),
                        (other, _) => {
                            return Err(D::Error::custom(format!(
                                "`health_cards.{other}` is not a boolean `enabled` or a string \
                                 (or null) `issuer`: {SHAPE}"
                            )))
                        }
                    }
                }
                Ok(change)
            }
            _ => Err(D::Error::custom(SHAPE)),
        }
    }
}

impl HealthCardsChange {
    /// `current` with this change made, checked. A tenant given only an issuer issues cards when
    /// it is new (`new`), and otherwise keeps what it was; one turned off has no issuer unless the
    /// same request names one (which is refused). The issuer is checked as the setting
    /// of a server with one key is, and kept with no trailing slash.
    pub fn resolve(
        &self,
        current: &HealthCardsSettings,
        new: bool,
    ) -> Result<HealthCardsSettings, String> {
        let issuer = match &self.issuer {
            // Turning cards off takes the issuer with it, as there is nothing for it to name.
            None if self.enabled == Some(false) => None,
            None => current.issuer.clone(),
            Some(None) => None,
            Some(Some(issuer)) => Some(crate::health_cards::validate_issuer(issuer)?),
        };
        let enabled = match (self.enabled, new) {
            (Some(enabled), _) => enabled,
            (None, true) => matches!(self.issuer, Some(Some(_))),
            (None, false) => current.enabled,
        };
        if !enabled && issuer.is_some() {
            return Err(
                "an issuer is for a tenant that issues health cards: set `enabled` to true, or \
                 leave the issuer out"
                    .into(),
            );
        }
        Ok(HealthCardsSettings { enabled, issuer })
    }
}

/// What `PATCH /admin/tenants/{name}` says of a tenant's limits. A member left out stays as it is;
/// `null` (`Some(None)`) takes the tenant's own value away, so the host's default applies again.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LimitsChange {
    #[serde(default, deserialize_with = "present")]
    pub requests_per_second: Option<Option<f64>>,
    #[serde(default, deserialize_with = "present")]
    pub burst: Option<Option<u32>>,
    #[serde(default, deserialize_with = "present")]
    pub storage_bytes: Option<Option<u64>>,
    #[serde(default, deserialize_with = "present")]
    pub connections: Option<Option<usize>>,
}

impl LimitsChange {
    /// `current`, the tenant's own limits, with this change made, checked as a new tenant's are.
    pub fn resolve(&self, current: &TenantLimits) -> Result<TenantLimits, String> {
        let limits = TenantLimits {
            requests_per_second: self
                .requests_per_second
                .unwrap_or(current.requests_per_second),
            burst: self.burst.unwrap_or(current.burst),
            storage_bytes: self.storage_bytes.unwrap_or(current.storage_bytes),
            connections: self.connections.unwrap_or(current.connections),
        };
        limits.validate()?;
        Ok(limits)
    }
}

/// The body of `PATCH /admin/tenants/{name}`: what to change of a tenant that exists. What it
/// leaves out stays.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateTenant {
    #[serde(default)]
    pub health_cards: Option<HealthCardsChange>,
    /// The tenant's own address (see [`TenantSettings::public_url`]); `Some(None)`, from `null`,
    /// takes it away, so the host's template makes it again.
    #[serde(default, deserialize_with = "present")]
    pub public_url: Option<Option<String>>,
    /// The tenant's packages (see [`TenantSettings::packages`]), the whole list, as
    /// `POST /admin/tenants` takes it. What is new or newer in them is installed as the tenant's
    /// start installs it (a newer version replaces the older, the same version is skipped), and
    /// the list is kept as given. A package left out of the list is not taken away.
    #[serde(default)]
    pub packages: Option<Vec<String>>,
    /// The authorization server whose tokens the tenant accepts (see
    /// [`TenantSettings::smart_trust`]); `Some(None)`, from `null`, takes it away.
    #[serde(default, deserialize_with = "present")]
    pub smart_trust: Option<Option<crate::auth::SmartTrust>>,
    /// The tenant's own limits (see [`TenantSettings::limits`]); `Some(None)`, from `null`, takes
    /// all of them away.
    #[serde(default, deserialize_with = "present")]
    pub limits: Option<Option<LimitsChange>>,
    /// Whether every write to the tenant is refused (see [`TenantSettings::read_only`]). When the
    /// change is answered, no write that had begun is still to come.
    #[serde(default)]
    pub read_only: Option<bool>,
}

/// A member that is there, as `Some`, whether it is `null` (`Some(None)`) or not.
fn present<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<Option<T>>, D::Error> {
    Option::<T>::deserialize(deserializer).map(Some)
}

/// The body of `POST /admin/tenants`.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateTenant {
    pub name: String,
    #[serde(default)]
    pub packages: Vec<String>,
    #[serde(default)]
    pub update_as_create: bool,
    /// `None` takes the process's own setting (`--smart`).
    #[serde(default)]
    pub smart: Option<bool>,
    #[serde(default)]
    pub health_cards: HealthCardsChange,
    #[serde(default)]
    pub limits: TenantLimits,
    /// The tenant's own address (see [`TenantSettings::public_url`]). `None`: the host's template
    /// makes it.
    #[serde(default)]
    pub public_url: Option<String>,
    /// See [`TenantSettings::smart_trust`].
    #[serde(default)]
    pub smart_trust: Option<crate::auth::SmartTrust>,
    /// See [`TenantSettings::read_only`].
    #[serde(default)]
    pub read_only: bool,
}

/// How long a closed tenant's rows are kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Grace {
    /// They are removed this long from now; zero removes them at once.
    For(Duration),
    /// Until told otherwise (`grace=none`).
    NoEnd,
}

impl Grace {
    /// What a person writes: `none`, or a length of time (see [`parse_duration`]).
    pub fn parse(text: &str) -> Result<Self, String> {
        match text.trim() {
            "none" => Ok(Grace::NoEnd),
            text => parse_duration(text)
                .map(Grace::For)
                .map_err(|err| format!("{err}, or `none` to keep the rows until told otherwise")),
        }
    }

    pub fn is_zero(self) -> bool {
        self == Grace::For(Duration::ZERO)
    }

    /// For the audit trail: the seconds, or `null` for no end.
    pub fn seconds(self) -> Option<u64> {
        match self {
            Grace::For(length) => Some(length.as_secs()),
            Grace::NoEnd => None,
        }
    }
}

/// How `DELETE /admin/tenants/{name}` was asked to delete.
#[derive(Clone, Debug, Default)]
pub struct DeleteTenant {
    /// How long the tenant's rows are kept, and it can be restored. `None` is the process's own
    /// default, or for a tenant that is closed already, what it was given.
    pub grace: Option<Grace>,
    /// Whether every resource is written out before the tenant stops being served. `None` is the
    /// process's own default.
    pub export: Option<bool>,
}

/// Why the admin API refused, with the status to say it with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdminError {
    pub status: StatusCode,
    pub message: String,
}

impl AdminError {
    pub fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }

    pub fn not_found(name: &str) -> Self {
        Self::new(
            StatusCode::NOT_FOUND,
            format!("there is no tenant `{name}`"),
        )
    }

    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNPROCESSABLE_ENTITY, message)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, message)
    }
}

/// What the process does for the admin API. Each method may block: it is called off the runtime.
/// A tenant is described as a JSON object; the host adds what it knows (how it is served here,
/// its counters, its last measured size) under `served`.
pub trait TenantAdmin: Send + Sync {
    /// Creates tenant `request.name` and opens it, or finds it: `(tenant, true)` when it is new,
    /// `(tenant, false)` when one with the same settings was there. One with other settings is a
    /// conflict (`409`).
    fn create(&self, request: CreateTenant) -> Result<(Value, bool), AdminError>;
    fn list(&self) -> Result<Vec<Value>, AdminError>;
    fn get(&self, name: &str) -> Result<Value, AdminError>;
    fn delete(&self, name: &str, request: DeleteTenant) -> Result<Value, AdminError>;
    fn restore(&self, name: &str) -> Result<Value, AdminError>;
    /// Changes what `request` names of tenant `name`, and answers the tenant as it is. A change
    /// of the tenant's settings is served by every process that serves it without a restart.
    /// Packages are installed before anything is recorded: a package that cannot be is a `422`,
    /// and the tenant's settings stay as they were.
    fn update(&self, name: &str, request: UpdateTenant) -> Result<Value, AdminError>;
    /// Replaces tenant `name`'s Health Cards signing key (see
    /// [`IssuerKey::rotate_tenant`](crate::IssuerKey::rotate_tenant)): `{"tenant", "kid",
    /// "replaced_kid", "keys"}`.
    fn rotate_health_cards(&self, name: &str) -> Result<Value, AdminError>;
    /// Everything tenant `name` holds, closed or not, as it is when this returns. What is answered
    /// writes it out, and until then, or until it is dropped, the tenant is not removed.
    fn archive(&self, name: &str) -> Result<WriteArchive, AdminError>;
    /// Makes tenant `name` from the archive in `body`, `read_only` or not, or as the archived one
    /// was. It is served when this returns; on an error there is nothing of it.
    fn load_archive(
        &self,
        name: &str,
        read_only: Option<bool>,
        body: &mut (dyn std::io::Read + Send),
    ) -> Result<Value, AdminError>;
}

pub(super) fn routes() -> Router<Arc<TenantHost>> {
    Router::new()
        .route("/tenants", get(list).post(create))
        .route("/tenants/{name}", get(read).patch(update).delete(remove))
        .route("/tenants/{name}/restore", post(restore))
        .route(
            "/tenants/{name}/archive",
            get(archive::write).post(archive::load),
        )
        .route(
            "/tenants/{name}/health-cards/rotate",
            post(rotate_health_cards),
        )
        .route("/metrics", get(metrics))
}

/// Whether the request carries the admin token, compared in constant time. A wrong one is counted
/// against its address, as at the admin API, and an address with too many is not checked.
pub(super) fn holds_admin_token(host: &TenantHost, headers: &HeaderMap) -> bool {
    let Some(expected) = host
        .config
        .admin_token
        .as_deref()
        .filter(|token| !token.is_empty())
    else {
        return false;
    };
    if !headers.contains_key(header::AUTHORIZATION) {
        return false;
    }
    let address = peer_key();
    if admin_failures_recent(host, &address) >= ADMIN_FAILURES_PER_MINUTE {
        return false;
    }
    if token_matches(headers, expected) {
        return true;
    }
    note_admin_failure(host, address);
    false
}

/// How many wrong admin tokens one address may send in a minute. Past that, its admin requests are
/// refused with 429 until the minute is over, the right token too, so guessing it gets nowhere.
/// Other addresses are not affected.
const ADMIN_FAILURES_PER_MINUTE: usize = 60;

/// Addresses whose wrong tokens are counted one by one; past it they share one count.
const ADMIN_FAILURE_ADDRESSES: usize = 4_096;

tokio::task_local! {
    /// The address of the connection the admin request came on.
    static PEER: Option<std::net::IpAddr>;
}

/// Note the connection's address for the admin API and `/healthz`.
pub(super) async fn remember_peer(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let peer = request
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|info| crate::governance::unmapped(info.0.ip()));
    PEER.scope(peer, next.run(request)).await
}

fn peer() -> Option<std::net::IpAddr> {
    PEER.try_with(|peer| *peer).ok().flatten()
}

fn peer_key() -> String {
    crate::governance::ip_key(peer())
}

fn admin_failures_recent(host: &TenantHost, address: &str) -> usize {
    let mut failures = host.admin_failures.lock().expect("admin failures");
    let minute = std::time::Duration::from_secs(60);
    let Some(times) = failures.get_mut(address) else {
        return 0;
    };
    times.retain(|at| at.elapsed() < minute);
    let count = times.len();
    if count == 0 {
        failures.remove(address);
    }
    count
}

fn note_admin_failure(host: &TenantHost, address: String) {
    let mut failures = host.admin_failures.lock().expect("admin failures");
    let minute = std::time::Duration::from_secs(60);
    let address = if failures.contains_key(&address) || failures.len() < ADMIN_FAILURE_ADDRESSES {
        address
    } else {
        failures.retain(|_, times| times.iter().any(|at| at.elapsed() < minute));
        if failures.len() < ADMIN_FAILURE_ADDRESSES {
            address
        } else {
            "overflow".to_string()
        }
    };
    tracing::warn!(
        remote = %peer().map_or_else(|| "unknown".to_string(), |ip| ip.to_string()),
        "admin request with a missing or wrong token"
    );
    failures
        .entry(address)
        .or_default()
        .push(std::time::Instant::now());
}

/// The admin token, compared in constant time; `None` when the request may go on.
fn refuse_unauthenticated(host: &TenantHost, headers: &HeaderMap) -> Option<Response> {
    let Some(expected) = host
        .config
        .admin_token
        .as_deref()
        .filter(|token| !token.is_empty())
    else {
        return Some(error(&AdminError::new(
            StatusCode::FORBIDDEN,
            "the admin API is off: give the process an admin token ([tenants] admin_token or \
             REFHIR_ADMIN_TOKEN)",
        )));
    };
    let address = peer_key();
    if admin_failures_recent(host, &address) >= ADMIN_FAILURES_PER_MINUTE {
        let mut response = error(&AdminError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "too many wrong admin tokens from this address; try again in a minute",
        ));
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from_static("60"));
        return Some(response);
    }
    if token_matches(headers, expected) {
        return None;
    }
    note_admin_failure(host, address);
    let mut response = error(&AdminError::new(
        StatusCode::UNAUTHORIZED,
        "the admin API needs the admin token as a bearer token",
    ));
    response
        .headers_mut()
        .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    Some(response)
}

fn token_matches(headers: &HeaderMap, expected: &str) -> bool {
    let given = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| {
            let (scheme, token) = value.split_once(' ')?;
            scheme.eq_ignore_ascii_case("bearer").then(|| token.trim())
        });
    let matches = given.is_some_and(|given| {
        let (left, right) = (
            Sha256::digest(given.as_bytes()),
            Sha256::digest(expected.as_bytes()),
        );
        left.iter()
            .zip(right.iter())
            .fold(0u8, |acc, (a, b)| acc | (a ^ b))
            == 0
    });
    matches
}

fn admin(host: &TenantHost) -> Result<Arc<dyn TenantAdmin>, Response> {
    host.admin.read().expect("admin").clone().ok_or_else(|| {
        error(&AdminError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "the process is starting",
        ))
    })
}

/// A request that changes tenants, on a process that does not: sent to the primary, or refused.
async fn not_here(
    host: &TenantHost,
    method: Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: Bytes,
) -> Option<Response> {
    match host.role().as_str() {
        "primary" => None,
        "replica" => {
            let target = match query {
                Some(query) => format!("{path}?{query}"),
                None => path.to_string(),
            };
            let request = match to_primary(host, method, &target, headers, |agent| {
                agent.timeout(Duration::from_secs(600))
            }) {
                Ok(request) => request.set("content-type", "application/json"),
                Err(refusal) => return Some(refusal),
            };
            let sent = tokio::task::spawn_blocking(move || {
                let result = if body.is_empty() {
                    request.call()
                } else {
                    request.send_bytes(&body)
                };
                match result {
                    Ok(response) | Err(ureq::Error::Status(_, response)) => {
                        let status = response.status();
                        let text = response.into_string().unwrap_or_default();
                        Ok((status, text))
                    }
                    Err(err) => Err(err.to_string()),
                }
            })
            .await;
            Some(match sent {
                Ok(Ok((status, text))) => (
                    StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY),
                    [(header::CONTENT_TYPE, "application/json")],
                    text,
                )
                    .into_response(),
                Ok(Err(message)) => error(&AdminError::new(
                    StatusCode::BAD_GATEWAY,
                    format!("could not reach the primary: {message}"),
                )),
                Err(_) => error(&AdminError::internal("forwarding task stopped")),
            })
        }
        _ => Some(standby()),
    }
}

fn standby() -> Response {
    error(&AdminError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "this process is a standby: send tenant changes to the primary",
    ))
}

/// A replica's request to its primary for what its caller asked of it, with the caller's admin token
/// and the replica's own gateway token.
fn to_primary(
    host: &TenantHost,
    method: Method,
    path_and_query: &str,
    headers: &HeaderMap,
    timeouts: impl FnOnce(ureq::AgentBuilder) -> ureq::AgentBuilder,
) -> Result<ureq::Request, Response> {
    let Some(base) = host.config.primary_url.as_deref() else {
        return Err(error(&AdminError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "this replica has no --primary-url to send tenant changes to",
        )));
    };
    let target = format!("{}{path_and_query}", base.trim_end_matches('/'));
    let mut request = timeouts(ureq::AgentBuilder::new().redirects(0))
        .build()
        .request(method.as_str(), &target);
    let authorization = headers.get(header::AUTHORIZATION);
    if let Some(authorization) = authorization.and_then(|value| value.to_str().ok()) {
        request = request.set("authorization", authorization);
    }
    if let Some(tokens) = &host.config.gateway_tokens {
        request = request.set(crate::GATEWAY_HEADER, tokens.own_text());
    }
    Ok(request)
}

async fn list(State(host): State<Arc<TenantHost>>, headers: HeaderMap) -> Response {
    if let Some(refusal) = refuse_unauthenticated(&host, &headers) {
        return refusal;
    }
    let admin = match admin(&host) {
        Ok(admin) => admin,
        Err(response) => return response,
    };
    match blocking(move || admin.list()).await {
        Ok(tenants) => {
            let tenants: Vec<Value> = tenants
                .into_iter()
                .map(|tenant| with_served(&host, tenant))
                .collect();
            reply(StatusCode::OK, json!({"tenants": tenants}))
        }
        Err(err) => error(&err),
    }
}

async fn create(
    State(host): State<Arc<TenantHost>>,
    method: Method,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(refusal) = refuse_unauthenticated(&host, &headers) {
        return refusal;
    }
    if let Some(elsewhere) = not_here(
        &host,
        method,
        "/admin/tenants",
        None,
        &headers,
        body.clone(),
    )
    .await
    {
        return elsewhere;
    }
    let request: CreateTenant = match serde_json::from_slice(&body) {
        Ok(request) => request,
        Err(err) => {
            return error(&AdminError::new(
                StatusCode::BAD_REQUEST,
                format!("the body: {err}"),
            ))
        }
    };
    if let Err(message) = request.limits.validate() {
        return error(&AdminError::invalid(message));
    }
    if let Err(message) = request
        .health_cards
        .resolve(&HealthCardsSettings::default(), true)
    {
        return error(&AdminError::new(StatusCode::BAD_REQUEST, message));
    }
    if let Some(Err(message)) = request.smart_trust.as_ref().map(|trust| trust.validate()) {
        return error(&AdminError::new(StatusCode::BAD_REQUEST, message));
    }
    let admin = match admin(&host) {
        Ok(admin) => admin,
        Err(response) => return response,
    };
    let name = request.name.clone();
    match blocking(move || admin.create(request)).await {
        Ok((tenant, created)) => {
            let mut response = reply(
                if created {
                    StatusCode::CREATED
                } else {
                    StatusCode::OK
                },
                with_served(&host, tenant),
            );
            if let Ok(location) = HeaderValue::from_str(&format!("/admin/tenants/{name}")) {
                response.headers_mut().insert(header::LOCATION, location);
            }
            response
        }
        Err(err) => error(&err),
    }
}

async fn read(
    State(host): State<Arc<TenantHost>>,
    Path(name): Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Some(refusal) = refuse_unauthenticated(&host, &headers) {
        return refusal;
    }
    let admin = match admin(&host) {
        Ok(admin) => admin,
        Err(response) => return response,
    };
    match blocking(move || admin.get(&name)).await {
        Ok(tenant) => reply(StatusCode::OK, with_served(&host, tenant)),
        Err(err) => error(&err),
    }
}

async fn update(
    State(host): State<Arc<TenantHost>>,
    Path(name): Path<String>,
    method: Method,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(refusal) = refuse_unauthenticated(&host, &headers) {
        return refusal;
    }
    if let Some(elsewhere) = not_here(
        &host,
        method,
        &format!("/admin/tenants/{name}"),
        None,
        &headers,
        body.clone(),
    )
    .await
    {
        return elsewhere;
    }
    let request: UpdateTenant = match serde_json::from_slice(&body) {
        Ok(request) => request,
        Err(err) => {
            return error(&AdminError::new(
                StatusCode::BAD_REQUEST,
                format!("the body: {err}"),
            ))
        }
    };
    // Whether the issuer is one is the request's to get right, whatever the tenant has now.
    if let Some(change) = &request.health_cards {
        let enabled = HealthCardsSettings {
            enabled: true,
            issuer: None,
        };
        if let Err(message) = change.resolve(&enabled, false) {
            return error(&AdminError::new(StatusCode::BAD_REQUEST, message));
        }
    }
    if let Some(Some(trust)) = &request.smart_trust {
        if let Err(message) = trust.validate() {
            return error(&AdminError::new(StatusCode::BAD_REQUEST, message));
        }
    }
    if let Some(Some(change)) = &request.limits {
        if let Err(message) = change.resolve(&TenantLimits::default()) {
            return error(&AdminError::invalid(message));
        }
    }
    let admin = match admin(&host) {
        Ok(admin) => admin,
        Err(response) => return response,
    };
    match blocking(move || admin.update(&name, request)).await {
        Ok(tenant) => reply(StatusCode::OK, with_served(&host, tenant)),
        Err(err) => error(&err),
    }
}

async fn rotate_health_cards(
    State(host): State<Arc<TenantHost>>,
    Path(name): Path<String>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    if let Some(refusal) = refuse_unauthenticated(&host, &headers) {
        return refusal;
    }
    if let Some(elsewhere) = not_here(
        &host,
        method,
        &format!("/admin/tenants/{name}/health-cards/rotate"),
        None,
        &headers,
        Bytes::new(),
    )
    .await
    {
        return elsewhere;
    }
    let admin = match admin(&host) {
        Ok(admin) => admin,
        Err(response) => return response,
    };
    match blocking(move || admin.rotate_health_cards(&name)).await {
        Ok(rotated) => reply(StatusCode::OK, rotated),
        Err(err) => error(&err),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeleteQuery {
    grace: Option<String>,
    export: Option<bool>,
}

async fn remove(
    State(host): State<Arc<TenantHost>>,
    Path(name): Path<String>,
    method: Method,
    query: Result<Query<DeleteQuery>, axum::extract::rejection::QueryRejection>,
    uri: axum::http::Uri,
    headers: HeaderMap,
) -> Response {
    if let Some(refusal) = refuse_unauthenticated(&host, &headers) {
        return refusal;
    }
    if let Some(elsewhere) = not_here(
        &host,
        method,
        &format!("/admin/tenants/{name}"),
        uri.query(),
        &headers,
        Bytes::new(),
    )
    .await
    {
        return elsewhere;
    }
    let Query(query) = match query {
        Ok(query) => query,
        Err(err) => return error(&AdminError::new(StatusCode::BAD_REQUEST, err.body_text())),
    };
    let grace = match query.grace.as_deref().map(Grace::parse).transpose() {
        Ok(grace) => grace,
        Err(message) => return error(&AdminError::new(StatusCode::BAD_REQUEST, message)),
    };
    let admin = match admin(&host) {
        Ok(admin) => admin,
        Err(response) => return response,
    };
    let request = DeleteTenant {
        grace,
        export: query.export,
    };
    match blocking(move || admin.delete(&name, request)).await {
        Ok(tenant) => reply(StatusCode::OK, with_served(&host, tenant)),
        Err(err) => error(&err),
    }
}

async fn restore(
    State(host): State<Arc<TenantHost>>,
    Path(name): Path<String>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    if let Some(refusal) = refuse_unauthenticated(&host, &headers) {
        return refusal;
    }
    if let Some(elsewhere) = not_here(
        &host,
        method,
        &format!("/admin/tenants/{name}/restore"),
        None,
        &headers,
        Bytes::new(),
    )
    .await
    {
        return elsewhere;
    }
    let admin = match admin(&host) {
        Ok(admin) => admin,
        Err(response) => return response,
    };
    match blocking(move || admin.restore(&name)).await {
        Ok(tenant) => reply(StatusCode::OK, with_served(&host, tenant)),
        Err(err) => error(&err),
    }
}

/// `GET /admin/metrics`: every tenant's counters, in the Prometheus text format.
async fn metrics(State(host): State<Arc<TenantHost>>, headers: HeaderMap) -> Response {
    if let Some(refusal) = refuse_unauthenticated(&host, &headers) {
        return refusal;
    }
    let states = host.states();
    let mut families: Vec<(&str, &str, &str, Vec<String>)> = Vec::new();
    let mut add =
        |family: &'static str, kind: &'static str, help: &'static str, line: String| match families
            .iter_mut()
            .find(|entry| entry.0 == family)
        {
            Some(entry) => entry.3.push(line),
            None => families.push((family, kind, help, vec![line])),
        };
    let pool_stats = host.pool_stats.read().expect("pool stats").clone();
    for (name, state) in &states {
        add(
            "refhir_tenant_up",
            "gauge",
            "1 when the tenant is served by this process",
            format!(
                "refhir_tenant_up{{tenant=\"{name}\"}} {}",
                u8::from(matches!(state, TenantState::Ready(_)))
            ),
        );
        if let Some(counters) = host.counters(name) {
            for (family, kind, help, labels, value) in counters.samples() {
                add(
                    family,
                    kind,
                    help,
                    format!("{family}{{tenant=\"{name}\"{labels}}} {value}"),
                );
            }
        }
        if let Some((bytes, _)) = host.storage(name) {
            add(
                "refhir_tenant_storage_bytes",
                "gauge",
                "What the tenant stores, as last measured",
                format!(
                    "refhir_tenant_storage_bytes{{tenant=\"{name}\"}} {}",
                    bytes.total
                ),
            );
            if let Some(objects) = bytes.objects {
                add(
                    "refhir_tenant_object_bytes",
                    "gauge",
                    "Binary content the tenant keeps in the object store, a part of \
                     refhir_tenant_storage_bytes",
                    format!("refhir_tenant_object_bytes{{tenant=\"{name}\"}} {objects}"),
                );
            }
        }
        if let Some((disk, age)) = host.disk(name) {
            add(
                "refhir_tenant_disk_bytes",
                "gauge",
                "Disk the tenant's records take, search rows and indexes included, as last estimated",
                format!(
                    "refhir_tenant_disk_bytes{{tenant=\"{name}\"}} {}",
                    disk.records
                ),
            );
            add(
                "refhir_tenant_audit_bytes",
                "gauge",
                "Disk the tenant's audit trail takes, indexes included, as last estimated",
                format!(
                    "refhir_tenant_audit_bytes{{tenant=\"{name}\"}} {}",
                    disk.audit
                ),
            );
            add(
                "refhir_tenant_disk_measured_seconds_ago",
                "gauge",
                "Age of the tenant's disk and audit sizes",
                format!(
                    "refhir_tenant_disk_measured_seconds_ago{{tenant=\"{name}\"}} {}",
                    age.as_secs()
                ),
            );
        }
        if let Some(stats) = pool_stats.as_ref().and_then(|stats| stats(name)) {
            add(
                "refhir_tenant_connections_in_use",
                "gauge",
                "Database connections the tenant holds now",
                format!(
                    "refhir_tenant_connections_in_use{{tenant=\"{name}\"}} {}",
                    stats.in_use
                ),
            );
            add(
                "refhir_tenant_connections_max",
                "gauge",
                "Database connections the tenant may hold at once (its share of the pool)",
                format!(
                    "refhir_tenant_connections_max{{tenant=\"{name}\"}} {}",
                    stats.max
                ),
            );
            add(
                "refhir_tenant_connection_waits_total",
                "counter",
                "Times the tenant waited for a database connection",
                format!(
                    "refhir_tenant_connection_waits_total{{tenant=\"{name}\"}} {}",
                    stats.waits
                ),
            );
        }
    }
    let mut out = String::new();
    for (family, kind, help, lines) in families {
        out.push_str(&format!("# HELP {family} {help}\n# TYPE {family} {kind}\n"));
        for line in lines {
            out.push_str(&line);
            out.push('\n');
        }
    }
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/plain; version=0.0.4")],
        out,
    )
        .into_response()
}

/// `tenant` with what this process knows of it under `served`.
fn with_served(host: &TenantHost, mut tenant: Value) -> Value {
    let Some(name) = tenant
        .get("name")
        .and_then(Value::as_str)
        .map(str::to_string)
    else {
        return tenant;
    };
    let mut served = json!({
        "status": host.state(&name).map_or("not served", |state| state.name()),
    });
    if let Some(TenantState::Unavailable(reason)) = host.state(&name) {
        served["detail"] = json!(reason);
    }
    if let Some(TenantState::Ready(app)) = host.state(&name) {
        // Whether it holds the compiled definitions that tenants with the same ones hold in
        // common, which is most of what a tenant costs in memory.
        served["shared_catalog"] = json!(app.catalog.read().expect("catalog").reads_shared_rows());
    }
    if let Some(counters) = host.counters(&name) {
        served["metrics"] = counters.json();
    }
    if let Some((bytes, age)) = host.storage(&name) {
        served["storage_bytes"] = json!(bytes.total);
        if let Some(objects) = bytes.objects {
            served["object_bytes"] = json!(objects);
        }
        served["storage_measured_seconds_ago"] = json!(age.as_secs());
    }
    if let Some((disk, age)) = host.disk(&name) {
        served["disk_bytes"] = json!(disk.records);
        served["audit_bytes"] = json!(disk.audit);
        served["disk_measured_seconds_ago"] = json!(age.as_secs());
    }
    if let Some(limits) = host.limits(&name) {
        served["limits"] = serde_json::to_value(limits).unwrap_or(Value::Null);
    }
    tenant["served"] = served;
    tenant
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, AdminError> + Send + 'static,
) -> Result<T, AdminError> {
    let address = peer();
    tokio::task::spawn_blocking(move || {
        BLOCKING_PEER.set(address);
        let done = work();
        BLOCKING_PEER.set(None);
        done
    })
    .await
    .unwrap_or_else(|_| Err(AdminError::internal("the admin task stopped")))
}

thread_local! {
    static BLOCKING_PEER: std::cell::Cell<Option<std::net::IpAddr>> =
        const { std::cell::Cell::new(None) };
}

/// The address the admin request being served came from, for its audit row.
pub fn admin_peer() -> Option<std::net::IpAddr> {
    peer().or_else(|| BLOCKING_PEER.get())
}

fn reply(status: StatusCode, body: Value) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        body.to_string(),
    )
        .into_response()
}

fn error(err: &AdminError) -> Response {
    reply(err.status, json!({"error": err.message}))
}

/// `30s`, `15m`, `24h`, `7d`, or a bare number of seconds.
pub fn parse_duration(text: &str) -> Result<Duration, String> {
    let text = text.trim();
    let (number, unit) = match text.find(|c: char| !c.is_ascii_digit()) {
        Some(at) => text.split_at(at),
        None => (text, "s"),
    };
    let value: u64 = number
        .parse()
        .map_err(|_| format!("`{text}` is not a duration: use 30s, 15m, 24h or 7d"))?;
    let seconds = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3_600,
        "d" => 86_400,
        _ => {
            return Err(format!(
                "`{text}` is not a duration: use 30s, 15m, 24h or 7d"
            ))
        }
    };
    Ok(Duration::from_secs(value.saturating_mul(seconds)))
}
