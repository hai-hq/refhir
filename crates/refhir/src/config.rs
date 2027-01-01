//! Optional `refhir.toml` — CLI flags override file values when both are set.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use refhir_server::{ClientRate, GovernanceConfig, QuotaLimits};
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize, Default)]
pub struct FileConfig {
    #[serde(default)]
    pub fhir: FhirSection,
    #[serde(default)]
    pub server: ServerSection,
    #[serde(default)]
    pub database: DatabaseSection,
    #[serde(default)]
    pub conformance: ConformanceSection,
    #[serde(default)]
    pub smart: SmartSection,
    #[serde(default)]
    pub health_cards: HealthCardsSection,
    #[serde(default)]
    pub export: ExportSection,
    #[serde(default)]
    pub objects: ObjectsSection,
    #[serde(default)]
    pub terminology: TerminologySection,
    #[serde(default)]
    pub features: FeaturesSection,
    #[serde(default)]
    pub subscriptions: SubscriptionsSection,
    /// Present means on: a section with numbers in it that is not switched on would leave an
    /// operator believing they are protected.
    pub rate_limit: Option<RateLimitSection>,
    pub quota: Option<QuotaSection>,
    pub audit: Option<AuditSection>,
    pub request_log: Option<RequestLogSection>,
    pub metering: Option<MeteringSection>,
    /// Changes to the built-in de-identification policy: what the de-identified view hides.
    pub deidentify: Option<refhir_fhir::PolicyOverride>,
    #[serde(default)]
    pub mcp: McpSection,
    #[serde(default)]
    pub search: SearchSection,
    #[serde(default)]
    pub events: EventsSection,
    #[serde(default)]
    pub transaction: TransactionSection,
    /// Sections nothing here reads. A misspelt `[rate_limt]` would otherwise leave the server
    /// without the limit its operator thinks it has, so they are named at start-up.
    #[serde(flatten)]
    pub unknown: BTreeMap<String, toml::Value>,
    #[serde(default)]
    pub cluster: ClusterSection,
    #[serde(default)]
    pub tenants: TenantsSection,
}

/// Serving every tenant of a shared Postgres database from one process. See `TenantsConfig`.
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct TenantsSection {
    pub serve_all: Option<bool>,
    pub path_prefix: Option<String>,
    pub domain: Option<String>,
    pub public_url: Option<String>,
    pub admin_token: Option<String>,
    pub admin_bind: Option<String>,
    pub connections_per_tenant: Option<usize>,
    pub warm_up: Option<bool>,
    pub delete_grace: Option<String>,
    pub export_on_delete: Option<bool>,
    pub delete_hook: Option<String>,
    pub storage_check_interval: Option<String>,
    pub disk_check_interval: Option<String>,
    pub limits: Option<refhir_server::tenancy::TenantLimits>,
    pub allow_row_security_bypass: Option<bool>,
}

/// How a process that serves every tenant of a shared database is set up (`--all-tenants`).
#[derive(Debug, Clone)]
pub struct TenantsConfig {
    /// Serve every tenant of the database, rather than one (`--tenant`) or a classic database.
    pub serve_all: bool,
    /// `/t/{tenant}/…`; `None` turns path routing off.
    pub path_prefix: Option<String>,
    /// `{tenant}.{domain}`; `None` turns host routing off.
    pub domain: Option<String>,
    /// Each tenant's address, with `{tenant}` in it, or the base the path prefix is added to.
    /// Falls back to `--public-url`.
    pub public_url: Option<String>,
    /// The bearer token of the admin API (`REFHIR_ADMIN_TOKEN`).
    pub admin_token: Option<String>,
    /// A listener of its own for the admin API and the probes.
    pub admin_bind: Option<String>,
    /// Connections of the pool one tenant may hold at once; `None` is half the pool.
    pub connections_per_tenant: Option<usize>,
    /// Whether a primary makes the packages and catalogs a new tenant starts from when it starts,
    /// by making a tenant of its own for the purpose and removing it again.
    pub warm_up: bool,
    /// How long a deleted tenant's rows are kept, and it can be restored.
    pub delete_grace: std::time::Duration,
    /// Whether a tenant's resources are written out when it is deleted.
    pub export_on_delete: bool,
    /// A URL told (`POST`) when a tenant is deleted.
    pub delete_hook: Option<String>,
    /// How often each tenant's storage is measured.
    pub storage_check_interval: std::time::Duration,
    /// How often each tenant's disk is measured in the background. `None`: only when a tenant is
    /// asked for (`GET /admin/tenants/{name}`).
    pub disk_check_interval: Option<std::time::Duration>,
    /// The limits of a tenant that sets none of its own.
    pub limits: refhir_server::tenancy::TenantLimits,
    /// Whether to serve every tenant as a role that row-level security does not bind (a
    /// superuser, or one with BYPASSRLS). Off, such a host refuses to start.
    pub allow_row_security_bypass: bool,
}

impl Default for TenantsConfig {
    fn default() -> Self {
        Self {
            serve_all: false,
            path_prefix: Some(refhir_server::tenancy::DEFAULT_PATH_PREFIX.to_string()),
            domain: None,
            public_url: None,
            admin_token: None,
            admin_bind: None,
            connections_per_tenant: None,
            warm_up: true,
            delete_grace: std::time::Duration::from_secs(7 * 86_400),
            export_on_delete: true,
            delete_hook: None,
            storage_check_interval: std::time::Duration::from_secs(300),
            disk_check_interval: None,
            limits: Default::default(),
            allow_row_security_bypass: false,
        }
    }
}

impl TenantsConfig {
    fn apply_file(&mut self, file: &TenantsSection) -> Result<(), String> {
        use refhir_server::tenancy::admin::parse_duration;
        if let Some(on) = file.serve_all {
            self.serve_all = on;
        }
        if let Some(prefix) = &file.path_prefix {
            // An empty prefix turns path routing off.
            self.path_prefix = (!prefix.is_empty()).then(|| prefix.clone());
        }
        if let Some(domain) = &file.domain {
            self.domain = (!domain.is_empty()).then(|| domain.clone());
        }
        if file.public_url.is_some() {
            self.public_url = file.public_url.clone();
        }
        if file.admin_token.is_some() {
            self.admin_token = file.admin_token.clone();
        }
        if file.admin_bind.is_some() {
            self.admin_bind = file.admin_bind.clone();
        }
        if let Some(share) = file.connections_per_tenant {
            if share == 0 {
                return Err("tenants.connections_per_tenant must be a positive number".into());
            }
            self.connections_per_tenant = Some(share);
        }
        if let Some(on) = file.warm_up {
            self.warm_up = on;
        }
        if let Some(on) = file.allow_row_security_bypass {
            self.allow_row_security_bypass = on;
        }
        if let Some(grace) = &file.delete_grace {
            self.delete_grace =
                parse_duration(grace).map_err(|err| format!("tenants.delete_grace: {err}"))?;
        }
        if let Some(export) = file.export_on_delete {
            self.export_on_delete = export;
        }
        if file.delete_hook.is_some() {
            self.delete_hook = file.delete_hook.clone();
        }
        if let Some(every) = &file.storage_check_interval {
            let every = parse_duration(every)
                .map_err(|err| format!("tenants.storage_check_interval: {err}"))?;
            if every.is_zero() {
                return Err("tenants.storage_check_interval must be longer than 0".into());
            }
            self.storage_check_interval = every;
        }
        if let Some(every) = &file.disk_check_interval {
            let every = parse_duration(every)
                .map_err(|err| format!("tenants.disk_check_interval: {err}"))?;
            if every.is_zero() {
                return Err(
                    "tenants.disk_check_interval must be longer than 0: leave it out to measure a \
                     tenant's disk only when it is asked for"
                        .into(),
                );
            }
            self.disk_check_interval = Some(every);
        }
        if let Some(limits) = &file.limits {
            limits
                .validate()
                .map_err(|err| format!("[tenants.limits]: {err}"))?;
            self.limits = limits.clone();
        }
        Ok(())
    }
}

/// Running several processes against one database. See `Role`.
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct ClusterSection {
    /// `primary` (default), `standby`, or `replica`.
    pub role: Option<String>,
    /// Where a replica sends writes and reads that need a newer snapshot than it has.
    pub primary_url: Option<String>,
    /// A Postgres hot standby that a replica reads documents, indexes, and the watermark from.
    pub postgres_read_url: Option<String>,
    /// How often, in milliseconds, a replica with a read URL checks the standby's watermark.
    pub postgres_read_poll_ms: Option<u64>,
    /// Most Postgres connections to open (default 8). On SQLite, the read connections opened
    /// next to the one writer (default: the CPU count, at least 4 and at most 16).
    pub db_pool: Option<usize>,
    /// How replicas hear of commits: `database` (default) or `primary`.
    pub commit_bus: Option<String>,
}

/// How a replica hears of the primary's commits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CommitBusKind {
    /// Postgres `NOTIFY`, then a read of the log.
    #[default]
    Database,
    /// A note for each commit from the primary over one WebSocket.
    Primary,
}

impl CommitBusKind {
    pub fn parse(text: &str) -> Result<Self, String> {
        match text.trim().to_ascii_lowercase().as_str() {
            "database" => Ok(Self::Database),
            "primary" => Ok(Self::Primary),
            other => Err(format!(
                "unknown commit_bus `{other}`: use database or primary"
            )),
        }
    }
}

/// What this process does in a deployment with more than one process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// The one process that writes. Refuses to start while another primary holds the lease.
    Primary,
    /// Waits for the lease and becomes the primary when the current one is gone.
    Standby,
    /// Serves reads from the database the primary writes; sends everything else to it.
    Replica,
}

impl Role {
    pub fn parse(text: &str) -> Result<Self, String> {
        match text.trim().to_ascii_lowercase().as_str() {
            "primary" => Ok(Role::Primary),
            "standby" => Ok(Role::Standby),
            "replica" => Ok(Role::Replica),
            other => Err(format!(
                "unknown role `{other}`: use primary, standby or replica"
            )),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Role::Primary => "primary",
            Role::Standby => "standby",
            Role::Replica => "replica",
        }
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct ServerSection {
    pub bind: Option<String>,
    pub public_url: Option<String>,
    /// Reverse proxies in front of this server. See `[server] trusted_proxy_hops` in
    /// `refhir.toml.example`.
    pub trusted_proxy_hops: Option<u8>,
    /// The networks those proxies connect from, such as `["10.0.0.0/8"]`. See
    /// `[server] trusted_proxy_peers` in `refhir.toml.example`.
    pub trusted_proxy_peers: Option<Vec<String>>,
    /// How many matches a search returns on a page when it names no `_count`. 0 returns them all.
    /// See `[server] default_page_size` in `refhir.toml.example`.
    pub default_page_size: Option<usize>,
    /// The largest request body (or `/sync` message) the server takes, in bytes. See
    /// `[server] max_request_bytes` in `refhir.toml.example`.
    pub max_request_bytes: Option<usize>,
    /// The most assumptions one write may carry. See `[server] max_assumptions` in
    /// `refhir.toml.example`.
    pub max_assumptions: Option<usize>,
    /// The most entries one transaction or batch Bundle may hold. See `[server]
    /// max_bundle_entries` in `refhir.toml.example`.
    pub max_bundle_entries: Option<usize>,
    /// Serve without SMART on an address other than loopback. See `[server]
    /// allow_unauthenticated` in `refhir.toml.example`.
    pub allow_unauthenticated: Option<bool>,
    /// The secrets a gateway in front sends, any one of which a request needs. See `[server]
    /// gateway_tokens` in `refhir.toml.example`.
    pub gateway_tokens: Option<Vec<String>>,
    /// The most threads that run blocking work at once. See `[server] max_blocking_threads` in
    /// `refhir.toml.example`.
    pub max_blocking_threads: Option<usize>,
    /// How long an idle blocking thread waits for work before it stops.
    pub blocking_keep_alive_seconds: Option<u64>,
    /// The most requests answered at once; 0 is no limit. See `[server] max_requests_in_flight`
    /// in `refhir.toml.example`.
    pub max_requests_in_flight: Option<usize>,
    /// The most commits in progress at once; 0 is no limit.
    pub max_commits_in_progress: Option<usize>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct DatabaseSection {
    /// `sqlite` (default), `memory`, or `postgres`.
    pub kind: Option<String>,
    pub sqlite_path: Option<String>,
    pub postgres_url: Option<String>,
    /// The tenant this process serves, in a Postgres database that many tenants share. Created
    /// with `refhir tenant create`.
    pub tenant: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct FhirSection {
    /// Bundled core for this release (`r4` today). Future: `r5`.
    pub version: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct ConformanceSection {
    /// Optional implementation guides for `[fhir].version`, installed after release defaults.
    pub packages: Option<Vec<String>>,
    pub reference_policy: Option<String>,
    /// Let `PUT [type]/[id]` create a resource under an id the client names. Off by default: the
    /// server assigns ids and a PUT to an unknown id is a 405.
    pub update_as_create: Option<bool>,
    pub package_registry: Option<String>,
    pub package_cache: Option<String>,
    /// A file made by `refhir package-bundle`: the release's packages, prepared ahead of time, for
    /// a first start to install instead of downloading them. Found beside the binary when unset.
    pub package_bundle: Option<String>,
    /// Whether the server may download packages (from `package_registry`). Off unless set: the
    /// release's packages come from the prepared file.
    pub package_download: Option<bool>,
}

/// SMART Health Cards. The server issues them when it has a key to sign them with.
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct HealthCardsSection {
    /// A PEM file holding the signing key: an unencrypted PKCS#8 private key on P-256.
    /// `REFHIR_HEALTH_CARDS_KEY_FILE` sets it too.
    pub key_file: Option<String>,
    /// The address cards name as their issuer (`iss`), where the key set is published at
    /// `[issuer]/.well-known/jwks.json`. Without it, it is `[public_url]/health-cards`.
    /// `REFHIR_HEALTH_CARDS_ISSUER` sets it too.
    pub issuer: Option<String>,
    /// A JWKS file of public keys the key set also holds: keys that signed cards and were
    /// replaced. `REFHIR_HEALTH_CARDS_EXTRA_KEYS_FILE` sets it too.
    pub extra_keys_file: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct SmartSection {
    pub enabled: Option<bool>,
    pub patient: Option<String>,
    pub encounter: Option<String>,
    pub fhir_user: Option<String>,
    pub dcr_token: Option<String>,
    pub confidential_secret: Option<String>,
    /// Accept any username with no credential check. Testing only.
    pub demo_login: Option<bool>,
    /// Store signing keys without `REFHIR_SIGNING_KEY_PASSPHRASE` on a bind other than loopback.
    pub allow_unencrypted_signing_key: Option<bool>,
    /// The scopes the built-in `public` client may be granted; empty turns it off.
    pub public_client_scopes: Option<Vec<String>>,
    /// Sign users in through an OpenID Connect provider.
    pub oidc: Option<OidcSection>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct OidcSection {
    pub issuer: Option<String>,
    pub client_id: Option<String>,
    pub client_secret: Option<String>,
    pub scopes: Option<Vec<String>>,
    pub fhir_user_claim: Option<String>,
    pub redirect_uri: Option<String>,
    /// Only let users whose ID token carries one of these values for each named claim sign in,
    /// e.g. `allowed_claims = { organization_id = ["org_..."] }`.
    pub allowed_claims: Option<std::collections::BTreeMap<String, Vec<String>>>,
    /// Only let users with a verified email in one of these domains sign in.
    pub allowed_email_domains: Option<Vec<String>>,
    /// Bind a person to a FHIR resource by search when the ID token has no `fhir_user_claim`.
    pub fhir_user_lookup: Option<FhirUserLookupSection>,
    /// Use the signed-in user's own `Patient` as the launch patient instead of the picker.
    pub patient_from_fhir_user: Option<bool>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct FhirUserLookupSection {
    /// `Practitioner` (default), `Patient`, `RelatedPerson` or `Person`.
    pub resource_type: Option<String>,
    /// ID token claim to search for: `sub` (default), `email`, or any other claim.
    pub claim: Option<String>,
    /// Search parameter to match it against. Default `identifier`.
    pub search_param: Option<String>,
    /// Identifier system for `system|value`.
    pub system: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct ExportSection {
    pub dir: Option<String>,
}

/// Object storage for export files and large `Binary` content. See `refhir_fhir::Objects`.
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct ObjectsSection {
    /// `local` (default) or `s3`, which is any S3-compatible store.
    pub backend: Option<String>,
    pub endpoint: Option<String>,
    pub region: Option<String>,
    pub bucket: Option<String>,
    pub prefix: Option<String>,
    /// `256KiB`, `1MiB`, or a number of bytes.
    pub binary_inline_limit: Option<ByteSize>,
    pub redirect: Option<bool>,
    pub sweep_interval: Option<String>,
    pub sweep_grace: Option<String>,
}

/// A size as a number of bytes or as text with a unit.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum ByteSize {
    Bytes(u64),
    Text(String),
}

impl ByteSize {
    pub fn bytes(&self) -> Result<u64, String> {
        match self {
            ByteSize::Bytes(bytes) => Ok(*bytes),
            ByteSize::Text(text) => parse_size(text),
        }
    }
}

/// `512`, `256KiB`, `4MiB` or `1GiB`.
pub fn parse_size(text: &str) -> Result<u64, String> {
    let text = text.trim();
    let at = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(at);
    let invalid = || format!("`{text}` is not a size: use a number of bytes, KiB, MiB or GiB");
    let value: u64 = number.parse().map_err(|_| invalid())?;
    let scale: u64 = match unit.trim() {
        "" | "B" => 1,
        "KiB" => 1 << 10,
        "MiB" => 1 << 20,
        "GiB" => 1 << 30,
        _ => return Err(invalid()),
    };
    value.checked_mul(scale).ok_or_else(invalid)
}

/// `[objects]` with `backend = "s3"`, resolved.
#[derive(Debug, Clone)]
pub struct ObjectsConfig {
    pub endpoint: Option<String>,
    pub region: Option<String>,
    pub bucket: String,
    pub options: refhir_fhir::ObjectsOptions,
}

/// The tenant name in object keys of a deployment that has no tenants.
pub const DEFAULT_OBJECTS_TENANT: &str = "default";

impl ObjectsConfig {
    /// The tenant's objects. `None` is a deployment with no tenants.
    pub fn for_tenant(
        &self,
        tenant: Option<&str>,
    ) -> Result<std::sync::Arc<refhir_fhir::Objects>, String> {
        Ok(std::sync::Arc::new(refhir_fhir::Objects::new(
            self.store()?,
            &self.options,
            tenant.unwrap_or(DEFAULT_OBJECTS_TENANT),
        )))
    }

    /// The store, with the keys from the environment.
    pub fn store(&self) -> Result<std::sync::Arc<dyn refhir_fhir::BlobStore>, String> {
        let store = refhir_fhir::S3BlobStore::from_env(
            &self.bucket,
            self.endpoint.as_deref(),
            self.region.as_deref(),
        )
        .map_err(|err| format!("[objects]: {err}"))?;
        Ok(std::sync::Arc::new(store))
    }
}

/// What became of the files of a tenant that is being removed.
pub enum RemovedFiles {
    Removed(usize),
    /// They are still in the store, for this reason.
    Kept(String),
}

/// Deletes what tenant `name` keeps in the object store, for whoever is about to remove its rows.
/// `recorded` is how many files the database says it has there. An error means that some may be
/// left, so the rows must stay: they are how the next attempt knows of the tenant.
pub fn remove_tenant_files(
    objects: Option<&ObjectsConfig>,
    name: &str,
    recorded: u64,
) -> Result<RemovedFiles, String> {
    let Some(objects) = objects else {
        return Ok(match recorded {
            0 => RemovedFiles::Removed(0),
            _ => RemovedFiles::Kept(format!(
                "{recorded} files of tenant `{name}` stay in the object store: [objects] is not \
                 set here"
            )),
        });
    };
    // Without the name in them, the keys do not say which tenant an object is of.
    if !objects.options.prefix.contains("{tenant}") {
        return Ok(RemovedFiles::Kept(format!(
            "the files of tenant `{name}` stay in the object store: objects.prefix has no \
             {{tenant}}, so other tenants may use them"
        )));
    }
    objects
        .for_tenant(Some(name))?
        .remove_all()
        .map(RemovedFiles::Removed)
        .map_err(|err| format!("its files in the object store were not all deleted: {err}"))
}

fn resolve_objects(section: &ObjectsSection) -> Result<Option<ObjectsConfig>, String> {
    let backend = section.backend.as_deref().unwrap_or("local");
    match backend {
        "local" => {
            let s3_only = [
                section.endpoint.is_some(),
                section.region.is_some(),
                section.bucket.is_some(),
                section.prefix.is_some(),
                section.binary_inline_limit.is_some(),
                section.redirect.is_some(),
                section.sweep_interval.is_some(),
                section.sweep_grace.is_some(),
            ];
            if s3_only.contains(&true) {
                return Err(
                    "[objects] has settings for a store, but backend is \"local\": set \
                     backend = \"s3\""
                        .into(),
                );
            }
            Ok(None)
        }
        "s3" => {
            let bucket = section
                .bucket
                .clone()
                .filter(|bucket| !bucket.is_empty())
                .ok_or("[objects] backend = \"s3\" needs a bucket")?;
            let mut options = refhir_fhir::ObjectsOptions::default();
            if let Some(prefix) = &section.prefix {
                options.prefix = prefix.clone();
            }
            if let Some(limit) = &section.binary_inline_limit {
                let bytes = limit
                    .bytes()
                    .map_err(|err| format!("objects.binary_inline_limit: {err}"))?;
                options.binary_inline_limit = usize::try_from(bytes)
                    .map_err(|_| "objects.binary_inline_limit is too large".to_string())?;
            }
            if let Some(redirect) = section.redirect {
                options.redirect = redirect;
            }
            let duration = |name: &str, text: &str| {
                refhir_server::tenancy::admin::parse_duration(text)
                    .map_err(|err| format!("objects.{name}: {err}"))
            };
            if let Some((every, grace)) = options.sweep.as_mut() {
                if let Some(text) = &section.sweep_interval {
                    *every = duration("sweep_interval", text)?;
                }
                if let Some(text) = &section.sweep_grace {
                    *grace = duration("sweep_grace", text)?;
                }
            }
            if options.sweep.is_some_and(|(every, _)| every.is_zero()) {
                options.sweep = None;
            }
            Ok(Some(ObjectsConfig {
                endpoint: section.endpoint.clone(),
                region: section.region.clone(),
                bucket,
                options,
            }))
        }
        other => Err(format!(
            "objects.backend `{other}` is not one ReFHIR knows: use \"local\" or \"s3\""
        )),
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct TerminologySection {
    pub urls: Option<Vec<String>>,
}

/// The MCP endpoint at `/mcp`. See `refhir_server::McpConfig`.
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct McpSection {
    pub enabled: Option<bool>,
    pub writes: Option<bool>,
    pub write_types: Option<Vec<String>>,
    pub require_basis: Option<bool>,
    pub approval: Option<bool>,
    pub max_sessions: Option<usize>,
    pub max_sessions_per_caller: Option<usize>,
    pub max_watches: Option<usize>,
    pub session_idle_seconds: Option<u64>,
}

/// What other systems can follow. See `refhir_server::EventsConfig`.
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct EventsSection {
    pub feed_endpoint: Option<bool>,
    pub sink: Option<String>,
    pub view: Option<String>,
}

/// The most one API transaction may read and write. `0` is no limit.
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct TransactionSection {
    pub max_rows_read: Option<usize>,
    pub max_bytes_read: Option<usize>,
    pub max_read_ranges: Option<usize>,
    pub max_writes: Option<usize>,
}

/// How search reads the index, and where searches are answered. See `refhir_server::SearchConfig`.
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct SearchSection {
    /// Write word and trigram rows, and read them for `_text`, `_content`, and `:contains`.
    pub text_rows: Option<bool>,
    pub backend: Option<String>,
    pub route: Option<Vec<String>>,
    pub max_lag: Option<String>,
    pub tantivy: Option<TantivySection>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct TantivySection {
    pub dir: Option<String>,
    pub serve: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct FeaturesSection {
    pub trace_engine: Option<bool>,
    pub sdc_archiver: Option<bool>,
    /// `[features] subscription_private_endpoints` in `refhir.toml.example`.
    pub subscription_private_endpoints: Option<bool>,
    /// `[features] subscription_allowed_endpoints` in `refhir.toml.example`.
    pub subscription_allowed_endpoints: Option<Vec<String>>,
}

/// `[subscriptions]`: how a failed rest-hook notification is tried again.
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct SubscriptionsSection {
    pub retry_attempts: Option<u8>,
    pub retry_backoff_ms: Option<u64>,
    pub retry_max_backoff_ms: Option<u64>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct RateLimitSection {
    pub enabled: Option<bool>,
    pub requests_per_second: Option<f64>,
    pub burst: Option<u32>,
    pub anonymous_requests_per_second: Option<f64>,
    pub anonymous_burst: Option<u32>,
    pub auth_failures_per_minute: Option<u32>,
    pub max_sync_connections: Option<u32>,
    pub max_live_queries: Option<u32>,
    pub servers: Option<u32>,
    pub cost: Option<CostSection>,
    #[serde(default)]
    pub clients: BTreeMap<String, ClientRateSection>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct CostSection {
    pub read: Option<u32>,
    pub search: Option<u32>,
    pub write: Option<u32>,
    pub bundle: Option<u32>,
    pub operation: Option<u32>,
    pub export: Option<u32>,
    pub sync: Option<u32>,
    pub auth: Option<u32>,
    pub discovery: Option<u32>,
    pub admin: Option<u32>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct ClientRateSection {
    pub requests_per_second: Option<f64>,
    pub burst: Option<u32>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct QuotaLimitsSection {
    pub requests_per_day: Option<u64>,
    pub writes_per_day: Option<u64>,
    pub bytes_per_day: Option<u64>,
    pub requests_per_month: Option<u64>,
    pub writes_per_month: Option<u64>,
    pub bytes_per_month: Option<u64>,
}

impl From<&QuotaLimitsSection> for QuotaLimits {
    fn from(section: &QuotaLimitsSection) -> Self {
        QuotaLimits {
            requests_per_day: section.requests_per_day,
            writes_per_day: section.writes_per_day,
            bytes_per_day: section.bytes_per_day,
            requests_per_month: section.requests_per_month,
            writes_per_month: section.writes_per_month,
            bytes_per_month: section.bytes_per_month,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct QuotaSection {
    pub enabled: Option<bool>,
    pub requests_per_day: Option<u64>,
    pub writes_per_day: Option<u64>,
    pub bytes_per_day: Option<u64>,
    pub requests_per_month: Option<u64>,
    pub writes_per_month: Option<u64>,
    pub bytes_per_month: Option<u64>,
    /// How often the totals are reread from the database, to see other servers' counts.
    pub refresh_seconds: Option<u64>,
    #[serde(default)]
    pub clients: BTreeMap<String, QuotaLimitsSection>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct AuditSection {
    pub enabled: Option<bool>,
    pub reads: Option<bool>,
    pub include_query: Option<bool>,
    pub retention_days: Option<u32>,
    pub unattributed_per_second: Option<f64>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct RequestLogSection {
    pub enabled: Option<bool>,
    pub store: Option<bool>,
    pub retention_hours: Option<u32>,
    pub refused_per_second: Option<f64>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct MeteringSection {
    pub enabled: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FhirRelease {
    R4,
}

/// FHIR release defaults plus optional `[conformance].packages` / `--package` IGs.
#[derive(Debug, Clone)]
pub enum PackagePlan {
    Bundled(FhirRelease, Vec<String>),
}

fn no_limit_at_zero(value: usize) -> usize {
    if value == 0 {
        usize::MAX
    } else {
        value
    }
}

/// Requests in flight for each database connection, unless `max_requests_in_flight` says.
pub const REQUESTS_PER_CONNECTION: usize = 8;

/// Commits in progress for each database connection, unless `max_commits_in_progress` says.
pub const COMMITS_PER_CONNECTION: usize = 32;

/// Tokio's own default cap on blocking threads.
pub const DEFAULT_MAX_BLOCKING_THREADS: usize = 512;
/// Longer than Tokio's 10 s, so a pause between bursts does not end the threads.
pub const DEFAULT_BLOCKING_KEEP_ALIVE: Duration = Duration::from_secs(60);

/// Resolved settings used to start the server (file + env + CLI).
#[derive(Debug, Clone)]
pub struct ResolvedConfig {
    pub sqlite: Option<String>,
    pub memory: bool,
    pub postgres: Option<String>,
    pub packages: PackagePlan,
    pub bind: String,
    pub references: String,
    pub update_as_create: bool,
    /// `[search] text_rows`.
    pub text_rows: bool,
    pub auth: bool,
    pub public_url: Option<String>,
    pub smart_patient: Option<String>,
    pub smart_encounter: Option<String>,
    pub smart_fhir_user: Option<String>,
    pub smart_dcr_token: Option<String>,
    pub smart_confidential_secret: Option<String>,
    pub smart_public_client_scopes: Option<Vec<String>>,
    pub smart_demo_login: bool,
    /// The PEM file with the key that signs SMART Health Cards; `None` issues none.
    pub health_cards_key_file: Option<String>,
    /// What cards name as `iss` instead of `[public_url]/health-cards`.
    pub health_cards_issuer: Option<String>,
    /// A JWKS file of retired public keys that the card key set keeps publishing.
    pub health_cards_extra_keys_file: Option<String>,
    pub oidc: Option<refhir_server::OidcConfig>,
    pub export_dir: String,
    /// `[objects]` with an S3-compatible store; `None` is the local directory and inline `Binary`.
    pub objects: Option<ObjectsConfig>,
    pub terminology_urls: Vec<String>,
    pub trace_engine: bool,
    pub sdc_archiver: bool,
    /// Whether a Subscription's rest-hook may send to a loopback or private address.
    pub subscription_private_endpoints: bool,
    /// The origins a rest-hook may send to though they are at such an address.
    pub subscription_allowed_endpoints: Vec<refhir_server::HookOrigin>,
    /// How a failed rest-hook notification is tried again.
    pub subscription_retry: refhir_server::HookRetry,
    /// Matches on the page of a search that names no `_count`; 0 is every match.
    pub default_page_size: usize,
    /// The largest request body, or `/sync` message, in bytes; above it the answer is a 413.
    pub max_request_bytes: usize,
    /// The most assumptions one write may carry; 0 refuses any.
    pub max_assumptions: usize,
    /// Start without SMART on an address other than loopback, where a gateway in front decides
    /// who gets through.
    pub allow_unauthenticated: bool,
    /// The secrets of the gateway in front: a request without one of them is refused.
    pub gateway_tokens: Option<refhir_server::GatewayTokens>,
    /// Store signing keys in the database without a passphrase on a bind other than loopback.
    pub allow_unencrypted_signing_key: bool,
    /// The cap on the runtime's blocking threads.
    pub max_blocking_threads: usize,
    /// How long an idle blocking thread is kept.
    pub blocking_keep_alive: Duration,
    /// The most requests answered at once: `None` is [`REQUESTS_PER_CONNECTION`] for each
    /// connection of the pool, `Some(0)` is no limit.
    pub max_requests_in_flight: Option<usize>,
    /// The most commits in progress at once: `None` is [`COMMITS_PER_CONNECTION`] for each
    /// connection of the pool, `Some(0)` is no limit.
    pub max_commits_in_progress: Option<usize>,
    /// Observing by default: usage, the request log and the audit trail are on, and nothing is
    /// limited until an operator sizes a limit for their traffic.
    pub governance: GovernanceConfig,
    pub role: Role,
    pub primary_url: Option<String>,
    /// See [`ClusterSection::postgres_read_url`].
    pub postgres_read: Option<String>,
    /// See [`ClusterSection::postgres_read_poll_ms`].
    pub postgres_read_poll: Duration,
    /// Database connections to open at most; `None` means the default.
    pub db_pool: Option<usize>,
    pub commit_bus: CommitBusKind,
    /// What every process of the cluster presents to join the commit stream.
    pub cluster_secret: Option<String>,
    /// The tenant this process serves, in a Postgres database that many tenants share; `None` is a
    /// database that holds one deployment.
    pub tenant: Option<String>,
    /// Serving every tenant of a shared database from this process.
    pub tenants: TenantsConfig,
    /// What the de-identified view hides; `None` is the built-in policy.
    pub deidentify: Option<std::sync::Arc<refhir_fhir::DeidentifyPolicy>>,
    pub mcp: refhir_server::McpConfig,
    /// The change feed at `GET /$changes`.
    pub events: refhir_server::EventsConfig,
    pub search: refhir_server::SearchConfig,
    /// The limits of an API transaction.
    pub transaction_limits: refhir_database::TransactionLimits,
}

impl ResolvedConfig {
    /// The limit on requests in flight for a process whose pool has `pool_size` connections.
    pub fn request_limit(&self, pool_size: usize) -> Option<refhir_server::RequestLimit> {
        match self.max_requests_in_flight {
            Some(0) => None,
            Some(count) => Some(refhir_server::RequestLimit::new(count)),
            None => Some(refhir_server::RequestLimit::new(
                pool_size.max(1).saturating_mul(REQUESTS_PER_CONNECTION),
            )),
        }
    }

    /// The limit on commits in progress for a process whose pool has `pool_size` connections.
    pub fn commit_limit(
        &self,
        pool_size: usize,
    ) -> Option<std::sync::Arc<refhir_database::CommitLimit>> {
        let max = match self.max_commits_in_progress {
            Some(0) => return None,
            Some(count) => count,
            None => pool_size.max(1).saturating_mul(COMMITS_PER_CONNECTION),
        };
        Some(std::sync::Arc::new(refhir_database::CommitLimit::new(max)))
    }

    pub fn defaults() -> Self {
        Self {
            sqlite: None,
            memory: false,
            postgres: None,
            packages: PackagePlan::Bundled(FhirRelease::R4, Vec::new()),
            bind: "127.0.0.1:8080".to_string(),
            references: "strict".to_string(),
            update_as_create: false,
            text_rows: false,
            auth: false,
            public_url: None,
            smart_patient: None,
            smart_encounter: None,
            smart_fhir_user: None,
            smart_dcr_token: None,
            smart_confidential_secret: None,
            smart_public_client_scopes: None,
            smart_demo_login: false,
            health_cards_key_file: None,
            health_cards_issuer: None,
            health_cards_extra_keys_file: None,
            oidc: None,
            export_dir: "export".to_string(),
            objects: None,
            terminology_urls: Vec::new(),
            trace_engine: false,
            sdc_archiver: false,
            subscription_private_endpoints: false,
            subscription_allowed_endpoints: Vec::new(),
            subscription_retry: refhir_server::HookRetry::default(),
            default_page_size: refhir_server::DEFAULT_PAGE_SIZE,
            max_request_bytes: refhir_server::DEFAULT_MAX_REQUEST_BYTES,
            max_assumptions: refhir_server::DEFAULT_MAX_ASSUMPTIONS,
            allow_unauthenticated: false,
            gateway_tokens: None,
            allow_unencrypted_signing_key: false,
            max_blocking_threads: DEFAULT_MAX_BLOCKING_THREADS,
            blocking_keep_alive: DEFAULT_BLOCKING_KEEP_ALIVE,
            max_requests_in_flight: None,
            max_commits_in_progress: None,
            governance: GovernanceConfig::observing(),
            role: Role::Primary,
            primary_url: None,
            postgres_read: None,
            postgres_read_poll: DEFAULT_POSTGRES_READ_POLL,
            db_pool: None,
            commit_bus: CommitBusKind::Database,
            cluster_secret: None,
            tenant: None,
            tenants: TenantsConfig::default(),
            deidentify: None,
            mcp: refhir_server::McpConfig::default(),
            events: refhir_server::EventsConfig::default(),
            search: refhir_server::SearchConfig::default(),
            transaction_limits: refhir_database::TransactionLimits::default(),
        }
    }

    pub fn apply_file(&mut self, file: &FileConfig) -> Result<(), String> {
        if let Some(role) = &file.cluster.role {
            self.role = Role::parse(role)?;
        }
        if file.cluster.primary_url.is_some() {
            self.primary_url = file.cluster.primary_url.clone();
        }
        if file.cluster.postgres_read_url.is_some() {
            self.postgres_read = file.cluster.postgres_read_url.clone();
        }
        if let Some(ms) = file.cluster.postgres_read_poll_ms {
            self.postgres_read_poll = poll_interval(ms, "cluster.postgres_read_poll_ms")?;
        }
        if let Some(size) = file.cluster.db_pool {
            if size == 0 {
                return Err("cluster.db_pool must be a positive number".into());
            }
            self.db_pool = Some(size);
        }
        if let Some(bus) = &file.cluster.commit_bus {
            self.commit_bus = CommitBusKind::parse(bus)?;
        }
        if let Some(v) = &file.server.bind {
            self.bind = v.clone();
        }
        if file.server.public_url.is_some() {
            self.public_url = file.server.public_url.clone();
        }
        if let Some(size) = file.server.default_page_size {
            self.default_page_size = size;
        }
        if let Some(count) = file.server.max_assumptions {
            self.max_assumptions = count;
        }
        if let Some(allow) = file.server.allow_unauthenticated {
            self.allow_unauthenticated = allow;
        }
        if let Some(tokens) = &file.server.gateway_tokens {
            self.gateway_tokens = match tokens.as_slice() {
                [] => None,
                tokens => Some(
                    refhir_server::GatewayTokens::new(tokens)
                        .map_err(|err| format!("[server] gateway_tokens: {err}"))?,
                ),
            };
        }
        if let Some(bytes) = file.server.max_request_bytes {
            if bytes == 0 {
                return Err("server.max_request_bytes must be a positive number".into());
            }
            self.max_request_bytes = bytes;
        }
        if let Some(threads) = file.server.max_blocking_threads {
            if threads == 0 {
                return Err("server.max_blocking_threads must be a positive number".into());
            }
            self.max_blocking_threads = threads;
        }
        if let Some(seconds) = file.server.blocking_keep_alive_seconds {
            self.blocking_keep_alive = Duration::from_secs(seconds);
        }
        if let Some(count) = file.server.max_requests_in_flight {
            self.max_requests_in_flight = Some(count);
        }
        if let Some(count) = file.server.max_commits_in_progress {
            self.max_commits_in_progress = Some(count);
        }

        match file.database.kind.as_deref() {
            Some("memory") => {
                self.memory = true;
                self.sqlite = None;
                self.postgres = None;
            }
            Some("postgres") => {
                if let Some(url) = &file.database.postgres_url {
                    self.postgres = Some(url.clone());
                    self.memory = false;
                    self.sqlite = None;
                } else if env_value("REFHIR_POSTGRES_URL").is_none()
                    && env_value("REFHIR_POSTGRES_URL_FILE").is_none()
                {
                    // Falling back to a local SQLite file would put clinical data on the wrong disk.
                    return Err(
                        "[database] kind = \"postgres\" needs postgres_url or REFHIR_POSTGRES_URL"
                            .into(),
                    );
                }
            }
            Some("sqlite") | None => {
                if let Some(path) = &file.database.sqlite_path {
                    self.sqlite = Some(path.clone());
                    self.memory = false;
                    self.postgres = None;
                }
            }
            Some(other) => {
                return Err(format!(
                    "unknown [database] kind `{other}`: use sqlite, memory or postgres"
                ));
            }
        }
        if file.database.postgres_url.is_some()
            && file.database.kind.as_deref() != Some("sqlite")
            && (file.database.kind.as_deref() == Some("postgres") || file.database.kind.is_none())
        {
            self.postgres = file.database.postgres_url.clone();
            self.memory = false;
            self.sqlite = None;
        }

        if let Some(tenant) = &file.database.tenant {
            self.tenant = Some(tenant.clone());
        }
        self.tenants.apply_file(&file.tenants)?;

        self.packages = package_plan_from_file(&file.fhir, &file.conformance)?;

        if let Some(v) = &file.conformance.reference_policy {
            self.references = v.clone();
        }
        if let Some(v) = file.conformance.update_as_create {
            self.update_as_create = v;
        }
        if let Some(v) = file.search.text_rows {
            self.text_rows = v;
        }
        // The environment wins over the file (file < env < CLI), so only fill gaps.
        if let Some(v) = &file.conformance.package_registry {
            if env_value("REFHIR_PACKAGE_REGISTRY").is_none() {
                std::env::set_var("REFHIR_PACKAGE_REGISTRY", v);
            }
        }
        if let Some(v) = &file.conformance.package_cache {
            if env_value("REFHIR_PACKAGE_CACHE").is_none() {
                std::env::set_var("REFHIR_PACKAGE_CACHE", v);
            }
        }
        if file.conformance.package_download == Some(true)
            && env_value("REFHIR_PACKAGE_DOWNLOAD").is_none()
        {
            std::env::set_var("REFHIR_PACKAGE_DOWNLOAD", "true");
        }
        if let Some(v) = &file.conformance.package_bundle {
            if env_value("REFHIR_PACKAGE_BUNDLE").is_none() {
                std::env::set_var("REFHIR_PACKAGE_BUNDLE", v);
            }
        }

        if let Some(v) = file.smart.enabled {
            self.auth = v;
        }
        if file.smart.patient.is_some() {
            self.smart_patient = file.smart.patient.clone();
        }
        if file.smart.encounter.is_some() {
            self.smart_encounter = file.smart.encounter.clone();
        }
        if file.smart.fhir_user.is_some() {
            self.smart_fhir_user = file.smart.fhir_user.clone();
        }
        if file.smart.dcr_token.is_some() {
            self.smart_dcr_token = file.smart.dcr_token.clone();
        }
        if file.smart.confidential_secret.is_some() {
            self.smart_confidential_secret = file.smart.confidential_secret.clone();
        }
        if let Some(v) = file.smart.demo_login {
            self.smart_demo_login = v;
        }
        if let Some(v) = file.smart.allow_unencrypted_signing_key {
            self.allow_unencrypted_signing_key = v;
        }
        if file.smart.public_client_scopes.is_some() {
            self.smart_public_client_scopes = file.smart.public_client_scopes.clone();
        }
        if file.health_cards.key_file.is_some() {
            self.health_cards_key_file = file.health_cards.key_file.clone();
        }
        if file.health_cards.issuer.is_some() {
            self.health_cards_issuer = file.health_cards.issuer.clone();
        }
        if file.health_cards.extra_keys_file.is_some() {
            self.health_cards_extra_keys_file = file.health_cards.extra_keys_file.clone();
        }
        if let Some(section) = &file.smart.oidc {
            let oidc = self
                .oidc
                .get_or_insert_with(|| refhir_server::OidcConfig::new("", ""));
            if let Some(v) = &section.issuer {
                oidc.issuer = v.clone();
            }
            if let Some(v) = &section.client_id {
                oidc.client_id = v.clone();
            }
            if section.client_secret.is_some() {
                oidc.client_secret = section.client_secret.clone();
            }
            if let Some(v) = &section.scopes {
                oidc.scopes = v.clone();
            }
            if let Some(v) = &section.fhir_user_claim {
                oidc.fhir_user_claim = v.clone();
            }
            if section.redirect_uri.is_some() {
                oidc.redirect_uri = section.redirect_uri.clone();
            }
            if let Some(v) = &section.allowed_claims {
                oidc.allowed_claims = v.clone();
            }
            if let Some(v) = &section.allowed_email_domains {
                oidc.allowed_email_domains = v.clone();
            }
            if let Some(v) = section.patient_from_fhir_user {
                oidc.patient_from_fhir_user = v;
            }
            if let Some(lookup) = &section.fhir_user_lookup {
                let mut found = refhir_server::FhirUserLookup::new(
                    lookup.resource_type.as_deref().unwrap_or("Practitioner"),
                );
                if let Some(v) = &lookup.claim {
                    found.claim = v.clone();
                }
                if let Some(v) = &lookup.search_param {
                    found.search_param = v.clone();
                }
                found.system = lookup.system.clone();
                oidc.fhir_user_lookup = Some(found);
            }
        }
        if let Some(v) = &file.export.dir {
            self.export_dir = v.clone();
        }
        self.objects = resolve_objects(&file.objects)?;
        if let Some(urls) = &file.terminology.urls {
            self.terminology_urls = urls.clone();
        }
        if let Some(v) = file.features.trace_engine {
            self.trace_engine = v;
        }
        if let Some(v) = file.features.sdc_archiver {
            self.sdc_archiver = v;
        }
        if let Some(v) = file.features.subscription_private_endpoints {
            self.subscription_private_endpoints = v;
        }
        if let Some(origins) = &file.features.subscription_allowed_endpoints {
            self.subscription_allowed_endpoints = origins
                .iter()
                .enumerate()
                .map(|(at, origin)| {
                    refhir_server::HookOrigin::parse(origin).map_err(|err| {
                        format!(
                            "[features] subscription_allowed_endpoints: entry {} {err}",
                            at + 1
                        )
                    })
                })
                .collect::<Result<_, _>>()?;
        }
        let retry = &file.subscriptions;
        if let Some(attempts) = retry.retry_attempts {
            if attempts == 0 {
                return Err("[subscriptions] retry_attempts must be 1 or more".into());
            }
            self.subscription_retry.attempts = attempts;
        }
        if let Some(ms) = retry.retry_backoff_ms {
            self.subscription_retry.backoff = std::time::Duration::from_millis(ms);
        }
        if let Some(ms) = retry.retry_max_backoff_ms {
            self.subscription_retry.max_backoff = std::time::Duration::from_millis(ms);
        }
        if let Some(change) = &file.deidentify {
            let policy = refhir_fhir::DeidentifyPolicy::builtin()
                .with_override(change.clone())
                .map_err(|err| format!("[deidentify]: {err}"))?;
            self.deidentify = Some(std::sync::Arc::new(policy));
        }
        self.apply_mcp(&file.mcp)?;
        self.apply_events(&file.events)?;
        self.apply_search(&file.search)?;
        let limits = &mut self.transaction_limits;
        for (value, slot) in [
            (file.transaction.max_rows_read, &mut limits.max_rows_read),
            (file.transaction.max_bytes_read, &mut limits.max_bytes_read),
            (
                file.transaction.max_read_ranges,
                &mut limits.max_read_ranges,
            ),
            (file.transaction.max_writes, &mut limits.max_writes),
        ] {
            if let Some(value) = value {
                *slot = no_limit_at_zero(value);
            }
        }
        self.apply_governance(file)
    }

    fn apply_events(&mut self, section: &EventsSection) -> Result<(), String> {
        if let Some(v) = section.feed_endpoint {
            self.events.feed_endpoint = v;
        }
        if let Some(view) = &section.view {
            self.events.view =
                refhir_server::EventView::parse(view).map_err(|err| format!("[events] {err}"))?;
        }
        match section.sink.as_deref() {
            None | Some("none") => Ok(()),
            Some(other) => Err(format!(
                "[events] sink = \"{other}\": this build has no event sinks. Use \"none\", and read \
                 the change feed at GET /$changes"
            )),
        }
    }

    fn apply_search(&mut self, section: &SearchSection) -> Result<(), String> {
        use refhir_fhir::search_index::RouteKind;
        let search = &mut self.search;
        if let Some(backend) = &section.backend {
            search.backend = refhir_server::SearchBackend::parse(backend)?;
        }
        if let Some(route) = &section.route {
            search.route = route
                .iter()
                .map(|name| {
                    RouteKind::parse(name).ok_or_else(|| {
                        let known: Vec<&str> =
                            RouteKind::ALL.iter().map(|kind| kind.name()).collect();
                        format!(
                            "search.route has no kind \"{name}\": use {}",
                            known.join(", ")
                        )
                    })
                })
                .collect::<Result<_, _>>()?;
        }
        if let Some(lag) = &section.max_lag {
            search.max_lag = parse_lag(lag)?;
        }
        if let Some(tantivy) = &section.tantivy {
            if let Some(dir) = &tantivy.dir {
                search.tantivy_dir = dir.into();
            }
            match tantivy.serve.as_deref() {
                None | Some("each") => {}
                Some(other) => {
                    return Err(format!(
                        "search.tantivy.serve is \"each\", not \"{other}\": each process holds its own copy"
                    ))
                }
            }
        }
        Ok(())
    }

    fn apply_mcp(&mut self, section: &McpSection) -> Result<(), String> {
        let mcp = &mut self.mcp;
        if let Some(v) = section.enabled {
            mcp.enabled = v;
        }
        if let Some(v) = section.writes {
            mcp.writes = v;
        }
        if let Some(v) = &section.write_types {
            mcp.write_types = v.clone();
        }
        if let Some(v) = section.require_basis {
            mcp.require_basis = v;
        }
        if let Some(v) = section.approval {
            mcp.approval = v;
        }
        if let Some(v) = section.max_sessions {
            if v == 0 {
                return Err("[mcp] max_sessions must be at least 1".into());
            }
            mcp.max_sessions = v;
        }
        if let Some(v) = section.max_sessions_per_caller {
            if v == 0 {
                return Err("[mcp] max_sessions_per_caller must be at least 1".into());
            }
            mcp.max_sessions_per_caller = v;
        }
        if let Some(v) = section.max_watches {
            mcp.max_watches = v;
        }
        if let Some(v) = section.session_idle_seconds {
            mcp.session_idle = std::time::Duration::from_secs(v);
        }
        if mcp.writes && mcp.write_types.is_empty() {
            return Err(
                "[mcp] writes = true needs write_types: the resource types MCP clients may write"
                    .into(),
            );
        }
        Ok(())
    }

    fn apply_governance(&mut self, file: &FileConfig) -> Result<(), String> {
        let governance = &mut self.governance;
        if let Some(entries) = file.server.max_bundle_entries {
            if entries == 0 {
                return Err("[server] max_bundle_entries must be at least 1".into());
            }
            governance.max_bundle_entries = entries;
        }
        if let Some(hops) = file.server.trusted_proxy_hops {
            governance.proxy.trusted_hops = hops;
        }
        if let Some(peers) = &file.server.trusted_proxy_peers {
            governance.proxy.trusted_peers = peers
                .iter()
                .map(|text| {
                    refhir_server::Cidr::parse(text)
                        .map_err(|err| format!("[server] trusted_proxy_peers: {err}"))
                })
                .collect::<Result<_, _>>()?;
        }
        if let Some(section) = &file.metering {
            if let Some(v) = section.enabled {
                governance.metering = v;
            }
        }
        if let Some(section) = &file.request_log {
            let log = &mut governance.request_log;
            log.enabled = section.enabled.unwrap_or(true);
            if let Some(v) = section.store {
                log.store = v;
            }
            if let Some(v) = section.retention_hours {
                log.retention_hours = v;
            }
            if let Some(v) = section.refused_per_second {
                log.refused_per_second = v;
            }
        }
        if let Some(section) = &file.audit {
            let audit = &mut governance.audit;
            audit.enabled = section.enabled.unwrap_or(true);
            if let Some(v) = section.reads {
                audit.reads = v;
            }
            if let Some(v) = section.include_query {
                audit.include_query = v;
            }
            if section.retention_days.is_some() {
                audit.retention_days = section.retention_days;
            }
            if let Some(v) = section.unattributed_per_second {
                audit.unattributed_per_second = v;
            }
        }
        if let Some(section) = &file.rate_limit {
            let rate = &mut governance.rate_limit;
            rate.enabled = section.enabled.unwrap_or(true);
            if let Some(v) = section.requests_per_second {
                rate.requests_per_second = v;
            }
            if let Some(v) = section.burst {
                rate.burst = v;
            }
            if section.anonymous_requests_per_second.is_some() {
                rate.anonymous_requests_per_second = section.anonymous_requests_per_second;
            }
            if section.anonymous_burst.is_some() {
                rate.anonymous_burst = section.anonymous_burst;
            }
            if let Some(v) = section.auth_failures_per_minute {
                rate.auth_failures_per_minute = v;
            }
            if let Some(v) = section.max_sync_connections {
                rate.max_sync_connections = v;
            }
            if let Some(v) = section.max_live_queries {
                rate.max_live_queries = v;
            }
            if section.servers.is_some() {
                rate.servers = section.servers;
            }
            if let Some(cost) = &section.cost {
                let costs = &mut rate.costs;
                for (slot, value) in [
                    (&mut costs.read, cost.read),
                    (&mut costs.search, cost.search),
                    (&mut costs.write, cost.write),
                    (&mut costs.bundle, cost.bundle),
                    (&mut costs.operation, cost.operation),
                    (&mut costs.export, cost.export),
                    (&mut costs.sync, cost.sync),
                    (&mut costs.auth, cost.auth),
                    (&mut costs.discovery, cost.discovery),
                    (&mut costs.admin, cost.admin),
                ] {
                    if let Some(value) = value {
                        *slot = value;
                    }
                }
            }
            for (client, over) in &section.clients {
                rate.clients.insert(
                    client.clone(),
                    ClientRate {
                        requests_per_second: over.requests_per_second,
                        burst: over.burst,
                    },
                );
            }
        }
        if let Some(section) = &file.quota {
            let quota = &mut governance.quota;
            quota.enabled = section.enabled.unwrap_or(true);
            quota.limits = QuotaLimits {
                requests_per_day: section.requests_per_day,
                writes_per_day: section.writes_per_day,
                bytes_per_day: section.bytes_per_day,
                requests_per_month: section.requests_per_month,
                writes_per_month: section.writes_per_month,
                bytes_per_month: section.bytes_per_month,
            };
            if let Some(seconds) = section.refresh_seconds {
                quota.refresh = Duration::from_secs(seconds.max(1));
            }
            for (client, limits) in &section.clients {
                quota.clients.insert(client.clone(), limits.into());
            }
        }
        Ok(())
    }

    /// A one-line account of what is on, for the log at start-up.
    pub fn describe_governance(&self) -> String {
        let governance = &self.governance;
        let mut parts = Vec::new();
        parts.push(
            if governance.metering {
                "metering on"
            } else {
                "metering off"
            }
            .to_string(),
        );
        parts.push(if governance.audit.enabled {
            format!(
                "audit on ({}{}{})",
                if governance.audit.reads {
                    "reads and changes"
                } else {
                    "changes only"
                },
                match governance.audit.retention_days {
                    Some(days) => format!(", kept {days} days"),
                    None => ", kept forever".to_string(),
                },
                if governance.audit.chain_key.is_some() {
                    ", chained with a key"
                } else {
                    ", chained with no key"
                }
            )
        } else {
            "audit OFF".to_string()
        });
        parts.push(if governance.request_log.enabled {
            if governance.request_log.store {
                format!(
                    "request log on (kept {}h)",
                    governance.request_log.retention_hours
                )
            } else {
                "request log on (log lines only)".to_string()
            }
        } else {
            "request log off".to_string()
        });
        let rate = &governance.rate_limit;
        parts.push(if rate.enabled {
            format!(
                "rate limit {}/s burst {}",
                rate.requests_per_second, rate.burst
            )
        } else {
            "rate limit off".to_string()
        });
        parts.push(if governance.quota.enabled {
            "quotas on".to_string()
        } else {
            "quotas off".to_string()
        });
        parts.join(", ")
    }
}

pub fn parse_fhir_release(version: &str) -> Result<FhirRelease, String> {
    match version.trim().to_ascii_lowercase().as_str() {
        "r4" | "4.0.1" | "4.0" => Ok(FhirRelease::R4),
        other => Err(format!(
            "unsupported [fhir].version `{other}` (only r4 is supported in this build)"
        )),
    }
}

pub fn resolve_fhir_release(fhir: &FhirSection) -> Result<FhirRelease, String> {
    parse_fhir_release(fhir.version.as_deref().unwrap_or("r4"))
}

/// `fhirVersion` recorded in the conformance store for packages in this release.
pub fn fhir_version_for_release(release: FhirRelease) -> &'static str {
    match release {
        FhirRelease::R4 => "4.0.1",
    }
}

pub fn release_name(release: FhirRelease) -> &'static str {
    match release {
        FhirRelease::R4 => "r4",
    }
}

pub fn release_from_plan(plan: &PackagePlan) -> FhirRelease {
    let PackagePlan::Bundled(release, _) = plan;
    *release
}

/// Refuse starting with a different `[fhir].version` than the database was created with.
pub fn check_release_matches_database(
    release: FhirRelease,
    store: &dyn refhir_persistence::ConformanceStore,
) -> Result<(), String> {
    check_stored_release(stored_fhir_version(store)?.as_deref(), release)
}

fn stored_fhir_version(
    store: &dyn refhir_persistence::ConformanceStore,
) -> Result<Option<String>, String> {
    let packages = store.load_packages().map_err(|err| err.to_string())?;
    canonical_stored_fhir_version(
        packages
            .iter()
            .map(|package| package.fhir_version.as_str())
            .collect(),
    )
}

/// One `fhir_version` across all installed packages, if any.
pub fn canonical_stored_fhir_version(versions: Vec<&str>) -> Result<Option<String>, String> {
    if versions.is_empty() {
        return Ok(None);
    }
    let first = versions[0];
    for other in &versions[1..] {
        if *other != first {
            return Err(format!(
                "conformance database has mixed FHIR versions ({first} vs {other}); use a new database"
            ));
        }
    }
    Ok(Some(first.to_string()))
}

pub fn check_stored_release(stored: Option<&str>, release: FhirRelease) -> Result<(), String> {
    let expected = fhir_version_for_release(release);
    let Some(stored) = stored else {
        return Ok(());
    };
    if stored == expected {
        return Ok(());
    }
    Err(format!(
        "this database was created for FHIR {stored}; [fhir].version = \"{}\" ({expected}) is not allowed — use a new database to change release",
        release_name(release),
    ))
}

fn package_plan_from_file(
    fhir: &FhirSection,
    section: &ConformanceSection,
) -> Result<PackagePlan, String> {
    let release = resolve_fhir_release(fhir)?;
    let igs = section.packages.clone().unwrap_or_default();
    Ok(PackagePlan::Bundled(release, igs))
}

/// How often a replica with a read URL checks the standby's watermark by default.
pub const DEFAULT_POSTGRES_READ_POLL: Duration = Duration::from_millis(25);

fn poll_interval(ms: u64, name: &str) -> Result<Duration, String> {
    if ms == 0 {
        return Err(format!("{name} must be a positive number"));
    }
    Ok(Duration::from_millis(ms))
}

/// Environment overrides for secrets and URLs. Applied after the config file and before the CLI
/// flags, so precedence is file < env < CLI.
pub fn apply_env(cfg: &mut ResolvedConfig) -> Result<(), String> {
    if let Some(role) = env_value("REFHIR_ROLE") {
        cfg.role = Role::parse(&role)?;
    }
    if let Some(url) = env_value("REFHIR_PRIMARY_URL") {
        cfg.primary_url = Some(url);
    }
    if let Some(url) = secret_env("REFHIR_POSTGRES_READ_URL")? {
        cfg.postgres_read = Some(url);
    }
    if let Some(ms) = env_value("REFHIR_POSTGRES_READ_POLL_MS") {
        let ms = ms
            .parse::<u64>()
            .map_err(|_| format!("REFHIR_POSTGRES_READ_POLL_MS must be a number, not `{ms}`"))?;
        cfg.postgres_read_poll = poll_interval(ms, "REFHIR_POSTGRES_READ_POLL_MS")?;
    }
    if let Some(bus) = env_value("REFHIR_COMMIT_BUS") {
        cfg.commit_bus = CommitBusKind::parse(&bus)?;
    }
    if let Some(secret) = secret_env("REFHIR_CLUSTER_SECRET")? {
        cfg.cluster_secret = Some(secret);
    }
    if let Some(tenant) = env_value("REFHIR_TENANT") {
        cfg.tenant = Some(tenant);
    }
    if let Some(on) = env_value("REFHIR_ALL_TENANTS") {
        cfg.tenants.serve_all = on == "1" || on.eq_ignore_ascii_case("true");
    }
    if let Some(on) = env_value("REFHIR_TENANTS_WARM_UP") {
        cfg.tenants.warm_up = !["0", "false", "no", "off"]
            .iter()
            .any(|off| on.trim().eq_ignore_ascii_case(off));
    }
    if let Some(token) = secret_env("REFHIR_ADMIN_TOKEN")? {
        cfg.tenants.admin_token = Some(token);
    }
    if let Some(on) = env_value("REFHIR_ALLOW_ROW_SECURITY_BYPASS") {
        cfg.tenants.allow_row_security_bypass = on == "1" || on.eq_ignore_ascii_case("true");
    }
    if let Some(size) = env_value("REFHIR_DB_POOL") {
        cfg.db_pool = Some(
            size.parse::<usize>()
                .ok()
                .filter(|size| *size > 0)
                .ok_or_else(|| format!("REFHIR_DB_POOL must be a positive number, not `{size}`"))?,
        );
    }
    if let Some(url) = postgres_url_from_env()? {
        cfg.postgres = Some(url);
        cfg.memory = false;
        cfg.sqlite = None;
    }
    if let Some(url) = env_value("REFHIR_PUBLIC_URL") {
        cfg.public_url = Some(url);
    }
    if let Some(value) = env_value("REFHIR_ALLOW_UNAUTHENTICATED") {
        cfg.allow_unauthenticated =
            matches!(value.to_ascii_lowercase().as_str(), "1" | "true" | "yes");
    }
    // Set but empty is not "unset": it is what a secret that was not filled in looks like, and the
    // server would start without asking for one.
    let tokens = match secret_env("REFHIR_GATEWAY_TOKENS")? {
        None => std::env::var("REFHIR_GATEWAY_TOKENS").ok(),
        tokens => tokens,
    };
    if let Some(list) = tokens {
        let tokens: Vec<&str> = list.split(',').map(str::trim).collect();
        cfg.gateway_tokens = Some(
            refhir_server::GatewayTokens::new(&tokens)
                .map_err(|err| format!("REFHIR_GATEWAY_TOKENS: {err}"))?,
        );
    }
    if let Some(value) = env_value("REFHIR_ALLOW_UNENCRYPTED_SIGNING_KEY") {
        cfg.allow_unencrypted_signing_key =
            matches!(value.to_ascii_lowercase().as_str(), "1" | "true" | "yes");
    }
    if let Some(threads) = env_value("REFHIR_MAX_BLOCKING_THREADS") {
        cfg.max_blocking_threads = threads
            .parse::<usize>()
            .ok()
            .filter(|threads| *threads > 0)
            .ok_or_else(|| {
                format!("REFHIR_MAX_BLOCKING_THREADS must be a positive number, not `{threads}`")
            })?;
    }
    if let Some(seconds) = env_value("REFHIR_BLOCKING_KEEP_ALIVE_SECONDS") {
        cfg.blocking_keep_alive =
            seconds
                .parse::<u64>()
                .map(Duration::from_secs)
                .map_err(|_| {
                    format!("REFHIR_BLOCKING_KEEP_ALIVE_SECONDS must be a number, not `{seconds}`")
                })?;
    }
    if let Some(count) = env_value("REFHIR_MAX_REQUESTS_IN_FLIGHT") {
        cfg.max_requests_in_flight = Some(count.parse::<usize>().map_err(|_| {
            format!(
                "REFHIR_MAX_REQUESTS_IN_FLIGHT must be a number (0 for no limit), not `{count}`"
            )
        })?);
    }
    if let Some(count) = env_value("REFHIR_MAX_COMMITS_IN_PROGRESS") {
        cfg.max_commits_in_progress = Some(count.parse::<usize>().map_err(|_| {
            format!(
                "REFHIR_MAX_COMMITS_IN_PROGRESS must be a number (0 for no limit), not `{count}`"
            )
        })?);
    }
    {
        let limits = &mut cfg.transaction_limits;
        for (name, slot) in [
            (
                "REFHIR_TRANSACTION_MAX_ROWS_READ",
                &mut limits.max_rows_read,
            ),
            (
                "REFHIR_TRANSACTION_MAX_BYTES_READ",
                &mut limits.max_bytes_read,
            ),
            (
                "REFHIR_TRANSACTION_MAX_READ_RANGES",
                &mut limits.max_read_ranges,
            ),
            ("REFHIR_TRANSACTION_MAX_WRITES", &mut limits.max_writes),
        ] {
            if let Some(value) = env_value(name) {
                let value = value.parse::<usize>().map_err(|_| {
                    format!("{name} must be a number (0 for no limit), not `{value}`")
                })?;
                *slot = no_limit_at_zero(value);
            }
        }
    }
    if let Some(size) = env_value("REFHIR_DEFAULT_PAGE_SIZE") {
        cfg.default_page_size = size.parse::<usize>().map_err(|_| {
            format!("REFHIR_DEFAULT_PAGE_SIZE must be a number (0 for no limit), not `{size}`")
        })?;
    }
    if let Some(count) = env_value("REFHIR_MAX_ASSUMPTIONS") {
        cfg.max_assumptions = count.parse::<usize>().map_err(|_| {
            format!("REFHIR_MAX_ASSUMPTIONS must be a number (0 refuses any), not `{count}`")
        })?;
    }
    if let Some(bytes) = env_value("REFHIR_MAX_REQUEST_BYTES") {
        cfg.max_request_bytes = bytes
            .parse::<usize>()
            .ok()
            .filter(|bytes| *bytes > 0)
            .ok_or_else(|| {
                format!("REFHIR_MAX_REQUEST_BYTES must be a number of bytes above 0, not `{bytes}`")
            })?;
    }
    if let Some(value) = env_value("REFHIR_UPDATE_AS_CREATE") {
        cfg.update_as_create = matches!(value.to_ascii_lowercase().as_str(), "1" | "true" | "yes");
    }
    // The key to the audit chain is a secret and stays out of the config file; the database it
    // protects must not be where it lives.
    if let Some(key) = secret_env("REFHIR_AUDIT_KEY")? {
        cfg.governance.audit.chain_key = Some(refhir_persistence::ChainKey::new(key.into_bytes()));
    }
    if let Some(token) = secret_env("REFHIR_SMART_DCR_TOKEN")? {
        cfg.smart_dcr_token = Some(token);
    }
    if let Some(secret) = secret_env("REFHIR_SMART_CONFIDENTIAL_SECRET")? {
        cfg.smart_confidential_secret = Some(secret);
    }
    // The server crate reads the passphrase from the environment.
    if let Some(passphrase) = secret_env("REFHIR_SIGNING_KEY_PASSPHRASE")? {
        if env_value("REFHIR_SIGNING_KEY_PASSPHRASE").is_none() {
            std::env::set_var("REFHIR_SIGNING_KEY_PASSPHRASE", passphrase);
        }
    }
    if let Some(key) = secret_env("REFHIR_EVENTS_PSEUDONYM_KEY")? {
        cfg.events.pseudonym_key = Some(key);
    }
    if let Some(path) = env_value("REFHIR_HEALTH_CARDS_KEY_FILE") {
        cfg.health_cards_key_file = Some(path);
    }
    // Set but empty is not "unset": it reaches the check at startup, which refuses it, and cards do
    // not quietly name the server's own address.
    if let Ok(issuer) = std::env::var("REFHIR_HEALTH_CARDS_ISSUER") {
        cfg.health_cards_issuer = Some(issuer);
    }
    if let Some(path) = env_value("REFHIR_HEALTH_CARDS_EXTRA_KEYS_FILE") {
        cfg.health_cards_extra_keys_file = Some(path);
    }
    let issuer = env_value("REFHIR_OIDC_ISSUER");
    let client_id = env_value("REFHIR_OIDC_CLIENT_ID");
    let client_secret = secret_env("REFHIR_OIDC_CLIENT_SECRET")?;
    if issuer.is_some() || client_id.is_some() || client_secret.is_some() {
        let oidc = cfg
            .oidc
            .get_or_insert_with(|| refhir_server::OidcConfig::new("", ""));
        if let Some(v) = issuer {
            oidc.issuer = v;
        }
        if let Some(v) = client_id {
            oidc.client_id = v;
        }
        if client_secret.is_some() {
            oidc.client_secret = client_secret;
        }
    }
    Ok(())
}

fn env_value(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

/// The secret in `name`, or in the file that `name` with `_FILE` added names.
fn secret_env(name: &str) -> Result<Option<String>, String> {
    let file_var = format!("{name}_FILE");
    match (env_value(name), env_value(&file_var)) {
        (Some(_), Some(_)) => Err(format!("set {name} or {file_var}, not both")),
        (Some(value), None) => Ok(Some(value)),
        (None, Some(path)) => read_secret_file(&file_var, &path).map(Some),
        (None, None) => Ok(None),
    }
}

/// `REFHIR_POSTGRES_URL`, or the file `REFHIR_POSTGRES_URL_FILE` names.
pub fn postgres_url_from_env() -> Result<Option<String>, String> {
    secret_env("REFHIR_POSTGRES_URL")
}

/// A secret kept in a file, without the line ending after it.
pub fn read_secret_file(what: &str, path: &str) -> Result<String, String> {
    let text =
        fs::read_to_string(path).map_err(|err| format!("{what}: cannot read {path}: {err}"))?;
    let value = text.trim_end_matches(['\r', '\n']);
    if value.is_empty() {
        return Err(format!("{what}: {path} is empty"));
    }
    Ok(value.to_string())
}

/// Whether a user other than the owner can read `path`. Always false off Unix.
pub fn readable_by_others(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path).is_ok_and(|meta| meta.permissions().mode() & 0o044 != 0)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        false
    }
}

/// The settings in `file` that hold a secret.
fn secrets_in(file: &FileConfig) -> Vec<&'static str> {
    let mut found = Vec::new();
    if file
        .database
        .postgres_url
        .as_deref()
        .is_some_and(postgres_url_has_password)
    {
        found.push("[database] postgres_url");
    }
    if file
        .server
        .gateway_tokens
        .as_ref()
        .is_some_and(|tokens| !tokens.is_empty())
    {
        found.push("[server] gateway_tokens");
    }
    if file.smart.dcr_token.is_some() {
        found.push("[smart] dcr_token");
    }
    if file.smart.confidential_secret.is_some() {
        found.push("[smart] confidential_secret");
    }
    if file
        .smart
        .oidc
        .as_ref()
        .is_some_and(|oidc| oidc.client_secret.is_some())
    {
        found.push("[smart.oidc] client_secret");
    }
    if file.tenants.admin_token.is_some() {
        found.push("[tenants] admin_token");
    }
    found
}

/// A key-value `password=`, or a URL with `user:password@`.
fn postgres_url_has_password(url: &str) -> bool {
    if url.contains("password=") {
        return true;
    }
    url.split_once("://")
        .and_then(|(_, rest)| rest.split(['/', '?']).next())
        .and_then(|authority| authority.rsplit_once('@'))
        .is_some_and(|(user, _)| user.contains(':'))
}

/// What to say at start-up about the config file at `path`.
pub fn file_warnings(path: &Path, file: &FileConfig) -> Vec<String> {
    let secrets = secrets_in(file);
    if secrets.is_empty() || !readable_by_others(path) {
        return Vec::new();
    }
    vec![format!(
        "{} holds {} and other users can read it: run chmod 600 on it, or move the secrets to \
         environment variables",
        path.display(),
        secrets.join(", ")
    )]
}

/// The value after `--sqlite` or `--postgres`. A word that starts with `--` is the next flag,
/// which the first was left without a value to take, and not a database named `--memory`.
pub fn database_value(flag: &str, value: String) -> Result<String, String> {
    if value.starts_with("--") {
        return Err(format!("{flag} needs a value, not the flag {value}"));
    }
    Ok(value)
}

pub fn discover_config_path(cli_path: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = cli_path {
        return Some(p.to_path_buf());
    }
    if let Ok(p) = std::env::var("REFHIR_CONFIG") {
        if !p.is_empty() {
            return Some(PathBuf::from(p));
        }
    }
    for candidate in ["refhir.toml", "/etc/refhir/refhir.toml"] {
        let path = Path::new(candidate);
        if path.is_file() {
            return Some(path.to_path_buf());
        }
    }
    None
}

/// A duration such as `2s` or `500ms`.
fn parse_lag(text: &str) -> Result<std::time::Duration, String> {
    let text = text.trim();
    let invalid = || format!("search.max_lag `{text}` is not a duration: use 2s or 500ms");
    if let Some(ms) = text.strip_suffix("ms") {
        return ms
            .parse::<u64>()
            .map(std::time::Duration::from_millis)
            .map_err(|_| invalid());
    }
    refhir_server::tenancy::admin::parse_duration(text).map_err(|_| invalid())
}

pub fn load_file(path: &Path) -> Result<FileConfig, Box<dyn std::error::Error>> {
    let text = fs::read_to_string(path)?;
    let cfg: FileConfig = toml::from_str(&text)?;
    Ok(cfg)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tests that set or read process environment variables take turns.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn a_primary_that_serves_every_tenant_warms_up_unless_told_not_to() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let mut tenants = TenantsConfig::default();
        assert!(tenants.warm_up);
        let file: TenantsSection = toml::from_str("warm_up = false").unwrap();
        tenants.apply_file(&file).unwrap();
        assert!(!tenants.warm_up);
        let mut cfg = ResolvedConfig::defaults();
        std::env::set_var("REFHIR_TENANTS_WARM_UP", "0");
        apply_env(&mut cfg).unwrap();
        assert!(!cfg.tenants.warm_up);
        for off in ["false", "No", " off "] {
            std::env::set_var("REFHIR_TENANTS_WARM_UP", off);
            apply_env(&mut cfg).unwrap();
            assert!(!cfg.tenants.warm_up, "{off:?}");
        }
        std::env::set_var("REFHIR_TENANTS_WARM_UP", "1");
        apply_env(&mut cfg).unwrap();
        assert!(cfg.tenants.warm_up);
        std::env::remove_var("REFHIR_TENANTS_WARM_UP");
    }

    #[test]
    fn the_standby_poll_comes_from_the_file_and_the_environment_overrides_it() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut cfg = ResolvedConfig::defaults();
        assert_eq!(cfg.postgres_read_poll, DEFAULT_POSTGRES_READ_POLL);
        let file: FileConfig = toml::from_str("[cluster]\npostgres_read_poll_ms = 100\n").unwrap();
        cfg.apply_file(&file).unwrap();
        assert_eq!(cfg.postgres_read_poll, Duration::from_millis(100));
        std::env::set_var("REFHIR_POSTGRES_READ_POLL_MS", "250");
        let applied = apply_env(&mut cfg);
        std::env::remove_var("REFHIR_POSTGRES_READ_POLL_MS");
        applied.unwrap();
        assert_eq!(cfg.postgres_read_poll, Duration::from_millis(250));
        let zero: FileConfig = toml::from_str("[cluster]\npostgres_read_poll_ms = 0\n").unwrap();
        assert!(ResolvedConfig::defaults().apply_file(&zero).is_err());
    }

    #[test]
    fn the_health_cards_key_file_comes_from_the_file_and_the_environment_overrides_it() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let file: FileConfig =
            toml::from_str("[health_cards]\nkey_file = \"/etc/refhir/cards.pem\"\n").unwrap();
        assert!(
            file.unknown.is_empty(),
            "the section is one the server reads"
        );
        let mut cfg = ResolvedConfig::defaults();
        assert_eq!(cfg.health_cards_key_file, None, "no key, no cards");
        cfg.apply_file(&file).unwrap();
        assert_eq!(
            cfg.health_cards_key_file.as_deref(),
            Some("/etc/refhir/cards.pem")
        );
        std::env::set_var("REFHIR_HEALTH_CARDS_KEY_FILE", "/run/secrets/cards.pem");
        let applied = apply_env(&mut cfg);
        std::env::remove_var("REFHIR_HEALTH_CARDS_KEY_FILE");
        applied.unwrap();
        assert_eq!(
            cfg.health_cards_key_file.as_deref(),
            Some("/run/secrets/cards.pem")
        );
    }

    #[test]
    fn the_health_cards_issuer_and_extra_keys_come_from_the_file_and_the_environment_overrides_them(
    ) {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let file: FileConfig = toml::from_str(
            "[health_cards]\nissuer = \"https://health.clinic.example\"\n\
             extra_keys_file = \"/etc/refhir/old-keys.json\"\n",
        )
        .unwrap();
        assert!(file.unknown.is_empty());
        let mut cfg = ResolvedConfig::defaults();
        assert_eq!(cfg.health_cards_issuer, None);
        assert_eq!(cfg.health_cards_extra_keys_file, None);
        cfg.apply_file(&file).unwrap();
        assert_eq!(
            cfg.health_cards_issuer.as_deref(),
            Some("https://health.clinic.example")
        );
        assert_eq!(
            cfg.health_cards_extra_keys_file.as_deref(),
            Some("/etc/refhir/old-keys.json")
        );
        std::env::set_var(
            "REFHIR_HEALTH_CARDS_ISSUER",
            "https://cards.boolbyte.example",
        );
        std::env::set_var("REFHIR_HEALTH_CARDS_EXTRA_KEYS_FILE", "/run/old.json");
        let applied = apply_env(&mut cfg);
        std::env::remove_var("REFHIR_HEALTH_CARDS_ISSUER");
        std::env::remove_var("REFHIR_HEALTH_CARDS_EXTRA_KEYS_FILE");
        applied.unwrap();
        assert_eq!(
            cfg.health_cards_issuer.as_deref(),
            Some("https://cards.boolbyte.example")
        );
        assert_eq!(
            cfg.health_cards_extra_keys_file.as_deref(),
            Some("/run/old.json")
        );
        std::env::set_var("REFHIR_HEALTH_CARDS_ISSUER", "");
        let applied = apply_env(&mut cfg);
        std::env::remove_var("REFHIR_HEALTH_CARDS_ISSUER");
        applied.unwrap();
        assert_eq!(
            cfg.health_cards_issuer.as_deref(),
            Some(""),
            "an empty issuer is kept, for startup to refuse"
        );
    }

    #[test]
    fn env_overrides_file_values() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut cfg = ResolvedConfig::defaults();
        cfg.postgres = Some("postgres://CHANGE_ME".into());
        cfg.smart_confidential_secret = Some("from-file".into());
        std::env::set_var("REFHIR_POSTGRES_URL", "postgres://real");
        std::env::set_var("REFHIR_SMART_CONFIDENTIAL_SECRET", "from-env");
        std::env::set_var("REFHIR_OIDC_ISSUER", "https://idp.example");
        std::env::set_var("REFHIR_OIDC_CLIENT_ID", "refhir");
        std::env::set_var("REFHIR_OIDC_CLIENT_SECRET", "idp-secret");
        apply_env(&mut cfg).unwrap();
        for name in [
            "REFHIR_OIDC_ISSUER",
            "REFHIR_OIDC_CLIENT_ID",
            "REFHIR_OIDC_CLIENT_SECRET",
        ] {
            std::env::remove_var(name);
        }
        let oidc = cfg.oidc.clone().expect("oidc from env");
        assert_eq!(oidc.issuer, "https://idp.example");
        assert_eq!(oidc.client_id, "refhir");
        assert_eq!(oidc.client_secret.as_deref(), Some("idp-secret"));
        assert!(oidc.validate().is_ok());
        std::env::remove_var("REFHIR_POSTGRES_URL");
        std::env::remove_var("REFHIR_SMART_CONFIDENTIAL_SECRET");
        assert_eq!(cfg.postgres.as_deref(), Some("postgres://real"));
        assert_eq!(cfg.smart_confidential_secret.as_deref(), Some("from-env"));
    }

    #[test]
    fn the_tenant_comes_from_the_file_and_the_environment_overrides_it() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::remove_var("REFHIR_TENANT");
        let file: FileConfig = toml::from_str(
            "[database]\nkind = \"postgres\"\npostgres_url = \"postgres://x/y\"\n\
             tenant = \"from-file\"\n",
        )
        .unwrap();
        let mut cfg = ResolvedConfig::defaults();
        assert_eq!(cfg.tenant, None, "no tenant unless one is named");
        cfg.apply_file(&file).unwrap();
        assert_eq!(cfg.tenant.as_deref(), Some("from-file"));

        std::env::set_var("REFHIR_TENANT", "from-env");
        apply_env(&mut cfg).unwrap();
        std::env::remove_var("REFHIR_TENANT");
        assert_eq!(cfg.tenant.as_deref(), Some("from-env"));

        // An empty variable counts as unset, as for every other setting.
        std::env::set_var("REFHIR_TENANT", "");
        apply_env(&mut cfg).unwrap();
        std::env::remove_var("REFHIR_TENANT");
        assert_eq!(cfg.tenant.as_deref(), Some("from-env"));
    }

    #[test]
    fn oidc_allowlist_and_fhir_user_binding_come_from_the_file() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let file: FileConfig = toml::from_str(
            r#"
            [smart.oidc]
            issuer = "https://idp.example"
            client_id = "refhir"
            allowed_claims = { organization_id = ["org_a", "org_b"] }
            allowed_email_domains = ["example.com"]
            patient_from_fhir_user = true
            [smart.oidc.fhir_user_lookup]
            system = "https://idp.example/sub"
            "#,
        )
        .unwrap();
        let mut cfg = ResolvedConfig::defaults();
        cfg.apply_file(&file).unwrap();
        let oidc = cfg.oidc.expect("oidc");
        assert_eq!(oidc.allowed_claims["organization_id"], ["org_a", "org_b"]);
        assert_eq!(oidc.allowed_email_domains, ["example.com"]);
        assert!(oidc.patient_from_fhir_user);
        let lookup = oidc.fhir_user_lookup.clone().expect("lookup");
        assert_eq!(lookup.resource_type, "Practitioner");
        assert_eq!(lookup.claim, "sub");
        assert_eq!(lookup.search_param, "identifier");
        assert_eq!(lookup.system.as_deref(), Some("https://idp.example/sub"));
        assert!(oidc.validate().is_ok());
    }

    #[test]
    fn oidc_stays_open_and_unbound_unless_configured() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let file: FileConfig = toml::from_str(
            "[smart.oidc]\nissuer = \"https://idp.example\"\nclient_id = \"refhir\"\n",
        )
        .unwrap();
        let mut cfg = ResolvedConfig::defaults();
        cfg.apply_file(&file).unwrap();
        let oidc = cfg.oidc.expect("oidc");
        assert!(oidc.allowed_claims.is_empty());
        assert!(oidc.allowed_email_domains.is_empty());
        assert!(oidc.fhir_user_lookup.is_none());
        assert!(!oidc.patient_from_fhir_user);
    }

    #[test]
    fn an_unknown_or_incomplete_database_kind_is_rejected() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut cfg = ResolvedConfig::defaults();
        let typo = FileConfig {
            database: DatabaseSection {
                kind: Some("postgresql".into()),
                postgres_url: Some("postgres://x".into()),
                ..DatabaseSection::default()
            },
            ..FileConfig::default()
        };
        assert!(cfg.apply_file(&typo).unwrap_err().contains("postgresql"));
        std::env::remove_var("REFHIR_POSTGRES_URL");
        let no_url = FileConfig {
            database: DatabaseSection {
                kind: Some("postgres".into()),
                ..DatabaseSection::default()
            },
            ..FileConfig::default()
        };
        assert!(cfg.apply_file(&no_url).is_err());
    }

    #[test]
    fn serving_without_smart_elsewhere_is_allowed_by_the_file_or_the_environment() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::remove_var("REFHIR_ALLOW_UNAUTHENTICATED");
        assert!(!ResolvedConfig::defaults().allow_unauthenticated);
        assert!(resolved("[server]\nallow_unauthenticated = true\n").allow_unauthenticated);
        let mut cfg = ResolvedConfig::defaults();
        std::env::set_var("REFHIR_ALLOW_UNAUTHENTICATED", "1");
        apply_env(&mut cfg).unwrap();
        assert!(cfg.allow_unauthenticated);
        std::env::set_var("REFHIR_ALLOW_UNAUTHENTICATED", "false");
        apply_env(&mut cfg).unwrap();
        assert!(!cfg.allow_unauthenticated);
        std::env::remove_var("REFHIR_ALLOW_UNAUTHENTICATED");
    }

    #[test]
    fn a_bad_entry_in_the_list_of_subscription_endpoints_is_refused() {
        let apply = |text: &str| {
            let file: FileConfig = toml::from_str(text).unwrap();
            let mut cfg = ResolvedConfig::defaults();
            cfg.apply_file(&file)
                .map(|_| cfg.subscription_allowed_endpoints.len())
        };
        assert_eq!(apply(""), Ok(0));
        let list = "[features]\nsubscription_allowed_endpoints = [\"http://ops.internal:3301\"";
        assert_eq!(apply(&format!("{list}]\n")), Ok(1));
        let err = apply(&format!("{list}, \"http://ops.internal:3301/hooks\"]\n")).unwrap_err();
        assert!(
            err.contains("[features] subscription_allowed_endpoints: entry 2"),
            "{err}"
        );
    }

    #[test]
    fn gateway_tokens_come_from_the_file_then_the_environment_and_bad_ones_are_refused() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::remove_var("REFHIR_GATEWAY_TOKENS");
        let count = |cfg: &ResolvedConfig| cfg.gateway_tokens.as_ref().map(|t| t.count());
        assert_eq!(count(&ResolvedConfig::defaults()), None);
        assert_eq!(count(&resolved("[server]\ngateway_tokens = []\n")), None);
        let mut cfg = resolved("[server]\ngateway_tokens = [\"a-token-of-the-file\"]\n");
        assert_eq!(count(&cfg), Some(1));
        apply_env(&mut cfg).unwrap();
        assert_eq!(count(&cfg), Some(1), "no variable leaves the file's");
        std::env::set_var(
            "REFHIR_GATEWAY_TOKENS",
            "first-token-of-two, second-token-of-two\n",
        );
        apply_env(&mut cfg).unwrap();
        assert_eq!(count(&cfg), Some(2));
        assert!(!format!("{cfg:?}").contains("token-of-two"), "{cfg:?}");
        // A variable that was left empty does not turn the check off without a word.
        for bad in ["", "short", "first-token-of-two,"] {
            std::env::set_var("REFHIR_GATEWAY_TOKENS", bad);
            let err = apply_env(&mut ResolvedConfig::defaults()).unwrap_err();
            assert!(
                err.contains("REFHIR_GATEWAY_TOKENS") && err.contains("16 characters"),
                "{bad}: {err}"
            );
        }
        // Left empty, it does not hide the file that holds them.
        let path = std::env::temp_dir().join(format!("refhir-gateway-{}", std::process::id()));
        fs::write(&path, "first-token-of-two,second-token-of-two\n").unwrap();
        std::env::set_var("REFHIR_GATEWAY_TOKENS", "");
        std::env::set_var("REFHIR_GATEWAY_TOKENS_FILE", &path);
        let mut cfg = ResolvedConfig::defaults();
        let applied = apply_env(&mut cfg);
        std::env::remove_var("REFHIR_GATEWAY_TOKENS_FILE");
        std::env::remove_var("REFHIR_GATEWAY_TOKENS");
        fs::remove_file(&path).ok();
        applied.unwrap();
        assert_eq!(count(&cfg), Some(2));
        let short: FileConfig = toml::from_str("[server]\ngateway_tokens = [\"short\"]\n").unwrap();
        let err = ResolvedConfig::defaults().apply_file(&short).unwrap_err();
        assert!(err.contains("[server] gateway_tokens"), "{err}");
    }

    #[test]
    fn the_assumption_limit_comes_from_the_file_then_the_environment() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::remove_var("REFHIR_MAX_ASSUMPTIONS");
        assert_eq!(
            ResolvedConfig::defaults().max_assumptions,
            refhir_server::DEFAULT_MAX_ASSUMPTIONS
        );
        let mut cfg = resolved("[server]\nmax_assumptions = 3\n");
        assert_eq!(cfg.max_assumptions, 3);
        std::env::set_var("REFHIR_MAX_ASSUMPTIONS", "0");
        apply_env(&mut cfg).unwrap();
        assert_eq!(cfg.max_assumptions, 0);
        std::env::set_var("REFHIR_MAX_ASSUMPTIONS", "many");
        let err = apply_env(&mut cfg).unwrap_err();
        assert!(err.to_string().contains("REFHIR_MAX_ASSUMPTIONS"), "{err}");
        std::env::remove_var("REFHIR_MAX_ASSUMPTIONS");
    }

    #[test]
    fn the_default_page_size_comes_from_the_file_then_the_environment() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::remove_var("REFHIR_DEFAULT_PAGE_SIZE");
        assert_eq!(
            ResolvedConfig::defaults().default_page_size,
            refhir_server::DEFAULT_PAGE_SIZE
        );
        let mut cfg = resolved("[server]\ndefault_page_size = 25\n");
        assert_eq!(cfg.default_page_size, 25);
        assert_eq!(
            resolved("[server]\ndefault_page_size = 0\n").default_page_size,
            0
        );
        // The environment wins over the file.
        std::env::set_var("REFHIR_DEFAULT_PAGE_SIZE", "7");
        apply_env(&mut cfg).unwrap();
        assert_eq!(cfg.default_page_size, 7);
        // A value that is not a size is refused, and says which setting it was.
        for bad in ["abc", "-1", "2.5", ""] {
            std::env::set_var("REFHIR_DEFAULT_PAGE_SIZE", bad);
            let mut cfg = ResolvedConfig::defaults();
            // An empty variable is the same as none.
            match apply_env(&mut cfg) {
                Ok(()) => assert_eq!((bad, cfg.default_page_size), ("", 100)),
                Err(message) => assert!(message.contains("REFHIR_DEFAULT_PAGE_SIZE"), "{message}"),
            }
        }
        std::env::remove_var("REFHIR_DEFAULT_PAGE_SIZE");
        // A negative size in the file does not parse.
        assert!(toml::from_str::<FileConfig>("[server]\ndefault_page_size = -1\n").is_err());
    }

    fn resolved(text: &str) -> ResolvedConfig {
        let file: FileConfig = toml::from_str(text).expect("parses");
        let mut cfg = ResolvedConfig::defaults();
        cfg.apply_file(&file).expect("applies");
        cfg
    }

    #[test]
    fn a_server_started_with_no_file_records_everything_and_limits_nothing() {
        let governance = ResolvedConfig::defaults().governance;
        assert!(governance.metering && governance.audit.enabled && governance.request_log.enabled);
        assert!(governance.audit.reads && governance.audit.include_query);
        assert_eq!(
            governance.audit.retention_days, None,
            "audit is kept until someone says otherwise"
        );
        assert!(!governance.rate_limit.enabled && !governance.quota.enabled);
        assert_eq!(governance.proxy.trusted_hops, 0);
    }

    #[test]
    fn the_governance_sections_are_read_from_the_file() {
        let cfg = resolved(
            r#"
            [server]
            trusted_proxy_hops = 2
            trusted_proxy_peers = ["10.0.0.0/8", "fd00::/8"]

            [metering]
            enabled = true

            [request_log]
            store = false

            [audit]
            reads = false
            include_query = false
            retention_days = 2190

            [rate_limit]
            requests_per_second = 20
            burst = 40
            anonymous_requests_per_second = 2.5
            anonymous_burst = 10
            auth_failures_per_minute = 8
            max_sync_connections = 3
            max_live_queries = 12

            [rate_limit.cost]
            export = 40
            read = 2

            [rate_limit.clients.batch]
            requests_per_second = 300
            burst = 600

            [rate_limit.clients.trusted]
            requests_per_second = 0

            [quota]
            requests_per_day = 100000
            writes_per_month = 50000
            refresh_seconds = 10

            [quota.clients.acme]
            requests_per_day = 1000000
            bytes_per_day = 0
            "#,
        );
        let g = &cfg.governance;
        assert_eq!(g.proxy.trusted_hops, 2);
        assert_eq!(g.proxy.trusted_peers.len(), 2);
        assert!(g.proxy.trusted_peers[0].contains("10.1.2.3".parse().unwrap()));
        assert!(!g.proxy.trusted_peers[0].contains("11.0.0.1".parse().unwrap()));
        assert!(!g.request_log.store && g.request_log.enabled);
        assert!(g.audit.enabled && !g.audit.reads && !g.audit.include_query);
        assert_eq!(g.audit.retention_days, Some(2190));
        let rate = &g.rate_limit;
        assert!(rate.enabled);
        assert_eq!((rate.requests_per_second, rate.burst), (20.0, 40));
        assert_eq!(rate.anonymous_requests_per_second, Some(2.5));
        assert_eq!(rate.anonymous_burst, Some(10));
        assert_eq!(
            (
                rate.auth_failures_per_minute,
                rate.max_sync_connections,
                rate.max_live_queries
            ),
            (8, 3, 12)
        );
        assert_eq!(
            (rate.costs.export, rate.costs.read, rate.costs.search),
            (40, 2, 2),
            "the rest keep their default"
        );
        assert_eq!(rate.for_client("batch"), (300.0, 600));
        assert_eq!(rate.for_client("trusted").0, 0.0, "exempt");
        let quota = &g.quota;
        assert!(quota.enabled);
        assert_eq!(quota.refresh, Duration::from_secs(10));
        assert_eq!(quota.for_client("anyone").requests_per_day, Some(100_000));
        assert_eq!(quota.for_client("anyone").writes_per_month, Some(50_000));
        assert_eq!(quota.for_client("acme").requests_per_day, Some(1_000_000));
        // A client's own section overrides field by field: what it leaves out is inherited,
        // and a zero lifts a limit the default sets.
        assert_eq!(
            quota.for_client("acme").writes_per_month,
            Some(50_000),
            "inherited"
        );
        assert_eq!(
            quota.for_client("acme").bytes_per_day,
            None,
            "lifted by a zero"
        );
    }

    #[test]
    fn a_proxy_network_that_is_not_one_is_refused() {
        let file: FileConfig =
            toml::from_str("[server]\ntrusted_proxy_peers = [\"10.0.0.0/40\"]\n").unwrap();
        let err = ResolvedConfig::defaults().apply_file(&file).unwrap_err();
        assert!(err.contains("trusted_proxy_peers"), "{err}");
    }

    #[test]
    fn a_section_that_is_present_is_on_unless_it_says_otherwise() {
        let on = resolved("[rate_limit]\nrequests_per_second = 5\nburst = 20\n");
        assert!(
            on.governance.rate_limit.enabled,
            "numbers without enabled = true still limit"
        );
        let off = resolved("[rate_limit]\nenabled = false\nrequests_per_second = 5\n");
        assert!(!off.governance.rate_limit.enabled);
        assert!(
            resolved("[quota]\nrequests_per_day = 1\n")
                .governance
                .quota
                .enabled
        );
        assert!(
            !resolved("[quota]\nenabled = false\n")
                .governance
                .quota
                .enabled
        );
        assert!(
            !resolved("[audit]\nenabled = false\n")
                .governance
                .audit
                .enabled
        );
        assert!(
            resolved("[audit]\nreads = false\n")
                .governance
                .audit
                .enabled
        );
        assert!(
            !resolved("[metering]\nenabled = false\n")
                .governance
                .metering
        );
        assert!(
            !resolved("[request_log]\nenabled = false\n")
                .governance
                .request_log
                .enabled
        );
    }

    #[test]
    fn a_misspelt_key_in_a_governance_section_is_an_error_and_an_unknown_section_is_named() {
        for typo in [
            "[rate_limit]\nrequests_per_secnd = 5\n",
            "[rate_limit.cost]\nexports = 5\n",
            "[rate_limit.clients.a]\nburts = 5\n",
            "[quota]\nrequest_per_day = 5\n",
            "[audit]\nread = false\n",
        ] {
            assert!(toml::from_str::<FileConfig>(typo).is_err(), "{typo}");
        }
        let file: FileConfig = toml::from_str("[rate_limt]\nenabled = true\n").unwrap();
        assert_eq!(file.unknown.keys().collect::<Vec<_>>(), ["rate_limt"]);
        let file: FileConfig = toml::from_str("[rate_limit]\nenabled = true\n").unwrap();
        assert!(file.unknown.is_empty());
    }

    #[test]
    fn a_misspelt_key_in_any_section_is_an_error() {
        for typo in [
            "[server]\nbnd = \"0.0.0.0:8080\"\n",
            "[server]\nallow_unauthenticate = true\n",
            "[database]\npostgres = \"postgres://x\"\n",
            "[fhir]\nversions = \"r4\"\n",
            "[conformance]\npackage = [\"a@1\"]\n",
            "[health_cards]\nkeyfile = \"/k.pem\"\n",
            "[smart]\nenable = true\n",
            "[smart.oidc]\nallowed_email_domain = [\"example.com\"]\n",
            "[smart.oidc]\nallowed_claim = { org = [\"a\"] }\n",
            "[smart.oidc.fhir_user_lookup]\nsearch_parameter = \"identifier\"\n",
            "[export]\ndirectory = \"/data\"\n",
            "[terminology]\nurl = [\"https://tx.example\"]\n",
            "[features]\ntrace = true\n",
            "[cluster]\nrole_ = \"primary\"\n",
        ] {
            let err = toml::from_str::<FileConfig>(typo).expect_err(typo);
            assert!(err.to_string().contains("unknown field"), "{typo}: {err}");
        }
    }

    #[test]
    fn the_runtime_pool_comes_from_the_file_then_the_environment() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::remove_var("REFHIR_MAX_BLOCKING_THREADS");
        std::env::remove_var("REFHIR_BLOCKING_KEEP_ALIVE_SECONDS");
        let cfg = ResolvedConfig::defaults();
        assert_eq!(cfg.max_blocking_threads, 512);
        assert_eq!(cfg.blocking_keep_alive, Duration::from_secs(60));
        let mut cfg =
            resolved("[server]\nmax_blocking_threads = 64\nblocking_keep_alive_seconds = 5\n");
        assert_eq!(cfg.max_blocking_threads, 64);
        assert_eq!(cfg.blocking_keep_alive, Duration::from_secs(5));
        std::env::set_var("REFHIR_MAX_BLOCKING_THREADS", "32");
        std::env::set_var("REFHIR_BLOCKING_KEEP_ALIVE_SECONDS", "120");
        let applied = apply_env(&mut cfg);
        std::env::remove_var("REFHIR_BLOCKING_KEEP_ALIVE_SECONDS");
        applied.unwrap();
        assert_eq!(cfg.max_blocking_threads, 32);
        assert_eq!(cfg.blocking_keep_alive, Duration::from_secs(120));
        std::env::set_var("REFHIR_MAX_BLOCKING_THREADS", "0");
        let refused = apply_env(&mut cfg);
        std::env::remove_var("REFHIR_MAX_BLOCKING_THREADS");
        assert!(refused.unwrap_err().contains("REFHIR_MAX_BLOCKING_THREADS"));
        let file: FileConfig = toml::from_str("[server]\nmax_blocking_threads = 0\n").unwrap();
        assert!(ResolvedConfig::defaults().apply_file(&file).is_err());
    }

    #[test]
    fn transaction_limits_have_defaults_and_can_be_set() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let cfg = ResolvedConfig::defaults();
        assert_eq!(
            cfg.transaction_limits,
            refhir_database::TransactionLimits::default()
        );
        let mut cfg = resolved("[transaction]\nmax_writes = 5\nmax_rows_read = 0\n");
        assert_eq!(cfg.transaction_limits.max_writes, 5);
        assert_eq!(cfg.transaction_limits.max_rows_read, usize::MAX);
        std::env::set_var("REFHIR_TRANSACTION_MAX_READ_RANGES", "7");
        let applied = apply_env(&mut cfg);
        std::env::remove_var("REFHIR_TRANSACTION_MAX_READ_RANGES");
        applied.unwrap();
        assert_eq!(cfg.transaction_limits.max_read_ranges, 7);
    }

    #[test]
    fn the_commit_limit_follows_the_pool_unless_it_is_set() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::remove_var("REFHIR_MAX_COMMITS_IN_PROGRESS");
        let cfg = ResolvedConfig::defaults();
        assert_eq!(cfg.commit_limit(8).map(|limit| limit.max()), Some(256));
        let mut cfg = resolved("[server]\nmax_commits_in_progress = 5\n");
        assert_eq!(cfg.commit_limit(8).map(|limit| limit.max()), Some(5));
        std::env::set_var("REFHIR_MAX_COMMITS_IN_PROGRESS", "0");
        let applied = apply_env(&mut cfg);
        std::env::remove_var("REFHIR_MAX_COMMITS_IN_PROGRESS");
        applied.unwrap();
        assert!(cfg.commit_limit(8).is_none(), "0 is no limit");
    }

    #[test]
    fn the_request_limit_follows_the_pool_unless_it_is_set() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::remove_var("REFHIR_MAX_REQUESTS_IN_FLIGHT");
        let cfg = ResolvedConfig::defaults();
        assert_eq!(cfg.request_limit(8).map(|limit| limit.max()), Some(64));
        assert_eq!(cfg.request_limit(16).map(|limit| limit.max()), Some(128));
        let mut cfg = resolved("[server]\nmax_requests_in_flight = 200\n");
        assert_eq!(cfg.request_limit(8).map(|limit| limit.max()), Some(200));
        std::env::set_var("REFHIR_MAX_REQUESTS_IN_FLIGHT", "0");
        let applied = apply_env(&mut cfg);
        std::env::remove_var("REFHIR_MAX_REQUESTS_IN_FLIGHT");
        applied.unwrap();
        assert!(cfg.request_limit(8).is_none(), "0 is no limit");
        std::env::set_var("REFHIR_MAX_REQUESTS_IN_FLIGHT", "many");
        let refused = apply_env(&mut cfg);
        std::env::remove_var("REFHIR_MAX_REQUESTS_IN_FLIGHT");
        assert!(refused
            .unwrap_err()
            .contains("REFHIR_MAX_REQUESTS_IN_FLIGHT"));
    }

    #[test]
    fn a_secret_comes_from_the_file_its_variable_with_file_added_names() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("refhir-secret-files-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let write = |name: &str, text: &str| {
            let path = dir.join(name);
            fs::write(&path, text).unwrap();
            path.to_string_lossy().into_owned()
        };
        let url = write("url", "postgres://u:p@db/refhir\n");
        let token = write("token", "dcr-token-from-a-file");
        let empty = write("empty", "\n");
        for name in ["REFHIR_POSTGRES_URL", "REFHIR_SMART_DCR_TOKEN"] {
            std::env::remove_var(name);
        }
        std::env::set_var("REFHIR_POSTGRES_URL_FILE", &url);
        std::env::set_var("REFHIR_SMART_DCR_TOKEN_FILE", &token);
        let mut cfg = ResolvedConfig::defaults();
        let applied = apply_env(&mut cfg);
        std::env::remove_var("REFHIR_SMART_DCR_TOKEN_FILE");
        applied.unwrap();
        assert_eq!(cfg.postgres.as_deref(), Some("postgres://u:p@db/refhir"));
        assert_eq!(
            cfg.smart_dcr_token.as_deref(),
            Some("dcr-token-from-a-file")
        );

        // Both, an empty file, and a missing file are refused, and say which variable.
        std::env::set_var("REFHIR_POSTGRES_URL", "postgres://other");
        let both = apply_env(&mut ResolvedConfig::defaults()).unwrap_err();
        std::env::remove_var("REFHIR_POSTGRES_URL");
        assert!(both.contains("not both"), "{both}");
        std::env::set_var("REFHIR_POSTGRES_URL_FILE", &empty);
        let err = apply_env(&mut ResolvedConfig::defaults()).unwrap_err();
        assert!(
            err.contains("REFHIR_POSTGRES_URL_FILE") && err.contains("empty"),
            "{err}"
        );
        std::env::set_var("REFHIR_POSTGRES_URL_FILE", dir.join("missing").as_os_str());
        let err = apply_env(&mut ResolvedConfig::defaults()).unwrap_err();
        std::env::remove_var("REFHIR_POSTGRES_URL_FILE");
        assert!(err.contains("cannot read"), "{err}");
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_postgres_url_with_a_password_is_told_from_one_without() {
        for url in [
            "postgresql://refhir:secret@db:5432/refhir",
            "host=db user=refhir password=secret",
            "postgres://refhir:p%40ss@db/refhir?sslmode=verify-full",
        ] {
            assert!(postgres_url_has_password(url), "{url}");
        }
        for url in [
            "postgresql://refhir@db:5432/refhir",
            "postgres://db/refhir?sslrootcert=/etc/a:b",
            "host=db user=refhir",
        ] {
            assert!(!postgres_url_has_password(url), "{url}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_config_file_with_secrets_that_others_can_read_is_named_at_start() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("refhir-config-mode-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("refhir.toml");
        let with_secret = "[server]\ngateway_tokens = [\"s3cret-value-of-the-gateway\"]\n\
                           [smart]\nconfidential_secret = \"s3cret-value\"\n";
        fs::write(&path, with_secret).unwrap();
        let file: FileConfig = toml::from_str(with_secret).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        let warnings = file_warnings(&path, &file);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("[server] gateway_tokens, [smart] confidential_secret"));
        assert!(
            !warnings[0].contains("s3cret-value"),
            "the value is never said"
        );
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(file_warnings(&path, &file).is_empty());
        // A file with no secret in it may be read by anyone.
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        let plain: FileConfig = toml::from_str("[server]\nbind = \"0.0.0.0:8080\"\n").unwrap();
        assert!(file_warnings(&path, &plain).is_empty());
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_configurations_that_ship_with_the_server_parse_and_pass_validation() {
        for (name, text) in [
            (
                "refhir.toml.example",
                include_str!("../../../refhir.toml.example"),
            ),
            (
                "deploy/refhir.production.toml",
                include_str!("../../../deploy/refhir.production.toml"),
            ),
            (
                "deploy/docker/refhir.toml",
                include_str!("../../../deploy/docker/refhir.toml"),
            ),
            (
                "deploy/inferno/refhir.toml",
                include_str!("../../../deploy/inferno/refhir.toml"),
            ),
        ] {
            let file: FileConfig =
                toml::from_str(text).unwrap_or_else(|err| panic!("{name}: {err}"));
            assert!(
                file.unknown.is_empty(),
                "{name}: {:?}",
                file.unknown.keys().collect::<Vec<_>>()
            );
            let mut cfg = ResolvedConfig::defaults();
            cfg.apply_file(&file)
                .unwrap_or_else(|err| panic!("{name}: {err}"));
            cfg.governance
                .validate(cfg.auth)
                .unwrap_or_else(|err| panic!("{name}: {err}"));
        }
    }

    #[test]
    fn the_audit_key_comes_from_the_environment_and_is_never_printed() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut cfg = ResolvedConfig::defaults();
        assert!(cfg.governance.audit.chain_key.is_none());
        assert!(cfg.describe_governance().contains("chained with no key"));
        std::env::set_var("REFHIR_AUDIT_KEY", "0123456789abcdef0123456789abcdef");
        apply_env(&mut cfg).unwrap();
        std::env::remove_var("REFHIR_AUDIT_KEY");
        assert_eq!(
            cfg.governance.audit.chain_key.as_ref().map(|key| key.len()),
            Some(32)
        );
        assert!(cfg.describe_governance().contains("chained with a key"));
        assert!(
            !format!("{cfg:?}").contains("0123456789abcdef"),
            "a key is not in Debug output"
        );
        assert!(cfg.governance.validate(false).is_ok());
        // Too short to be a secret is refused when the server starts.
        std::env::set_var("REFHIR_AUDIT_KEY", "short");
        apply_env(&mut cfg).unwrap();
        std::env::remove_var("REFHIR_AUDIT_KEY");
        assert!(cfg.governance.validate(false).is_err());
    }

    #[test]
    fn what_is_on_is_described_in_one_line() {
        let mut cfg = resolved(
            "[rate_limit]\nrequests_per_second = 20\nburst = 40\n[audit]\nretention_days = 30\n",
        );
        let line = cfg.describe_governance();
        assert!(line.contains("rate limit 20/s burst 40"), "{line}");
        assert!(
            line.contains("audit on (reads and changes, kept 30 days, chained with no key)"),
            "{line}"
        );
        assert!(line.contains("quotas off"), "{line}");
        cfg.governance.audit.enabled = false;
        assert!(cfg.describe_governance().contains("audit OFF"));
    }

    #[test]
    fn the_change_feed_is_off_until_events_turns_it_on() {
        let cfg = resolved("");
        assert!(!cfg.events.feed_endpoint);
        assert_eq!(cfg.events.view, refhir_server::EventView::Full);
        let cfg =
            resolved("[events]\nfeed_endpoint = true\nsink = \"none\"\nview = \"deidentified\"\n");
        assert!(cfg.events.feed_endpoint);
        assert_eq!(cfg.events.view, refhir_server::EventView::Deidentified);
        for (text, refused) in [
            ("[events]\nview = \"masked\"\n", "view"),
            ("[events]\nsink = \"kafka\"\n", "no event sinks"),
        ] {
            let file: FileConfig = toml::from_str(text).unwrap();
            let err = ResolvedConfig::defaults().apply_file(&file).unwrap_err();
            assert!(err.contains(refused), "{err}");
        }
        assert!(toml::from_str::<FileConfig>("[events]\nfeed = true\n").is_err());
    }

    #[test]
    fn the_pseudonym_key_of_the_feed_comes_from_the_environment_and_is_never_printed() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut cfg = ResolvedConfig::defaults();
        std::env::set_var("REFHIR_EVENTS_PSEUDONYM_KEY", "feed-key-0123456789");
        apply_env(&mut cfg).unwrap();
        std::env::remove_var("REFHIR_EVENTS_PSEUDONYM_KEY");
        assert_eq!(
            cfg.events.pseudonym_key.as_deref(),
            Some("feed-key-0123456789")
        );
        assert!(!format!("{cfg:?}").contains("feed-key-0123456789"));
    }

    #[test]
    fn search_is_configured_in_its_section() {
        let cfg = resolved("");
        assert_eq!(cfg.search.backend, refhir_server::SearchBackend::Database);
        assert_eq!(cfg.search.max_lag, std::time::Duration::from_secs(2));
        let cfg = resolved(
            "[search]\nbackend = \"tantivy\"\nroute = [\"token\", \"total\"]\nmax_lag = \"500ms\"\n\
             [search.tantivy]\ndir = \"/var/lib/refhir/search\"\nserve = \"each\"\n",
        );
        assert_eq!(cfg.search.backend, refhir_server::SearchBackend::Tantivy);
        assert_eq!(cfg.search.route.len(), 2);
        assert_eq!(cfg.search.max_lag, std::time::Duration::from_millis(500));
        assert_eq!(
            cfg.search.tantivy_dir,
            std::path::PathBuf::from("/var/lib/refhir/search")
        );
        for bad in [
            "[search]\nbackend = \"opensearch\"\n",
            "[search]\nroute = [\"text\"]\n",
            "[search]\nmax_lag = \"soon\"\n",
            "[search.tantivy]\nserve = \"role\"\n",
        ] {
            let file: FileConfig = toml::from_str(bad).unwrap();
            let mut cfg = ResolvedConfig::defaults();
            assert!(cfg.apply_file(&file).is_err(), "{bad}");
        }
    }

    #[test]
    fn mcp_and_the_deidentified_view_are_configured_in_their_sections() {
        let cfg = resolved("");
        assert!(cfg.mcp.enabled && !cfg.mcp.writes && cfg.mcp.require_basis);
        assert!(cfg.deidentify.is_none(), "the built-in policy applies");

        let cfg = resolved(
            "[mcp]\nwrites = true\nwrite_types = [\"Observation\"]\nrequire_basis = false\n\
             session_idle_seconds = 60\nmax_watches = 5\nmax_sessions_per_caller = 3\n\
             [deidentify.data_types]\nAddress = \"remove\"\n\
             [deidentify.types.Patient.elements]\nbirthDate = \"keep\"\n",
        );
        assert!(cfg.mcp.writes && !cfg.mcp.require_basis);
        assert_eq!(cfg.mcp.write_types, ["Observation"]);
        assert_eq!(cfg.mcp.session_idle, std::time::Duration::from_secs(60));
        assert_eq!(
            (cfg.mcp.max_watches, cfg.mcp.max_sessions_per_caller),
            (5, 3)
        );
        let policy = cfg.deidentify.expect("a policy");
        assert_eq!(
            policy.data_types.get("Address"),
            Some(&refhir_fhir::DeidentifyAction::Remove)
        );

        let mut cfg = ResolvedConfig::defaults();
        let file: FileConfig = toml::from_str("[mcp]\nwrites = true\n").unwrap();
        let err = cfg.apply_file(&file).unwrap_err();
        assert!(err.contains("write_types"), "{err}");
        assert!(toml::from_str::<FileConfig>(
            "[deidentify.types.Patient.elements]\nname = \"blur\"\n"
        )
        .is_err());
        assert!(toml::from_str::<FileConfig>("[deidentify]\nunknown = 1\n").is_err());
    }

    #[test]
    fn fhir_version_parses_r4() {
        assert_eq!(parse_fhir_release("r4").unwrap(), FhirRelease::R4);
        assert_eq!(parse_fhir_release("4.0.1").unwrap(), FhirRelease::R4);
        assert!(parse_fhir_release("r5").is_err());
    }

    #[test]
    fn release_cannot_change_on_existing_database() {
        assert!(check_stored_release(Some("4.0.1"), FhirRelease::R4).is_ok());
        assert!(check_stored_release(Some("5.0.0"), FhirRelease::R4).is_err());
        assert!(check_stored_release(None, FhirRelease::R4).is_ok());
    }

    #[test]
    fn canonical_stored_fhir_version_rejects_mixed_packages() {
        assert!(canonical_stored_fhir_version(vec![]).unwrap().is_none());
        assert_eq!(
            canonical_stored_fhir_version(vec!["4.0.1", "4.0.1"]).unwrap(),
            Some("4.0.1".into())
        );
        assert!(canonical_stored_fhir_version(vec!["4.0.1", "5.0.0"]).is_err());
    }

    #[test]
    fn packages_install_after_release_defaults() {
        let file = FileConfig {
            fhir: FhirSection {
                version: Some("r4".into()),
            },
            conformance: ConformanceSection {
                packages: Some(vec!["hl7.fhir.us.core@6.1.0".into()]),
                ..ConformanceSection::default()
            },
            ..FileConfig::default()
        };
        let plan = package_plan_from_file(&file.fhir, &file.conformance).unwrap();
        assert!(matches!(
            plan,
            PackagePlan::Bundled(FhirRelease::R4, extras) if extras.len() == 1
        ));
    }

    #[test]
    fn invalid_fhir_version_in_file_is_rejected() {
        let file = FileConfig {
            fhir: FhirSection {
                version: Some("r5".into()),
            },
            ..FileConfig::default()
        };
        assert!(package_plan_from_file(&file.fhir, &file.conformance).is_err());
    }

    #[test]
    fn a_tenants_files_are_kept_when_they_cannot_be_told_from_others() {
        let kept = |objects: Option<&ObjectsConfig>, recorded| match remove_tenant_files(
            objects, "acme", recorded,
        )
        .unwrap()
        {
            RemovedFiles::Kept(why) => why,
            RemovedFiles::Removed(files) => format!("removed {files}"),
        };
        let shared = objects_of("[objects]\nbackend = \"s3\"\nbucket = \"b\"\nprefix = \"x\"\n");
        let why = kept(shared.unwrap().as_ref(), 3);
        assert!(why.contains("other tenants may use them"), "{why}");
        // No store is set, and the database says there are files in one.
        assert!(kept(None, 3).contains("3 files of tenant `acme` stay"));
        assert_eq!(kept(None, 0), "removed 0");
    }

    fn objects_of(text: &str) -> Result<Option<ObjectsConfig>, String> {
        let file: FileConfig = toml::from_str(text).map_err(|err| err.to_string())?;
        assert!(file.unknown.is_empty());
        let mut cfg = ResolvedConfig::defaults();
        cfg.apply_file(&file)?;
        Ok(cfg.objects)
    }

    #[test]
    fn objects_are_local_unless_a_store_is_set() {
        assert!(objects_of("").unwrap().is_none());
        assert!(objects_of("[objects]\nbackend = \"local\"\n")
            .unwrap()
            .is_none());
        let stray = objects_of("[objects]\nbucket = \"b\"\n").unwrap_err();
        assert!(stray.contains("backend = \"s3\""), "{stray}");
        let s3 = objects_of(
            "[objects]\nbackend = \"s3\"\nendpoint = \"http://127.0.0.1:9000\"\n\
             region = \"auto\"\nbucket = \"b\"\nbinary_inline_limit = \"1MiB\"\n\
             redirect = false\nsweep_interval = \"0s\"\n",
        )
        .unwrap()
        .unwrap();
        assert_eq!(s3.bucket, "b");
        assert_eq!(s3.endpoint.as_deref(), Some("http://127.0.0.1:9000"));
        assert_eq!(s3.region.as_deref(), Some("auto"));
        assert_eq!(s3.options.binary_inline_limit, 1 << 20);
        assert!(!s3.options.redirect);
        assert_eq!(s3.options.sweep, None);
        assert_eq!(s3.options.prefix, "{tenant}/");
        let defaults = objects_of("[objects]\nbackend = \"s3\"\nbucket = \"b\"\n")
            .unwrap()
            .unwrap();
        assert_eq!(defaults.options.binary_inline_limit, 256 * 1024);
        assert!(defaults.options.redirect);
        assert_eq!(
            defaults.options.sweep,
            Some((
                std::time::Duration::from_secs(86_400),
                std::time::Duration::from_secs(3_600)
            ))
        );
        let bytes =
            objects_of("[objects]\nbackend = \"s3\"\nbucket = \"b\"\nbinary_inline_limit = 1024\n")
                .unwrap()
                .unwrap();
        assert_eq!(bytes.options.binary_inline_limit, 1024);
        assert!(objects_of("[objects]\nbackend = \"s3\"\n")
            .unwrap_err()
            .contains("bucket"));
        assert!(objects_of("[objects]\nbackend = \"gcs\"\n").is_err());
        assert!(objects_of(
            "[objects]\nbackend = \"s3\"\nbucket = \"b\"\nbinary_inline_limit = \"1MB\"\n"
        )
        .is_err());
        assert!(
            objects_of("[objects]\nbackend = \"s3\"\nbucket = \"b\"\naccess_key = \"x\"\n")
                .is_err()
        );
    }

    #[test]
    fn sizes_take_binary_units() {
        assert_eq!(parse_size("512"), Ok(512));
        assert_eq!(parse_size("256KiB"), Ok(262_144));
        assert_eq!(parse_size("4MiB"), Ok(4 << 20));
        assert_eq!(parse_size("1GiB"), Ok(1 << 30));
        assert!(parse_size("1.5MiB").is_err());
        assert!(parse_size("1kb").is_err());
        assert!(parse_size("99999999999999GiB").is_err());
    }
}
