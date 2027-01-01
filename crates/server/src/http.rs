//! HTTP FHIR mapped onto the operation registry.
//! The router does not implement a second engine.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use axum::body::{Body, Bytes};
use axum::extract::ws::Message;
use axum::extract::{Extension, OriginalUri, Path, Query, RawQuery, State, WebSocketUpgrade};
use axum::http::{header, HeaderMap, Method, Request, StatusCode, Uri};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::{SinkExt, StreamExt};
use refhir_database::{CommitError, Database};
use refhir_fhir::{outcome_code, Catalog, ConformanceStore, FhirError, RunError, RunResult};
use serde_json::{json, Value};

use crate::sync;

#[derive(Clone, Debug)]
pub struct ServerConfig {
    pub auth: bool,
    pub export_dir: String,
    pub terminology_urls: Vec<String>,
    /// Form Archiver: QuestionnaireResponse may be created, not read.
    pub sdc_archiver: bool,
    /// Absolute FHIR base URL used in SMART discovery (issuer, endpoints). It is the address the
    /// server starts with: a tenant's can be changed while it is served
    /// ([`TenantApp::set_public_url`]), so the server keeps it only where a request reads it,
    /// [`AppState::public_url`], and its `AppState::config` has none.
    pub public_url: Option<String>,
    /// Patient id established for `launch/patient` when none is supplied.
    pub smart_patient: Option<String>,
    /// Encounter id established for `launch/encounter` when none is supplied.
    pub smart_encounter: Option<String>,
    /// Relative FHIR identity used as the `fhirUser` claim, e.g. `Patient/smart`.
    pub smart_fhir_user: Option<String>,
    /// RFC 7591 initial access token required for `POST /oauth/register`.
    pub smart_dcr_token: Option<String>,
    /// Secret for the built-in `confidential` client. Generated when unset.
    pub smart_confidential_secret: Option<String>,
    /// The scopes the built-in `public` client may be granted. `None` leaves it as registered;
    /// an empty list turns it off.
    pub smart_public_client_scopes: Option<Vec<String>>,
    /// Sign users in through an external OpenID Connect provider. This is the login for real
    /// deployments.
    pub oidc: Option<crate::auth::OidcConfig>,
    /// Accept any username with no credential check. For testing only; ignored when `oidc` is set.
    pub smart_demo_login: bool,
    /// The key that signs SMART Health Cards. Without one the server issues none, and says so.
    pub health_cards: Option<std::sync::Arc<crate::health_cards::IssuerKey>>,
    /// Injected SMART tables for tests. A fresh store is created when this is `None`.
    pub smart: Option<std::sync::Arc<crate::auth::SmartStore>>,
    /// Where a replica sends what it cannot do itself: writes, and reads that need a newer
    /// snapshot than it has. Unused by a primary.
    pub primary_url: Option<String>,
    /// A replica that has not refreshed within this long reports itself unhealthy.
    pub max_staleness: std::time::Duration,
    /// How long `/readyz` waits for its database query before it says `unavailable`.
    pub ready_timeout: std::time::Duration,
    /// How long `/readyz` reuses its last database result. The endpoint is open, so this keeps
    /// the query count at one per interval however many callers probe it.
    pub ready_cache: std::time::Duration,
    /// How long a replica waits for `X-Refhir-Min-Ts` before sending the request to the primary.
    pub min_ts_wait: std::time::Duration,
    /// How often an open `/sync` socket checks that its token is still valid. It is also checked
    /// when the socket receives a message and when the token's own expiry passes, so a revoked
    /// token ends its sockets within this long and an expired one at once.
    pub sync_token_recheck: std::time::Duration,
    /// Table of background jobs such as `$export`. `refhir` passes the database's own, so jobs
    /// outlive a restart. Without one they live in memory and end with the process.
    pub jobs: Option<crate::jobs::SharedJobStore>,
    /// `[objects]`: the store for export files and large `Binary` content. `None` keeps export
    /// files in `export_dir` and `Binary` content in the database.
    pub objects: Option<Arc<refhir_fhir::Objects>>,
    /// Rate limits, metering, request logs, quotas and the audit trail. All off by default.
    pub governance: crate::governance::GovernanceConfig,
    /// Where usage, the request log and the audit trail are written. `refhir` passes the
    /// database's own, so they outlive a restart. Without one they live in memory and end with
    /// the process.
    pub governance_store: Option<SharedGovernanceStore>,
    /// How many matches a search `GET` returns on one page when it names no `_count`; the rest
    /// follow behind the `next` link. `0` returns every match in one response, as a search used to.
    /// Only the searches a client sends are paged this way: a conditional update or delete, a
    /// `_has` or chained search, a live query and GraphQL read every match.
    pub default_page_size: usize,
    /// The tenant this process serves, when the database is shared by tenants. It is sent to the
    /// primary with everything a replica forwards, and a primary refuses what arrives from a
    /// process of another tenant, so a replica pointed at the wrong primary cannot write into a
    /// tenant that is not its own. `None` is a database with no tenants.
    pub tenant: Option<String>,
    /// The largest request this server takes, in bytes: the body of a REST request (what a
    /// replica buffers to forward, too), or one `/sync` message. Above it the answer is a 413 with
    /// an OperationOutcome (`too-costly`), and nothing is written.
    pub max_request_bytes: usize,
    /// The secrets of the gateway in front, one of which every request must carry in
    /// [`crate::GATEWAY_HEADER`]; the probes (`/livez`, `/readyz`, `/healthz`) need none. A replica
    /// sends the first with what it asks of its primary. `None` asks for nothing. [`tenant_app`]
    /// does not check them: the process that serves its router does, for every tenant at once
    /// ([`crate::tenancy::HostConfig::gateway_tokens`]).
    pub gateway_tokens: Option<crate::GatewayTokens>,
    /// Whether a Subscription's rest-hook may send to a loopback, private, link-local or other
    /// non-public address. Off, the address an endpoint's name resolves to is checked as it is
    /// connected to, so a client that may write a Subscription cannot use the server to reach
    /// what only it can reach (a cloud metadata service, an admin port, the database). Turn it on
    /// only where every receiver is on your own network.
    pub subscription_private_endpoints: bool,
    /// The origins a rest-hook may send to though they are at such an address. Every other
    /// endpoint is judged as `subscription_private_endpoints` says.
    pub subscription_allowed_endpoints: Vec<crate::HookOrigin>,
    /// How a failed rest-hook notification is tried again.
    pub subscription_retry: crate::jobs::HookRetry,
    /// The most assumptions one write may carry: queries the write rests on, each re-run in the
    /// write's own transaction and compared with the result the client relied on. Each is a
    /// search the write runs, so a write with more is refused (`400`) before any of them runs.
    /// `0` refuses every write that carries one.
    pub max_assumptions: usize,
    /// What the de-identified view hides, and how. `None` is the built-in policy
    /// (`refhir_fhir::DeidentifyPolicy::builtin`).
    pub deidentify: Option<Arc<refhir_fhir::DeidentifyPolicy>>,
    /// The MCP endpoint at `/mcp`: whether it is served, and what its write tools may do.
    pub mcp: crate::mcp::McpConfig,
    /// An authorization server whose access tokens the server accepts as its own. A request that
    /// carries a token is checked against it even where `auth` is off. A tenant's can be changed
    /// while it is served ([`TenantApp::set_smart_trust`]).
    pub smart_trust: Option<crate::auth::SmartTrust>,
    /// `[events]`: the change feed at `GET /$changes`. Off by default.
    pub events: crate::feed::EventsConfig,
    /// Where searches are answered (`[search]`).
    pub search: crate::search::SearchConfig,
    /// The most requests answered at once; above it a request gets `503` with `Retry-After`.
    /// The probes are outside it, and a websocket counts only until its upgrade is answered.
    /// `None` has no limit.
    pub request_limit: Option<crate::RequestLimit>,
    /// How a test holds Subscription delivery back, and knows when it is done.
    #[cfg(test)]
    pub(crate) delivery: crate::jobs::DeliveryProbe,
}

/// What [`ServerConfig::max_assumptions`] is unless it is set.
pub const DEFAULT_MAX_ASSUMPTIONS: usize = 16;

/// The REST header a write carries its assumptions in: a JSON array, each item what a `/sync`
/// `Mutation` puts in its `assumptions` (`udfPath`, `args`, `fingerprint`).
pub const ASSUMPTIONS_HEADER: &str = "x-refhir-assumptions";

/// The page a search `GET` that names no `_count` gets. FHIR leaves the page size to the server.
pub const DEFAULT_PAGE_SIZE: usize = 100;

/// What [`ServerConfig::max_request_bytes`] is unless it is set: room for a 10 MB file sent as a
/// `Binary` in JSON (base64 makes it about 13.4 MB), and for a transaction of many resources.
pub const DEFAULT_MAX_REQUEST_BYTES: usize = 32 * 1024 * 1024;

/// The database-backed governance tables, as passed in `ServerConfig::governance_store`.
#[derive(Clone)]
pub struct SharedGovernanceStore(pub std::sync::Arc<dyn refhir_persistence::GovernanceStore>);

impl SharedGovernanceStore {
    pub fn new(store: std::sync::Arc<dyn refhir_persistence::GovernanceStore>) -> Self {
        Self(store)
    }
}

impl std::fmt::Debug for SharedGovernanceStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SharedGovernanceStore")
    }
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            auth: false,
            export_dir: "export".into(),
            terminology_urls: Vec::new(),
            sdc_archiver: false,
            health_cards: None,
            public_url: None,
            smart_patient: None,
            smart_encounter: None,
            smart_fhir_user: None,
            smart_dcr_token: None,
            smart_confidential_secret: None,
            smart_public_client_scopes: None,
            oidc: None,
            smart_demo_login: false,
            smart: None,
            primary_url: None,
            max_staleness: std::time::Duration::from_secs(5),
            ready_timeout: std::time::Duration::from_secs(2),
            ready_cache: std::time::Duration::from_secs(1),
            min_ts_wait: std::time::Duration::from_millis(250),
            sync_token_recheck: std::time::Duration::from_secs(30),
            jobs: None,
            objects: None,
            governance: crate::governance::GovernanceConfig::default(),
            governance_store: None,
            default_page_size: DEFAULT_PAGE_SIZE,
            tenant: None,
            max_request_bytes: DEFAULT_MAX_REQUEST_BYTES,
            gateway_tokens: None,
            subscription_private_endpoints: false,
            subscription_allowed_endpoints: Vec::new(),
            subscription_retry: crate::jobs::HookRetry::default(),
            max_assumptions: DEFAULT_MAX_ASSUMPTIONS,
            deidentify: None,
            mcp: crate::mcp::McpConfig::default(),
            smart_trust: None,
            events: crate::feed::EventsConfig::default(),
            search: crate::search::SearchConfig::default(),
            request_limit: None,
            #[cfg(test)]
            delivery: Default::default(),
        }
    }
}

#[derive(Clone)]
pub struct AppState {
    pub db: Arc<Database>,
    pub catalog: Arc<RwLock<Catalog>>,
    pub store: Arc<dyn ConformanceStore>,
    pub config: ServerConfig,
    pub smart: Arc<crate::auth::SmartStore>,
    pub oidc: Option<Arc<crate::auth::Oidc>>,
    pub jobs: Arc<crate::jobs::JobRunner>,
    pub governance: Arc<crate::governance::Governance>,
    pub(crate) ready_probe: Arc<crate::health::ReadyProbe>,
    /// The `$websocket` sockets of this server's Subscriptions.
    pub(crate) sockets: Arc<crate::jobs::Sockets>,
    /// How Subscription delivery is doing, for `/healthz?verbose=1`.
    pub(crate) delivery_health: Arc<crate::jobs::DeliveryHealth>,
    /// Said when this server stops being served (a process that serves many tenants stops one),
    /// so the sockets and tasks that would otherwise keep it alive end.
    pub(crate) stop: Stop,
    /// The address the server is reached at now (see [`ServerConfig::public_url`]).
    pub(crate) public_url: PublicUrl,
    /// The sessions of the MCP endpoint.
    pub(crate) mcp: Arc<crate::mcp::McpState>,
    /// The authorization server whose tokens are accepted (see [`ServerConfig::smart_trust`]).
    pub(crate) trust: crate::auth::TrustCell,
    /// The change feed, where it is served.
    pub(crate) feed: Option<Arc<crate::feed::FeedState>>,
    /// The tenant's search index, when `[search] backend` names one.
    pub(crate) search: Option<crate::search::SearchSetup>,
}

impl AppState {
    /// The absolute address the server is reached at from outside, as it is now, with no trailing
    /// slash, when it is set.
    pub fn public_url(&self) -> Option<Arc<str>> {
        self.public_url.get()
    }
}

/// The address a server is reached at, which every request reads and a process that serves many
/// tenants can change for one while it is served. Kept with no trailing slash.
#[derive(Clone, Default)]
pub(crate) struct PublicUrl(Arc<RwLock<Option<Arc<str>>>>);

impl PublicUrl {
    fn new(url: Option<String>) -> Self {
        let cell = Self::default();
        cell.set(url);
        cell
    }

    pub(crate) fn get(&self) -> Option<Arc<str>> {
        self.0.read().expect("public url").clone()
    }

    fn set(&self, url: Option<String>) {
        *self.0.write().expect("public url") = url.map(|url| Arc::from(url.trim_end_matches('/')));
    }
}

/// Tells what a server keeps running that it has stopped being served. Until then it is never
/// said, and a server that runs for the life of the process never says it.
#[derive(Clone)]
pub struct Stop(Arc<tokio::sync::watch::Sender<bool>>);

impl Default for Stop {
    fn default() -> Self {
        Self(Arc::new(tokio::sync::watch::channel(false).0))
    }
}

impl Stop {
    pub fn stop(&self) {
        self.0.send_replace(true);
    }

    pub fn is_stopped(&self) -> bool {
        *self.0.borrow()
    }

    /// Resolves once [`Stop::stop`] is called, at once if it was.
    pub async fn stopped(&self) {
        let mut watch = self.0.subscribe();
        let _ = watch.wait_for(|stopped| *stopped).await;
    }
}

/// One server's router, with what it takes to stop serving it: what a process that serves many
/// tenants keeps for each.
pub struct TenantApp {
    pub router: Router,
    /// The server's catalog, to say what it holds (see `Catalog::reads_shared_rows`).
    pub catalog: Arc<RwLock<Catalog>>,
    pub governance: Arc<crate::governance::Governance>,
    pub stop: Stop,
    public_url: PublicUrl,
    trust: crate::auth::TrustCell,
    db: Arc<Database>,
}

impl TenantApp {
    /// From now on, refuses (or takes again) every write, by whatever route, with `403`. What was
    /// being committed is committed when this returns. A replica sends its writes to the primary,
    /// so it is the primary that refuses them. The audit trail is kept whole meanwhile.
    pub fn set_read_only(&self, read_only: bool) {
        self.governance.keep_audit(read_only);
        self.db.refuse_writes(read_only && !self.db.is_read_only());
    }

    pub(crate) fn refuses_writes(&self) -> bool {
        self.db.writes_refused()
    }

    /// Changes the address the server is reached at, from its next request on: what SMART
    /// discovery, token audiences, the Health Cards issuer and links name. How requests reach it
    /// does not change.
    pub fn set_public_url(&self, url: Option<String>) {
        self.public_url.set(url);
    }

    /// Changes the authorization server whose tokens the server accepts, from its next request
    /// on. Unchanged settings keep the keys already fetched.
    pub fn set_smart_trust(&self, trust: Option<crate::auth::SmartTrust>) {
        self.trust.set(trust);
    }

    /// Ends its sockets and background work and writes what governance buffered. Requests already
    /// being answered finish; the caller stops sending new ones first.
    pub async fn shut_down(&self) {
        self.stop.stop();
        self.governance.flush().await;
        self.governance.leave().await;
    }
}

/// Delete expired OAuth rows once a minute. Reads ignore expired rows, so this only reclaims
/// space. It stops when the store is dropped, and does nothing outside a tokio runtime.
fn prune_in_background(smart: &Arc<crate::auth::SmartStore>) {
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let smart = Arc::downgrade(smart);
    runtime.spawn(async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(60));
        loop {
            tick.tick().await;
            let Some(store) = smart.upgrade() else { break };
            let _ = tokio::task::spawn_blocking(move || store.prune()).await;
        }
    });
}

pub fn app(
    db: Arc<Database>,
    catalog: Arc<RwLock<Catalog>>,
    store: Arc<dyn ConformanceStore>,
) -> Router {
    app_with(db, catalog, store, ServerConfig::default())
}

pub fn app_with(
    db: Arc<Database>,
    catalog: Arc<RwLock<Catalog>>,
    store: Arc<dyn ConformanceStore>,
    config: ServerConfig,
) -> Router {
    app_parts(db, catalog, store, config).0
}

/// The router, and the governance state behind it, which a server flushes on shutdown.
pub fn app_parts(
    db: Arc<Database>,
    catalog: Arc<RwLock<Catalog>>,
    store: Arc<dyn ConformanceStore>,
    config: ServerConfig,
) -> (Router, Arc<crate::governance::Governance>) {
    let (tokens, max_request_bytes) = (config.gateway_tokens.clone(), config.max_request_bytes);
    let app = tenant_app(db, catalog, store, config);
    let router = crate::gateway::guard(app.router, tokens, max_request_bytes, |request| {
        crate::gateway::is_probe(request.uri().path())
    });
    (router, app.governance)
}

/// The router of one server and what stops it (see [`TenantApp`]).
pub fn tenant_app(
    db: Arc<Database>,
    catalog: Arc<RwLock<Catalog>>,
    store: Arc<dyn ConformanceStore>,
    config: ServerConfig,
) -> TenantApp {
    {
        let mut current = catalog.write().expect("catalog");
        current.set_sdc_archiver(config.sdc_archiver);
        if let Some(policy) = &config.deidentify {
            current.set_deidentify_policy(policy.clone());
        }
    }
    let router = Router::new()
        .route("/healthz", get(crate::cluster::healthz))
        .route("/metadata", get(metadata))
        .route("/.well-known/smart-configuration", get(smart_config))
        .route("/.well-known/jwks.json", get(jwks))
        .route(
            "/oauth/authorize",
            get(oauth_authorize).post(oauth_authorize_post),
        )
        .route("/oauth/token", post(oauth_token))
        .route("/oauth/introspect", post(oauth_introspect))
        .route("/oauth/revoke", post(oauth_revoke))
        .route("/oauth/register", post(oauth_register))
        .route("/oauth/manage", get(oauth_manage))
        .route("/oauth/ehr-launch", get(oauth_ehr_launch))
        .route(
            "/oauth/interact",
            get(oauth_interact).post(oauth_interact_post),
        )
        .route("/oauth/oidc/callback", get(oauth_oidc_callback))
        .route("/oauth/style.json", get(oauth_style))
        .route("/graphql", post(graphql_route))
        .route("/sync", get(sync_ws))
        .route(
            "/mcp",
            post(crate::mcp::post)
                .get(crate::mcp::get)
                .delete(crate::mcp::delete),
        )
        .route(
            "/.well-known/oauth-protected-resource",
            get(crate::mcp::protected_resource),
        )
        .route(
            "/.well-known/oauth-protected-resource/mcp",
            get(crate::mcp::protected_resource),
        )
        .route(
            "/.well-known/oauth-authorization-server",
            get(oauth_server_metadata),
        )
        .route("/_history", get(system_history))
        .route("/_audit", get(crate::governance::audit_events))
        .route("/_audit/verify", get(crate::governance::audit_verify))
        .route("/_usage", get(crate::governance::usage))
        .route("/_requests", get(crate::governance::requests))
        .route("/$export", post(export_system))
        .route("/$changes", get(crate::feed::changes))
        .route("/export/{job}", get(export_status))
        .route("/export/{job}/file", get(export_file))
        .route("/", post(bundle_post))
        .route(
            "/{resource_type}",
            get(search)
                .post(create)
                .put(conditional_update)
                .delete(conditional_delete),
        )
        .route("/{resource_type}/_history", get(type_history))
        .route("/{resource_type}/$validate", post(validate_op))
        .route("/{resource_type}/$populate", post(populate_type))
        .route("/{resource_type}/$assemble", post(assemble_type))
        .route("/{resource_type}/$next-question", post(next_question_type))
        .route("/{resource_type}/$behavior", post(behavior_type))
        .route("/{resource_type}/$extract", post(extract_type))
        .route("/{resource_type}/$install", post(install_op))
        .route(
            "/{resource_type}/$expand",
            post(expand_op).get(terminology_get),
        )
        .route("/{resource_type}/$expandability", post(expandability_op))
        .route(
            "/{resource_type}/$validate-code",
            post(validate_code_op).get(terminology_get),
        )
        .route(
            "/{resource_type}/$lookup",
            post(lookup_op).get(terminology_get),
        )
        .route(
            "/{resource_type}/$translate",
            post(translate_op).get(terminology_get),
        )
        .route(
            "/{resource_type}/$subsumes",
            post(subsumes_op).get(terminology_get),
        )
        .route("/{resource_type}/$match", post(match_op))
        .route("/{resource_type}/$submit", post(submit_op))
        .route("/{resource_type}/$export", post(export_type))
        .route(
            "/{resource_type}/$summary",
            get(summary_type).post(summary_type),
        )
        .route("/{resource_type}/{id}/_history/{vid}", get(vread))
        .route("/{resource_type}/{id}/_history", get(instance_history))
        .route("/{resource_type}/{id}/$meta", get(meta_get).post(meta_post))
        .route("/{resource_type}/{id}/$validate", post(validate_instance))
        .route(
            "/{resource_type}/{id}/$expand",
            post(terminology_instance_post).get(terminology_get),
        )
        .route(
            "/{resource_type}/{id}/$validate-code",
            post(terminology_instance_post).get(terminology_get),
        )
        .route(
            "/{resource_type}/{id}/$subsumes",
            post(terminology_instance_post).get(terminology_get),
        )
        .route(
            "/{resource_type}/{id}/$translate",
            post(terminology_instance_post).get(terminology_get),
        )
        .route("/{resource_type}/{id}/$populate", post(populate_instance))
        .route("/{resource_type}/{id}/$assemble", post(assemble_instance))
        .route(
            "/{resource_type}/{id}/$next-question",
            post(next_question_instance),
        )
        .route("/{resource_type}/{id}/$behavior", post(behavior_instance))
        .route("/{resource_type}/{id}/$extract", post(extract_instance))
        .route("/{resource_type}/{id}/$apply", post(apply_op))
        .route("/{resource_type}/{id}/$everything", get(everything))
        .route("/{resource_type}/{id}/$document", get(document_op))
        .route(
            "/{resource_type}/{id}/$summary",
            get(summary_instance).post(summary_instance),
        )
        .route(
            "/{resource_type}/{id}/$health-cards-issue",
            post(health_cards_issue),
        )
        .route(
            "/health-cards/.well-known/jwks.json",
            get(health_cards_jwks),
        )
        .route("/{resource_type}/{id}/$websocket", get(subscription_socket))
        .route("/{resource_type}/{id}/$export", post(export_instance))
        .route(
            "/{resource_type}/{id}",
            get(read).put(update).delete(remove).patch(patch_op),
        )
        .route(
            "/{resource_type}/{id}/{compartment}",
            get(compartment_search),
        );
    // Without a store from the caller, SMART state lives in memory and ends with the process.
    let smart = config.smart.clone().unwrap_or_else(|| {
        let secret = config
            .smart_confidential_secret
            .clone()
            .unwrap_or_else(|| format!("secret-{}", uuid::Uuid::new_v4()));
        Arc::new(crate::auth::SmartStore::with_confidential_secret(secret))
    });
    // Only the writer reclaims expired OAuth rows; a reader has nothing to delete with.
    if !db.is_read_only() {
        prune_in_background(&smart);
    }
    let jobs = crate::jobs::start(&db, &catalog, &config);
    let governance = crate::governance::Governance::new(
        config.governance.clone(),
        config.auth,
        config
            .governance_store
            .as_ref()
            .map(|shared| shared.0.clone()),
    );
    governance.start_background();
    let stop = Stop::default();
    let feed = crate::feed::start(&db, &config.events, &stop);
    let state = AppState {
        db: db.clone(),
        catalog: catalog.clone(),
        store: store.clone(),
        // The address is read from `public_url` below, which can change; a copy here would not.
        config: ServerConfig {
            public_url: None,
            smart_trust: None,
            ..config.clone()
        },
        smart,
        oidc: config.oidc.clone().map(|cfg| {
            Arc::new(crate::auth::Oidc::new(cfg).expect("oidc config is validated at startup"))
        }),
        jobs,
        governance: governance.clone(),
        ready_probe: Arc::default(),
        sockets: Arc::default(),
        delivery_health: Arc::default(),
        stop,
        public_url: PublicUrl::new(config.public_url.clone()),
        mcp: Arc::default(),
        trust: crate::auth::TrustCell::new(config.smart_trust.clone()),
        feed,
        search: crate::search::SearchSetup::open(
            &config.search,
            config.tenant.as_deref(),
            &db,
            &catalog,
            config.min_ts_wait,
        ),
    };
    let (sockets, stop) = (state.sockets.clone(), state.stop.clone());
    let delivery_health = state.delivery_health.clone();
    let public_url = state.public_url.clone();
    let trust = state.trust.clone();
    // Outermost first: cors, the format of an error, the legacy request line (silent once
    // governance logs instead), the limit on requests in flight, governance's scope,
    // authentication, the caller's own limits, and then what a replica does with a request it
    // cannot serve. The limits come before that, so that a request is turned away before a replica
    // buffers its body to forward it or waits for a snapshot.
    let router = router
        // Innermost, so it covers each handler and nothing that only forwards a request.
        .layer(middleware::from_fn(carry_assumptions))
        // Every body is held to `max_request_bytes` by `limit_body`, before any handler reads it,
        // so axum's own limit (2 MB, answered in plain text) is off.
        .layer(axum::extract::DefaultBodyLimit::disable())
        .layer(middleware::from_fn_with_state(state.clone(), limit_body))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            crate::cluster::cluster_layer,
        ))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            crate::governance::gate,
        ))
        // Inside the guard, so the view a request runs in is there for everything it runs.
        .layer(middleware::from_fn(crate::view::view_layer))
        .layer(middleware::from_fn_with_state(state.clone(), smart_guard))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            crate::governance::govern,
        ));
    // Outside everything that authenticates, meters or reads the body, so that a request above
    // the limit costs next to nothing. Inside CORS, so that a browser can read the 503.
    let router = match config.request_limit.clone() {
        Some(limit) => router.layer(middleware::from_fn_with_state(
            limit,
            crate::overload::limit,
        )),
        None => router,
    };
    let router = router
        .layer(middleware::from_fn_with_state(state.clone(), request_log))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            errors_as_asked,
        ))
        .layer(middleware::from_fn_with_state(state.clone(), cors))
        // After every layer, on purpose: `layer` wraps only the routes added before it, so the
        // probes skip SMART, CORS, request logging and a replica's forwarding. Keep them here.
        .route("/livez", get(crate::health::livez))
        .route("/readyz", get(crate::health::readyz))
        .with_state(state);
    // Hooks, subscriptions and terminology fetches run where commits are made.
    let served = db.clone();
    if !db.is_read_only() {
        crate::jobs::attach(
            db,
            catalog.clone(),
            store,
            &config,
            sockets,
            delivery_health,
            stop.clone(),
        );
    }
    TenantApp {
        router,
        catalog,
        governance,
        stop,
        public_url,
        trust,
        db: served,
    }
}

pub async fn execute(
    db: &Arc<Database>,
    catalog: &Arc<RwLock<Catalog>>,
    store: &Arc<dyn ConformanceStore>,
    path: &str,
    args: Value,
) -> Result<RunResult, RunError> {
    execute_reading(db, catalog, store, path, args, Reads::Content).await
}

/// How the reads of an operation treat `Binary` content that is in the object store.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reads {
    /// The content is put back in `data`, as for every client.
    Content,
    /// The reference is left in place of `data`, for a read that redirects to the store.
    References,
}

async fn execute_reading(
    db: &Arc<Database>,
    catalog: &Arc<RwLock<Catalog>>,
    store: &Arc<dyn ConformanceStore>,
    path: &str,
    args: Value,
    reads: Reads,
) -> Result<RunResult, RunError> {
    // The engine's half of a card is the record unsigned. Only `issue_health_cards` holds the key
    // that makes it a card, so asked for by name anywhere else it is refused, not answered bare.
    if path
        .split_once('/')
        .is_some_and(|(_, op)| op == "$health-cards-issue")
    {
        return Err(RunError::Fhir(FhirError::Unsupported(format!(
            "{path} is signed with the server's health card key and is not run here"
        ))));
    }
    // A REST request that carries assumptions reaches the engine through `execute_write`. One that
    // gets here instead is an operation that does not check them, and running it would commit what
    // the client asked to have checked, unchecked.
    if CARRIES_ASSUMPTIONS
        .try_with(|carries| *carries)
        .unwrap_or(false)
    {
        return Err(RunError::Fhir(FhirError::Invalid(format!(
            "{path} does not take X-Refhir-Assumptions: send them with a create, update, patch, \
             delete, transaction, $submit or $meta-add/$meta-delete"
        ))));
    }
    let mut args = args;
    // Assumptions reach the engine only through `execute_assuming`, which holds them to the
    // server's limit. Whatever else put one under the name is not obeyed.
    if let Some(object) = args.as_object_mut() {
        object.remove(refhir_fhir::ASSUMPTIONS);
    }
    run_engine(db, catalog, store, path, args, reads).await
}

/// Run an operation that rests on `assumptions`: the queries a client read and the fingerprints of
/// the results it relied on (see `refhir_fhir::fingerprint`). The engine re-runs each in the
/// operation's own transaction, as the caller, and refuses the operation (`412`) if a result has
/// changed. More than `limit` are refused before any runs. Each query run is metered as a search.
pub async fn execute_assuming(
    db: &Arc<Database>,
    catalog: &Arc<RwLock<Catalog>>,
    store: &Arc<dyn ConformanceStore>,
    path: &str,
    args: Value,
    assumptions: Option<Value>,
    limit: usize,
) -> Result<RunResult, RunError> {
    let Some(assumptions) = assumptions else {
        return execute(db, catalog, store, path, args).await;
    };
    let invalid = |message: String| Err(RunError::Fhir(FhirError::Invalid(message)));
    let Value::Array(list) = assumptions else {
        return invalid("assumptions must be a JSON array".into());
    };
    if list.len() > limit {
        return invalid(format!(
            "a write may carry at most {limit} assumptions, and this one carries {}",
            list.len()
        ));
    }
    // A replica's snapshot can be behind the result the client relied on, and the write commits on
    // the primary anyway: it is handed on unchecked, and the primary checks the assumptions in the
    // transaction that commits.
    if db.is_read_only() {
        return Err(RunError::Commit(CommitError::ReadOnly));
    }
    let count = list.len();
    let mut args = args;
    let Some(object) = args.as_object_mut() else {
        return invalid("operation arguments must be an object".into());
    };
    object.insert(refhir_fhir::ASSUMPTIONS.into(), Value::Array(list));
    let outcome = run_engine(db, catalog, store, path, args, Reads::Content).await;
    // A replica runs the queries and then cannot commit; the primary it hands the write to runs
    // them again and counts them there.
    if count > 0 && !matches!(outcome, Err(RunError::Commit(CommitError::ReadOnly))) {
        if let Some(scope) = crate::governance::current() {
            scope.governance().record_assumed(&scope, count);
        }
    }
    outcome
}

tokio::task_local! {
    /// Whether the REST request being handled carries [`ASSUMPTIONS_HEADER`]. `execute` refuses
    /// such a request, so an operation that does not check assumptions cannot commit one unchecked.
    static CARRIES_ASSUMPTIONS: bool;
    /// The search work of the operation `run_engine` ran, for [`SEARCH_WORK_HEADER`].
    static SEARCH_WORK: std::cell::Cell<Option<refhir_fhir::SearchWork>>;
    /// The content of the raw `Binary` the operation writes (see [`raw_binary`]).
    static RAW_BODY: refhir_fhir::RawBinary;
}

/// The response header that states the work of a search, when [`SEARCH_WORK_ENV`] is `1`.
pub const SEARCH_WORK_HEADER: &str = "x-refhir-search-work";

/// The environment variable that turns on [`SEARCH_WORK_HEADER`].
pub const SEARCH_WORK_ENV: &str = "REFHIR_SEARCH_WORK_HEADER";

fn search_work_header_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var(SEARCH_WORK_ENV).is_ok_and(|value| value == "1"))
}

/// Say, for the rest of the request, whether it carries assumptions.
async fn carry_assumptions(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let carries = request.headers().contains_key(ASSUMPTIONS_HEADER);
    CARRIES_ASSUMPTIONS.scope(carries, next.run(request)).await
}

/// A REST write, with the assumptions its [`ASSUMPTIONS_HEADER`] carries. With assumptions, the
/// patient compartment of a patient-scoped token is stamped on the arguments, so the queries see
/// only what the token's own searches would.
async fn execute_write(
    app: &AppState,
    headers: &HeaderMap,
    query: Option<&str>,
    path: &str,
    mut args: Value,
) -> Result<RunResult, RunError> {
    let mut values = headers.get_all(ASSUMPTIONS_HEADER).iter();
    let Some(value) = values.next() else {
        return execute(&app.db, &app.catalog, &app.store, path, args).await;
    };
    if values.next().is_some() {
        return Err(RunError::Fhir(FhirError::Invalid(
            "X-Refhir-Assumptions is sent once, with every assumption in its array".into(),
        )));
    }
    assumptions_are_ascii(headers)?;
    let assumptions: Value = serde_json::from_slice(value.as_bytes()).map_err(|err| {
        RunError::Fhir(FhirError::Invalid(format!(
            "X-Refhir-Assumptions must be a JSON array: {err}"
        )))
    })?;
    if let Some(object) = args.as_object_mut() {
        limit_to_patient(app, headers, query, object);
    }
    execute_assuming(
        &app.db,
        &app.catalog,
        &app.store,
        path,
        args,
        Some(assumptions),
        app.config.max_assumptions,
    )
    .await
}

/// Refuses an [`ASSUMPTIONS_HEADER`] that is not ASCII. A replica hands a write to the primary with
/// its headers, and such a header cannot be sent on: the write would reach the primary without its
/// assumptions and commit unchecked. Refused by every process, it is refused wherever it lands.
pub(crate) fn assumptions_are_ascii(headers: &HeaderMap) -> Result<(), RunError> {
    let mut values = headers.get_all(ASSUMPTIONS_HEADER).iter();
    if values.all(|value| value.to_str().is_ok()) {
        return Ok(());
    }
    Err(RunError::Fhir(FhirError::Invalid(
        "X-Refhir-Assumptions must be ASCII: write other characters as JSON escapes, such as \\u00e9"
            .into(),
    )))
}

/// The operation at `path`, as the engine answers it.
async fn run_engine(
    db: &Arc<Database>,
    catalog: &Arc<RwLock<Catalog>>,
    store: &Arc<dyn ConformanceStore>,
    path: &str,
    args: Value,
    reads: Reads,
) -> Result<RunResult, RunError> {
    // A request made with a token runs only what the token allows: the engine checks each
    // interaction against these, whatever the request said it would do. What the client put
    // under the name is not the server's word, so it is replaced.
    let mut args = args;
    if let Some(object) = args.as_object_mut() {
        if let Ok(scopes) = crate::auth::CALLER_SCOPES.try_with(|scopes| scopes.clone()) {
            object.insert("_readScopes".into(), json!(*scopes));
        }
        // The compartment a patient-scoped token is limited to, for every operation the request
        // runs. The engine holds each read and write to it.
        if let Some(patient) = crate::auth::request_patient() {
            object.remove(refhir_fhir::PATIENT_COMPARTMENT);
            if let Some(patient) = patient {
                object.insert(refhir_fhir::PATIENT_COMPARTMENT.into(), json!(patient));
            }
        }
    }
    // The pseudonym key is the server's; see `crate::view`.
    crate::view::stamp(&mut args);
    let charge = crate::governance::admit_operation(path, &args)?;
    let heads = refhir_fhir::head_entries(path, &args);
    // Whoever is running this is attributed in the audit trail by what the engine reports it
    // did, not by what the request said it would.
    let mut audit = crate::governance::begin_audit(path, &args);
    // Only the search the handler routed may use the index: the engine takes it for its first.
    let route = crate::search::ROUTING
        .try_with(|routing| routing.route.clone())
        .ok()
        .filter(|_| path.ends_with("/search"));
    let db = db.clone();
    let catalog = catalog.clone();
    let store = store.clone();
    let path = path.to_string();
    let raw = RAW_BODY.try_with(Arc::clone).ok();
    let outcome = match crate::overload::blocking(move || {
        let commit = || refhir_fhir::commit_operation(store.as_ref(), &db, &catalog, &path, &args);
        let run = || match &raw {
            Some(raw) => refhir_fhir::with_raw_binary(raw.clone(), commit),
            None => commit(),
        };
        let read = || match reads {
            Reads::Content => run(),
            Reads::References => refhir_fhir::with_object_references(run),
        };
        let (result, answered) = match route {
            Some(route) => refhir_fhir::search_index::with_route(route, read),
            None => (read(), None),
        };
        (result, answered, refhir_fhir::take_search_work())
    })
    .await
    {
        Ok((result, answered, work)) => {
            let _ = SEARCH_WORK.try_with(|cell| cell.set(Some(work)));
            if let Some(answered) = answered {
                let _ = crate::search::ROUTING.try_with(|routing| routing.path.set(Some(answered)));
                if let Some(audit) = audit.as_mut() {
                    audit.search_path(answered.name());
                }
            }
            if let Ok(run) = &result {
                // A page from the index is from its snapshot, which may be older than this one.
                match answered {
                    Some(refhir_fhir::search_index::SearchPath::Index(at)) => {
                        crate::cluster::report_ts(at)
                    }
                    _ => crate::cluster::report_ts(run.ts),
                }
            }
            result
        }
        Err(_) => Err(RunError::Commit(CommitError::Invalid(
            "operation worker stopped".into(),
        ))),
    };
    if let Some(audit) = audit {
        audit.finish(&outcome);
    }
    charge.settle(&outcome);
    // The audit has read whose the resources were, which a HEAD does not answer.
    outcome.map(|mut result| {
        refhir_fhir::drop_bodies(&mut result.value, &heads);
        result
    })
}

async fn metadata(
    State(app): State<AppState>,
    headers: HeaderMap,
    uri: axum::http::Uri,
) -> Response {
    let cached = app.catalog.read().expect("catalog").capability_statement();
    let mut statement = Value::clone(&cached);
    if crate::auth::advertised(&app) {
        if let Some(rest) = statement
            .pointer_mut("/rest/0")
            .and_then(|value| value.as_object_mut())
        {
            rest.insert(
                "security".into(),
                crate::auth::security_extension(&app, &headers),
            );
        }
    }
    if app.config.health_cards.is_some() {
        // Health cards are issued only where a signing key is set, so only then is it named.
        if let Some(patient) = statement
            .pointer_mut("/rest/0/resource")
            .and_then(|value| value.as_array_mut())
            .and_then(|resources| {
                resources.iter_mut().find(|resource| {
                    resource.get("type").and_then(|kind| kind.as_str()) == Some("Patient")
                })
            })
        {
            if let Some(operations) = patient
                .get_mut("operation")
                .and_then(|operations| operations.as_array_mut())
            {
                operations.push(json!({
                    "name": "health-cards-issue",
                    "definition": "http://hl7.org/fhir/uv/smart-health-cards-and-links/OperationDefinition/patient-i-health-cards-issue"
                }));
            }
        }
    }
    render(
        &app,
        StatusCode::OK,
        statement,
        prefers_xml(&headers, uri.query()),
    )
}

async fn cors(State(app): State<AppState>, request: Request<Body>, next: Next) -> Response {
    let path = request.uri().path().to_string();
    let origin = request
        .headers()
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let origin_ok = match &origin {
        Some(origin) if !is_discovery(&path) => origin_registered(&app, origin).await,
        _ => false,
    };
    if request.method() == axum::http::Method::OPTIONS {
        let mut response = StatusCode::NO_CONTENT.into_response();
        apply_cors(response.headers_mut(), &path, origin.as_deref(), origin_ok);
        return response;
    }
    let mut response = next.run(request).await;
    apply_cors(response.headers_mut(), &path, origin.as_deref(), origin_ok);
    response
}

fn is_discovery(path: &str) -> bool {
    path == "/metadata"
        || path.starts_with("/.well-known")
        // A health card is checked by an app in a browser, which reads the key set from here.
        || path == "/health-cards/.well-known/jwks.json"
}

/// Whether `origin` belongs to a registered SMART client. The list is cached in memory; when
/// the cache has expired the read goes to the database, which must not happen on an async
/// worker thread (the synchronous Postgres client refuses to run there).
async fn origin_registered(app: &AppState, origin: &str) -> bool {
    if app.smart.origins_are_cached() {
        return crate::auth::origin_allowed(&app.smart, origin);
    }
    let smart = app.smart.clone();
    let origin = origin.to_string();
    tokio::task::spawn_blocking(move || crate::auth::origin_allowed(&smart, &origin))
        .await
        .unwrap_or(false)
}

/// Refuse a request that a page on another site sent through the browser. A request with an
/// `Origin` must come from this server or a registered client. A page with the same origin as
/// `Host` is this server's only when `Host` names it, which stops DNS rebinding.
pub(crate) async fn foreign_browser(app: &AppState, headers: &HeaderMap) -> Option<Response> {
    let host = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok());
    let refused = || Some(forbidden_response("this request's origin is not allowed"));
    let origin = headers.get(header::ORIGIN)?;
    let Ok(origin) = origin.to_str() else {
        return refused();
    };
    if crate::auth::origin_is_ours(app, origin, host) || origin_registered(app, origin).await {
        None
    } else {
        refused()
    }
}

fn apply_cors(headers: &mut HeaderMap, path: &str, origin: Option<&str>, origin_ok: bool) {
    let allow = if is_discovery(path) {
        Some("*".to_string())
    } else if let (Some(origin), true) = (origin, origin_ok) {
        Some(origin.to_string())
    } else {
        None
    };
    if let Some(allow) = allow {
        if let Ok(value) = allow.parse() {
            headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, value);
            if allow != "*" {
                headers.append(header::VARY, header::HeaderValue::from_static("Origin"));
            }
        }
    }
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        header::HeaderValue::from_static("GET, POST, PUT, PATCH, DELETE, HEAD, OPTIONS"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        header::HeaderValue::from_static(
            "Authorization, Content-Type, Accept, Prefer, If-Match, If-None-Match, X-Refhir-Min-Ts",
        ),
    );
    headers.insert(
        header::ACCESS_CONTROL_EXPOSE_HEADERS,
        header::HeaderValue::from_static(
            "Location, Content-Location, ETag, WWW-Authenticate, X-Refhir-Commit-Ts, Retry-After, \
             X-Refhir-Checkpoint, Link, X-Request-Id, RateLimit-Limit, RateLimit-Remaining, RateLimit-Reset, Preference-Applied",
        ),
    );
}

async fn request_log(State(app): State<AppState>, request: Request<Body>, next: Next) -> Response {
    // Governance logs every request itself, with a request id and the caller.
    if app.governance.config.request_log.enabled {
        return next.run(request).await;
    }
    let method = request.method().clone();
    let uri = request.uri().clone();
    let started = std::time::Instant::now();
    let response = next.run(request).await;
    let status = response.status();
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    let search_path = response
        .extensions()
        .get::<crate::search::AnsweredBy>()
        .map(|answered| answered.0.name());
    log_http_request(
        &method,
        uri.path(),
        uri.query(),
        status,
        elapsed_ms,
        search_path,
    );
    response
}

fn log_http_request(
    method: &axum::http::Method,
    path: &str,
    query: Option<&str>,
    status: StatusCode,
    elapsed_ms: f64,
    search_path: Option<&str>,
) {
    let redacted = log_query(query);
    let query = redacted.as_deref();
    if status.is_server_error() {
        tracing::error!(
            method = %method,
            path,
            query,
            status = status.as_u16(),
            elapsed_ms,
            search_path,
            "http request"
        );
    } else if status.is_client_error() {
        tracing::warn!(
            method = %method,
            path,
            query,
            status = status.as_u16(),
            elapsed_ms,
            search_path,
            "http request"
        );
    } else {
        tracing::info!(
            method = %method,
            path,
            query,
            status = status.as_u16(),
            elapsed_ms,
            search_path,
            "http request"
        );
    }
}

/// Query parameters whose values are credentials.
const SECRET_PARAMS: [&str; 7] = [
    "access_token",
    "client_secret",
    "session",
    "state",
    "code",
    "code_verifier",
    "refresh_token",
];

/// Search controls whose values say nothing about a person.
const PLAIN_PARAMS: [&str; 16] = [
    "_count",
    "_offset",
    "_sort",
    "_summary",
    "_total",
    "_format",
    "_elements",
    "_include",
    "_revinclude",
    "_include:iterate",
    "_revinclude:iterate",
    "_contained",
    "_containedType",
    "_since",
    "_pretty",
    "verbose",
];

/// The query with the values of credentials replaced by `REDACTED`.
pub(crate) fn redact_query(query: Option<&str>) -> Option<String> {
    rewrite_query(query, |key, pair| {
        if SECRET_PARAMS.contains(&key) {
            format!("{key}=REDACTED")
        } else {
            pair.to_string()
        }
    })
}

/// The query as a log line holds it: credentials redacted, and search values (names, identifiers,
/// birth dates) left out, so only the parameter names remain.
pub(crate) fn log_query(query: Option<&str>) -> Option<String> {
    rewrite_query(query, |key, pair| {
        if SECRET_PARAMS.contains(&key) {
            format!("{key}=REDACTED")
        } else if PLAIN_PARAMS.contains(&key) || !pair.contains('=') {
            pair.to_string()
        } else {
            key.to_string()
        }
    })
}

fn rewrite_query(query: Option<&str>, each: impl Fn(&str, &str) -> String) -> Option<String> {
    let query = query?;
    Some(
        query
            .split('&')
            .map(|pair| each(pair.split_once('=').map_or(pair, |(key, _)| key), pair))
            .collect::<Vec<_>>()
            .join("&"),
    )
}

/// A type or id segment that holds `%`. Valid types and ids never do, and the guard and the
/// handler must read the same id.
fn encoded_segment(path: &str) -> bool {
    let mut segments = path.trim_start_matches('/').split('/');
    let first = segments.next().unwrap_or("");
    if matches!(first, "oauth" | ".well-known" | "health-cards") {
        return false;
    }
    first.contains('%') || segments.next().is_some_and(|id| id.contains('%'))
}

async fn smart_guard(
    State(app): State<AppState>,
    mut request: Request<axum::body::Body>,
    next: Next,
) -> Response {
    if !crate::auth::enforced(&app, request.headers(), request.uri().query()) {
        return next.run(request).await;
    }
    // The guard reads the path as sent; the routes decode it.
    if encoded_segment(request.uri().path()) {
        return outcome(
            StatusCode::BAD_REQUEST,
            "invalid",
            "a resource type or id in the path cannot be percent-encoded",
        );
    }
    let path = request.uri().path().to_string();
    // `/healthz` stays open for a load balancer. Its `verbose` form shows commit counts,
    // timings and pool use, and takes a token like any other path.
    let verbose_health = path == "/healthz"
        && request.uri().query().is_some_and(|query| {
            query
                .split('&')
                .any(|pair| pair.split('=').next() == Some("verbose"))
        });
    let open = (path == "/healthz" && !verbose_health)
        || path == "/metadata"
        || path.starts_with("/.well-known")
        || path == "/health-cards/.well-known/jwks.json"
        || path.starts_with("/oauth/");
    if open {
        return next.run(request).await;
    }
    let method = request.method().as_str().to_string();
    let query = request.uri().query().map(str::to_string);
    // The caller is resolved once here, and everything after reads it from the request. A token
    // that is not cached is read from the database: keep that off the async worker threads.
    let resolved = if crate::auth::lookup_is_cheap(&app, request.headers(), query.as_deref()) {
        crate::auth::resolve_caller(&app, request.headers(), query.as_deref())
    } else {
        let (guard_app, headers, query) = (app.clone(), request.headers().clone(), query.clone());
        match run_blocking_with(move || {
            crate::auth::resolve_caller(&guard_app, &headers, query.as_deref())
        })
        .await
        {
            Ok(resolved) => resolved,
            Err(response) => return response,
        }
    };
    let scopes = match resolved.scopes() {
        Ok(Some(scopes)) => Arc::new(scopes.to_vec()),
        Ok(None) => return crate::auth::unauthorized("a bearer token is required"),
        Err(refusal) if path == "/mcp" => {
            return crate::mcp::unauthorized(&app, request.headers(), refusal);
        }
        Err(refusal) => return refusal,
    };
    // A caller refused for want of scope is still known, and the refusal is attributed to them.
    // One that only a gateway vouches for has no identity.
    if let (Some(scope), crate::auth::Caller::Known { record, .. }) =
        (crate::governance::current(), &resolved)
    {
        scope.set_identity(crate::auth::identity_of(record));
    }
    let caller = Arc::new(crate::auth::RequestCaller::new(resolved));
    if path == "/sync" || path == "/mcp" {
        match crate::auth::open_sync_session_for(&app, request.headers(), caller.caller.clone()) {
            Ok(session) => {
                request.extensions_mut().insert(session);
            }
            Err(response) if path == "/mcp" => {
                return crate::mcp::unauthorized(&app, request.headers(), response);
            }
            Err(response) => return response,
        }
        return crate::auth::REQUEST_CALLER
            .scope(caller, next.run(request))
            .await;
    }
    let resource = fhir_type_from_path(&path);
    let mut bundle = None;
    // The path of a GraphQL request says nothing of what it does, so its handler judges each
    // field before any runs, as an operation over `/sync` is judged, by the session put here.
    let by_fields = method == "POST" && path == "/graphql";
    if by_fields {
        match crate::auth::open_sync_session_for(&app, request.headers(), caller.caller.clone()) {
            Ok(session) => {
                request.extensions_mut().insert(session);
            }
            Err(response) => return response,
        }
    } else if let Some(refusal) =
        crate::auth::check_caller(&app, &caller.caller, &method, &resource, &path)
    {
        // The path of a Bundle says nothing of what it does, so it is not refused by that alone.
        if method != "POST" || path != "/" {
            return refusal;
        }
        match bundle_within_scopes(&app, &scopes, refusal, &mut request).await {
            Ok(body) => bundle = Some(body),
            Err(refusal) => return refusal,
        }
    }
    // What is not answered by the engine is not de-identified, so a token held to that view may
    // not ask for it.
    if crate::view::is_deidentified(&scopes) {
        if let Some(why) = crate::view::refused_path(&path) {
            return forbidden_response(&format!(
                "this token is limited to the de-identified view, and {why}"
            ));
        }
    }
    if let Some(patient) = caller.patient.clone().filter(|_| !by_fields) {
        if let Some(response) =
            reject_patient_http(&app, &patient, &method, &path, bundle, &mut request).await
        {
            return response;
        }
    }
    crate::auth::REQUEST_CALLER
        .scope(
            caller,
            crate::auth::CALLER_SCOPES.scope(scopes, next.run(request)),
        )
        .await
}

/// Judge what was sent to `POST /` by its entries, as `/sync` judges a Bundle, for a caller whose
/// scopes do not let them create every type. The body comes back parsed, when each of its entries
/// may run; the engine checks each again as it runs it. What has no entries to be judged by, as a
/// batch or a transaction has, gets the `refusal` its path was given.
async fn bundle_within_scopes(
    app: &AppState,
    scopes: &[String],
    refusal: Response,
    request: &mut Request<Body>,
) -> Result<Value, Response> {
    admit_before_reading(app, "POST", "/").await?;
    let Some(body) = buffered_body(app, request).await? else {
        return Err(refusal);
    };
    let entries = body.get("entry").and_then(Value::as_array);
    let kind = match body.get("type").and_then(Value::as_str) {
        Some(kind @ ("batch" | "transaction"))
            if body["resourceType"] == "Bundle"
                && entries.is_some_and(|entries| !entries.is_empty()) =>
        {
            kind
        }
        _ => return Err(refusal),
    };
    let update_create = app.catalog.read().expect("catalog").update_create();
    match crate::auth::authorize_bundle(scopes, update_create, &body) {
        Ok(()) => Ok(body),
        Err(reason) => {
            // Recorded as a refusal over `/sync` is, with the entry that was refused.
            if let Some(scope) = crate::governance::current() {
                let path = format!("Bundle/{kind}");
                crate::governance::audit_denied(&scope, &path, &Value::Null, 403, &reason);
            }
            Err(forbidden_response(&reason))
        }
    }
}

/// Apply the caller's limits before the guard reads and parses a body: a refusal must not cost the
/// work it is meant to spare. The limiting layer does not charge the request again.
async fn admit_before_reading(app: &AppState, method: &str, path: &str) -> Result<(), Response> {
    let Some(scope) = crate::governance::current() else {
        return Ok(());
    };
    let class = crate::governance::classify(method, path);
    app.governance
        .admit_once(&scope, class)
        .await
        .map_err(|rejection| rejection.into_response())
}

/// Refuse what a patient-scoped token may not send. The engine holds every resource the request
/// reads or writes to the patient; this refuses the request shapes that reach across patients, and
/// checks the entries of a Bundle, which a transaction runs outside the engine's checks. `sent` is
/// the Bundle, where the guard has read it already.
async fn reject_patient_http(
    app: &AppState,
    patient: &str,
    method: &str,
    path: &str,
    sent: Option<Value>,
    request: &mut Request<Body>,
) -> Option<Response> {
    let if_none_exist = request.headers().contains_key("if-none-exist");
    let bundle = match crate::auth::patient_http_shape(method, path, patient, if_none_exist) {
        Ok(bundle) => bundle,
        Err(message) => return Some(forbidden_response(&message)),
    };
    if !bundle {
        return None;
    }
    let body = match sent {
        Some(body) => body,
        None => {
            if let Err(refusal) = admit_before_reading(app, method, path).await {
                return Some(refusal);
            }
            match buffered_body(app, request).await {
                Ok(Some(body)) => body,
                Ok(None) => return Some(forbidden_response("request body is required")),
                Err(response) => return Some(response),
            }
        }
    };
    let operation = if body.get("type").and_then(Value::as_str) == Some("batch") {
        "Bundle/batch"
    } else {
        "Bundle/transaction"
    };
    let (db, catalog, patient) = (app.db.clone(), app.catalog.clone(), patient.to_string());
    let checked = run_blocking_with(move || {
        let catalog = catalog.read().expect("catalog");
        crate::auth::guard_patient_operation(
            &db,
            &catalog,
            &patient,
            operation,
            &json!({"resource": body}),
        )
    })
    .await;
    match checked {
        Ok(Ok(())) => None,
        Ok(Err(message)) => Some(forbidden_response(&message)),
        Err(response) => Some(response),
    }
}

async fn buffered_body(
    app: &AppState,
    request: &mut Request<Body>,
) -> Result<Option<Value>, Response> {
    let body = std::mem::replace(request.body_mut(), Body::empty());
    let limit = app.config.max_request_bytes;
    let bytes = read_body(request.headers(), body, limit).await?;
    *request.body_mut() = Body::from(bytes.clone());
    if bytes.is_empty() {
        return Ok(None);
    }
    parse_body(app, &bytes).map(Some)
}

/// Holds the body of every request to [`ServerConfig::max_request_bytes`], whichever route it is
/// for, and answers a larger one with a 413 OperationOutcome before anything reads it. The body
/// is handed on whole, so the handlers' own reading of it cannot fail on its size.
async fn limit_body(State(app): State<AppState>, request: Request<Body>, next: Next) -> Response {
    // Whatever the method: a `GET` route can read a body too (`$summary`). Only a body known to be
    // empty, as most `GET`s and every socket upgrade have, is passed on untouched.
    if axum::body::HttpBody::size_hint(request.body()).exact() == Some(0)
        && !request.headers().contains_key(header::CONTENT_LENGTH)
    {
        return next.run(request).await;
    }
    if let Some(refusal) = form_write(&request) {
        return refusal;
    }
    let (parts, body) = request.into_parts();
    match read_body(&parts.headers, body, app.config.max_request_bytes).await {
        Ok(bytes) => {
            next.run(Request::from_parts(parts, Body::from(bytes)))
                .await
        }
        Err(response) => response,
    }
}

/// Refuse a write sent as a form or plain text, which a page on any site can make a browser send
/// with no preflight. The sign-in pages, `_search`, and Binary content take those types.
fn form_write(request: &Request<Body>) -> Option<Response> {
    if !matches!(
        *request.method(),
        Method::POST | Method::PUT | Method::PATCH
    ) {
        return None;
    }
    let media = request
        .headers()
        .get(header::CONTENT_TYPE)?
        .to_str()
        .ok()?
        .split(';')
        .next()?
        .trim()
        .to_ascii_lowercase();
    if !matches!(
        media.as_str(),
        "text/plain" | "application/x-www-form-urlencoded" | "multipart/form-data"
    ) {
        return None;
    }
    let path = request.uri().path();
    if path.contains("/oauth/")
        || path.ends_with("/_search")
        || path.split('/').any(|segment| segment == "Binary")
    {
        return None;
    }
    Some(outcome(
        StatusCode::UNSUPPORTED_MEDIA_TYPE,
        "not-supported",
        "send the body as application/fhir+json, application/json, or application/fhir+xml",
    ))
}

/// A request's body, read whole: at most `limit` bytes, or a 413 OperationOutcome. One that says
/// in `Content-Length` that it is larger is refused before any of it is read.
pub(crate) async fn read_body(
    headers: &HeaderMap,
    body: Body,
    limit: usize,
) -> Result<Bytes, Response> {
    if declared_length(headers).is_some_and(|length| length > limit as u64) {
        return Err(too_large(limit));
    }
    axum::body::to_bytes(body, limit).await.map_err(|err| {
        let mut source: Option<&(dyn std::error::Error + 'static)> = Some(&err);
        while let Some(cause) = source {
            if cause.is::<http_body_util::LengthLimitError>() {
                return too_large(limit);
            }
            source = cause.source();
        }
        outcome(
            StatusCode::BAD_REQUEST,
            "invalid",
            &format!("could not read the request body: {err}"),
        )
    })
}

/// Reads the body of a request that is refused, and keeps none of it. An answer sent while the
/// client is still sending closes the connection under it, and many clients then report a broken
/// connection instead of the answer. A body over `limit` is not read to its end, nor is one that
/// the client holds back until it hears that it may send it (`Expect: 100-continue`).
pub(crate) async fn discard_body(request: Request<Body>, limit: usize) {
    use http_body_util::BodyExt as _;
    let headers = request.headers();
    let waits = headers
        .get(header::EXPECT)
        .is_some_and(|value| value.as_bytes().eq_ignore_ascii_case(b"100-continue"));
    if waits || declared_length(headers).is_some_and(|length| length > limit as u64) {
        return;
    }
    let mut body = request.into_body();
    let mut read = 0;
    while let Some(Ok(frame)) = body.frame().await {
        read += frame.data_ref().map_or(0, Bytes::len);
        if read > limit {
            return;
        }
    }
}

fn declared_length(headers: &HeaderMap) -> Option<u64> {
    headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse().ok())
}

/// The answer to a request larger than [`ServerConfig::max_request_bytes`].
pub(crate) fn too_large(limit: usize) -> Response {
    outcome(
        StatusCode::PAYLOAD_TOO_LARGE,
        "too-costly",
        &too_large_text(limit),
    )
}

pub(crate) fn too_large_text(limit: usize) -> String {
    format!("the request is larger than the {limit} bytes this server accepts")
}

pub(crate) fn forbidden_response(message: &str) -> Response {
    outcome(StatusCode::FORBIDDEN, "forbidden", message)
}

fn fhir_type_from_path(path: &str) -> String {
    let segment = path.trim_start_matches('/').split('/').next().unwrap_or("");
    // What the server recorded about its callers is read with the scope to read `AuditEvent`.
    if matches!(segment, "_audit" | "_usage" | "_requests") {
        return "AuditEvent".into();
    }
    if segment.is_empty()
        || segment.starts_with('$')
        || segment.starts_with('_')
        || matches!(segment, "graphql" | "sync" | "export")
    {
        "*".into()
    } else {
        segment.to_string()
    }
}

async fn sync_ws(
    ws: WebSocketUpgrade,
    State(app): State<AppState>,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
    session: Option<Extension<crate::auth::SyncSession>>,
) -> Response {
    if let Some(refusal) = crate::cluster::tenant_mismatch(&app, &headers) {
        return refusal;
    }
    if let Some(refusal) = foreign_browser(&app, &headers).await {
        return refusal;
    }
    if crate::auth::enforced(&app, &headers, query.as_deref()) && session.is_none() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let session = session.map(|Extension(session)| session);
    let storage = crate::tenancy::StorageLimit::current();
    // The upgrade is one request, but the connection that follows is many. It keeps the
    // scope of the request that opened it, so each message can be limited and attributed.
    let scope = crate::governance::current();
    let permit = match &scope {
        Some(scope) => match app.governance.open_sync_connection(scope) {
            Ok(permit) => Some(permit),
            Err(rejection) => return rejection.into_response(),
        },
        None => None,
    };
    // A replica answers queries itself and sends mutations to the primary as the same caller.
    let upstream = if app.db.is_read_only() {
        app.config
            .primary_url
            .as_deref()
            .map(|base| sync::Upstream {
                url: crate::cluster::sync_url(base),
                bearer: crate::auth::resolve_token(&headers, query.as_deref()),
                access: headers.get(crate::auth::ACCESS_HEADER).cloned(),
                tenant: app.config.tenant.clone(),
                gateway_tokens: app.config.gateway_tokens.clone(),
                max_message: app.config.max_request_bytes,
            })
    } else {
        None
    };
    // `$health-cards-issue` over the socket signs as it does over REST: with this server's (or
    // tenant's) key, naming the address the REST answer names, as it is when each card is signed.
    let cards = sync::Cards {
        key: app.config.health_cards.clone(),
        public_url: app.public_url.clone(),
        fallback: crate::auth::issuer(&app, &headers),
    };
    let cap = sync::socket_cap(app.config.max_request_bytes);
    ws.protocols([crate::auth::SYNC_PROTOCOL])
        .max_message_size(cap)
        .max_frame_size(cap)
        .on_upgrade(move |socket| async move {
            // The permit is held as long as the connection is.
            let _permit = permit;
            let stop = app.stop.clone();
            // A server that stops being served closes its sockets.
            tokio::select! {
                _ = sync::handle_socket(
                    socket,
                    sync::Served {
                        db: app.db,
                        catalog: app.catalog,
                        store: app.store,
                        cards,
                        max_message: app.config.max_request_bytes,
                        max_assumptions: app.config.max_assumptions,
                        storage,
                    },
                    session,
                    scope,
                    upstream,
                ) => {}
                _ = stop.stopped() => {}
            }
        })
        .into_response()
}

async fn bundle_post(
    State(app): State<AppState>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    body: Bytes,
) -> Response {
    let resource = match parse_body(&app, &body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let path = if resource.get("type").and_then(|value| value.as_str()) == Some("batch") {
        "Bundle/batch"
    } else {
        "Bundle/transaction"
    };
    let mut args = json!({"resource": resource});
    stamp_sdc(&app, &headers, &mut args);
    if let Some(object) = args.as_object_mut() {
        limit_to_patient(&app, &headers, uri.query(), object);
    }
    match execute_write(&app, &headers, uri.query(), path, args).await {
        Ok(result) => render(
            &app,
            StatusCode::OK,
            result.value,
            prefers_xml(&headers, uri.query()),
        ),
        Err(err) => error_response(err),
    }
}

async fn create(
    State(app): State<AppState>,
    Path(resource_type): Path<String>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    body: Bytes,
) -> Response {
    let (resource, raw) = match request_resource_or_raw(
        &app,
        &resource_type,
        None,
        &headers,
        &body,
        raw_binary(&app),
    ) {
        Ok(sent) => sent,
        Err(response) => return response,
    };
    let raw = raw.then_some(&body);
    let condition = match if_none_exist(&headers) {
        Ok(condition) => condition,
        Err(err) => return error_response(err),
    };
    let (path, mut args) = if let Some(query) = condition {
        (
            format!("{resource_type}/conditional-create"),
            json!({"resource": resource, "ifNoneExist": query}),
        )
    } else {
        (
            format!("{resource_type}/create"),
            json!({"resource": resource}),
        )
    };
    stamp_sdc(&app, &headers, &mut args);
    match with_raw_body(raw, execute_write(&app, &headers, uri.query(), &path, args)).await {
        Ok(result) => {
            let id = result.value["id"].as_str().unwrap_or("");
            let location = format!("{resource_type}/{id}/_history/{}", result.ts);
            let status = if result.status == 200 {
                StatusCode::OK
            } else {
                StatusCode::CREATED
            };
            resource_response(
                &app,
                status,
                with_content(result, raw),
                Some(location),
                prefers_xml(&headers, uri.query()),
            )
        }
        Err(err) => error_response(err),
    }
}

async fn validate_op(
    State(app): State<AppState>,
    Path(resource_type): Path<String>,
    body: Bytes,
) -> Response {
    let resource = match parse_body(&app, &body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    match execute(
        &app.db,
        &app.catalog,
        &app.store,
        &format!("{resource_type}/$validate"),
        json!({"resource": resource}),
    )
    .await
    {
        Ok(result) => fhir_json(StatusCode::OK, result.value),
        Err(err) => error_response(err),
    }
}

async fn populate_type(
    State(app): State<AppState>,
    Path(resource_type): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    sdc_call(app, resource_type, None, "$populate", headers, body).await
}

async fn assemble_type(
    State(app): State<AppState>,
    Path(resource_type): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    sdc_call(app, resource_type, None, "$assemble", headers, body).await
}

async fn next_question_type(
    State(app): State<AppState>,
    Path(resource_type): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    sdc_call(app, resource_type, None, "$next-question", headers, body).await
}

async fn behavior_type(
    State(app): State<AppState>,
    Path(resource_type): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    sdc_call(app, resource_type, None, "$behavior", headers, body).await
}

async fn extract_type(
    State(app): State<AppState>,
    Path(resource_type): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    sdc_call(app, resource_type, None, "$extract", headers, body).await
}

async fn populate_instance(
    State(app): State<AppState>,
    Path((resource_type, id)): Path<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    sdc_call(app, resource_type, Some(id), "$populate", headers, body).await
}

async fn assemble_instance(
    State(app): State<AppState>,
    Path((resource_type, id)): Path<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    sdc_call(app, resource_type, Some(id), "$assemble", headers, body).await
}

async fn next_question_instance(
    State(app): State<AppState>,
    Path((resource_type, id)): Path<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    sdc_call(
        app,
        resource_type,
        Some(id),
        "$next-question",
        headers,
        body,
    )
    .await
}

async fn behavior_instance(
    State(app): State<AppState>,
    Path((resource_type, id)): Path<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    sdc_call(app, resource_type, Some(id), "$behavior", headers, body).await
}

async fn extract_instance(
    State(app): State<AppState>,
    Path((resource_type, id)): Path<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    sdc_call(app, resource_type, Some(id), "$extract", headers, body).await
}

async fn sdc_call(
    app: AppState,
    resource_type: String,
    id: Option<String>,
    op: &str,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let resource = if body.is_empty() {
        json!({})
    } else {
        match parse_body(&app, &body) {
            Ok(value) => value,
            Err(response) => return response,
        }
    };
    let mut args = json!({"resource": resource});
    if let Some(id) = id {
        args["id"] = json!(id);
    }
    stamp_sdc(&app, &headers, &mut args);
    match execute(
        &app.db,
        &app.catalog,
        &app.store,
        &format!("{resource_type}/{op}"),
        args,
    )
    .await
    {
        Ok(result) => fhir_json(StatusCode::OK, result.value),
        Err(err) => error_response(err),
    }
}

async fn install_op(
    State(app): State<AppState>,
    Path(resource_type): Path<String>,
    body: Bytes,
) -> Response {
    if resource_type != "ImplementationGuide" {
        return outcome(
            StatusCode::BAD_REQUEST,
            "not-supported",
            "$install is an ImplementationGuide operation",
        );
    }
    if !app.config.auth {
        return crate::auth::unauthorized("ImplementationGuide/$install requires authentication");
    }
    terminology_op(app, resource_type, "$install", body).await
}

async fn expand_op(
    State(app): State<AppState>,
    Path(resource_type): Path<String>,
    body: Bytes,
) -> Response {
    terminology_op(app, resource_type, "$expand", body).await
}

/// What a `GET` of a terminology operation puts in the query string, as the arguments a `POST`
/// body of plain JSON would hold: a parameter given twice counts once, as its first value.
fn query_args(params: Vec<(String, String)>) -> serde_json::Map<String, Value> {
    let mut args = serde_json::Map::new();
    for (name, value) in params {
        args.entry(name).or_insert(Value::String(value));
    }
    args
}

/// The operation a terminology route is for: the last segment of the path it matched.
fn route_op(uri: &Uri) -> &str {
    uri.path().rsplit('/').next().unwrap_or("")
}

/// The terminology operations have no side effects, so R4 allows each as a `GET` with its
/// parameters in the query string, at the type or, with an `[id]` in the path, at an instance.
/// (What cannot be a query parameter, a `coding` or a `codeableConcept`, is sent as a `POST`.)
async fn terminology_get(
    State(app): State<AppState>,
    Path(path): Path<HashMap<String, String>>,
    OriginalUri(uri): OriginalUri,
    Query(params): Query<Vec<(String, String)>>,
) -> Response {
    let mut args = query_args(params);
    if let Some(id) = path.get("id") {
        args.insert(refhir_fhir::INSTANCE.into(), json!(id));
    }
    let resource_type = path.get("resource_type").cloned().unwrap_or_default();
    terminology_call(app, resource_type, route_op(&uri), Value::Object(args)).await
}

/// A terminology operation sent to an instance, `ValueSet/[id]/$expand`, as a `POST`. The body
/// may be empty: what is asked of is the instance, and nothing else is needed.
async fn terminology_instance_post(
    State(app): State<AppState>,
    Path(path): Path<HashMap<String, String>>,
    OriginalUri(uri): OriginalUri,
    body: Bytes,
) -> Response {
    let mut args = if body.is_empty() {
        json!({})
    } else {
        match parse_body(&app, &body) {
            Ok(value) => value,
            Err(response) => return response,
        }
    };
    let Some(object) = args.as_object_mut() else {
        return outcome(
            StatusCode::BAD_REQUEST,
            "invalid",
            "the parameters of an operation are a JSON object",
        );
    };
    if let Some(id) = path.get("id") {
        object.insert(refhir_fhir::INSTANCE.into(), json!(id));
    }
    let resource_type = path.get("resource_type").cloned().unwrap_or_default();
    terminology_call(app, resource_type, route_op(&uri), args).await
}

async fn expandability_op(
    State(app): State<AppState>,
    Path(resource_type): Path<String>,
    body: Bytes,
) -> Response {
    terminology_op(app, resource_type, "$expandability", body).await
}

async fn validate_code_op(
    State(app): State<AppState>,
    Path(resource_type): Path<String>,
    body: Bytes,
) -> Response {
    terminology_op(app, resource_type, "$validate-code", body).await
}

async fn lookup_op(
    State(app): State<AppState>,
    Path(resource_type): Path<String>,
    body: Bytes,
) -> Response {
    terminology_op(app, resource_type, "$lookup", body).await
}

async fn translate_op(
    State(app): State<AppState>,
    Path(resource_type): Path<String>,
    body: Bytes,
) -> Response {
    terminology_op(app, resource_type, "$translate", body).await
}

/// `POST [base]/Claim/$submit` (and `CoverageEligibilityRequest/$submit`): the body is the
/// `Parameters` with a `resource`, or the Claim or Bundle itself, as R4 allows when that is the
/// only input. It writes the request, whatever it came with and the response, so the token needs
/// to be allowed to create each of them, not only the type in the path.
async fn submit_op(
    State(app): State<AppState>,
    Path(resource_type): Path<String>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    body: Bytes,
) -> Response {
    let resource = match parse_body(&app, &body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let update_creates = app.catalog.read().expect("catalog").update_create();
    let writes = refhir_fhir::submission_writes(&resource_type, &resource, update_creates);
    if let Some(response) = crate::auth::require_scopes(&app, &headers, uri.query(), &writes) {
        return response;
    }
    match execute_write(
        &app,
        &headers,
        uri.query(),
        &format!("{resource_type}/$submit"),
        json!({"resource": resource}),
    )
    .await
    {
        Ok(result) => resource_response(
            &app,
            StatusCode::OK,
            result.value,
            None,
            prefers_xml(&headers, uri.query()),
        ),
        Err(err) => error_response(err),
    }
}

/// `POST [base]/ChargeItemDefinition/[id]/$apply`: the body is the operation's `Parameters`
/// (`chargeItem`, and `account` if there is one). It reads a ChargeItem and an Account the path does
/// not name, so the token needs to be able to read them, and it answers an Invoice that is not
/// stored.
async fn apply_op(
    State(app): State<AppState>,
    Path((resource_type, id)): Path<(String, String)>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    body: Bytes,
) -> Response {
    let resource = match parse_body(&app, &body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    if let Some(response) = crate::auth::require_scopes(
        &app,
        &headers,
        uri.query(),
        &refhir_fhir::apply_reads(&resource),
    ) {
        return response;
    }
    // The conditions of a definition follow references, and only what the token may read is theirs
    // to follow: the engine is told the token's scopes, as an SDC operation is.
    let mut args = json!({"id": id, "resource": resource});
    stamp_sdc(&app, &headers, &mut args);
    match execute(
        &app.db,
        &app.catalog,
        &app.store,
        &format!("{resource_type}/$apply"),
        args,
    )
    .await
    {
        Ok(result) => fhir_json(StatusCode::OK, result.value),
        Err(err) => error_response(err),
    }
}

/// `POST [base]/Patient/$match`: the body is the operation's `Parameters`, and what the engine makes
/// of them (and refuses in them) is its answer. It reads, so a replica answers it itself.
async fn match_op(
    State(app): State<AppState>,
    Path(resource_type): Path<String>,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
    body: Bytes,
) -> Response {
    // The organization is the managingOrganization of the Patient sent. Ignoring it as a query
    // parameter would answer for every organization, which is what the sender did not ask for.
    let named_organization = query.as_deref().unwrap_or("").split('&').any(|pair| {
        let name = pair.split_once('=').map_or(pair, |(name, _)| name);
        crate::auth::percent_decode(name) == "organization"
    });
    if named_organization {
        return outcome(
            StatusCode::BAD_REQUEST,
            "invalid",
            "unknown parameter organization: $match takes resource, onlyCertainMatches and count",
        );
    }
    // A RelatedPerson is matched within the organization of its Patient, which is read: a token
    // that may not search Patients may not learn which exist or whose they are.
    if resource_type == "RelatedPerson" {
        let reads = [("Patient".to_string(), "search")];
        if let Some(response) =
            crate::auth::require_scopes(&app, &headers, query.as_deref(), &reads)
        {
            return response;
        }
    }
    terminology_op(app, resource_type, "$match", body).await
}

async fn terminology_op(app: AppState, resource_type: String, op: &str, body: Bytes) -> Response {
    let args = match parse_body(&app, &body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    terminology_call(app, resource_type, op, args).await
}

async fn terminology_call(app: AppState, resource_type: String, op: &str, args: Value) -> Response {
    match execute(
        &app.db,
        &app.catalog,
        &app.store,
        &format!("{resource_type}/{op}"),
        args,
    )
    .await
    {
        Ok(result) => fhir_json(StatusCode::OK, result.value),
        Err(err) => error_response(err),
    }
}

async fn read(
    State(app): State<AppState>,
    Path((resource_type, id)): Path<(String, String)>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    Query(params): Query<Vec<(String, String)>>,
) -> Response {
    if let Some(response) = archiver_read(&app, &resource_type) {
        return response;
    }
    if let Some(objects) = &app.config.objects {
        if wants_binary_content(&resource_type, &headers, &params) {
            let path = format!("{resource_type}/read");
            return binary_file(&app, objects, &path, json!({"id": id}), &headers).await;
        }
    }
    match execute(
        &app.db,
        &app.catalog,
        &app.store,
        &format!("{resource_type}/read"),
        json!({"id": id}),
    )
    .await
    {
        Ok(result) if caller_has(&headers, &result.value) => not_modified(&result.value),
        Ok(result) if wants_binary_content(&resource_type, &headers, &params) => {
            binary_content(result.value)
        }
        Ok(result) => resource_response(
            &app,
            StatusCode::OK,
            result.value,
            None,
            prefers_xml(&headers, uri.query()),
        ),
        Err(err) => error_response(err),
    }
}

/// Whether the `If-None-Match` of a read names the version of `resource` it found, or any (`*`).
/// The read has run, so whoever may not read the resource is refused before this. A tag that is
/// not a version of this server's is one the resource does not have, and the read is answered.
fn caller_has(headers: &HeaderMap, resource: &Value) -> bool {
    let Some(version) = resource.pointer("/meta/versionId").and_then(Value::as_str) else {
        return false;
    };
    headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|tags| tags.split(','))
        .map(str::trim)
        .any(|tag| {
            let opaque = tag.strip_prefix("W/").unwrap_or(tag);
            tag == "*" || opaque.trim_matches('"') == version
        })
}

/// The answer to a conditional read of a version the caller has: `304`, its `ETag`, and no body.
fn not_modified(resource: &Value) -> Response {
    let mut response = StatusCode::NOT_MODIFIED.into_response();
    if let Some(etag) = version_etag(resource) {
        response.headers_mut().insert(header::ETAG, etag);
    }
    response
}

/// The `ETag` of a resource: its `meta.versionId`, as FHIR has it.
fn version_etag(resource: &Value) -> Option<header::HeaderValue> {
    let version = resource.pointer("/meta/versionId")?.as_str()?;
    format!("W/\"{version}\"").parse().ok()
}

/// Puts the `If-Match` and `If-None-Match` of a request that writes on its arguments, where the
/// engine checks them in the write's own transaction.
fn stamp_preconditions(headers: &HeaderMap, args: &mut Value) -> Result<(), RunError> {
    if let Some(tag) = if_match(headers)? {
        args["ifMatch"] = json!(tag);
    }
    if let Some(tags) = none_match(headers)? {
        args["ifNoneMatch"] = json!(tags);
    }
    Ok(())
}

/// The `If-Match` of a request that writes. One that cannot be read is refused, not left out:
/// without it, the write would go over a version the client has not seen.
pub(crate) fn if_match(headers: &HeaderMap) -> Result<Option<&str>, RunError> {
    headers
        .get(header::IF_MATCH)
        .map(|value| value.to_str())
        .transpose()
        .map_err(|_| {
            RunError::Fhir(FhirError::Invalid(
                "invalid If-Match: it is the ETag of a version, such as W/\"3\"".into(),
            ))
        })
}

/// The `If-None-Exist` of a create. One that cannot be read is refused, not left out: without it,
/// the create would make a second of what the client asked to have once. So is one sent twice, of
/// which a replica would send the primary only the last.
pub(crate) fn if_none_exist(headers: &HeaderMap) -> Result<Option<&str>, RunError> {
    let mut values = headers.get_all("if-none-exist").iter();
    let first = values.next().map(|value| value.to_str()).transpose();
    match (first, values.next()) {
        (Ok(query), None) => Ok(query),
        _ => Err(RunError::Fhir(FhirError::Invalid(
            "invalid If-None-Exist: it is sent once, and is a search with characters that are not \
             ASCII percent-encoded, such as name=Zo%C3%AB"
                .into(),
        ))),
    }
}

/// The `If-None-Match` of a request that writes, sent once or more (a list, RFC 9110 section 5.3).
/// One that cannot be read is refused, not left out: without it, the write would go over what the
/// client asked to have kept.
pub(crate) fn none_match(headers: &HeaderMap) -> Result<Option<String>, RunError> {
    let tags = headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .map(|value| value.to_str())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| {
            RunError::Fhir(FhirError::Invalid(
                "invalid If-None-Match: it is * or the ETags of versions, such as W/\"3\"".into(),
            ))
        })?;
    Ok((!tags.is_empty()).then(|| tags.join(", ")))
}

async fn update(
    State(app): State<AppState>,
    Path((resource_type, id)): Path<(String, String)>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    body: Bytes,
) -> Response {
    let (resource, raw) = match request_resource_or_raw(
        &app,
        &resource_type,
        Some(&id),
        &headers,
        &body,
        raw_binary(&app),
    ) {
        Ok(sent) => sent,
        Err(response) => return response,
    };
    let raw = raw.then_some(&body);
    let mut args = json!({"id": id, "resource": resource});
    if let Err(err) = stamp_preconditions(&headers, &mut args) {
        return error_response(err);
    }
    stamp_sdc(&app, &headers, &mut args);
    let path = format!("{resource_type}/update");
    match with_raw_body(raw, execute_write(&app, &headers, uri.query(), &path, args)).await {
        Ok(result) => {
            let location = format!("{resource_type}/{id}/_history/{}", result.ts);
            let status = if result.status == 201 {
                StatusCode::CREATED
            } else {
                StatusCode::OK
            };
            resource_response(
                &app,
                status,
                with_content(result, raw),
                Some(location),
                prefers_xml(&headers, uri.query()),
            )
        }
        Err(err) => error_response(err),
    }
}

async fn remove(
    State(app): State<AppState>,
    Path((resource_type, id)): Path<(String, String)>,
    headers: HeaderMap,
    uri: axum::http::Uri,
) -> Response {
    let mut args = json!({"id": id});
    if let Err(err) = stamp_preconditions(&headers, &mut args) {
        return error_response(err);
    }
    match execute_write(
        &app,
        &headers,
        uri.query(),
        &format!("{resource_type}/delete"),
        args,
    )
    .await
    {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(err) => error_response(err),
    }
}

async fn search(
    State(app): State<AppState>,
    Path(resource_type): Path<String>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    Query(params): Query<Vec<(String, String)>>,
) -> Response {
    if let Some(response) = archiver_read(&app, &resource_type) {
        return response;
    }
    if let Some(response) = authorize(&app, &headers, uri.query(), "GET", &resource_type, None) {
        return response;
    }
    let xml = prefers_xml(&headers, uri.query());
    let mut args = search_object(params);
    args.remove("access_token");
    limit_to_patient(&app, &headers, uri.query(), &mut args);
    let lenient = handle_unreadable_values(&headers, &mut args);
    ask_for_default_page(&app, &mut args);
    let args = Value::Object(args);
    let path = format!("{resource_type}/search");
    let ((outcome, work), answered) = routed_search(
        &app,
        &headers,
        counting_search(execute(&app.db, &app.catalog, &app.store, &path, args)),
    )
    .await;
    let response = match outcome {
        Ok(result) => note_handling(render(&app, StatusCode::OK, result.value, xml), lenient),
        Err(err) => note_handling(error_response(err), lenient),
    };
    with_search_work(with_search_path(response, answered), work)
}

/// The output of `run` and, when [`SEARCH_WORK_ENV`] is on, the search work it took.
async fn counting_search<T>(
    run: impl std::future::Future<Output = T>,
) -> (T, Option<refhir_fhir::SearchWork>) {
    if !search_work_header_on() {
        return (run.await, None);
    }
    SEARCH_WORK
        .scope(std::cell::Cell::new(None), async {
            let outcome = run.await;
            (outcome, SEARCH_WORK.with(std::cell::Cell::get))
        })
        .await
}

fn with_search_work(mut response: Response, work: Option<refhir_fhir::SearchWork>) -> Response {
    if let Some(value) = work.and_then(|work| header::HeaderValue::from_str(&work.to_string()).ok())
    {
        response.headers_mut().insert(SEARCH_WORK_HEADER, value);
    }
    response
}

/// Runs a plain search with the tenant's index lent to it, and says which path answered.
async fn routed_search<T>(
    app: &AppState,
    headers: &HeaderMap,
    work: impl std::future::Future<Output = T>,
) -> (T, Option<refhir_fhir::search_index::SearchPath>) {
    let Some(routing) = crate::search::routing(app.search.as_ref(), &app.db, headers) else {
        return (work.await, None);
    };
    crate::search::ROUTING
        .scope(routing, async {
            let value = work.await;
            let answered = crate::search::ROUTING.with(|routing| routing.path.get());
            if let Some(setup) = app.search.as_ref() {
                setup.count(answered);
            }
            (value, answered)
        })
        .await
}

fn with_search_path(
    mut response: Response,
    answered: Option<refhir_fhir::search_index::SearchPath>,
) -> Response {
    if let Some(path) = answered {
        response
            .extensions_mut()
            .insert(crate::search::AnsweredBy(path));
    }
    response
}

async fn instance_history(
    State(app): State<AppState>,
    Path((resource_type, id)): Path<(String, String)>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    Query(params): Query<Vec<(String, String)>>,
) -> Response {
    if let Some(response) = archiver_read(&app, &resource_type) {
        return response;
    }
    let mut args = query_object(params);
    args.insert("id".into(), Value::String(id));
    let path = format!("{resource_type}/history");
    history(&app, &headers, &uri, &path, Value::Object(args)).await
}

async fn vread(
    State(app): State<AppState>,
    Path((resource_type, id, vid)): Path<(String, String, String)>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    Query(params): Query<Vec<(String, String)>>,
) -> Response {
    if let Some(response) = archiver_read(&app, &resource_type) {
        return response;
    }
    if let Some(objects) = &app.config.objects {
        if wants_binary_content(&resource_type, &headers, &params) {
            let path = format!("{resource_type}/vread");
            let args = json!({"id": id, "versionId": vid});
            return binary_file(&app, objects, &path, args, &headers).await;
        }
    }
    match execute(
        &app.db,
        &app.catalog,
        &app.store,
        &format!("{resource_type}/vread"),
        json!({"id": id, "versionId": vid}),
    )
    .await
    {
        Ok(result) if caller_has(&headers, &result.value) => not_modified(&result.value),
        Ok(result) if wants_binary_content(&resource_type, &headers, &params) => {
            binary_content(result.value)
        }
        Ok(result) => resource_response(
            &app,
            StatusCode::OK,
            result.value,
            None,
            prefers_xml(&headers, uri.query()),
        ),
        Err(err) => error_response(err),
    }
}

fn query_object(params: Vec<(String, String)>) -> serde_json::Map<String, Value> {
    let mut args = serde_json::Map::new();
    for (key, value) in params {
        if let Some(existing) = args.get(&key).and_then(|item| item.as_str()) {
            args.insert(key, Value::String(format!("{existing},{value}")));
        } else {
            args.insert(key, Value::String(value));
        }
    }
    args
}

/// The query of a search as arguments. A parameter given more than once is AND in a search
/// (`date=ge2020&date=lt2021`) and a comma inside one value is OR, so the occurrences are not
/// joined by a comma as `query_object` joins them.
fn search_object(params: Vec<(String, String)>) -> serde_json::Map<String, Value> {
    let mut folded = std::collections::BTreeMap::new();
    for (key, value) in params {
        refhir_fhir::add_param(&mut folded, key, value);
    }
    folded
        .into_iter()
        .map(|(key, value)| (key, Value::String(value)))
        .collect()
}

async fn type_history(
    State(app): State<AppState>,
    Path(resource_type): Path<String>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    Query(params): Query<Vec<(String, String)>>,
) -> Response {
    if let Some(response) = archiver_read(&app, &resource_type) {
        return response;
    }
    let args = Value::Object(query_object(params));
    let path = format!("{resource_type}/history");
    history(&app, &headers, &uri, &path, args).await
}

async fn system_history(
    State(app): State<AppState>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    Query(params): Query<Vec<(String, String)>>,
) -> Response {
    let args = Value::Object(query_object(params));
    history(&app, &headers, &uri, "system/history", args).await
}

/// The search of a conditional update or delete, as it was sent: the engine decodes it. A token in
/// the URL says who asks and is no part of it, and what is searched for is kept in the audit trail.
fn conditional_search(uri: &axum::http::Uri) -> String {
    uri.query()
        .unwrap_or("")
        .split('&')
        .filter(|pair| pair.split('=').next() != Some("access_token"))
        .collect::<Vec<_>>()
        .join("&")
}

async fn conditional_update(
    State(app): State<AppState>,
    Path(resource_type): Path<String>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    body: Bytes,
) -> Response {
    let resource = match request_resource(&app, &resource_type, None, &headers, &body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let query = conditional_search(&uri);
    let mut args = json!({"resource": resource, "query": query});
    if let Err(err) = stamp_preconditions(&headers, &mut args) {
        return error_response(err);
    }
    match execute_write(
        &app,
        &headers,
        uri.query(),
        &format!("{resource_type}/conditional-update"),
        args,
    )
    .await
    {
        Ok(result) => {
            let status = if result.status == 201 {
                StatusCode::CREATED
            } else {
                StatusCode::OK
            };
            resource_response(
                &app,
                status,
                result.value,
                None,
                prefers_xml(&headers, uri.query()),
            )
        }
        Err(err) => error_response(err),
    }
}

async fn conditional_delete(
    State(app): State<AppState>,
    Path(resource_type): Path<String>,
    headers: HeaderMap,
    uri: axum::http::Uri,
) -> Response {
    let query = conditional_search(&uri);
    let mut args = json!({"query": query});
    if let Err(err) = stamp_preconditions(&headers, &mut args) {
        return error_response(err);
    }
    match execute_write(
        &app,
        &headers,
        uri.query(),
        &format!("{resource_type}/conditional-delete"),
        args,
    )
    .await
    {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(err) => error_response(err),
    }
}

async fn patch_op(
    State(app): State<AppState>,
    Path((resource_type, id)): Path<(String, String)>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    body: Bytes,
) -> Response {
    let patch = match parse_body(&app, &body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let mut args = json!({"id": id, "patch": patch});
    if let Err(err) = stamp_preconditions(&headers, &mut args) {
        return error_response(err);
    }
    match execute_write(
        &app,
        &headers,
        uri.query(),
        &format!("{resource_type}/patch"),
        args,
    )
    .await
    {
        Ok(result) => resource_response(
            &app,
            StatusCode::OK,
            result.value,
            None,
            prefers_xml(&headers, uri.query()),
        ),
        Err(err) => error_response(err),
    }
}

async fn subscription_socket(
    ws: WebSocketUpgrade,
    State(app): State<AppState>,
    Path((resource_type, id)): Path<(String, String)>,
    headers: HeaderMap,
    uri: axum::http::Uri,
) -> Response {
    // Notifications are delivered by the process that commits, so a socket opened on a replica
    // would never hear anything.
    if app.db.is_read_only() {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "subscription sockets are served by the primary",
        )
            .into_response();
    }
    if resource_type != "Subscription" {
        return outcome(
            StatusCode::NOT_FOUND,
            "not-found",
            "$websocket is an operation on a Subscription",
        );
    }
    // The socket is sent whatever the Subscription matches, so the caller must be allowed to read
    // the Subscription (which reading it as them checks) and to search all its criteria reach.
    let subscription = match execute(
        &app.db,
        &app.catalog,
        &app.store,
        "Subscription/read",
        json!({"id": id}),
    )
    .await
    {
        Ok(result) => result.value,
        Err(err) => return error_response(err),
    };
    if let Some(refusal) = foreign_browser(&app, &headers).await {
        return refusal;
    }
    let criteria = subscription
        .get("criteria")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let mut session = None;
    if crate::auth::enforced(&app, &headers, uri.query()) {
        let query = uri.query();
        if crate::auth::patient_compartment(&app, &headers, query).is_some() {
            return forbidden_response(
                "a token limited to one patient cannot listen to a Subscription",
            );
        }
        let scopes = crate::auth::token_scopes(&app, &headers, query).unwrap_or_default();
        let allowed = refhir_fhir::criteria_within_scopes(
            &app.catalog.read().expect("catalog"),
            &scopes,
            &criteria,
        );
        if let Err(err) = allowed {
            return error_response(RunError::Fhir(err));
        }
        session = match crate::auth::open_sync_session(&app, &headers, query) {
            Ok(session) => Some(session),
            Err(response) => return response,
        };
    }
    ws.on_upgrade(move |socket| async move {
        let mut rx = app.sockets.register(id.clone());
        let (mut sink, mut stream) = socket.split();
        let stop = app.stop.clone();
        let checks = session
            .as_ref()
            .and_then(crate::auth::SyncSession::token_checks);
        let mut every = checks
            .filter(|(every, _)| !every.is_zero())
            .map(|(every, _)| {
                let mut interval =
                    tokio::time::interval_at(tokio::time::Instant::now() + every, every);
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                interval
            });
        let expires = checks
            .map(|(_, remaining)| tokio::time::Instant::now() + remaining.min(SOCKET_LONGEST_WAIT));
        loop {
            let recheck = async {
                match every.as_mut() {
                    Some(every) => {
                        every.tick().await;
                    }
                    None => std::future::pending().await,
                }
            };
            let expiry = async {
                match expires {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                _ = stop.stopped() => break,
                _ = recheck => {
                    if let Some(session) = &session {
                        if !session.is_live().await {
                            break;
                        }
                    }
                }
                _ = expiry => {
                    if let Some(session) = &session {
                        if !session.is_live().await {
                            break;
                        }
                    }
                }
                payload = rx.recv() => {
                    let Some(payload) = payload else { break };
                    // What the token was checked for: a Subscription whose criteria changed since
                    // may send what the token cannot read, so the socket closes.
                    if session.is_some()
                        && !subscription_unchanged(&app, &id, &criteria).await
                    {
                        break;
                    }
                    if sink.send(Message::Text(payload)).await.is_err() {
                        break;
                    }
                }
                incoming = stream.next() => {
                    if incoming.is_none() {
                        break;
                    }
                }
            }
        }
    })
    .into_response()
}

/// A token that lives longer than this is not given its own timer; the periodic check covers it.
const SOCKET_LONGEST_WAIT: std::time::Duration = std::time::Duration::from_secs(10 * 365 * 86_400);

/// Whether the Subscription `id` still has `criteria` and is still active.
async fn subscription_unchanged(app: &AppState, id: &str, criteria: &str) -> bool {
    let Ok(result) = execute(
        &app.db,
        &app.catalog,
        &app.store,
        "Subscription/read",
        json!({"id": id}),
    )
    .await
    else {
        return false;
    };
    result
        .value
        .get("criteria")
        .and_then(Value::as_str)
        .unwrap_or("")
        == criteria
        && result.value.get("status").and_then(Value::as_str) != Some("off")
}

async fn compartment_search(
    State(app): State<AppState>,
    Path((compartment, id, resource_type)): Path<(String, String, String)>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    Query(params): Query<Vec<(String, String)>>,
) -> Response {
    let mut args = search_object(params);
    args.insert(
        "_compartment".into(),
        Value::String(format!("{compartment}/{id}")),
    );
    limit_to_patient(&app, &headers, uri.query(), &mut args);
    let lenient = handle_unreadable_values(&headers, &mut args);
    ask_for_default_page(&app, &mut args);
    let path = format!("{resource_type}/search");
    let ((response, work), answered) = routed_search(
        &app,
        &headers,
        counting_search(read_as_asked(
            &app,
            &headers,
            &uri,
            &path,
            Value::Object(args),
        )),
    )
    .await;
    with_search_work(
        with_search_path(note_handling(response, lenient), answered),
        work,
    )
}

async fn meta_get(
    State(app): State<AppState>,
    Path((resource_type, id)): Path<(String, String)>,
) -> Response {
    run_read(&app, &format!("{resource_type}/$meta"), json!({"id": id})).await
}

async fn meta_post(
    State(app): State<AppState>,
    Path((resource_type, id)): Path<(String, String)>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    Query(params): Query<Vec<(String, String)>>,
    body: Bytes,
) -> Response {
    let resource = match parse_body(&app, &body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let delete = params.iter().any(|(key, _)| key == "_delete");
    let op = if delete { "$meta-delete" } else { "$meta-add" };
    match execute_write(
        &app,
        &headers,
        uri.query(),
        &format!("{resource_type}/{op}"),
        json!({"id": id, "resource": resource}),
    )
    .await
    {
        Ok(result) => fhir_json(StatusCode::OK, result.value),
        Err(err) => error_response(err),
    }
}

async fn validate_instance(
    State(app): State<AppState>,
    Path((resource_type, id)): Path<(String, String)>,
    Query(params): Query<Vec<(String, String)>>,
    body: Bytes,
) -> Response {
    let mut args = query_object(params);
    args.insert("id".into(), Value::String(id));
    if !body.is_empty() {
        match parse_body(&app, &body) {
            Ok(value) => {
                args.insert("resource".into(), value);
            }
            Err(response) => return response,
        }
    }
    run_read(
        &app,
        &format!("{resource_type}/$validate"),
        Value::Object(args),
    )
    .await
}

async fn everything(
    State(app): State<AppState>,
    Path((resource_type, id)): Path<(String, String)>,
    headers: HeaderMap,
    Query(params): Query<Vec<(String, String)>>,
) -> Response {
    // The caller's scopes ride with the request, so the answer holds only what they may read.
    let mut args = json!({"id": id});
    // A page at a time, as a search: the page asked for, or the server's.
    if let Some(object) = args.as_object_mut() {
        for (name, value) in params {
            if name == "_count" || name == "_offset" {
                object.insert(name, Value::String(value));
            }
        }
        ask_for_default_page(&app, object);
    }
    stamp_sdc(&app, &headers, &mut args);
    run_read(&app, &format!("{resource_type}/$everything"), args).await
}

async fn document_op(
    State(app): State<AppState>,
    Path((resource_type, id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let mut args = json!({"id": id});
    stamp_sdc(&app, &headers, &mut args);
    // A token that belongs to one patient is held to that patient's record by what the engine
    // follows from the Composition, as it is by what a search finds.
    if let Some(map) = args.as_object_mut() {
        limit_to_patient(&app, &headers, None, map);
    }
    run_read(&app, &format!("{resource_type}/$document"), args).await
}

async fn summary_instance(
    State(app): State<AppState>,
    Path((resource_type, id)): Path<(String, String)>,
    headers: HeaderMap,
    Query(params): Query<Vec<(String, String)>>,
    body: Bytes,
) -> Response {
    summary_call(app, resource_type, Some(id), headers, params, body).await
}

async fn summary_type(
    State(app): State<AppState>,
    Path(resource_type): Path<String>,
    headers: HeaderMap,
    Query(params): Query<Vec<(String, String)>>,
    body: Bytes,
) -> Response {
    summary_call(app, resource_type, None, headers, params, body).await
}

/// `$health-cards-issue` over REST. What it answers is [`issue_health_cards`]'s, as over `/sync`.
async fn health_cards_issue(
    State(app): State<AppState>,
    Path((resource_type, id)): Path<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let key = app.config.health_cards.as_deref();
    if let Err(refused) = cards_refusal(key, &resource_type) {
        return fhir_json(refused.status(), refused.outcome());
    }
    let parameters = match parse_body(&app, &body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let mut args = json!({"id": id, "resource": parameters});
    stamp_sdc(&app, &headers, &mut args);
    let base = crate::auth::issuer(&app, &headers);
    match issue_health_cards(
        &app.db,
        &app.catalog,
        &app.store,
        key,
        &base,
        &resource_type,
        args,
    )
    .await
    {
        Ok(result) => fhir_json(StatusCode::OK, result.value),
        Err(OperationError::Run(err)) => error_response(err),
        Err(refused) => fhir_json(refused.status(), refused.outcome()),
    }
}

/// Why an operation answered no result: the server refused it before the engine ran (or could not
/// finish what the engine began, as a key that cannot sign a card), or the engine said why.
pub(crate) enum OperationError {
    Refused {
        status: StatusCode,
        code: &'static str,
        message: String,
    },
    Run(RunError),
}

impl OperationError {
    pub(crate) fn status(&self) -> StatusCode {
        match self {
            Self::Refused { status, .. } => *status,
            Self::Run(err) => run_error_status(err),
        }
    }

    pub(crate) fn outcome(&self) -> Value {
        match self {
            Self::Refused { code, message, .. } => outcome_json(code, message),
            Self::Run(err) => outcome_value(err),
        }
    }
}

/// What `$health-cards-issue` is refused for before anything is read: a server (or tenant) with
/// no key, or a resource that is not a Patient.
fn cards_refusal<'a>(
    key: Option<&'a crate::health_cards::IssuerKey>,
    resource_type: &str,
) -> Result<&'a crate::health_cards::IssuerKey, OperationError> {
    let Some(key) = key else {
        return Err(OperationError::Refused {
            status: StatusCode::NOT_IMPLEMENTED,
            code: "not-supported",
            message: "this server issues no health cards: no signing key is set".into(),
        });
    };
    if resource_type != "Patient" {
        return Err(OperationError::Refused {
            status: StatusCode::BAD_REQUEST,
            code: "not-supported",
            message: "$health-cards-issue is a Patient operation".into(),
        });
    }
    Ok(key)
}

/// `$health-cards-issue`, however it was sent: the engine picks and shrinks what each card holds,
/// and this signs it with `key`, the key of the server or tenant it was sent to. `base` is that
/// server's address, which the `iss` names when the key names no issuer of its own, and which
/// each `resourceLink` points into. REST and `/sync` both answer what this returns.
pub(crate) async fn issue_health_cards(
    db: &Arc<Database>,
    catalog: &Arc<RwLock<Catalog>>,
    store: &Arc<dyn ConformanceStore>,
    key: Option<&crate::health_cards::IssuerKey>,
    base: &str,
    resource_type: &str,
    args: Value,
) -> Result<RunResult, OperationError> {
    let key = cards_refusal(key, resource_type)?;
    let mut result = run_engine(
        db,
        catalog,
        store,
        "Patient/$health-cards-issue",
        args,
        Reads::Content,
    )
    .await
    .map_err(OperationError::Run)?;
    result.value =
        issued_cards(key, base, &result.value).map_err(|message| OperationError::Refused {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            code: "exception",
            message,
        })?;
    Ok(result)
}

/// The response of `$health-cards-issue`: each credential signed, and a `resourceLink` for each
/// resource in it that says where on this server it is. No credential is an empty Parameters.
fn issued_cards(
    key: &crate::health_cards::IssuerKey,
    base: &str,
    material: &Value,
) -> Result<Value, String> {
    let iss = key
        .issuer()
        .unwrap_or_else(|| format!("{base}/health-cards"));
    let nbf = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    let fhir_version = material
        .get("fhirVersion")
        .and_then(|version| version.as_str())
        .unwrap_or("4.0.1");
    let credentials = material
        .get("credentials")
        .and_then(|credentials| credentials.as_array())
        .cloned()
        .unwrap_or_default();
    let mut cards = Vec::new();
    let mut links = Vec::new();
    for (index, credential) in credentials.iter().enumerate() {
        let types: Vec<String> = credential
            .get("types")
            .and_then(|types| types.as_array())
            .map(|types| {
                types
                    .iter()
                    .filter_map(|kind| kind.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let bundle = credential.get("bundle").cloned().unwrap_or(Value::Null);
        cards.push(json!({
            "name": "verifiableCredential",
            "valueString": key.sign(&iss, nbf, &types, fhir_version, &bundle)?
        }));
        for link in credential
            .get("links")
            .and_then(|links| links.as_array())
            .into_iter()
            .flatten()
        {
            let bundled = link.get("bundledResource").and_then(|value| value.as_str());
            let hosted = link.get("hostedResource").and_then(|value| value.as_str());
            if let (Some(bundled), Some(hosted)) = (bundled, hosted) {
                links.push(json!({"name": "resourceLink", "part": [
                    {"name": "vcIndex", "valueInteger": index},
                    {"name": "bundledResource", "valueUri": bundled},
                    {"name": "hostedResource", "valueUri": format!("{base}/{hosted}")}
                ]}));
            }
        }
    }
    let mut parameter = cards;
    parameter.extend(links);
    if parameter.is_empty() {
        return Ok(json!({"resourceType": "Parameters"}));
    }
    Ok(json!({"resourceType": "Parameters", "parameter": parameter}))
}

/// The public key that checks the cards, where a card's `iss` says to look for it.
async fn health_cards_jwks(State(app): State<AppState>) -> Response {
    match &app.config.health_cards {
        Some(key) => axum::Json(key.jwks()).into_response(),
        None => outcome(
            StatusCode::NOT_FOUND,
            "not-found",
            "this server issues no health cards",
        ),
    }
}

/// `$summary`, by `GET` (the patient is the id in the path, or the `identifier` of the query) or
/// by `POST` (the same, or a Parameters body).
async fn summary_call(
    app: AppState,
    resource_type: String,
    id: Option<String>,
    headers: HeaderMap,
    params: Vec<(String, String)>,
    body: Bytes,
) -> Response {
    let mut args = json!({});
    // Only what the operation defines is taken from the query. The server's own controls ride
    // beside the caller's arguments, so a client does not get to name them.
    for (key, value) in params {
        if matches!(key.as_str(), "identifier" | "profile") {
            args[key] = json!(value);
        }
    }
    if !body.is_empty() {
        match parse_body(&app, &body) {
            Ok(value) => args["resource"] = value,
            Err(response) => return response,
        }
    }
    if let Some(id) = id {
        args["id"] = json!(id);
    }
    stamp_sdc(&app, &headers, &mut args);
    run_read(&app, &format!("{resource_type}/$summary"), args).await
}

async fn subsumes_op(
    State(app): State<AppState>,
    Path(resource_type): Path<String>,
    body: Bytes,
) -> Response {
    terminology_op(app, resource_type, "$subsumes", body).await
}

async fn smart_config(State(app): State<AppState>, headers: HeaderMap) -> Response {
    if !crate::auth::advertised(&app) {
        return StatusCode::NOT_FOUND.into_response();
    }
    crate::auth::configuration(&app, &headers)
}

/// RFC 8414 metadata, at the issuer's own address. Where another server issues the tokens, its
/// metadata is at its own address, not here.
async fn oauth_server_metadata(State(app): State<AppState>, headers: HeaderMap) -> Response {
    if !app.config.auth || app.trust.get().is_some() {
        return StatusCode::NOT_FOUND.into_response();
    }
    crate::auth::configuration(&app, &headers)
}

async fn jwks(State(app): State<AppState>) -> Response {
    run_blocking(move || crate::auth::jwks(&app)).await
}

async fn oauth_authorize(
    State(app): State<AppState>,
    headers: HeaderMap,
    uri: axum::http::Uri,
) -> Response {
    let query = uri.query().map(str::to_string);
    run_blocking(move || crate::auth::authorize(&app, &headers, query.as_deref(), &[])).await
}

async fn oauth_authorize_post(
    State(app): State<AppState>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    body: Bytes,
) -> Response {
    let query = uri.query().map(str::to_string);
    run_blocking(move || crate::auth::authorize(&app, &headers, query.as_deref(), &body)).await
}

async fn oauth_token(State(app): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    run_blocking(move || crate::auth::issue(&app, &headers, &body)).await
}

async fn oauth_introspect(
    State(app): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    run_blocking(move || crate::auth::introspect(&app, &headers, &body)).await
}

async fn oauth_revoke(State(app): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    run_blocking(move || crate::auth::revoke(&app, &headers, &body)).await
}

async fn oauth_register(State(app): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    run_blocking(move || crate::auth::register(&app, &headers, &body)).await
}

async fn oauth_manage(State(app): State<AppState>, headers: HeaderMap) -> Response {
    run_blocking(move || crate::auth::manage(&app, &headers)).await
}

async fn oauth_interact(
    State(app): State<AppState>,
    headers: HeaderMap,
    uri: axum::http::Uri,
) -> Response {
    let session = uri
        .query()
        .and_then(|query| {
            query.split('&').find_map(|pair| {
                let (key, value) = pair.split_once('=')?;
                if key == "session" {
                    Some(crate::auth::percent_decode(value))
                } else {
                    None
                }
            })
        })
        .unwrap_or_default();
    // Starting an OpenID Connect login fetches provider metadata over blocking HTTP.
    run_blocking(move || crate::auth::interact_get(&app, &headers, &session)).await
}

async fn oauth_oidc_callback(
    State(app): State<AppState>,
    headers: HeaderMap,
    uri: axum::http::Uri,
) -> Response {
    let query = uri.query().unwrap_or("").to_string();
    run_blocking(move || crate::auth::oidc_callback(&app, &headers, &query)).await
}

/// Run blocking work (database or HTTP calls) off the async worker threads.
async fn run_blocking(work: impl FnOnce() -> Response + Send + 'static) -> Response {
    run_blocking_with(work)
        .await
        .unwrap_or_else(|response| response)
}

async fn run_blocking_with<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, Response> {
    // A task-local does not cross into a blocking thread, so the scope goes along with the work.
    let scope = crate::governance::current();
    crate::overload::blocking(move || crate::governance::in_blocking(scope, work))
        .await
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "authorization handler failed",
            )
                .into_response()
        })
}

async fn oauth_interact_post(
    State(app): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let form = crate::auth::parse_authorize_form(body.as_ref());
    run_blocking(move || crate::auth::interact_post(&app, &headers, &form)).await
}

async fn oauth_ehr_launch(
    State(app): State<AppState>,
    headers: HeaderMap,
    uri: axum::http::Uri,
) -> Response {
    let query = uri.query().map(str::to_string);
    run_blocking(move || crate::auth::ehr_launch(&app, &headers, query.as_deref())).await
}

async fn oauth_style() -> Response {
    crate::auth::style()
}

async fn graphql_route(
    State(app): State<AppState>,
    session: Option<axum::Extension<crate::auth::SyncSession>>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    body: Bytes,
) -> Response {
    let session = session.map(|axum::Extension(session)| session);
    // The guard gives one to every request that is held to scopes.
    if session.is_none() && crate::auth::enforced(&app, &headers, uri.query()) {
        return crate::auth::unauthorized("a bearer token is required");
    }
    crate::graphql::handle(&app, &headers, session.as_ref(), &body).await
}

async fn export_system(
    State(app): State<AppState>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    body: Bytes,
) -> Response {
    let caller = export_caller(&app, &headers, &uri);
    crate::jobs::accept_export(&app, &caller, None, None, &body).await
}

async fn export_type(
    State(app): State<AppState>,
    Path(resource_type): Path<String>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    body: Bytes,
) -> Response {
    let caller = export_caller(&app, &headers, &uri);
    crate::jobs::accept_export(&app, &caller, Some(resource_type), None, &body).await
}

async fn export_instance(
    State(app): State<AppState>,
    Path((resource_type, id)): Path<(String, String)>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    body: Bytes,
) -> Response {
    let caller = export_caller(&app, &headers, &uri);
    crate::jobs::accept_export(&app, &caller, Some(resource_type), Some(id), &body).await
}

async fn export_status(
    State(app): State<AppState>,
    Path(job): Path<String>,
    headers: HeaderMap,
    uri: axum::http::Uri,
) -> Response {
    let caller = export_caller(&app, &headers, &uri);
    crate::jobs::status(&app, &caller, &job).await
}

async fn export_file(
    State(app): State<AppState>,
    Path(job): Path<String>,
    headers: HeaderMap,
    uri: axum::http::Uri,
) -> Response {
    let caller = export_caller(&app, &headers, &uri);
    crate::jobs::file(&app, &caller, &job).await
}

/// Who asks for an export, and what their token may read: an export holds only what its caller
/// may read, and is polled and fetched only by them. Empty where authorization is off.
fn export_caller(
    app: &AppState,
    headers: &HeaderMap,
    uri: &axum::http::Uri,
) -> crate::jobs::ExportCaller {
    let query = uri.query();
    crate::jobs::ExportCaller {
        owner: crate::auth::identity(app, headers, query).map(|identity| {
            json!({"client": identity.client_id, "user": identity.user}).to_string()
        }),
        scopes: if crate::auth::enforced(app, headers, query) {
            Some(crate::auth::token_scopes(app, headers, query).unwrap_or_default())
        } else {
            None
        },
    }
}

/// [`run_read`], answered in XML when the request asks for that.
async fn read_as_asked(
    app: &AppState,
    headers: &HeaderMap,
    uri: &axum::http::Uri,
    path: &str,
    args: Value,
) -> Response {
    let xml = prefers_xml(headers, uri.query());
    match execute(&app.db, &app.catalog, &app.store, path, args).await {
        Ok(result) => render(app, StatusCode::OK, result.value, xml),
        Err(err) => error_response(err),
    }
}

/// A page of a history. When `_format` asks for XML, its links do too, so that whoever follows
/// them gets the next page as this one.
async fn history(
    app: &AppState,
    headers: &HeaderMap,
    uri: &axum::http::Uri,
    path: &str,
    args: Value,
) -> Response {
    let xml = prefers_xml(headers, uri.query());
    match execute(&app.db, &app.catalog, &app.store, path, args).await {
        Ok(mut result) => {
            let links = result.value.get_mut("link").and_then(Value::as_array_mut);
            if let (true, Some(format)) = (xml, format_asked(uri.query())) {
                for link in links.into_iter().flatten() {
                    if let Some(Value::String(url)) = link.get_mut("url") {
                        url.push_str(&format!("&_format={format}"));
                    }
                }
            }
            render(app, StatusCode::OK, result.value, xml)
        }
        Err(err) => error_response(err),
    }
}

async fn run_read(app: &AppState, path: &str, args: Value) -> Response {
    match execute(&app.db, &app.catalog, &app.store, path, args).await {
        Ok(result) => fhir_json(StatusCode::OK, result.value),
        Err(err) => error_response(err),
    }
}

/// Say which compartment a request may touch, in the one place the engine reads it. A
/// patient-scoped token's compartment replaces whatever the request had under that name; any other
/// caller has none, and what a request put there is dropped. This is separate from `_compartment`,
/// which the client may set, because the two are combined: a client can narrow a search but never
/// widen it past its token.
fn limit_to_patient(
    app: &AppState,
    headers: &HeaderMap,
    query: Option<&str>,
    args: &mut serde_json::Map<String, Value>,
) {
    args.remove(refhir_fhir::PATIENT_COMPARTMENT);
    if let Some(compartment) = crate::auth::patient_compartment(app, headers, query) {
        args.insert(
            refhir_fhir::PATIENT_COMPARTMENT.into(),
            Value::String(compartment),
        );
    }
}

/// Say how a search is to treat a parameter value it cannot read, in the one place the engine
/// reads it. A search is strict (a `400` naming the parameter) unless the request has `Prefer:
/// handling=lenient`, which leaves such a parameter out and says so in the bundle. What the query
/// string had under `_handling` is dropped: the header is the only way to ask. Returns whether
/// the request asked for lenient.
fn handle_unreadable_values(
    headers: &HeaderMap,
    args: &mut serde_json::Map<String, Value>,
) -> bool {
    args.remove(refhir_fhir::HANDLING);
    let lenient = prefers_lenient(headers);
    if lenient {
        args.insert(refhir_fhir::HANDLING.into(), json!("lenient"));
    }
    lenient
}

/// Ask for the server's page size on a search that names no `_count`, so a client that does not
/// ask for a page is not sent every match in one response. The engine applies it, and the Bundle's
/// `self` link shows the `_count` that applied while the audit trail keeps the query as the client
/// sent it. A `_count` the client gave, `_count=0` included, is kept as it is. What the query
/// string had under `_defaultCount` is dropped: only the server's setting says. The engine's
/// `page_by_default` (in the fhir crate) is where the page is applied.
fn ask_for_default_page(app: &AppState, args: &mut serde_json::Map<String, Value>) {
    args.remove(refhir_fhir::DEFAULT_COUNT);
    if app.config.default_page_size > 0 {
        args.insert(
            refhir_fhir::DEFAULT_COUNT.into(),
            Value::String(app.config.default_page_size.to_string()),
        );
    }
}

/// What a search's answer says about `Prefer`, which it depends on: `Vary` for caches, so the
/// lenient answer to a URL is not served to a client that did not ask for it, and, when the
/// preference was honored, `Preference-Applied` (RFC 7240), so a client can tell a server that
/// understood it from one that ignored it.
fn note_handling(mut response: Response, lenient: bool) -> Response {
    response
        .headers_mut()
        .append(header::VARY, header::HeaderValue::from_static("Prefer"));
    if lenient && response.status() == StatusCode::OK {
        response.headers_mut().insert(
            "preference-applied",
            header::HeaderValue::from_static("handling=lenient"),
        );
    }
    response
}

/// Whether the request has `handling=lenient` among its `Prefer` preferences (RFC 7240: a comma
/// separated list of `token[=value][; parameter]`, the value possibly quoted). Anything else, an
/// unknown value included, leaves the search strict.
fn prefers_lenient(headers: &HeaderMap) -> bool {
    headers
        .get_all("prefer")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .filter_map(|preference| preference.split(';').next()?.split_once('='))
        .any(|(name, value)| {
            name.trim().eq_ignore_ascii_case("handling")
                && value
                    .trim()
                    .trim_matches('"')
                    .eq_ignore_ascii_case("lenient")
        })
}

pub(crate) fn stamp_sdc(app: &AppState, headers: &HeaderMap, args: &mut Value) {
    if app.config.sdc_archiver {
        args["_sdcArchiver"] = json!(true);
    }
    if let Ok(scopes) = crate::auth::CALLER_SCOPES.try_with(|scopes| json!(**scopes)) {
        args["_readScopes"] = scopes;
    } else if crate::auth::enforced(app, headers, None) {
        args["_readScopes"] =
            json!(crate::auth::token_scopes(app, headers, None).unwrap_or_default());
    }
}

fn archiver_read(app: &AppState, resource_type: &str) -> Option<Response> {
    if app.config.sdc_archiver && resource_type == "QuestionnaireResponse" {
        Some(outcome(
            StatusCode::FORBIDDEN,
            "forbidden",
            "form archiver does not read QuestionnaireResponse",
        ))
    } else {
        None
    }
}

fn authorize(
    app: &AppState,
    headers: &HeaderMap,
    query: Option<&str>,
    method: &str,
    resource_type: &str,
    patient: Option<&str>,
) -> Option<Response> {
    crate::auth::check(app, headers, query, method, resource_type, "", patient)
}

/// The resource in a body, sent as JSON or as XML. XML is known by its first character: a body
/// that starts with `<` is not JSON.
fn parse_body(app: &AppState, bytes: &[u8]) -> Result<Value, Response> {
    if bytes.is_empty() {
        return Err(outcome(
            StatusCode::BAD_REQUEST,
            "invalid",
            "request body is required",
        ));
    }
    let start = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    if start.trim_ascii_start().first() == Some(&b'<') {
        let catalog = app.catalog.read().expect("catalog");
        return std::str::from_utf8(start)
            .map_err(|err| err.to_string())
            .and_then(|text| crate::xml::to_json(text, catalog.schema()))
            .map_err(|err| {
                let message = format!("invalid XML: {err}");
                outcome(StatusCode::BAD_REQUEST, "invalid", &message)
            });
    }
    serde_json::from_slice(bytes).map_err(|err| {
        outcome(
            StatusCode::BAD_REQUEST,
            "invalid",
            &format!("invalid JSON: {err}"),
        )
    })
}

/// The resource as a request sends it. A `Binary` may be sent as its content alone (R4
/// http.html#binary): a body whose `Content-Type` is not a FHIR format is the content, that type is
/// its `contentType`, and `X-Security-Context` is its `securityContext`. Anything else is the
/// resource in JSON or XML.
fn request_resource(
    app: &AppState,
    resource_type: &str,
    id: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
) -> Result<Value, Response> {
    request_resource_or_raw(app, resource_type, id, headers, body, None).map(|(value, _)| value)
}

/// [`request_resource`]; with `direct`, raw content over that many bytes is left out of the
/// resource, and `true` says so: the commit takes it as it was sent (see [`raw_binary`]).
fn request_resource_or_raw(
    app: &AppState,
    resource_type: &str,
    id: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
    direct: Option<usize>,
) -> Result<(Value, bool), Response> {
    let raw = (resource_type == "Binary")
        .then(|| headers.get(header::CONTENT_TYPE))
        .flatten()
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| {
            let media = media_type(value);
            !media.is_empty() && !is_fhir_media_type(&media)
        });
    let Some(content_type) = raw else {
        return parse_body(app, body).map(|value| (value, false));
    };
    // Stored as base64 it is a third larger. Content the server could not take back as the
    // resource (a `PUT` of what a read returned, a `/sync` mutation) is refused here, so that
    // whatever is created this way can also be sent again as JSON.
    const ROOM: usize = 1024;
    let limit = app.config.max_request_bytes;
    let encoded = body.len().div_ceil(3) * 4;
    if encoded
        .saturating_add(content_type.len())
        .saturating_add(ROOM)
        > limit
    {
        return Err(outcome(
            StatusCode::PAYLOAD_TOO_LARGE,
            "too-costly",
            &format!(
                "the content is {} bytes; as a Binary in JSON (base64) it would be larger than \
                 the {limit} bytes this server accepts",
                body.len()
            ),
        ));
    }
    use base64::Engine as _;
    let mut binary = serde_json::Map::new();
    binary.insert("resourceType".into(), json!("Binary"));
    if let Some(id) = id {
        binary.insert("id".into(), json!(id));
    }
    binary.insert("contentType".into(), json!(content_type));
    if let Some(context) = headers
        .get("x-security-context")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        binary.insert("securityContext".into(), json!({"reference": context}));
    }
    let left_out = direct.is_some_and(|limit| body.len() > limit);
    if !body.is_empty() && !left_out {
        binary.insert(
            "data".into(),
            json!(base64::engine::general_purpose::STANDARD.encode(body)),
        );
    }
    Ok((Value::Object(binary), left_out))
}

/// The inline limit of the object store that raw `Binary` content may go to as it was sent: one
/// is set, and this server commits and runs the hook that moves content there.
fn raw_binary(app: &AppState) -> Option<usize> {
    app.config
        .objects
        .as_ref()
        .filter(|_| !app.db.is_read_only() && app.db.has_before_commit())
        .map(|objects| objects.inline_limit())
}

/// `work`, whose commit takes `body` as the content of the `Binary` it writes.
async fn with_raw_body<T>(raw: Option<&Bytes>, work: impl std::future::Future<Output = T>) -> T {
    match raw {
        Some(body) => RAW_BODY.scope(Arc::new(body.clone()), work).await,
        None => work.await,
    }
}

/// The response's `Binary` with `body` back in it, when the write took `body` as it was sent.
fn with_content(result: RunResult, raw: Option<&Bytes>) -> Value {
    use base64::Engine as _;
    let mut value = result.value;
    if let Some(body) = raw.filter(|body| result.wrote && !body.is_empty()) {
        if value.get("resourceType").and_then(Value::as_str) == Some("Binary")
            && value.get("data").is_none()
        {
            if let Some(object) = value.as_object_mut() {
                object.insert(
                    "data".into(),
                    json!(base64::engine::general_purpose::STANDARD.encode(body)),
                );
            }
        }
    }
    value
}

/// `type/subtype` of a `Content-Type` or of one range of an `Accept`, lower case, with no
/// parameters.
fn media_type(value: &str) -> String {
    value
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

/// The media types a FHIR resource is sent and asked for in (R4 http.html#mime-type), with the
/// plain JSON and XML ones a client may use for them.
fn is_fhir_media_type(media: &str) -> bool {
    matches!(
        media,
        "application/fhir+json"
            | "application/json+fhir"
            | "application/json"
            | "application/fhir+xml"
            | "application/xml+fhir"
            | "application/xml"
            | "text/xml"
            | "application/fhir+turtle"
            | "text/turtle"
    )
}

/// Whether a read of a `Binary` asks for its content rather than the resource (R4
/// http.html#binary): no `_format` asks for a FHIR format, and the `Accept` names a type that is
/// not one. An `Accept` that is missing or is only `*/*` gets the resource, as for any other type.
fn wants_binary_content(
    resource_type: &str,
    headers: &HeaderMap,
    params: &[(String, String)],
) -> bool {
    if resource_type != "Binary" || params.iter().any(|(key, _)| key == "_format") {
        return false;
    }
    let Some(accept) = headers
        .get(header::ACCEPT)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    let mut other = false;
    for range in accept.split(',') {
        let media = media_type(range);
        if media.is_empty() || media == "*/*" {
            continue;
        }
        if is_fhir_media_type(&media) || media.contains("fhir") {
            return false;
        }
        other = true;
    }
    other
}

/// A `Binary`'s content, as its `contentType`, with its `securityContext` in `X-Security-Context`.
fn binary_content(value: Value) -> Response {
    use base64::Engine as _;
    let data = value.get("data").and_then(Value::as_str).unwrap_or("");
    // What the validator lets through: whitespace anywhere, and padding or none.
    const LENIENT: base64::engine::GeneralPurpose = base64::engine::GeneralPurpose::new(
        &base64::alphabet::STANDARD,
        base64::engine::GeneralPurposeConfig::new()
            .with_decode_padding_mode(base64::engine::DecodePaddingMode::Indifferent)
            .with_decode_allow_trailing_bits(true),
    );
    let decoded = if data.bytes().any(|byte| byte.is_ascii_whitespace()) {
        let compact: String = data.chars().filter(|c| !c.is_ascii_whitespace()).collect();
        LENIENT.decode(compact)
    } else {
        LENIENT.decode(data)
    };
    let Ok(bytes) = decoded else {
        return outcome(
            StatusCode::INTERNAL_SERVER_ERROR,
            "exception",
            "this Binary's data is not valid base64, so its content cannot be returned; ask for \
             the resource (Accept: application/fhir+json) instead",
        );
    };
    binary_response(&value, axum::body::Body::from(bytes))
}

/// A read of a `Binary`'s file where an object store is set. The read runs as any read does, with
/// its scope and `securityContext` checks, but leaves content in the store where it is. Content
/// in the store is then a redirect to a signed URL, or the bytes when the store cannot sign one
/// or redirects are off.
async fn binary_file(
    app: &AppState,
    objects: &Arc<refhir_fhir::Objects>,
    path: &str,
    args: Value,
    headers: &HeaderMap,
) -> Response {
    let read = execute_reading(
        &app.db,
        &app.catalog,
        &app.store,
        path,
        args,
        Reads::References,
    )
    .await;
    let value = match read {
        Ok(result) if caller_has(headers, &result.value) => return not_modified(&result.value),
        Ok(result) => result.value,
        Err(err) => return error_response(err),
    };
    let Some(sha256) = refhir_fhir::binary_reference(&value) else {
        return binary_content(value);
    };
    let key = objects.binary_key(&sha256);
    // The store sends the content as a download of the Binary's own type: objects are keyed by
    // their bytes, and another Binary with the same bytes may have stored them as another type.
    if objects.redirects() {
        let content_type = value
            .get("contentType")
            .and_then(Value::as_str)
            .unwrap_or("application/octet-stream");
        if let Some(url) =
            objects
                .store()
                .signed_download(&key, refhir_fhir::BINARY_URL_TTL, content_type)
        {
            return crate::jobs::redirect(&url);
        }
    }
    let store = objects.clone();
    let opened = tokio::task::spawn_blocking(move || store.store().get(&key)).await;
    match opened {
        Ok(Ok(reader)) => binary_response(
            &value,
            axum::body::Body::from_stream(crate::jobs::read_stream(reader)),
        ),
        Ok(Err(err)) => {
            tracing::error!(error = %err, "could not read Binary content from the object store");
            outcome(
                StatusCode::SERVICE_UNAVAILABLE,
                "transient",
                refhir_fhir::UNAVAILABLE,
            )
        }
        Err(_) => outcome(
            StatusCode::INTERNAL_SERVER_ERROR,
            "exception",
            "the read worker stopped",
        ),
    }
}

/// The response for a `Binary`'s content, sent as `body`.
fn binary_response(value: &Value, body: axum::body::Body) -> Response {
    let content_type = value
        .get("contentType")
        .and_then(Value::as_str)
        .and_then(|text| axum::http::HeaderValue::from_str(text).ok())
        .unwrap_or_else(|| axum::http::HeaderValue::from_static("application/octet-stream"));
    let mut response = (StatusCode::OK, body).into_response();
    let headers = response.headers_mut();
    // Whoever may write a Binary chooses its bytes and its type. Served from this origin, an
    // HTML or SVG Binary would run its script with the reader's session, so content is never
    // sniffed into something else, runs in a sandbox with nothing allowed, and a type a browser
    // would render as a page is downloaded instead.
    run_nothing(headers);
    if renders_as_page(content_type.to_str().unwrap_or("")) {
        headers.insert(
            header::CONTENT_DISPOSITION,
            axum::http::HeaderValue::from_static("attachment"),
        );
    }
    headers.insert(header::CONTENT_TYPE, content_type);
    if let Some(etag) = version_etag(value) {
        headers.insert(header::ETAG, etag);
    }
    if let Some(context) = value
        .pointer("/securityContext/reference")
        .and_then(Value::as_str)
        .and_then(|text| axum::http::HeaderValue::from_str(text).ok())
    {
        headers.insert("x-security-context", context);
    }
    response
}

/// Has a browser take the answer for the type it says it is, and run and load nothing in it.
fn run_nothing(headers: &mut HeaderMap) {
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        axum::http::HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        axum::http::HeaderValue::from_static("sandbox; default-src 'none'"),
    );
}

/// Whether a browser shown `content_type` would render it as a page that can run script.
fn renders_as_page(content_type: &str) -> bool {
    let media = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    media.is_empty()
        || media.starts_with("text/html")
        || media.contains("xml")
        || media.contains("javascript")
        || media.contains("ecmascript")
        || media == "text/xsl"
        || media == "multipart/x-mixed-replace"
        || media == "application/pdf"
}

/// The `_format` of a query, as it was sent.
fn format_asked(query: Option<&str>) -> Option<&str> {
    let mut pairs = query?.split('&').filter_map(|pair| pair.split_once('='));
    pairs.find_map(|(name, value)| (name == "_format").then_some(value))
}

/// Whether a request asks for its answer in XML. `_format` is there for clients that cannot set
/// `Accept`, and wins over it.
pub(crate) fn prefers_xml(headers: &HeaderMap, query: Option<&str>) -> bool {
    if let Some(value) = format_asked(query) {
        // The `+` of `application/fhir+xml` is a space in a query, unless it is escaped.
        let value = crate::auth::percent_decode(value).replace(' ', "+");
        return value.contains("fhir+xml")
            || matches!(value.as_str(), "xml" | "application/xml" | "text/xml");
    }
    headers
        .get(header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|accept| {
            let accept = accept.to_ascii_lowercase();
            (accept.contains("fhir+xml")
                || accept.contains("application/xml")
                || accept.contains("text/xml"))
                && !accept.contains("json")
        })
}

fn render(app: &AppState, status: StatusCode, value: Value, xml: bool) -> Response {
    if !xml {
        return fhir_json(status, value);
    }
    let text = {
        let catalog = app.catalog.read().expect("catalog");
        crate::xml::from_json(&value, catalog.schema())
    };
    let mut response = (status, text).into_response();
    mark_as_xml(response.headers_mut());
    response
}

/// Says that an answer is FHIR XML. A browser shows the narratives in one as the markup they are,
/// so it is told to run nothing.
fn mark_as_xml(headers: &mut HeaderMap) {
    headers.insert(
        header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("application/fhir+xml"),
    );
    run_nothing(headers);
}

/// Writes errors in XML for whoever asks for XML. They are made in many places, and some before a
/// handler runs (no token, too many requests, a body that is too large), so this is around them all.
async fn errors_as_asked(
    State(app): State<AppState>,
    request: Request<Body>,
    next: Next,
) -> Response {
    let xml = prefers_xml(request.headers(), request.uri().query());
    let response = next.run(request).await;
    error_as_asked(response, xml, Some(&app.catalog)).await
}

/// `response`, in XML when `xml` asks for that and it is an `OperationOutcome`. The catalog is that
/// of the server that answers; what answers outside of every server has none.
pub(crate) async fn error_as_asked(
    response: Response,
    xml: bool,
    catalog: Option<&RwLock<Catalog>>,
) -> Response {
    let status = response.status();
    let content_type = response.headers().get(header::CONTENT_TYPE);
    let is_json = content_type.is_some_and(|it| {
        [FHIR_JSON, "application/json"]
            .iter()
            .any(|json| it.as_bytes().starts_with(json.as_bytes()))
    });
    if !xml || !is_json || !(status.is_client_error() || status.is_server_error()) {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let bytes = axum::body::to_bytes(body, usize::MAX)
        .await
        .unwrap_or_default();
    // Not the error of something else, such as OAuth, or the answer to a HEAD, which has no body.
    let outcome = serde_json::from_slice::<Value>(&bytes)
        .ok()
        .filter(|value| value["resourceType"] == "OperationOutcome");
    let Some(outcome) = outcome else {
        return Response::from_parts(parts, Body::from(bytes));
    };
    let text = match catalog {
        Some(catalog) => {
            let catalog = catalog.read().expect("catalog");
            crate::xml::from_json(&outcome, catalog.schema())
        }
        None => crate::xml::from_json(&outcome, &refhir_validate::Schema::from_definitions(&[])),
    };
    parts.headers.remove(header::CONTENT_LENGTH);
    mark_as_xml(&mut parts.headers);
    Response::from_parts(parts, Body::from(text))
}

fn resource_response(
    app: &AppState,
    status: StatusCode,
    value: Value,
    location: Option<String>,
    xml: bool,
) -> Response {
    let etag = version_etag(&value);
    let mut response = render(app, status, value, xml);
    let headers = response.headers_mut();
    if let Some(location) = location.and_then(|value| value.parse().ok()) {
        headers.insert(header::LOCATION, location);
    }
    if let Some(etag) = etag {
        headers.insert(header::ETAG, etag);
    }
    response
}

const FHIR_JSON: &str = "application/fhir+json";

pub fn fhir_json_public(status: StatusCode, value: Value) -> Response {
    fhir_json(status, value)
}

fn fhir_json(status: StatusCode, value: Value) -> Response {
    (status, [(header::CONTENT_TYPE, FHIR_JSON)], Json(value)).into_response()
}

pub(crate) fn error_response(err: RunError) -> Response {
    if let RunError::Fhir(FhirError::Outcome(value)) = &err {
        tracing::warn!(diagnostics = %value, "fhir operation failed");
        return fhir_json(StatusCode::BAD_REQUEST, value.clone());
    }
    if let RunError::Fhir(FhirError::Unprocessable(value)) = &err {
        tracing::warn!(diagnostics = %value, "fhir operation failed");
        return fhir_json(StatusCode::UNPROCESSABLE_ENTITY, value.clone());
    }
    if let RunError::Fhir(FhirError::MethodNotAllowed(message)) = &err {
        tracing::warn!(diagnostics = %message, "fhir operation failed");
        let mut response = outcome(StatusCode::METHOD_NOT_ALLOWED, "not-supported", message);
        // RFC 9110 requires an Allow header on a 405. These are the methods that act on an
        // existing instance; creating one with a chosen id is not among them.
        response.headers_mut().insert(
            header::ALLOW,
            axum::http::HeaderValue::from_static("GET, HEAD, PATCH, DELETE"),
        );
        return response;
    }
    let (status, code, diagnostics) = match &err {
        RunError::Commit(CommitError::Unavailable(message))
        | RunError::Fhir(FhirError::Unavailable(message)) => {
            tracing::warn!(status = 503, code = "transient", diagnostics = %message, "fhir operation failed");
            return overloaded_response(message);
        }
        RunError::Commit(CommitError::Occ(_)) => {
            tracing::warn!(
                status = 503,
                code = "transient",
                diagnostics = OCC_EXHAUSTED,
                "fhir operation failed"
            );
            return overloaded_response(OCC_EXHAUSTED);
        }
        RunError::Commit(CommitError::ReadOnly) => {
            return crate::cluster::read_only_response(crate::cluster::READ_ONLY_MESSAGE)
        }
        RunError::Fhir(FhirError::Storage(detail)) => {
            return internal_error(detail, STORAGE_FAILED);
        }
        RunError::Commit(other) => {
            return internal_error(&other.to_string(), &other.client_message())
        }
        RunError::Fhir(fhir) => (fhir_status(fhir), outcome_code(fhir), fhir.to_string()),
    };
    tracing::warn!(
        status = status.as_u16(),
        code,
        diagnostics = %diagnostics,
        "fhir operation failed"
    );
    outcome(status, code, &diagnostics)
}

/// A 500 that names the request and not the storage error, which is logged.
fn internal_error(detail: &str, shown: &str) -> Response {
    outcome(
        StatusCode::INTERNAL_SERVER_ERROR,
        "exception",
        &hidden_detail(detail, shown),
    )
}

/// The HTTP status `error_response` answers with.
pub(crate) fn run_error_status(err: &RunError) -> StatusCode {
    match err {
        RunError::Fhir(fhir) => fhir_status(fhir),
        RunError::Commit(
            CommitError::Occ(_) | CommitError::ReadOnly | CommitError::Unavailable(_),
        ) => StatusCode::SERVICE_UNAVAILABLE,
        RunError::Commit(_) => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

/// Diagnostics for a storage failure. The database's own message, which can name its tables and
/// hold row values, goes to the log only.
pub(crate) const STORAGE_FAILED: &str = "The database failed. The server log has the details.";

/// Diagnostics for a write that lost every OCC retry to other writes.
pub(crate) const OCC_EXHAUSTED: &str =
    "OCC retries exhausted under write contention. Retry the request.";

/// Seconds a client waits before it retries a write shed for contention.
pub(crate) const OCC_RETRY_AFTER_SECS: u64 = 1;

/// A 503 `transient` with `Retry-After`: the server shed the request and a retry can succeed.
pub(crate) fn overloaded_response(diagnostics: &str) -> Response {
    let mut response = outcome(StatusCode::SERVICE_UNAVAILABLE, "transient", diagnostics);
    response.headers_mut().insert(
        header::RETRY_AFTER,
        axum::http::HeaderValue::from(OCC_RETRY_AFTER_SECS),
    );
    response
}

fn other_read_only() -> String {
    crate::cluster::READ_ONLY_MESSAGE.to_string()
}

pub(crate) fn outcome_value(err: &RunError) -> Value {
    if let RunError::Fhir(FhirError::Outcome(value) | FhirError::Unprocessable(value)) = err {
        return value.clone();
    }
    let (code, diagnostics) = match err {
        RunError::Fhir(FhirError::Storage(detail)) => {
            ("exception", hidden_detail(detail, STORAGE_FAILED))
        }
        RunError::Fhir(fhir) => (outcome_code(fhir), fhir.to_string()),
        RunError::Commit(CommitError::Occ(_)) => ("transient", OCC_EXHAUSTED.into()),
        RunError::Commit(CommitError::ReadOnly) => ("transient", other_read_only()),
        RunError::Commit(CommitError::Unavailable(message)) => ("transient", message.clone()),
        RunError::Commit(other) => (
            "exception",
            hidden_detail(&other.to_string(), &other.client_message()),
        ),
    };
    outcome_json(code, &diagnostics)
}

/// Log a storage error and give back what a client is told in its place.
fn hidden_detail(detail: &str, shown: &str) -> String {
    let request = crate::governance::current().map(|scope| scope.request_id.clone());
    tracing::error!(request_id = request.as_deref(), diagnostics = %detail, "fhir operation failed");
    match request {
        Some(id) => format!("{shown} (request {id})"),
        None => shown.to_string(),
    }
}

/// An `OperationOutcome` of one error: what every refusal the server writes itself looks like.
pub(crate) fn outcome_json(code: &str, diagnostics: &str) -> Value {
    json!({
        "resourceType": "OperationOutcome",
        "issue": [{
            "severity": "error",
            "code": code,
            "diagnostics": diagnostics
        }]
    })
}

fn outcome(status: StatusCode, code: &str, diagnostics: &str) -> Response {
    fhir_json(status, outcome_json(code, diagnostics))
}

pub(crate) fn outcome_response(status: StatusCode, code: &str, diagnostics: &str) -> Response {
    outcome(status, code, diagnostics)
}

fn fhir_status(err: &FhirError) -> StatusCode {
    match err {
        FhirError::NotFound(_) | FhirError::UnknownResource(_) => StatusCode::NOT_FOUND,
        FhirError::Gone(_) => StatusCode::GONE,
        FhirError::Conflict(_) => StatusCode::CONFLICT,
        FhirError::Precondition(_) => StatusCode::PRECONDITION_FAILED,
        FhirError::Storage(_) => StatusCode::INTERNAL_SERVER_ERROR,
        FhirError::Unavailable(_) => StatusCode::SERVICE_UNAVAILABLE,
        FhirError::Forbidden(_) => StatusCode::FORBIDDEN,
        FhirError::Unprocessable(_) => StatusCode::UNPROCESSABLE_ENTITY,
        FhirError::MethodNotAllowed(_) => StatusCode::METHOD_NOT_ALLOWED,
        FhirError::Invalid(_) | FhirError::Outcome(_) | FhirError::Unsupported(_) => {
            StatusCode::BAD_REQUEST
        }
    }
}

#[cfg(test)]
mod query_redaction {
    use super::redact_query;

    #[test]
    fn access_token_is_not_logged() {
        assert_eq!(
            redact_query(Some("active=true&access_token=secret")).as_deref(),
            Some("active=true&access_token=REDACTED")
        );
        assert_eq!(
            redact_query(Some("active=true")).as_deref(),
            Some("active=true")
        );
        assert_eq!(redact_query(None), None);
    }
}
