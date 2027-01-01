//! `refhir --all-tenants`: one process serves every tenant of a shared Postgres database.
//!
//! Each tenant gets the server a process started with `--tenant` would have (its own database
//! handle, catalog, SMART tables, health card key, jobs and audit trail), built in this process and
//! put behind a [`TenantHost`] that picks the tenant of each request. The tenants share one pool of
//! connections and one connection each for the leases, the announcements and the listening (see
//! `refhir_postgres::SharedConnections`), so the process needs a handful of connections, not a
//! handful per tenant.
//!
//! The registry is the truth: the process reads it at start, and again whenever any process
//! changes it (it is announced) or every few seconds in case an announcement was missed. A tenant
//! that appears is opened, one that is deleted stops being served, and on the primary one whose
//! grace period is over has its rows removed. The admin API ([`TenantAdmin`]) changes the registry
//! and then does the same at once, so a tenant it creates is served when the call returns.

mod archive;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use refhir_database::Database;
use refhir_fhir::{Catalog, CatalogClock};
use refhir_persistence::{AuthStore, ConformanceStore, Lease, Persistence};
use refhir_postgres::{
    Created, Keep, Phase, PostgresPersistence, SharedConnections, SharedOptions, StorageUsage,
    Tenant,
};
use refhir_server::tenancy::{
    tenant_secret, validate_public_url, AdminError, CreateTenant, DeleteTenant, DiskBytes, Grace,
    HealthCardsSettings, HostConfig, Routing, StoredBytes, TenantAdmin, TenantHost, TenantLimits,
    TenantSettings, TenantState, UpdateTenant, WriteArchive,
};
use refhir_server::TenantApp;
use serde_json::{json, Value};
use tokio::net::TcpListener;

use crate::config::{release_from_plan, PackagePlan, ResolvedConfig, Role};

/// Connections the shared pool opens at most when `--db-pool` is not given. Every tenant draws on
/// it, so it is larger than a process that serves one needs.
const DEFAULT_HOST_POOL: usize = 16;
/// How often the registry is read even when no change was announced.
const REGISTRY_POLL: Duration = Duration::from_secs(5);
/// How often tenants whose disk is due to be measured are looked for, when `[tenants]
/// disk_check_interval` is set.
const DISK_POLL: Duration = Duration::from_secs(60);
/// How often deleted tenants past their grace period are looked for.
const PURGE_EVERY: Duration = Duration::from_secs(60);
/// How often a tenant whose lease another process holds asks for it again.
const LEASE_RETRY: Duration = Duration::from_secs(1);
/// Tenants whose catalog is loaded and packages installed at the same time. Each takes seconds of
/// CPU and a good deal of memory while it does, so a process with many tenants opens them a few at
/// a time (a tenant waiting for its lease or its primary does not count: it holds nothing yet).
const MAX_CONCURRENT_OPENS: usize = 4;
/// How long the process keeps the compiled catalogs a new tenant starts from and ends with after
/// they were last used: for as long as it runs, so that no tenant made after the warm-up compiles
/// them again, however long it has been since the one before.
const CATALOG_RETENTION: Duration = Duration::MAX;
/// The wait before a tenant that failed to open is tried again, doubling up to the longest.
const RETRY_FIRST: Duration = Duration::from_secs(5);
const RETRY_LONGEST: Duration = Duration::from_secs(300);

/// A standby or replica that serves every tenant must be given the two SMART secrets the tenants'
/// own are made from, since a process that makes them up would disagree with the others.
/// The fewest characters an admin token may have.
const MIN_ADMIN_TOKEN_CHARS: usize = 16;

fn check_secrets_pinned(
    role: Role,
    dcr: &Option<String>,
    confidential: &Option<String>,
) -> Result<(), String> {
    let pinned = |value: &Option<String>| value.as_deref().is_some_and(|text| !text.is_empty());
    if role != Role::Primary && !(pinned(dcr) && pinned(confidential)) {
        return Err(format!(
            "a {} that serves every tenant needs --smart-dcr-token and --smart-confidential-secret \
             (or REFHIR_SMART_DCR_TOKEN and REFHIR_SMART_CONFIDENTIAL_SECRET) set to the same \
             values on every process, since tenants' SMART secrets are made from them",
            role.name()
        ));
    }
    Ok(())
}

/// How many times a change to a tenant's settings is tried when others change it at the same time.
/// A try fails only when another request's change was made, so this many got in before it.
const UPDATE_ATTEMPTS: usize = 50;

/// How long to wait before the `attempts`th retry of a tenant that failed to open: the first wait,
/// doubling, up to the longest.
fn retry_delay(attempts: u32) -> Duration {
    RETRY_FIRST
        .saturating_mul(1u32 << attempts.saturating_sub(1).min(10))
        .min(RETRY_LONGEST)
}

/// A counting semaphore for [`MAX_CONCURRENT_OPENS`].
struct Permits {
    free: Mutex<usize>,
    freed: std::sync::Condvar,
}

struct Permit<'a>(&'a Permits);

impl Permits {
    fn new(count: usize) -> Self {
        Self {
            free: Mutex::new(count),
            freed: std::sync::Condvar::new(),
        }
    }

    fn acquire(&self) -> Permit<'_> {
        let mut free = self.free.lock().unwrap_or_else(|p| p.into_inner());
        while *free == 0 {
            free = self.freed.wait(free).unwrap_or_else(|p| p.into_inner());
        }
        *free -= 1;
        Permit(self)
    }
}

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        *self.0.free.lock().unwrap_or_else(|p| p.into_inner()) += 1;
        self.0.freed.notify_one();
    }
}

/// Gives a tenant's writer lease back unless the tenant opened: a lease kept by a tenant that
/// failed to open would keep every other process out of it.
struct ReleaseLease(Option<PostgresPersistence>);

impl Drop for ReleaseLease {
    fn drop(&mut self) {
        if let Some(persistence) = self.0.take() {
            persistence.release_writer_lease();
        }
    }
}

/// What a tenant this process serves is made of. Dropping it lets everything go once its
/// requests are answered.
struct Opened {
    persistence: PostgresPersistence,
    db: Arc<Database>,
    catalog: Arc<RwLock<Catalog>>,
    app: Arc<TenantApp>,
    /// A replica's catalog follower, stopped with the tenant.
    watcher: Mutex<Option<refhir_fhir::CatalogWatcher>>,
    /// The tenant's Health Cards key, when it issues cards, and the rows it is read from.
    cards: Option<Arc<refhir_server::IssuerKey>>,
    auth_store: Arc<dyn AuthStore>,
    /// The registry's `updated_at` of the tenant as this process last acted on it.
    applied: Mutex<String>,
    /// The packages the tenant was given (`TenantSettings::packages`) as this process installed
    /// them: when the registry lists others, it is opened again, which installs them.
    packages: Mutex<Vec<String>>,
}

/// One tenant's place in the process: being opened, open, or neither.
#[derive(Default)]
struct Entry {
    /// Held by whoever opens or stops the tenant, so two never do it at once.
    busy: Arc<Mutex<()>>,
    opened: Option<Arc<Opened>>,
    /// Set when the tenant should no longer be opened: an opener waiting for its lease gives up.
    cancelled: Arc<AtomicBool>,
}

pub(crate) struct Manager {
    /// Itself, for the work it hands to threads of their own.
    me: std::sync::Weak<Manager>,
    cfg: ResolvedConfig,
    url: String,
    shared: Arc<SharedConnections>,
    host: Arc<TenantHost>,
    routing: Routing,
    runtime: tokio::runtime::Handle,
    entries: Mutex<HashMap<String, Entry>>,
    /// Tenants that failed to open: how many times in a row, and when to try again.
    failed: Mutex<HashMap<String, (u32, std::time::Instant)>>,
    opens: Permits,
    /// Connections of the pool one tenant may hold, when its limits name none.
    default_share: usize,
    /// The secrets each tenant's are made from (see `tenant_secret`).
    dcr_secret: String,
    confidential_secret: String,
    /// Whether the process can sign SMART users in (an OIDC provider, or demo login).
    login: bool,
    /// Whether the warm-up has been started: once, by the process that first writes.
    warm_up_started: AtomicBool,
    /// Set when a change to a tenant (its Health Cards, its address) could not be applied, until it
    /// is.
    cards_retry: AtomicBool,
    /// With `commit_bus = "primary"`: the stream of the tenants this process writes, which a
    /// standby has too, for when it takes one over.
    stream: Option<Arc<refhir_server::CommitStream>>,
    /// With `commit_bus = "primary"` on a replica: the one connection to the primary.
    follower: Option<Arc<refhir_server::CommitFollower>>,
    /// The limit on requests in flight, which every tenant's server shares.
    request_limit: Option<refhir_server::RequestLimit>,
    /// The limit on commits in progress, which every tenant's database shares.
    commit_limit: Option<Arc<refhir_database::CommitLimit>>,
}

/// Runs the process: serves `listener` (and the admin listener, if any) until told to stop.
pub(crate) fn run(
    mut cfg: ResolvedConfig,
    runtime: &tokio::runtime::Runtime,
    listener: TcpListener,
    bootstrap: refhir_server::Bootstrap,
) -> Result<(), Box<dyn std::error::Error>> {
    let url = cfg
        .postgres
        .clone()
        .ok_or("--all-tenants needs --postgres: tenants share one Postgres database")?;
    if cfg.health_cards_key_file.is_some() {
        return Err(
            "[health_cards] key_file is one key, and each tenant signs its cards with its own: \
             leave it out, and create tenants with health_cards on"
                .into(),
        );
    }
    for (set, name) in [
        (&cfg.health_cards_issuer, "issuer"),
        (&cfg.health_cards_extra_keys_file, "extra_keys_file"),
    ] {
        if set.is_some() {
            tracing::warn!(
                "[health_cards] {name} is the setting of a server with one key file, and this \
                 process does not read it: set a tenant's issuer with PATCH /admin/tenants/{{name}} \
                 and replace its key with POST /admin/tenants/{{name}}/health-cards/rotate"
            );
        }
    }
    let role = cfg.role;
    let local = listener.local_addr()?;
    let routing = routing(&cfg, local)?;
    let pool_size = cfg.db_pool.unwrap_or(DEFAULT_HOST_POOL);
    let default_share = cfg
        .tenants
        .connections_per_tenant
        .unwrap_or((pool_size / 2).max(1))
        .min(pool_size);
    let login = cfg.oidc.is_some() || cfg.smart_demo_login;
    if cfg.auth || login {
        let loopback = local.ip().is_loopback();
        crate::check_login(&cfg, loopback)?;
    }
    // Any tenant can have SMART, whatever the process was started with, and each tenant's secrets
    // come from these two. Processes that disagree on them, or a standby that takes over with ones
    // it made up, would break every confidential client of every SMART tenant.
    check_secrets_pinned(role, &cfg.smart_dcr_token, &cfg.smart_confidential_secret)?;
    crate::fill_smart_credentials(&mut cfg.smart_dcr_token, &mut cfg.smart_confidential_secret)?;
    let shared = SharedConnections::connect(
        &url,
        &SharedOptions {
            pool_size,
            create_schema: role != Role::Replica,
        },
    )?;
    if !shared.row_security_applies() {
        if !cfg.tenants.allow_row_security_bypass {
            return Err(
                "the database role is a superuser or bypasses row-level security, so the database \
                 would not keep tenants apart: only this process's own statements would. Connect \
                 as an ordinary role that owns the database (see docs/clustering.md), or set \
                 [tenants] allow_row_security_bypass = true (REFHIR_ALLOW_ROW_SECURITY_BYPASS=1) to \
                 run like this anyway"
                    .into(),
            );
        }
        tracing::warn!(
            "the database role is a superuser or bypasses row-level security, so the database does \
             not keep tenants apart: only this process's own statements do \
             (allow_row_security_bypass is set)"
        );
    }
    refhir_fhir::retain_shared_catalogs(CATALOG_RETENTION);
    // The admin API makes and deletes tenants: a short token could be guessed.
    if let Some(token) = &cfg.tenants.admin_token {
        if !token.is_empty() && token.chars().count() < MIN_ADMIN_TOKEN_CHARS {
            return Err(format!(
                "the admin token ([tenants] admin_token or REFHIR_ADMIN_TOKEN) is shorter than \
                 {MIN_ADMIN_TOKEN_CHARS} characters; make one with `openssl rand -hex 32`"
            )
            .into());
        }
    }
    let host = TenantHost::new(HostConfig {
        routing: routing.clone(),
        admin_token: cfg.tenants.admin_token.clone(),
        role: role.name().to_string(),
        primary_url: cfg.primary_url.clone(),
        default_limits: cfg.tenants.limits.clone(),
        admin_separate: cfg.tenants.admin_bind.is_some(),
        gateway_tokens: cfg.gateway_tokens.clone(),
        max_request_bytes: cfg.max_request_bytes,
    });
    let streaming = cfg.commit_bus == crate::config::CommitBusKind::Primary;
    let secret = cfg.cluster_secret.clone().unwrap_or_default();
    let stream =
        (streaming && role != Role::Replica).then(|| refhir_server::CommitStream::new(&secret));
    let follower = match (streaming && role == Role::Replica, &cfg.primary_url) {
        (true, Some(primary)) => Some(refhir_server::CommitFollower::new(
            primary,
            &secret,
            cfg.gateway_tokens.clone(),
            true,
        )?),
        _ => None,
    };
    if let Some(follower) = &follower {
        let follower = follower.clone();
        host.set_commit_stream_status(move || follower.status());
    }
    let request_limit = cfg.request_limit(pool_size);
    let commit_limit = cfg.commit_limit(pool_size);
    match &request_limit {
        Some(limit) => tracing::info!(
            "at most {} requests in flight, for every tenant, {} of them kept for writes",
            limit.max(),
            limit.reserved_for_writes()
        ),
        None => tracing::info!("no limit on requests in flight"),
    }
    let manager = Arc::new_cyclic(|me| Manager {
        me: me.clone(),
        dcr_secret: cfg.smart_dcr_token.clone().unwrap_or_default(),
        confidential_secret: cfg.smart_confidential_secret.clone().unwrap_or_default(),
        login,
        url,
        shared: shared.clone(),
        host: host.clone(),
        routing,
        runtime: runtime.handle().clone(),
        entries: Mutex::new(HashMap::new()),
        failed: Mutex::new(HashMap::new()),
        opens: Permits::new(MAX_CONCURRENT_OPENS),
        default_share,
        warm_up_started: AtomicBool::new(false),
        cards_retry: AtomicBool::new(false),
        stream: stream.clone(),
        follower,
        request_limit,
        commit_limit,
        cfg,
    });
    host.set_admin(manager.clone());
    {
        let manager = Arc::downgrade(&manager);
        host.set_pool_stats(move |name| {
            manager
                .upgrade()?
                .opened(name)
                .and_then(|opened| opened.persistence.pool_stats())
        });
    }

    // The process answers from here on: tenants say they are starting until they are open.
    runtime.block_on(bootstrap.stop());
    let admin_listener = match &manager.cfg.tenants.admin_bind {
        Some(bind) => {
            let addr: SocketAddr = bind
                .parse()
                .map_err(|err| format!("[tenants] admin_bind `{bind}`: {err}"))?;
            Some(runtime.block_on(TcpListener::bind(addr))?)
        }
        None => None,
    };
    tracing::info!(
        "serving every tenant of the database as {} on http://{local}",
        role.name()
    );
    if let Some(admin) = &admin_listener {
        tracing::info!("admin API on http://{}", admin.local_addr()?);
    }

    manager.sync_registry();
    host.set_ready();
    manager.clone().start_background();
    // Only the process that writes makes tenants, and so only it has anything to get ready. A
    // standby is one from when it takes a tenant's lease (see `Manager::open`).
    if role == Role::Primary {
        manager.clone().start_warm_up();
    }

    let router = match &stream {
        Some(stream) => host.router_with(stream.router()),
        None => host.router(),
    };
    let admin_router = host.admin_router();
    runtime.block_on(async move {
        let main = axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(refhir_server::shutdown_signal());
        match admin_listener {
            Some(admin) => {
                let admin = axum::serve(admin, admin_router)
                    .with_graceful_shutdown(refhir_server::shutdown_signal());
                tokio::select! {
                    result = std::future::IntoFuture::into_future(main) => result?,
                    result = std::future::IntoFuture::into_future(admin) => result?,
                }
            }
            None => main.await?,
        }
        Ok::<(), std::io::Error>(())
    })?;
    tracing::info!("stopping; writing what each tenant buffered");
    let names: Vec<String> = manager
        .entries
        .lock()
        .expect("entries")
        .keys()
        .cloned()
        .collect();
    for name in names {
        manager.stop(
            &name,
            TenantState::Unavailable("the process is stopping".into()),
        );
    }
    Ok(())
}

/// How requests find their tenant, and each tenant's address.
fn routing(cfg: &ResolvedConfig, local: SocketAddr) -> Result<Routing, String> {
    let public_url = cfg
        .tenants
        .public_url
        .clone()
        .or_else(|| cfg.public_url.clone())
        .or_else(|| {
            // On a loopback bind the address a request arrives at is the one to name; anywhere
            // else it is a guess, and SMART and health cards would name it to the world.
            local.ip().is_loopback().then(|| format!("http://{local}"))
        });
    let routing = Routing {
        path_prefix: cfg.tenants.path_prefix.clone(),
        domain: cfg.tenants.domain.clone(),
        public_url,
    };
    routing.validate()?;
    if routing.public_url.is_none() {
        return Err(
            "--all-tenants on a non-loopback bind needs each tenant's address: set [tenants] \
             public_url (`https://fhir.example.com/t/{tenant}`) or --public-url"
                .into(),
        );
    }
    Ok(routing)
}

impl Manager {
    fn start_background(self: Arc<Self>) {
        let manager = self.clone();
        std::thread::Builder::new()
            .name("refhir-registry".into())
            .spawn(move || manager.watch_registry())
            .expect("registry thread");
        if self.cfg.role != Role::Replica {
            let manager = self.clone();
            std::thread::Builder::new()
                .name("refhir-purge".into())
                .spawn(move || loop {
                    std::thread::sleep(PURGE_EVERY);
                    manager.purge_due();
                })
                .expect("purge thread");
            // A thread of its own, so that `storage_bytes`, which a limit rests on, never waits.
            if let Some(every) = self.cfg.tenants.disk_check_interval {
                let manager = self.clone();
                std::thread::Builder::new()
                    .name("refhir-disk".into())
                    .spawn(move || {
                        let mut measured = HashMap::new();
                        loop {
                            manager.measure_disks(every, &mut measured);
                            std::thread::sleep(every.min(DISK_POLL));
                        }
                    })
                    .expect("disk thread");
            }
            let manager = self;
            std::thread::Builder::new()
                .name("refhir-storage".into())
                .spawn(move || loop {
                    manager.measure_storage();
                    std::thread::sleep(manager.cfg.tenants.storage_check_interval);
                })
                .expect("storage thread");
        }
    }

    /// Reads the registry again whenever it is announced as changed, and every few seconds.
    fn watch_registry(self: Arc<Self>) {
        let changes = self.shared.watch_registry();
        let mut last = String::new();
        loop {
            changes.wait(REGISTRY_POLL);
            match self.shared.registry_signature() {
                // Unchanged, unless a tenant that failed to open is due another try.
                Ok(signature) if signature == last && !self.retry_due() => continue,
                Ok(signature) => last = signature,
                Err(err) => {
                    tracing::warn!("cannot read the tenant registry: {err}");
                    continue;
                }
            }
            self.sync_registry();
        }
    }

    /// Notes that tenant `name` failed to open once more, and when it may be tried again.
    fn note_failure(&self, name: &str) {
        let mut failed = self.failed.lock().expect("failed");
        let attempts = failed.get(name).map_or(0, |(attempts, _)| *attempts) + 1;
        failed.insert(
            name.to_string(),
            (attempts, std::time::Instant::now() + retry_delay(attempts)),
        );
    }

    fn forget_failures(&self, name: &str) {
        self.failed.lock().expect("failed").remove(name);
    }

    /// Whether tenant `name` may be tried: it has not failed, or its wait is over.
    fn may_try(&self, name: &str) -> bool {
        self.failed
            .lock()
            .expect("failed")
            .get(name)
            .is_none_or(|(_, again)| *again <= std::time::Instant::now())
    }

    /// Whether some tenant that failed to open is due another try, or a change to a tenant's
    /// Health Cards is waiting to be applied.
    fn retry_due(&self) -> bool {
        if self.cards_retry.load(Ordering::SeqCst) {
            return true;
        }
        let now = std::time::Instant::now();
        self.failed
            .lock()
            .expect("failed")
            .values()
            .any(|(_, again)| *again <= now)
    }

    /// Opens what the registry has and this process does not serve, and stops what it no longer
    /// has.
    fn sync_registry(self: &Arc<Self>) {
        // A change that still cannot be applied sets this again below.
        self.cards_retry.store(false, Ordering::SeqCst);
        let tenants = match self.shared.list_tenants() {
            Ok(tenants) => tenants,
            Err(err) => {
                tracing::warn!("cannot read the tenant registry: {err}");
                return;
            }
        };
        let listed: HashMap<String, Tenant> = tenants
            .into_iter()
            .map(|tenant| (tenant.name.clone(), tenant))
            .collect();
        let known: Vec<String> = self
            .entries
            .lock()
            .expect("entries")
            .keys()
            .cloned()
            .collect();
        for name in known {
            match listed.get(&name) {
                Some(tenant) if !tenant.is_deleted() => {}
                Some(_) => self.stop(&name, TenantState::Deleted),
                None => {
                    self.stop(&name, TenantState::Deleted);
                    self.host.remove(&name);
                    self.entries.lock().expect("entries").remove(&name);
                }
            }
        }
        for (name, tenant) in listed {
            if tenant.is_deleted() {
                // One that is being loaded is not here yet, so it has no state to answer from.
                if tenant.phase != Some(Phase::Loading) && self.host.state(&name).is_none() {
                    self.host
                        .set(&name, TenantState::Deleted, TenantLimits::default());
                }
                continue;
            }
            let wanted = {
                let mut entries = self.entries.lock().expect("entries");
                let entry = entries.entry(name.clone()).or_default();
                let fresh =
                    entry.opened.is_none() && self.may_try(&name) && entry.busy.try_lock().is_ok();
                if fresh {
                    entry.cancelled.store(false, Ordering::SeqCst);
                }
                fresh
            };
            if wanted {
                let manager = self.clone();
                std::thread::Builder::new()
                    .name(format!("refhir-open-{name}"))
                    .spawn(move || {
                        if let Err(err) = manager.ensure_open(&name, &tenant) {
                            tracing::error!("tenant `{name}` cannot be served: {err}");
                        }
                    })
                    .expect("opener thread");
            } else {
                self.apply_changes(&name, &tenant);
            }
        }
    }

    /// Makes an open tenant serve what the registry now says of it: its limits, its address, the
    /// issuer its cards name, the key another process rotated. A tenant that starts or stops
    /// issuing cards is opened again, since what it is made of changes. Does nothing for a tenant
    /// it already acted on.
    fn apply_changes(self: &Arc<Self>, name: &str, tenant: &Tenant) {
        let Some(opened) = self.opened(name) else {
            // Whoever opens it reads its settings then; until then its limits are only reported.
            let entries = self.entries.lock().expect("entries");
            if entries
                .get(name)
                .is_some_and(|entry| entry.opened.is_none())
            {
                self.host
                    .set_limits(name, self.limits_of(&Self::settings_of(tenant)));
            }
            return;
        };
        // One pass at a time, from the registry as it is now: a pass that read the tenant before a
        // newer change was made must not put back what that change replaced.
        let mut applied = opened.applied.lock().expect("applied");
        if *applied == tenant.updated_at {
            return;
        }
        let tenant = match self.shared.get_tenant(name) {
            Ok(Some(latest)) if !latest.is_deleted() => latest,
            // Deleted or gone: the registry pass stops serving it.
            Ok(_) => return,
            Err(err) => {
                tracing::warn!("tenant `{name}`: its changes are not applied yet: {err}");
                self.cards_retry.store(true, Ordering::SeqCst);
                return;
            }
        };
        if *applied == tenant.updated_at {
            return;
        }
        let settings = Self::settings_of(&tenant);
        // First, as nothing below can fail or put it off.
        self.apply_limits(name, &opened, &settings);
        // A tenant given other packages is opened again, which installs them; what its primary
        // installs reaches a replica's catalog as any install does.
        let packages_changed = {
            let mut packages = opened.packages.lock().expect("packages");
            let changed = *packages != settings.packages;
            if self.cfg.role == Role::Replica {
                packages.clone_from(&settings.packages);
            }
            changed && self.cfg.role != Role::Replica
        };
        if packages_changed || settings.health_cards.enabled != opened.cards.is_some() {
            // What the tenant is made of changes: it is opened again, from what the registry says
            // by then.
            *applied = tenant.updated_at;
            self.reopen(name);
            return;
        }
        opened.app.set_read_only(settings.read_only);
        opened.app.set_public_url(self.address(name, &settings));
        opened.app.set_smart_trust(settings.smart_trust.clone());
        self.warn_of_cards_address(name, &settings);
        let Some(cards) = &opened.cards else {
            *applied = tenant.updated_at;
            return;
        };
        let result = cards
            .set_issuer(settings.health_cards.issuer.as_deref())
            .and_then(|()| cards.refresh(opened.auth_store.as_ref()));
        match result {
            Ok(rotated) => {
                if rotated {
                    tracing::info!(
                        "tenant `{name}` signs its health cards with key {}",
                        cards.kid()
                    );
                }
                *applied = tenant.updated_at;
            }
            Err(err) => {
                tracing::warn!(
                    "tenant `{name}`: its health card settings are not applied yet: {err}"
                );
                self.cards_retry.store(true, Ordering::SeqCst);
            }
        }
    }

    /// Holds an open tenant to the limits `settings` gives it, from its next request.
    fn apply_limits(&self, name: &str, opened: &Opened, settings: &TenantSettings) {
        let limits = self.limits_of(settings);
        opened
            .persistence
            .set_connection_share(self.share_of(&limits));
        let storage = limits.storage_bytes;
        let before = self.host.set_limits(name, limits);
        // The limit is compared with the last measurement, which can be minutes old, or not made
        // yet: a new limit is held against what the tenant stores now. Not on a replica, which
        // sends writes on to the primary and would never measure again.
        if self.cfg.role != Role::Replica
            && storage.is_some()
            && before.is_some_and(|before| before.storage_bytes != storage)
        {
            self.measure_tenant_storage(name, opened);
        }
    }

    /// Stops serving tenant `name` and opens it again, from a thread of its own.
    fn reopen(self: &Arc<Self>, name: &str) {
        let manager = self.clone();
        let name = name.to_string();
        let spawned = std::thread::Builder::new()
            .name(format!("refhir-reopen-{name}"))
            .spawn(move || {
                manager.stop(&name, TenantState::Starting);
                manager.reopen_later(&name);
            });
        if let Err(err) = spawned {
            tracing::warn!("cannot open the tenant again: {err}");
        }
    }

    fn settings_of(tenant: &Tenant) -> TenantSettings {
        serde_json::from_value(tenant.settings.clone()).unwrap_or_else(|err| {
            tracing::warn!(
                "tenant `{}` has settings this release does not read ({err}); serving it with none",
                tenant.name
            );
            TenantSettings::default()
        })
    }

    fn limits_of(&self, settings: &TenantSettings) -> TenantLimits {
        settings.limits.or(&self.cfg.tenants.limits)
    }

    /// The connections of the pool a tenant with `limits` may hold at once.
    fn share_of(&self, limits: &TenantLimits) -> usize {
        limits.connections.unwrap_or(self.default_share)
    }

    /// The address tenant `name` is reached at: its own, or else the one the host's template
    /// makes.
    fn address(&self, name: &str, settings: &TenantSettings) -> Option<String> {
        settings
            .public_url
            .clone()
            .or_else(|| self.routing.public_url(name))
    }

    /// Logs when tenant `name`'s cards name its address as their issuer and no verifier accepts
    /// it, as a server with one key file says at its start.
    fn warn_of_cards_address(&self, name: &str, settings: &TenantSettings) {
        if !settings.health_cards.enabled || settings.health_cards.issuer.is_some() {
            return;
        }
        if let Some(address) = self.address(name, settings) {
            if let Ok(Some(warning)) = crate::health_cards_address(Some(&address), true) {
                tracing::warn!("tenant `{name}`: {warning}");
            }
        }
    }

    /// Refuses `address` for tenant `name` when another tenant is reached at it: the two would
    /// name one SMART issuer and one card `iss`, each with keys of its own.
    fn refuse_taken_address(&self, name: &str, address: Option<&str>) -> Result<(), AdminError> {
        let Some(address) = address else {
            return Ok(());
        };
        let tenants = self.shared.list_tenants().map_err(Self::admin_error)?;
        let taken = tenants.iter().find(|other| {
            other.name != name
                && self
                    .address(&other.name, &Self::settings_of(other))
                    .as_deref()
                    == Some(address)
        });
        match taken {
            Some(other) => Err(AdminError::new(
                StatusCode::CONFLICT,
                format!(
                    "{address} is the address of tenant `{}`: each tenant needs one of its own",
                    other.name
                ),
            )),
            None => Ok(()),
        }
    }

    /// Opens tenant `name` unless it is open, and waits until it is. Blocks.
    fn ensure_open(self: &Arc<Self>, name: &str, tenant: &Tenant) -> Result<(), String> {
        let (busy, cancelled) = {
            let mut entries = self.entries.lock().expect("entries");
            let entry = entries.entry(name.to_string()).or_default();
            (entry.busy.clone(), entry.cancelled.clone())
        };
        let _busy = busy.lock().unwrap_or_else(|p| p.into_inner());
        if self.opened(name).is_some() {
            return Ok(());
        }
        let settings = Self::settings_of(tenant);
        let limits = self.limits_of(&settings);
        // A tenant created before the host refused open tenants, or by `refhir tenant create`.
        if let Some(refusal) = crate::open_tenant_refusal(&self.cfg, settings.smart) {
            let err = format!("tenant `{name}` is not served: {refusal}");
            self.host
                .set(name, TenantState::Unavailable(err.clone()), limits);
            self.note_failure(name);
            return Err(err);
        }
        let measure = limits.storage_bytes.is_some();
        self.host.set(name, TenantState::Starting, limits.clone());
        match self.open(name, &settings, &limits, &cancelled) {
            Ok(Some(opened)) => {
                *opened.applied.lock().expect("applied") = tenant.updated_at.clone();
                let opened = Arc::new(opened);
                {
                    // Together, so `apply_changes` does not take it for one that is not open and
                    // give it limits that are older than these.
                    let mut entries = self.entries.lock().expect("entries");
                    self.host
                        .set(name, TenantState::Ready(opened.app.clone()), limits);
                    if let Some(entry) = entries.get_mut(name) {
                        entry.opened = Some(opened.clone());
                    }
                }
                self.forget_failures(name);
                // Only now, so that whoever asks for a tenant that was loaded from an archive is
                // told it is active when it is.
                if tenant.phase == Some(Phase::Loading) && self.cfg.role != Role::Replica {
                    if let Err(err) = self.shared.load_opened(tenant) {
                        tracing::warn!("tenant `{name}` is open and still says `loading`: {err}");
                    }
                }
                // A storage limit holds from the first request, not from the first measurement.
                if measure {
                    self.measure_tenant_storage(name, &opened);
                }
                tracing::info!("serving tenant {name}");
                // Changed while it opened: it was opened as the registry said when it was read.
                if let Ok(Some(latest)) = self.shared.get_tenant(name) {
                    if !latest.is_deleted() && latest.updated_at != tenant.updated_at {
                        self.apply_changes(name, &latest);
                    }
                }
                Ok(())
            }
            Ok(None) => Ok(()),
            Err(err) => {
                self.host
                    .set_state(name, TenantState::Unavailable(err.clone()));
                self.note_failure(name);
                Err(err)
            }
        }
    }

    fn opened(&self, name: &str) -> Option<Arc<Opened>> {
        self.entries
            .lock()
            .expect("entries")
            .get(name)
            .and_then(|entry| entry.opened.clone())
    }

    /// Builds tenant `name`'s server for this process's role. `None` when it was cancelled while
    /// it waited (it was deleted, or the process is stopping).
    fn open(
        self: &Arc<Self>,
        name: &str,
        settings: &TenantSettings,
        limits: &TenantLimits,
        cancelled: &AtomicBool,
    ) -> Result<Option<Opened>, String> {
        let persistence =
            PostgresPersistence::open_tenant(&self.shared, name, self.share_of(limits))
                .map_err(|err| err.to_string())?;
        let store: Arc<dyn ConformanceStore> = Arc::new(persistence.clone());
        let auth_store: Arc<dyn AuthStore> = Arc::new(persistence.clone());
        let as_persistence: Arc<dyn Persistence> = Arc::new(persistence.clone());
        let objects = match &self.cfg.objects {
            Some(objects) => Some(objects.for_tenant(Some(name))?),
            None => None,
        };
        let as_persistence = match &objects {
            Some(objects) => objects.wrap(as_persistence),
            None => as_persistence,
        };
        let replica = self.cfg.role == Role::Replica;
        let mut watcher = None;
        let mut lease_guard = ReleaseLease(None);
        let (db, catalog) = if replica {
            let mut attempts = 0u64;
            let db = loop {
                if cancelled.load(Ordering::SeqCst) {
                    return Ok(None);
                }
                match Database::open_read_only(as_persistence.clone()) {
                    Ok(db)
                        if store
                            .load_packages()
                            .is_ok_and(|packages| !packages.is_empty()) =>
                    {
                        break Arc::new(db)
                    }
                    _ => {}
                }
                if attempts % 10 == 0 {
                    tracing::info!("tenant `{name}` waits for its primary");
                }
                attempts += 1;
                std::thread::sleep(Duration::from_secs(1));
            };
            let _permit = self.opens.acquire();
            let (loaded, version) = Catalog::open_consistent(store.as_ref(), CatalogClock::Stable)
                .map_err(|err| err.to_string())?;
            let catalog = Arc::new(RwLock::new(loaded));
            match &self.follower {
                Some(follower) => {
                    let _enter = self.runtime.enter();
                    let source = follower.source(Some(name.to_string()), as_persistence.clone());
                    db.start_follower(source, crate::REPLICA_NOTIFIED_REFRESH);
                }
                None => db.start_refresher(crate::REPLICA_NOTIFIED_REFRESH),
            }
            watcher = Some(refhir_fhir::watch_catalog(
                store.clone(),
                &catalog,
                version,
                crate::CATALOG_POLL,
                CatalogClock::Stable,
            ));
            (db, catalog)
        } else {
            {
                let host = self.host.clone();
                let manager = Arc::downgrade(self);
                let tenant = name.to_string();
                persistence.on_writer_lease_lost(move |reason| {
                    tracing::error!("tenant `{tenant}` lost its writer lease: {reason}");
                    if let Some(manager) = manager.upgrade() {
                        let tenant = tenant.clone();
                        // Not on the lease thread, which checks the other tenants.
                        std::thread::spawn(move || {
                            manager.stop(
                                &tenant,
                                TenantState::Unavailable("another process took it over".into()),
                            );
                            manager.reopen_later(&tenant);
                        });
                    } else {
                        host.set_state(
                            &tenant,
                            TenantState::Unavailable("another process took it over".into()),
                        );
                    }
                });
            }
            let mut said = false;
            loop {
                if cancelled.load(Ordering::SeqCst) {
                    return Ok(None);
                }
                match persistence
                    .try_acquire_writer_lease()
                    .map_err(|err| err.to_string())?
                {
                    Lease::Held { .. } => break,
                    Lease::Busy => {
                        if !said {
                            tracing::info!(
                                "tenant `{name}`: another process holds its writer lease; waiting \
                                 for it"
                            );
                            self.host.set_state(
                                name,
                                TenantState::Unavailable(
                                    "another process holds its writer lease".into(),
                                ),
                            );
                            said = true;
                        }
                        std::thread::sleep(LEASE_RETRY);
                    }
                }
            }
            // From here a failure gives the lease back, and the permit bounds the heavy part.
            lease_guard = ReleaseLease(Some(persistence.clone()));
            let _permit = self.opens.acquire();
            if self.cfg.role == Role::Standby {
                // Holding a tenant's lease makes this process its primary, and so the one that
                // changes tenants.
                self.host.set_role("primary");
                self.clone().start_warm_up();
            }
            crate::import::refuse_unfinished(as_persistence.as_ref())?;
            let db = Arc::new(Database::open(as_persistence).map_err(|err| err.to_string())?);
            if let Some(limit) = &self.commit_limit {
                db.set_commit_limit(limit.clone());
            }
            db.set_transaction_limits(self.cfg.transaction_limits);
            let catalog = Arc::new(RwLock::new(
                Catalog::open(store.as_ref()).map_err(|err| err.to_string())?,
            ));
            {
                // Nothing answers yet: the catalog is rebuilt in place, and what a change of the
                // tenant's terminology would make of it waits for `share_catalog` below.
                let mut starting = catalog.write().expect("catalog");
                starting.set_rebuild_in_place(true);
                starting.set_detach_deferred(true);
            }
            let prepared = (|| -> Result<(), Box<dyn std::error::Error>> {
                crate::config::check_release_matches_database(
                    release_from_plan(&self.cfg.packages),
                    store.as_ref(),
                )?;
                refhir_fhir::collect_superseded(store.as_ref(), &db, &catalog);
                let PackagePlan::Bundled(release, mut extra) = self.cfg.packages.clone();
                extra.extend(settings.packages.iter().cloned());
                crate::install_packages(
                    store.as_ref(),
                    &db,
                    &catalog,
                    &PackagePlan::Bundled(release, extra),
                )?;
                refhir_fhir::run_backfills(store.as_ref(), &db, &catalog)?;
                refhir_fhir::repair_conformance(store.as_ref(), &db, &catalog)?;
                Ok(())
            })();
            catalog
                .write()
                .expect("catalog")
                .set_rebuild_in_place(false);
            if let Err(err) = prepared {
                persistence.release_writer_lease();
                return Err(err.to_string());
            }
            // The installs above changed the catalog in place and left it a copy of its own. If
            // what it holds is what other tenants hold, it is put with theirs: a process that
            // serves many tenants keeps one copy of the definitions they have in common.
            match refhir_fhir::share_catalog(store.as_ref(), &catalog) {
                Ok(true) => tracing::info!("tenant `{name}` shares its catalog with the others"),
                Ok(false) => tracing::info!(
                    "tenant `{name}` keeps a catalog of its own: its definitions are not only \
                     what the tenants share"
                ),
                // A catalog that could not be made the tenant's own does not see what the tenant
                // wrote: the tenant is not served with it.
                Err(err) => {
                    persistence.release_writer_lease();
                    return Err(format!(
                        "tenant `{name}` could not settle its catalog: {err}"
                    ));
                }
            }
            (db, catalog)
        };
        if let Some(objects) = &objects {
            db.set_before_commit(Arc::new(refhir_fhir::OffloadBinaries(objects.clone())));
        }
        let policy = refhir_fhir::ReferencePolicy::parse(&self.cfg.references)
            .ok_or_else(|| "--references must be strict or fhir".to_string())?;
        {
            let mut current = catalog.write().expect("catalog");
            current.set_reference_policy(policy);
            current.set_update_create(settings.update_as_create || self.cfg.update_as_create);
        }
        refhir_fhir::start_text_rows(&db, &catalog, self.cfg.text_rows, !replica)
            .map_err(|err| format!("tenant `{name}` could not set up text rows: {err}"))?;
        let dcr = tenant_secret(&self.dcr_secret, name, "smart-dcr-token");
        let confidential = tenant_secret(&self.confidential_secret, name, "smart-confidential");
        let smart = if settings.smart {
            let tables = if replica {
                let tables = refhir_server::SmartStore::open_reader(auth_store.clone());
                wait_for(name, cancelled, "its SMART signing key", || {
                    tables.init_signing_key()
                })?;
                tables
            } else {
                let tables =
                    refhir_server::SmartStore::try_open(auth_store.clone(), confidential.clone())
                        .map_err(|err| err.to_string())?;
                tables.init_signing_key()?;
                tables
            };
            Some(Arc::new(tables))
        } else {
            None
        };
        let health_cards = if settings.health_cards.enabled {
            let key = if replica {
                wait_for(name, cancelled, "its health card key", || {
                    refhir_server::IssuerKey::for_tenant(auth_store.as_ref(), false).map(|_| ())
                })?;
                refhir_server::IssuerKey::for_tenant(auth_store.as_ref(), false)?
            } else {
                refhir_server::IssuerKey::for_tenant(auth_store.as_ref(), true)?
            };
            key.set_issuer(settings.health_cards.issuer.as_deref())
                .map_err(|err| format!("the tenant's health card issuer: {err}"))?;
            Some(Arc::new(key))
        } else {
            None
        };
        self.warn_of_cards_address(name, settings);
        let export_dir = PathBuf::from(&self.cfg.export_dir).join(name);
        let config = refhir_server::ServerConfig {
            auth: settings.smart,
            export_dir: export_dir.to_string_lossy().into_owned(),
            terminology_urls: self.cfg.terminology_urls.clone(),
            sdc_archiver: self.cfg.sdc_archiver,
            public_url: self.address(name, settings),
            smart_patient: self.cfg.smart_patient.clone(),
            smart_encounter: self.cfg.smart_encounter.clone(),
            smart_fhir_user: self.cfg.smart_fhir_user.clone(),
            smart_dcr_token: Some(dcr),
            smart_confidential_secret: Some(confidential),
            smart_public_client_scopes: self.cfg.smart_public_client_scopes.clone(),
            oidc: self.cfg.oidc.clone(),
            smart_demo_login: self.cfg.smart_demo_login,
            health_cards: health_cards.clone(),
            smart,
            primary_url: self.cfg.primary_url.clone(),
            tenant: Some(name.to_string()),
            max_staleness: Duration::from_secs(5),
            ready_timeout: Duration::from_secs(2),
            ready_cache: Duration::from_secs(1),
            min_ts_wait: Duration::from_millis(250),
            sync_token_recheck: Duration::from_secs(30),
            default_page_size: self.cfg.default_page_size,
            max_request_bytes: self.cfg.max_request_bytes,
            gateway_tokens: self.cfg.gateway_tokens.clone(),
            max_assumptions: self.cfg.max_assumptions,
            subscription_private_endpoints: self.cfg.subscription_private_endpoints,
            subscription_allowed_endpoints: self.cfg.subscription_allowed_endpoints.clone(),
            subscription_retry: self.cfg.subscription_retry,
            jobs: Some(refhir_server::SharedJobStore::new(Arc::new(
                persistence.clone(),
            ))),
            objects,
            governance: self.cfg.governance.clone(),
            governance_store: Some(refhir_server::SharedGovernanceStore::new(Arc::new(
                persistence.clone(),
            ))),
            deidentify: self.cfg.deidentify.clone(),
            mcp: self.cfg.mcp.clone(),
            events: self.cfg.events.clone(),
            search: self.cfg.search.clone(),
            request_limit: self.request_limit.clone(),
            smart_trust: settings.smart_trust.clone(),
        };
        // Opened: the lease is the tenant's now.
        lease_guard.0 = None;
        // The server starts tasks on the runtime.
        let _enter = self.runtime.enter();
        if let (Some(stream), false) = (&self.stream, replica) {
            stream.attach(Some(name.to_string()), &db);
        }
        let app = refhir_server::tenant_app(db.clone(), catalog.clone(), store, config);
        app.set_read_only(settings.read_only);
        Ok(Some(Opened {
            persistence,
            db,
            catalog,
            app: Arc::new(app),
            watcher: Mutex::new(watcher),
            cards: health_cards,
            auth_store,
            applied: Mutex::new(String::new()),
            packages: Mutex::new(settings.packages.clone()),
        }))
    }

    /// Stops serving tenant `name`, which then answers as `state` says: ends its sockets and
    /// background work, writes what it buffered, and gives up its writer lease.
    fn stop(&self, name: &str, state: TenantState) {
        let (busy, cancelled) = {
            let entries = self.entries.lock().expect("entries");
            match entries.get(name) {
                Some(entry) => (entry.busy.clone(), entry.cancelled.clone()),
                None => {
                    drop(entries);
                    self.host.set_state(name, state);
                    return;
                }
            }
        };
        // An opener waiting for the lease gives up, and then lets go of `busy`.
        cancelled.store(true, Ordering::SeqCst);
        self.forget_failures(name);
        let _busy = busy.lock().unwrap_or_else(|p| p.into_inner());
        // No new requests from here on.
        self.host.set_state(name, state);
        let opened = self
            .entries
            .lock()
            .expect("entries")
            .get_mut(name)
            .and_then(|entry| entry.opened.take());
        if let Some(stream) = &self.stream {
            stream.detach(&Some(name.to_string()));
        }
        if let Some(follower) = &self.follower {
            follower.forget(&Some(name.to_string()));
        }
        if let Some(opened) = opened {
            self.runtime.block_on(opened.app.shut_down());
            if let Some(watcher) = opened.watcher.lock().expect("watcher").take() {
                watcher.stop();
            }
            opened.persistence.release_writer_lease();
            tracing::info!("stopped serving tenant {name}");
        }
    }

    /// Gets ready, in the background, what the first tenant made over HTTP would otherwise do in its
    /// request: the process makes a tenant of its own for the purpose (see
    /// [`refhir_postgres::WARM_TENANT`]), opens it as it opens any, and removes it again. Opening
    /// it stores the release's packages for all tenants if the database does not have them, and
    /// compiles the catalogs that a new tenant starts from and ends with, which the process then
    /// keeps (see `CATALOG_RETENTION`), so the tenants made later find them.
    fn start_warm_up(self: Arc<Self>) {
        if !self.cfg.tenants.warm_up || self.warm_up_started.swap(true, Ordering::SeqCst) {
            return;
        }
        let spawned = std::thread::Builder::new()
            .name("refhir-warm-up".into())
            .spawn(move || self.warm_up());
        if let Err(err) = spawned {
            tracing::warn!("cannot start the warm-up of new tenants: {err}");
        }
    }

    fn warm_up(self: &Arc<Self>) {
        let started = std::time::Instant::now();
        let name = refhir_postgres::WARM_TENANT;
        if let Err(err) = self.shared.make_warm_tenant() {
            tracing::warn!("new tenants are not warmed up: {err}");
            return;
        }
        let cancelled = AtomicBool::new(false);
        let settings = TenantSettings::default();
        let limits = self.limits_of(&settings);
        let warmed = match self.open(name, &settings, &limits, &cancelled) {
            Ok(Some(opened)) => {
                self.runtime.block_on(opened.app.shut_down());
                if let Some(watcher) = opened.watcher.lock().expect("watcher").take() {
                    watcher.stop();
                }
                opened.persistence.release_writer_lease();
                true
            }
            Ok(None) => false,
            Err(err) => {
                tracing::warn!(
                    "new tenants are not warmed up, so the first one makes what they start from: \
                     {err}"
                );
                false
            }
        };
        match self.shared.remove_warm_tenant() {
            Ok(_) if warmed => tracing::info!(
                "ready to make tenants: the packages and catalogs they start from are in place, in \
                 {:.1?}",
                started.elapsed()
            ),
            Ok(_) => {}
            Err(err) => tracing::warn!("the tenant made to warm up could not be removed: {err}"),
        }
    }

    /// A tenant that lost its lease is opened again, which waits for the lease as a standby does.
    fn reopen_later(self: &Arc<Self>, name: &str) {
        let tenant = match self.shared.get_tenant(name) {
            Ok(Some(tenant)) if !tenant.is_deleted() => tenant,
            _ => return,
        };
        if let Some(entry) = self.entries.lock().expect("entries").get_mut(name) {
            entry.cancelled.store(false, Ordering::SeqCst);
        }
        if let Err(err) = self.ensure_open(name, &tenant) {
            tracing::error!("tenant `{name}` cannot be served: {err}");
        }
    }

    /// Removes the files and the rows of the deleted tenants whose grace period is over.
    fn purge_due(&self) {
        let due = match self.shared.tenants_due_for_purge() {
            Ok(due) => due,
            Err(err) => {
                tracing::warn!("cannot look for deleted tenants: {err}");
                return;
            }
        };
        for name in due {
            let _ = self.purge(&name, Purge::Due);
        }
    }

    /// Changes how long a tenant that is closed already is kept, or with no time left removes it
    /// now. What cannot be done leaves it as it was.
    fn change_closed(&self, name: &str, grace: Grace) -> Result<Value, AdminError> {
        if grace.is_zero() {
            let tenant = self
                .shared
                .get_tenant(name)
                .map_err(Self::admin_error)?
                .ok_or_else(|| AdminError::not_found(name))?;
            let mut body = self.describe(&tenant);
            let rows = self.purge(name, Purge::Closed).map_err(Self::admin_error)?;
            body["status"] = json!("removed");
            body["removed_rows"] = json!(rows);
            return Ok(body);
        }
        let tenant = self
            .shared
            .keep_deleted_tenant(name, keep(grace))
            .map_err(Self::admin_error)?
            .ok_or_else(|| AdminError::not_found(name))?;
        tracing::info!(
            tenant = name,
            remote = refhir_server::tenancy::admin_peer().map(|ip| ip.to_string()),
            "closed tenant is kept until {}",
            tenant.purge_after.as_deref().unwrap_or("told otherwise")
        );
        Ok(self.describe(&tenant))
    }

    /// The refusal of a name that a tenant which is not served still has.
    fn name_is_kept(tenant: &Tenant) -> AdminError {
        let name = &tenant.name;
        let why = match (tenant.phase, &tenant.purge_after) {
            (Some(Phase::Loading), _) => "is being loaded from an archive".to_string(),
            (Some(Phase::Removing), _) => "is being removed: ask again when it is gone".to_string(),
            (None, Some(day)) => format!(
                "is deleted and waits to be removed: restore it, or create it again after {day}"
            ),
            (None, None) => format!(
                "is deleted, and its rows are kept: restore it, or remove it with \
                 DELETE /admin/tenants/{name}?grace=0"
            ),
        };
        AdminError::new(StatusCode::CONFLICT, format!("tenant `{name}` {why}"))
    }

    /// Removes what tenant `name`, which is being removed, keeps in the object store.
    fn remove_files(
        &self,
        name: &str,
        recorded: u64,
    ) -> Result<(), refhir_persistence::PersistError> {
        use crate::config::RemovedFiles::{Kept, Removed};
        match crate::config::remove_tenant_files(self.cfg.objects.as_ref(), name, recorded) {
            Ok(Removed(0)) => {}
            Ok(Removed(files)) => {
                tracing::info!("removed deleted tenant {name}: {files} files in the store");
            }
            Ok(Kept(why)) => tracing::warn!("{why}"),
            Err(err) => return Err(refhir_persistence::PersistError::Definite(err)),
        }
        Ok(())
    }

    fn purge(&self, name: &str, which: Purge) -> Result<u64, refhir_persistence::PersistError> {
        self.stop(name, TenantState::Deleted);
        let files = |name: &str, recorded: u64| self.remove_files(name, recorded);
        let removed = match which {
            Purge::Due => self.shared.purge_tenant(name, &files),
            Purge::Closed => self.shared.remove_deleted_tenant(name, &files),
        };
        match removed {
            Ok(rows) => {
                tracing::info!("removed deleted tenant {name}: {rows} rows");
                let index = self
                    .cfg
                    .search
                    .tantivy_dir
                    .join(refhir_server::search_tenant_dir(Some(name)));
                if index.exists() {
                    if let Err(err) = std::fs::remove_dir_all(&index) {
                        tracing::warn!("search index of tenant `{name}` not removed: {err}");
                    }
                }
                self.host.remove(name);
                self.entries.lock().expect("entries").remove(name);
                Ok(rows)
            }
            Err(err) => {
                tracing::warn!("deleted tenant `{name}` not removed yet: {err}");
                Err(err)
            }
        }
    }

    fn opened_tenants(&self) -> Vec<(String, Arc<Opened>)> {
        self.entries
            .lock()
            .expect("entries")
            .iter()
            .filter_map(|(name, entry)| entry.opened.clone().map(|opened| (name.clone(), opened)))
            .collect()
    }

    /// Records an admin action in tenant `name`'s audit trail, and in the log, with the address
    /// it came from. The log line is kept also where the trail is not, such as for a tenant
    /// removed at once.
    fn record_admin(&self, name: &str, subtype: &str, action: &str, detail: &Value) {
        let remote = refhir_server::tenancy::admin_peer();
        tracing::info!(
            tenant = name,
            remote = remote.map(|ip| ip.to_string()).as_deref(),
            "admin {subtype}"
        );
        match self.opened(name) {
            Some(opened) => opened.app.governance.record_admin(subtype, action, detail),
            None => tracing::warn!(
                "tenant `{name}` is not open here, so {subtype} is not in its audit trail"
            ),
        }
    }

    fn measure_storage(&self) {
        for (name, opened) in self.opened_tenants() {
            self.measure_tenant_storage(&name, &opened);
        }
    }

    fn measure_tenant_storage(&self, name: &str, opened: &Opened) {
        match opened.persistence.storage_usage() {
            Ok(usage) => self.host.set_storage(name, self.stored_bytes(&usage)),
            Err(err) => tracing::warn!("cannot measure what tenant `{name}` stores: {err}"),
        }
    }

    fn stored_bytes(&self, usage: &StorageUsage) -> StoredBytes {
        StoredBytes {
            total: usage.bytes(),
            // A host that went back to `backend = "local"` still says what it left in the store.
            objects: (self.cfg.objects.is_some() || usage.objects > 0)
                .then_some(usage.object_bytes),
        }
    }

    /// Measures the disk of the open tenants that are not in `measured` within `every`. One that
    /// could not be measured waits its turn again like the rest.
    fn measure_disks(&self, every: Duration, measured: &mut HashMap<String, Instant>) {
        measured.retain(|_, at| at.elapsed() < every);
        for (name, opened) in self.opened_tenants() {
            if measured.contains_key(&name) {
                continue;
            }
            self.measure_disk(&name, &opened);
            measured.insert(name, Instant::now());
        }
    }

    /// Apart from `storage_usage`, whose figure a limit rests on: if this one cannot be had, that
    /// one still is, and the last disk figures stand with their age.
    fn measure_disk(&self, name: &str, opened: &Opened) {
        match opened.persistence.disk_usage() {
            Ok(usage) => self.host.set_disk(
                name,
                DiskBytes {
                    records: usage.records(),
                    audit: usage.audit,
                },
            ),
            Err(err) => tracing::warn!("cannot measure the disk tenant `{name}` takes: {err}"),
        }
    }

    /// The JSON the admin API answers with for `tenant`.
    fn describe(&self, tenant: &Tenant) -> Value {
        let settings = Self::settings_of(tenant);
        let mut body = json!({
            "name": tenant.name,
            "id": tenant.id,
            "created_at": tenant.created_at,
            "status": tenant.status(),
            "settings": tenant.settings,
            "primary_running": tenant.primary_running,
            // The address in effect: the tenant's own (`settings.public_url`), or the template's.
            "public_url": self.address(&tenant.name, &settings),
        });
        // Always the object, whether the tenant was made with `true` or with an issuer.
        body["settings"]["health_cards"] = settings.health_cards.report();
        if let Some(at) = &tenant.deleted_at {
            body["deleted_at"] = json!(at);
            body["purge_after"] = json!(tenant.purge_after);
        }
        if let Some(opened) = self.opened(&tenant.name) {
            if let Some(cards) = &opened.cards {
                body["health_cards"] = Self::cards_report(cards);
            }
            let store: &dyn ConformanceStore = &opened.persistence;
            if let Ok(packages) = store.load_packages() {
                let mut packages: Vec<Value> = packages
                    .into_iter()
                    .map(|package| json!({"name": package.name, "version": package.version}))
                    .collect();
                packages.sort_by_key(|package| package.to_string());
                body["packages"] = json!(packages);
            }
            body["latest_ts"] = json!(opened.db.latest_ts().to_string());
        }
        body
    }

    /// The key that signs a tenant's cards, and every key its key set holds (this one first):
    /// thumbprints, which are public.
    fn cards_report(cards: &refhir_server::IssuerKey) -> Value {
        let kids: Vec<Value> = cards.jwks()["keys"]
            .as_array()
            .map(|keys| keys.iter().map(|key| key["kid"].clone()).collect())
            .unwrap_or_default();
        json!({"kid": cards.kid(), "keys": kids})
    }

    /// The SMART credentials of tenant `name`, which only the admin API's create hands out.
    fn credentials(&self, name: &str) -> Value {
        json!({
            "registration_token": tenant_secret(&self.dcr_secret, name, "smart-dcr-token"),
            "confidential_client_id": "confidential",
            "confidential_client_secret": tenant_secret(&self.confidential_secret, name, "smart-confidential"),
        })
    }

    fn admin_error(err: refhir_persistence::PersistError) -> AdminError {
        let text = err.to_string();
        if text.contains("is not a tenant name") {
            AdminError::invalid(text)
        } else if refhir_postgres::is_busy(&err) {
            AdminError::new(StatusCode::CONFLICT, text)
        } else {
            AdminError::internal(text)
        }
    }

    /// Writes every resource of tenant `name` out before it is deleted; the file written.
    fn export_before_delete(&self, name: &str, opened: &Opened) -> Result<PathBuf, String> {
        let dir = PathBuf::from(&self.cfg.export_dir).join(name);
        std::fs::create_dir_all(&dir).map_err(|err| format!("{}: {err}", dir.display()))?;
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs())
            .unwrap_or(0);
        let path = dir.join(format!("deleted-{stamp}.ndjson"));
        refhir_server::export_everything(&opened.db, &opened.catalog, &path)?;
        Ok(path)
    }

    /// Tells the configured hook that tenant `name` was deleted. Its answer is reported, never
    /// a reason to undo the deletion.
    fn call_hook(&self, body: &Value) -> Option<Value> {
        let hook = self.cfg.tenants.delete_hook.as_deref()?;
        let sent = ureq::AgentBuilder::new()
            .timeout(Duration::from_secs(10))
            .build()
            .post(hook)
            .set("content-type", "application/json")
            .send_string(&body.to_string());
        Some(match sent {
            Ok(response) => json!({"status": response.status()}),
            Err(ureq::Error::Status(status, _)) => {
                tracing::warn!("the tenant delete hook answered {status}");
                json!({"status": status})
            }
            Err(err) => {
                tracing::warn!("the tenant delete hook could not be reached: {err}");
                json!({"error": err.to_string()})
            }
        })
    }
}

const SMART_NEEDS_LOGIN: &str = "SMART needs the process to sign users in: configure [smart.oidc] \
                                 (or demo login for testing) and start it again";

/// Which closed tenants [`Manager::purge`] takes: one whose day has come, or any.
#[derive(Clone, Copy)]
enum Purge {
    Due,
    Closed,
}

/// `grace` as the registry takes it.
fn keep(grace: Grace) -> Keep {
    match grace {
        Grace::For(length) => Keep::Seconds(length.as_secs()),
        Grace::NoEnd => Keep::UntilTold,
    }
}

/// A `public_url` the admin API was given, checked (see `validate_public_url`): one that is not an
/// address is a `400`.
fn checked_public_url(url: Option<&str>) -> Result<Option<String>, AdminError> {
    url.map(validate_public_url)
        .transpose()
        .map_err(|message| AdminError::new(StatusCode::BAD_REQUEST, message))
}

/// A `smart_trust` the admin API was given, checked: one that is not complete is a `400`.
fn checked_smart_trust(trust: Option<&refhir_server::SmartTrust>) -> Result<(), AdminError> {
    trust
        .map(refhir_server::SmartTrust::validate)
        .transpose()
        .map(|_| ())
        .map_err(|message| AdminError::new(StatusCode::BAD_REQUEST, message))
}

/// A change of a tenant's settings, for the audit trail: its subtype and what it was.
type Change = (&'static str, Value);

/// The packages the admin API was given, checked for what can be told from the list alone: an
/// empty one is a `422`.
fn check_package_specs(specs: &[String]) -> Result<(), AdminError> {
    if specs.iter().any(|spec| spec.trim().is_empty()) {
        return Err(AdminError::invalid(
            "a package is name@version, a directory or a .tgz",
        ));
    }
    Ok(())
}

/// Why installing packages failed, with the status to say it with: a problem with the package is a
/// `422`; the database or the registry failing is a `503`, worth asking again.
fn install_error(context: String, err: refhir_fhir::FhirError) -> AdminError {
    match err {
        refhir_fhir::FhirError::Storage(_) | refhir_fhir::FhirError::Unavailable(_) => {
            AdminError::new(StatusCode::SERVICE_UNAVAILABLE, format!("{context}: {err}"))
        }
        _ => AdminError::invalid(format!("{context}: {err}")),
    }
}

/// The packages in force in `store`, as `name@version`.
fn in_force(store: &dyn ConformanceStore) -> Result<Vec<String>, AdminError> {
    let packages = store
        .load_packages()
        .map_err(|err| AdminError::new(StatusCode::SERVICE_UNAVAILABLE, err.to_string()))?;
    Ok(packages
        .into_iter()
        .map(|package| format!("{}@{}", package.name, package.version))
        .collect())
}

/// Waits for something the tenant's primary makes, unless the tenant is cancelled meanwhile.
fn wait_for<T>(
    name: &str,
    cancelled: &AtomicBool,
    what: &str,
    mut attempt: impl FnMut() -> Result<T, String>,
) -> Result<T, String> {
    let mut attempts = 0u64;
    loop {
        match attempt() {
            Ok(value) => return Ok(value),
            Err(err) => {
                if cancelled.load(Ordering::SeqCst) {
                    return Err(format!("stopped while waiting for {what}"));
                }
                if attempts % 10 == 0 {
                    tracing::info!("tenant `{name}` waits for {what}: {err}");
                }
                attempts += 1;
                std::thread::sleep(Duration::from_secs(1));
            }
        }
    }
}

impl TenantAdmin for Manager {
    fn create(&self, request: CreateTenant) -> Result<(Value, bool), AdminError> {
        refhir_postgres::validate_tenant_name(&request.name)
            .map_err(|err| AdminError::invalid(err.to_string()))?;
        let health_cards = request
            .health_cards
            .resolve(&HealthCardsSettings::default(), true)
            .map_err(|message| AdminError::new(StatusCode::BAD_REQUEST, message))?;
        let public_url = checked_public_url(request.public_url.as_deref())?;
        checked_smart_trust(request.smart_trust.as_ref())?;
        let settings = TenantSettings {
            packages: request.packages,
            update_as_create: request.update_as_create,
            smart: request.smart.unwrap_or(self.cfg.auth),
            health_cards,
            limits: request.limits,
            public_url,
            smart_trust: request.smart_trust,
            read_only: request.read_only,
        };
        if settings.smart && !self.login {
            return Err(AdminError::invalid(SMART_NEEDS_LOGIN));
        }
        if let Some(refusal) = crate::open_tenant_refusal(&self.cfg, settings.smart) {
            return Err(AdminError::invalid(refusal));
        }
        check_package_specs(&settings.packages)?;
        self.refuse_taken_address(
            &request.name,
            self.address(&request.name, &settings).as_deref(),
        )?;
        let wanted = serde_json::to_value(&settings).expect("settings json");
        let name = request.name;
        let (tenant, created) = match self
            .shared
            .create_tenant(&name, &wanted)
            .map_err(Self::admin_error)?
        {
            Created::New(tenant) => (tenant, true),
            Created::Existing(tenant) => {
                if tenant.is_deleted() {
                    return Err(Self::name_is_kept(&tenant));
                }
                if Self::settings_of(&tenant) != settings {
                    return Err(AdminError::new(
                        StatusCode::CONFLICT,
                        format!(
                            "tenant `{name}` exists with other settings: {}",
                            tenant.settings
                        ),
                    ));
                }
                (tenant, false)
            }
        };
        let this = self.arc();
        // Another process may have removed a deleted tenant of this name: what this one stopped
        // for that is not what it opens now.
        if let Some(entry) = self.entries.lock().expect("entries").get_mut(&name) {
            entry.cancelled.store(false, Ordering::SeqCst);
        }
        if let Err(err) = this.ensure_open(&name, &tenant) {
            if created {
                // A tenant that never opened (a package that cannot be installed, say) is taken
                // back, so the same request can be sent again once it is fixed.
                this.stop(&name, TenantState::Deleted);
                let _ = refhir_postgres::delete_tenant(&self.url, &name);
                this.host.remove(&name);
                this.entries.lock().expect("entries").remove(&name);
                return Err(AdminError::invalid(format!(
                    "tenant `{name}` could not be opened, and was not created: {err}"
                )));
            }
            return Err(AdminError::new(StatusCode::SERVICE_UNAVAILABLE, err));
        }
        let tenant = self
            .shared
            .get_tenant(&name)
            .map_err(Self::admin_error)?
            .unwrap_or(tenant);
        if created {
            self.record_admin(&name, "tenant-create", "C", &json!({"tenant": name}));
        }
        let mut body = self.describe(&tenant);
        if settings.smart {
            body["smart"] = self.credentials(&name);
        }
        Ok((body, created))
    }

    fn archive(&self, name: &str) -> Result<WriteArchive, AdminError> {
        self.archive_tenant(name)
    }

    fn load_archive(
        &self,
        name: &str,
        read_only: Option<bool>,
        body: &mut (dyn std::io::Read + Send),
    ) -> Result<Value, AdminError> {
        self.load_tenant(name, read_only, body)
    }

    fn list(&self) -> Result<Vec<Value>, AdminError> {
        let tenants = self.shared.list_tenants().map_err(Self::admin_error)?;
        Ok(tenants.iter().map(|tenant| self.describe(tenant)).collect())
    }

    fn get(&self, name: &str) -> Result<Value, AdminError> {
        let tenant = self
            .shared
            .get_tenant(name)
            .map_err(Self::admin_error)?
            .ok_or_else(|| AdminError::not_found(name))?;
        let mut body = self.describe(&tenant);
        if let Some(opened) = self.opened(name) {
            if let Ok(usage) = opened.persistence.storage_usage() {
                let stored = self.stored_bytes(&usage);
                self.host.set_storage(name, stored);
                body["size"] = json!({
                    "documents": usage.documents,
                    "document_bytes": usage.document_bytes,
                    "index_rows": usage.index_rows,
                    "index_bytes": usage.index_bytes,
                    "bytes": usage.bytes(),
                });
                if stored.objects.is_some() {
                    body["size"]["objects"] = json!(usage.objects);
                    body["size"]["object_bytes"] = json!(usage.object_bytes);
                }
            }
            self.measure_disk(name, &opened);
        }
        Ok(body)
    }

    fn delete(&self, name: &str, request: DeleteTenant) -> Result<Value, AdminError> {
        let tenant = self
            .shared
            .get_tenant(name)
            .map_err(Self::admin_error)?
            .ok_or_else(|| AdminError::not_found(name))?;
        if tenant.phase == Some(Phase::Loading) && tenant.primary_running {
            return Err(Self::name_is_kept(&tenant));
        }
        if tenant.is_deleted() {
            return match request.grace {
                // Asking twice is safe: it keeps the day it was given.
                None => Ok(self.describe(&tenant)),
                Some(grace) => self.change_closed(name, grace),
            };
        }
        let grace = request
            .grace
            .unwrap_or(Grace::For(self.cfg.tenants.delete_grace));
        let export = request.export.unwrap_or(self.cfg.tenants.export_on_delete);
        let this = self.arc();
        // No new requests from here on; those being answered finish against the open tenant.
        let previous = self.host.set_state(name, TenantState::Deleted);
        // What is being answered finishes before the tenant is written out, so what it wrote is in
        // the export (a request that arrives from now on is refused).
        if let Some(counters) = self.host.counters(name) {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while counters.in_flight() > 0 && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        let mut exported = None;
        if export {
            match self.opened(name) {
                Some(opened) => match self.export_before_delete(name, &opened) {
                    Ok(path) => exported = Some(path),
                    Err(err) => {
                        if let Some(previous) = previous {
                            self.host.set_state(name, previous);
                        }
                        return Err(AdminError::internal(format!(
                            "tenant `{name}` was not deleted: writing its resources out failed: \
                             {err}"
                        )));
                    }
                },
                None => {
                    if let Some(previous) = previous {
                        self.host.set_state(name, previous);
                    }
                    return Err(AdminError::new(
                        StatusCode::SERVICE_UNAVAILABLE,
                        format!(
                            "tenant `{name}` is not open here, so its resources cannot be written \
                             out: try again when it is, or delete it with export=false"
                        ),
                    ));
                }
            }
        }
        let deleted = self
            .shared
            .delete_tenant(name, keep(grace))
            .map_err(Self::admin_error)?
            .ok_or_else(|| AdminError::not_found(name))?;
        // Before it stops, which writes out its audit trail.
        self.record_admin(
            name,
            "tenant-delete",
            "D",
            &json!({"tenant": name, "export": export, "grace_seconds": grace.seconds()}),
        );
        this.stop(name, TenantState::Deleted);
        let mut body = self.describe(&deleted);
        if let Some(path) = &exported {
            body["export"] = json!({"file": path.to_string_lossy()});
        }
        let hook = self.call_hook(&json!({
            "event": "tenant.deleted",
            "tenant": name,
            "deleted_at": deleted.deleted_at,
            "purge_after": deleted.purge_after,
            "export": exported.as_ref().map(|path| path.to_string_lossy().into_owned()),
        }));
        if let Some(hook) = hook {
            body["hook"] = hook;
        }
        if grace.is_zero() {
            // One that cannot be removed now is closed, and is tried again in a while.
            if let Ok(rows) = this.purge(name, Purge::Due) {
                body["status"] = json!("removed");
                body["removed_rows"] = json!(rows);
            }
        }
        Ok(body)
    }

    fn restore(&self, name: &str) -> Result<Value, AdminError> {
        let tenant = self
            .shared
            .restore_tenant(name)
            .map_err(Self::admin_error)?
            .ok_or_else(|| AdminError::not_found(name))?;
        let this = self.arc();
        if let Some(entry) = self.entries.lock().expect("entries").get_mut(name) {
            entry.cancelled.store(false, Ordering::SeqCst);
        }
        this.ensure_open(name, &tenant)
            .map_err(|err| AdminError::new(StatusCode::SERVICE_UNAVAILABLE, err))?;
        self.record_admin(name, "tenant-restore", "U", &json!({"tenant": name}));
        Ok(self.describe(&tenant))
    }

    fn update(&self, name: &str, request: UpdateTenant) -> Result<Value, AdminError> {
        let tenant = self.live_tenant(name)?;
        // The whole request is checked before anything is installed.
        self.plan_update(name, &tenant, &request)?;
        let installed = match &request.packages {
            Some(packages) => self.install_tenant_packages(name, packages)?,
            None => Vec::new(),
        };
        // An install can take minutes: the change is made to the tenant as it is now, so what
        // another request changed meanwhile stays.
        let mut tenant = match &request.packages {
            Some(_) => self.live_tenant(name)?,
            None => tenant,
        };
        let mut attempts = 0;
        let (updated, changes) = loop {
            let (raw, mut changes) = self.plan_update(name, &tenant, &request)?;
            if !installed.is_empty() && !changes.iter().any(|(subtype, _)| *subtype == "packages") {
                let packages = Self::settings_of(&tenant).packages;
                changes.push((
                    "packages",
                    json!({"tenant": name, "packages": {"from": packages, "to": packages}}),
                ));
            }
            for (subtype, detail) in &mut changes {
                if *subtype == "packages" {
                    detail["installed"] = json!(installed);
                }
            }
            if changes.is_empty() {
                return Ok(self.describe(&tenant));
            }
            if let Some(updated) = self
                .shared
                .update_tenant_settings(&tenant, &raw)
                .map_err(Self::admin_error)?
            {
                break (updated, changes);
            }
            // Another request changed the tenant since it was read: the change is made to what
            // that one left, so both stand.
            attempts += 1;
            if attempts == UPDATE_ATTEMPTS {
                return Err(AdminError::new(
                    StatusCode::CONFLICT,
                    format!("tenant `{name}` is being changed by other requests: ask again"),
                ));
            }
            tenant = self.live_tenant(name)?;
        };
        if request.packages.is_some() {
            // A tenant that failed to open, perhaps for a package it no longer lists, is tried
            // again at once with the list it now has.
            self.forget_failures(name);
        }
        // Recorded before it is applied: a tenant that is opened again flushes its audit trail
        // as it stops, and a row recorded after that would be lost.
        match self.opened(name) {
            Some(opened) => {
                for (subtype, detail) in &changes {
                    opened.app.governance.record_admin(subtype, "U", detail);
                }
            }
            None => {
                for (subtype, detail) in &changes {
                    tracing::warn!(
                        "tenant `{name}` is not open here, so this change is not in its audit \
                         trail: {subtype} {detail}"
                    );
                }
            }
        }
        // Served from now on, here and (when they hear of it) elsewhere, with no restart.
        let this = self.arc();
        this.apply_changes(name, &updated);
        Ok(self.describe(&updated))
    }

    fn rotate_health_cards(&self, name: &str) -> Result<Value, AdminError> {
        let tenant = self.live_tenant(name)?;
        if !Self::settings_of(&tenant).health_cards.enabled {
            return Err(AdminError::new(
                StatusCode::CONFLICT,
                format!(
                    "tenant `{name}` does not issue health cards: turn them on with \
                     PATCH /admin/tenants/{name} before rotating a key"
                ),
            ));
        }
        let opened = self.opened(name).ok_or_else(|| {
            AdminError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                format!("tenant `{name}` is not open here: try again when it is"),
            )
        })?;
        let Some(cards) = &opened.cards else {
            return Err(AdminError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                format!("tenant `{name}` is opening again with health cards: try again shortly"),
            ));
        };
        let rotated =
            refhir_server::IssuerKey::rotate_tenant(opened.auth_store.as_ref()).map_err(|err| {
                match err {
                    refhir_server::RotateError::Raced => AdminError::new(
                        StatusCode::CONFLICT,
                        format!("tenant `{name}`'s key was changed by another request: ask again"),
                    ),
                    refhir_server::RotateError::NoKey => {
                        AdminError::new(StatusCode::SERVICE_UNAVAILABLE, err.to_string())
                    }
                    refhir_server::RotateError::Failed(why) => AdminError::internal(why),
                }
            })?;
        // The key is replaced for good: what follows only spreads the news, so none of it fails
        // the request (asking again would replace the key a second time).
        // The other processes that serve the tenant take the new key when they hear of this.
        let touched = match self.shared.touch_tenant(name) {
            Ok(touched) => touched,
            Err(err) => {
                tracing::warn!(
                    "tenant `{name}`: other processes are not told of the new health card key: \
                     {err}"
                );
                None
            }
        };
        let read = cards.refresh(opened.auth_store.as_ref());
        if let Err(err) = &read {
            // This process signs with the replaced key, which is still published, until the
            // next pass over the registry reads the new one.
            tracing::warn!("tenant `{name}`: the new health card key is not read yet: {err}");
            self.cards_retry.store(true, Ordering::SeqCst);
        }
        tracing::info!(
            "tenant `{name}` signs its health cards with key {} (replacing {})",
            rotated.kid,
            rotated.replaced
        );
        opened.app.governance.record_admin(
            "health-cards-rotate",
            "E",
            &json!({"tenant": name, "kid": rotated.kid, "replaced_kid": rotated.replaced}),
        );
        let mut keys = Self::cards_report(cards)["keys"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        if keys.first() != Some(&json!(rotated.kid)) {
            keys.insert(0, json!(rotated.kid));
        }
        // The key is in use, but the registry may hold a change this process has not seen yet, so
        // what it says now is applied as any change is. Last, as that can open the tenant again,
        // which flushes its audit trail.
        if let (Ok(_), Some(touched)) = (read, touched) {
            self.arc().apply_changes(name, &touched);
        }
        Ok(json!({
            "tenant": name,
            "kid": rotated.kid,
            "replaced_kid": rotated.replaced,
            "keys": keys,
        }))
    }
}

impl Manager {
    /// Tenant `name` as the registry has it, which must be there and not deleted.
    fn live_tenant(&self, name: &str) -> Result<Tenant, AdminError> {
        let tenant = self
            .shared
            .get_tenant(name)
            .map_err(Self::admin_error)?
            .ok_or_else(|| AdminError::not_found(name))?;
        if tenant.is_deleted() {
            return Err(AdminError::new(
                StatusCode::CONFLICT,
                format!("tenant `{name}` is deleted: restore it first"),
            ));
        }
        Ok(tenant)
    }

    /// What `request` changes of `tenant`: its settings as they are to be written, and the changes
    /// for the audit trail. Checks the request, and changes nothing.
    fn plan_update(
        &self,
        name: &str,
        tenant: &Tenant,
        request: &UpdateTenant,
    ) -> Result<(Value, Vec<Change>), AdminError> {
        let mut raw = match &tenant.settings {
            Value::Object(_) => tenant.settings.clone(),
            _ => json!({}),
        };
        let mut changes = Vec::new();
        let current = Self::settings_of(tenant);
        if let Some(change) = &request.health_cards {
            let cards = change
                .resolve(&current.health_cards, false)
                .map_err(|message| AdminError::new(StatusCode::BAD_REQUEST, message))?;
            if cards != current.health_cards {
                changes.push((
                    "health-cards-settings",
                    json!({
                        "tenant": name,
                        "health_cards": {
                            "from": current.health_cards.report(),
                            "to": cards.report(),
                        },
                    }),
                ));
                raw["health_cards"] = serde_json::to_value(&cards).expect("settings json");
            }
        }
        if let Some(change) = &request.public_url {
            let url = checked_public_url(change.as_deref())?;
            if url != current.public_url {
                let next = TenantSettings {
                    public_url: url.clone(),
                    ..current.clone()
                };
                let to = self.address(name, &next);
                self.refuse_taken_address(name, to.as_deref())?;
                changes.push((
                    "public-url",
                    json!({
                        "tenant": name,
                        "public_url": {"from": self.address(name, &current), "to": to},
                    }),
                ));
                match url {
                    Some(url) => raw["public_url"] = json!(url),
                    None => {
                        if let Some(members) = raw.as_object_mut() {
                            members.remove("public_url");
                        }
                    }
                }
            }
        }
        if let Some(change) = &request.smart_trust {
            checked_smart_trust(change.as_ref())?;
            if *change != current.smart_trust {
                changes.push((
                    "smart-trust",
                    json!({
                        "tenant": name,
                        "smart_trust": {"from": current.smart_trust, "to": change},
                    }),
                ));
                match change {
                    Some(trust) => {
                        raw["smart_trust"] = serde_json::to_value(trust).expect("settings json")
                    }
                    None => {
                        if let Some(members) = raw.as_object_mut() {
                            members.remove("smart_trust");
                        }
                    }
                }
            }
        }
        if let Some(change) = &request.limits {
            let limits = match change {
                Some(change) => change
                    .resolve(&current.limits)
                    .map_err(AdminError::invalid)?,
                None => TenantLimits::default(),
            };
            if limits != current.limits {
                changes.push((
                    "limits",
                    json!({
                        "tenant": name,
                        "limits": {"from": current.limits, "to": limits},
                    }),
                ));
                raw["limits"] = serde_json::to_value(&limits).expect("settings json");
            }
        }
        if let Some(read_only) = request.read_only.filter(|to| *to != current.read_only) {
            changes.push((
                "read-only",
                json!({
                    "tenant": name,
                    "read_only": {"from": current.read_only, "to": read_only},
                }),
            ));
            if read_only {
                raw["read_only"] = json!(true);
            } else if let Some(members) = raw.as_object_mut() {
                members.remove("read_only");
            }
        }
        if let Some(packages) = &request.packages {
            check_package_specs(packages)?;
            if *packages != current.packages {
                changes.push((
                    "packages",
                    json!({
                        "tenant": name,
                        "packages": {"from": current.packages, "to": packages},
                    }),
                ));
                raw["packages"] = json!(packages);
            }
        }
        Ok((raw, changes))
    }

    /// Installs in tenant `name` what is new or newer in `specs`, as the tenant's start does: a
    /// newer version of a package replaces the older one, a version that is installed (or older
    /// than one that is) is skipped. Every package is read, with what it depends on, before any is
    /// installed, so one that cannot be read is refused with nothing written; one refused as it is
    /// stored has its install undone. Answers `name@version` of each package put in force.
    ///
    /// A tenant this process does not serve (it failed to open, or another process holds it) is
    /// only checked: the list it is given is installed by whoever opens it next, which for a
    /// process that serves it now is at once (see `apply_changes`). The tenant serves requests
    /// meanwhile, from the catalog it had until the new one is loaded.
    fn install_tenant_packages(
        &self,
        name: &str,
        specs: &[String],
    ) -> Result<Vec<String>, AdminError> {
        // Reading (and perhaps fetching) the packages holds nothing: the tenant can be stopped
        // meanwhile.
        let opened = self.opened(name);
        let elsewhere;
        let store: &dyn ConformanceStore = match &opened {
            Some(opened) => &opened.persistence,
            None => {
                elsewhere = PostgresPersistence::open_tenant(&self.shared, name, 1)
                    .map_err(Self::admin_error)?;
                &elsewhere
            }
        };
        let mut wanted = Vec::new();
        for spec in specs {
            let check = refhir_fhir::check_install(store, spec).map_err(|err| {
                install_error(
                    format!("package `{spec}` cannot be installed, so nothing was changed"),
                    err,
                )
            })?;
            if check.installs {
                wanted.push(spec.clone());
            }
        }
        let Some(opened) = opened.as_ref() else {
            return Ok(Vec::new());
        };
        // Held by whoever opens or stops the tenant: it is not stopped under the install.
        let busy = self
            .entries
            .lock()
            .expect("entries")
            .get(name)
            .map(|entry| entry.busy.clone());
        let Some(busy) = busy else {
            return Ok(Vec::new());
        };
        let _busy = busy.lock().unwrap_or_else(|p| p.into_inner());
        if !self
            .opened(name)
            .is_some_and(|now| Arc::ptr_eq(&now, opened))
        {
            // Stopped or opened again meanwhile: whoever opens it installs the list.
            return Ok(Vec::new());
        }
        let _installing = refhir_fhir::install_guard(&opened.catalog);
        let before = in_force(store)?;
        let result = crate::install_extra_packages(store, &opened.db, &opened.catalog, &wanted);
        let installed: Vec<String> = in_force(store)?
            .into_iter()
            .filter(|package| !before.contains(package))
            .collect();
        for package in &installed {
            tracing::info!("tenant `{name}`: installed {package}");
        }
        if let Err(err) = result {
            let stay = if installed.is_empty() {
                String::new()
            } else {
                format!(" ({} installed, and stay)", installed.join(", "))
            };
            return Err(install_error(
                format!(
                    "the packages could not all be installed, and the tenant's settings were not \
                     changed{stay}"
                ),
                err,
            ));
        }
        *opened.packages.lock().expect("packages") = specs.to_vec();
        if !installed.is_empty() {
            // The install left the tenant a catalog of its own; if it now holds what others do,
            // it is put with theirs.
            if let Err(err) = refhir_fhir::share_catalog(store, &opened.catalog) {
                tracing::warn!("tenant `{name}` keeps a catalog of its own: {err}");
            }
        }
        Ok(installed)
    }

    /// `self` as the `Arc` it lives in (the admin API holds it as one).
    fn arc(&self) -> Arc<Self> {
        self.me.upgrade().expect("the manager outlives its calls")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn at_most_the_permitted_number_of_tenants_open_at_once() {
        let permits = Arc::new(Permits::new(2));
        let (running, peak) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let workers: Vec<_> = (0..8)
            .map(|_| {
                let (permits, running, peak) = (permits.clone(), running.clone(), peak.clone());
                std::thread::spawn(move || {
                    let _permit = permits.acquire();
                    let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(30));
                    running.fetch_sub(1, Ordering::SeqCst);
                })
            })
            .collect();
        for worker in workers {
            worker.join().unwrap();
        }
        assert_eq!(
            peak.load(Ordering::SeqCst),
            2,
            "two ran together, never three"
        );
        // Every permit came back: all of them can be taken again at once.
        let (first, second) = (permits.acquire(), permits.acquire());
        drop((first, second));
    }

    #[test]
    fn a_tenant_that_failed_to_open_is_tried_again_after_a_growing_wait() {
        let waits: Vec<u64> = (1..=9).map(|n| retry_delay(n).as_secs()).collect();
        assert_eq!(waits, [5, 10, 20, 40, 80, 160, 300, 300, 300]);
        // The wait never overflows however many times it failed.
        assert_eq!(retry_delay(u32::MAX), RETRY_LONGEST);
        assert_eq!(retry_delay(0), RETRY_FIRST);
    }

    #[test]
    fn a_standby_or_replica_that_serves_every_tenant_needs_both_secrets_pinned() {
        let some = |text: &str| Some(text.to_string());
        for role in [Role::Standby, Role::Replica] {
            assert!(check_secrets_pinned(role, &None, &None).is_err());
            assert!(check_secrets_pinned(role, &some("a"), &None).is_err());
            assert!(check_secrets_pinned(role, &None, &some("b")).is_err());
            assert!(check_secrets_pinned(role, &some(""), &some("b")).is_err());
            assert!(check_secrets_pinned(role, &some("a"), &some("b")).is_ok());
        }
        let said = check_secrets_pinned(Role::Replica, &None, &None).unwrap_err();
        assert!(
            said.contains("--smart-dcr-token") && said.contains("replica"),
            "{said}"
        );
        // A primary may be the only process, and then makes (and warns about) its own.
        assert!(check_secrets_pinned(Role::Primary, &None, &None).is_ok());
    }
}
