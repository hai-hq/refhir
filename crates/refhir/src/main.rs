// Off by default; see docs/development.md.
#[cfg(feature = "mimalloc")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

mod archive;
mod config;
mod host;
mod import;
mod migrate;
mod package_bundle;
mod tenant;

use std::env;
use std::io::IsTerminal;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use refhir_fhir::BUNDLE_FILE;
use std::process::ExitCode;
use std::sync::{Arc, RwLock};

use config::{
    apply_env, check_release_matches_database, database_value, discover_config_path, file_warnings,
    load_file, read_secret_file, readable_by_others, release_from_plan, CommitBusKind, FhirRelease,
    PackagePlan, ResolvedConfig, Role,
};
use refhir_database::Database;
use refhir_fhir::{Catalog, CatalogClock};
use refhir_persistence::{
    AuthStore, ConformanceStore, GovernanceStore, JobStore, Lease, Persistence,
};
use refhir_postgres::{ConnectOptions, PostgresPersistence};
use refhir_sqlite::{SqliteOptions, SqlitePersistence};
use std::time::Duration;
use tokio::net::TcpListener;

/// Database connections to open when `--db-pool` is not given.
const DEFAULT_DB_POOL: usize = 8;
/// The refusal for a database named twice.
const ONE_DATABASE: &str = "pass only one of --sqlite, --memory, or --postgres";
/// How often a standby asks for the writer lease.
const STANDBY_POLL: Duration = Duration::from_secs(1);
/// How often a replica moves its snapshot up to the writer's watermark.
const REPLICA_REFRESH: Duration = Duration::from_millis(25);
/// How often a replica looks anyway when its backend announces publishes, in case it missed one.
const REPLICA_NOTIFIED_REFRESH: Duration = Duration::from_millis(500);
/// How often a replica checks whether the catalog changed.
const CATALOG_POLL: Duration = Duration::from_millis(250);

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("migrate") {
        return migrate::run(&args[1..]);
    }
    if args.first().map(String::as_str) == Some("package-bundle") {
        return package_bundle::run(&args[1..]);
    }
    if args.first().map(String::as_str) == Some("tenant") {
        return tenant::run(&args[1..]);
    }
    if args.first().map(String::as_str) == Some("import") {
        return import::run(&args[1..]);
    }
    match serve(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("refhir: {err}");
            ExitCode::from(1)
        }
    }
}

/// One backend serves every table the server keeps: the log, the conformance tables, the
/// SMART tables, the background jobs, and the usage, request log and audit tables.
type Stores = (
    Arc<dyn Persistence>,
    Arc<dyn ConformanceStore>,
    Arc<dyn AuthStore>,
    Arc<dyn JobStore>,
    Arc<dyn GovernanceStore>,
);

/// The runtime that serves requests. Every engine call runs on its blocking pool.
fn build_runtime(cfg: &ResolvedConfig) -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .max_blocking_threads(cfg.max_blocking_threads)
        .thread_keep_alive(cfg.blocking_keep_alive)
        .build()
}

/// Startup runs on this thread, outside the runtime: the synchronous Postgres client refuses
/// to block on a thread that belongs to one. The runtime only serves requests and runs the
/// small bootstrap server; `enter` lets startup spawn onto it.
fn serve(args: Vec<String>) -> Result<(), Box<dyn std::error::Error>> {
    let mut cfg = ResolvedConfig::defaults();
    let mut config_path: Option<std::path::PathBuf> = None;
    let mut cli_packages = Vec::new();
    let mut cli_sqlite: Option<Option<String>> = None;
    let mut cli_memory = false;
    let mut cli_postgres: Option<Option<String>> = None;
    // How many times the command line names a database, whichever flag does.
    let mut cli_databases = 0;
    let mut cli_bind: Option<String> = None;
    let mut cli_references: Option<String> = None;
    let mut cli_auth = false;
    let mut cli_public_url: Option<Option<String>> = None;
    let mut cli_smart_patient: Option<Option<String>> = None;
    let mut cli_smart_encounter: Option<Option<String>> = None;
    let mut cli_smart_fhir_user: Option<Option<String>> = None;
    let mut cli_smart_dcr_token: Option<Option<String>> = None;
    let mut cli_smart_confidential_secret: Option<Option<String>> = None;
    let mut cli_demo_login = false;
    let mut cli_oidc_issuer: Option<String> = None;
    let mut cli_oidc_client_id: Option<String> = None;
    let mut cli_export_dir: Option<String> = None;
    let mut cli_terminology_urls: Option<Vec<String>> = None;
    let mut cli_trace_engine = false;
    let mut cli_sdc_archiver = false;
    let mut cli_update_as_create = false;
    let mut cli_role: Option<Role> = None;
    let mut cli_primary_url: Option<String> = None;
    let mut cli_postgres_read: Option<String> = None;
    let mut cli_db_pool: Option<usize> = None;
    let mut cli_tenant: Option<String> = None;
    let mut cli_all_tenants = false;
    let mut cli_tenant_path_prefix: Option<String> = None;
    let mut cli_tenant_domain: Option<String> = None;
    let mut cli_admin_bind: Option<String> = None;

    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--help" | "-h" => {
                print_help();
                return Ok(());
            }
            "--version" | "-V" => {
                println!("refhir {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            "--config" => {
                index += 1;
                config_path = Some(std::path::PathBuf::from(required(
                    &args, index, "--config",
                )?));
            }
            "--sqlite" => {
                index += 1;
                cli_sqlite = Some(Some(database_value(
                    "--sqlite",
                    required(&args, index, "--sqlite")?,
                )?));
                cli_databases += 1;
            }
            "--memory" => {
                cli_memory = true;
                cli_databases += 1;
            }
            "--postgres" => {
                index += 1;
                cli_postgres = Some(Some(database_value(
                    "--postgres",
                    required(&args, index, "--postgres")?,
                )?));
                cli_databases += 1;
            }
            "--postgres-file" => {
                index += 1;
                cli_postgres = Some(Some(secret_flag(&args, index, "--postgres-file")?));
                cli_databases += 1;
            }
            "--package" => {
                index += 1;
                cli_packages.push(required(&args, index, "--package")?);
            }
            "--bind" => {
                index += 1;
                cli_bind = Some(required(&args, index, "--bind")?);
            }
            "--references" => {
                index += 1;
                cli_references = Some(required(&args, index, "--references")?);
            }
            "--smart" => cli_auth = true,
            "--public-url" => {
                index += 1;
                cli_public_url = Some(Some(required(&args, index, "--public-url")?));
            }
            "--smart-patient" => {
                index += 1;
                cli_smart_patient = Some(Some(required(&args, index, "--smart-patient")?));
            }
            "--smart-encounter" => {
                index += 1;
                cli_smart_encounter = Some(Some(required(&args, index, "--smart-encounter")?));
            }
            "--smart-fhir-user" => {
                index += 1;
                cli_smart_fhir_user = Some(Some(required(&args, index, "--smart-fhir-user")?));
            }
            "--smart-dcr-token" => {
                index += 1;
                cli_smart_dcr_token = Some(Some(required(&args, index, "--smart-dcr-token")?));
            }
            "--smart-confidential-secret" => {
                index += 1;
                cli_smart_confidential_secret =
                    Some(Some(required(&args, index, "--smart-confidential-secret")?));
            }
            "--smart-dcr-token-file" => {
                index += 1;
                cli_smart_dcr_token =
                    Some(Some(secret_flag(&args, index, "--smart-dcr-token-file")?));
            }
            "--smart-confidential-secret-file" => {
                index += 1;
                cli_smart_confidential_secret = Some(Some(secret_flag(
                    &args,
                    index,
                    "--smart-confidential-secret-file",
                )?));
            }
            "--smart-demo-login" => cli_demo_login = true,
            "--oidc-issuer" => {
                index += 1;
                cli_oidc_issuer = Some(required(&args, index, "--oidc-issuer")?);
            }
            "--oidc-client-id" => {
                index += 1;
                cli_oidc_client_id = Some(required(&args, index, "--oidc-client-id")?);
            }
            "--sdc-archiver" => cli_sdc_archiver = true,
            "--update-as-create" => cli_update_as_create = true,
            "--export-dir" => {
                index += 1;
                cli_export_dir = Some(required(&args, index, "--export-dir")?);
            }
            "--terminology" => {
                index += 1;
                let url = required(&args, index, "--terminology")?;
                cli_terminology_urls.get_or_insert_with(Vec::new).push(url);
            }
            "--trace-engine" => cli_trace_engine = true,
            "--role" => {
                index += 1;
                cli_role = Some(Role::parse(&required(&args, index, "--role")?)?);
            }
            "--standby" => cli_role = Some(Role::Standby),
            "--primary-url" => {
                index += 1;
                cli_primary_url = Some(required(&args, index, "--primary-url")?);
            }
            "--postgres-read" => {
                index += 1;
                cli_postgres_read = Some(required(&args, index, "--postgres-read")?);
            }
            "--tenant" => {
                index += 1;
                cli_tenant = Some(required(&args, index, "--tenant")?);
            }
            "--all-tenants" => cli_all_tenants = true,
            "--tenant-path-prefix" => {
                index += 1;
                cli_tenant_path_prefix = Some(required(&args, index, "--tenant-path-prefix")?);
            }
            "--tenant-domain" => {
                index += 1;
                cli_tenant_domain = Some(required(&args, index, "--tenant-domain")?);
            }
            "--admin-bind" => {
                index += 1;
                cli_admin_bind = Some(required(&args, index, "--admin-bind")?);
            }
            "--db-pool" => {
                index += 1;
                let size = required(&args, index, "--db-pool")?;
                cli_db_pool = Some(
                    size.parse::<usize>()
                        .ok()
                        .filter(|size| *size > 0)
                        .ok_or_else(|| {
                            format!("--db-pool must be a positive number, not `{size}`")
                        })?,
                );
            }
            other => return Err(format!("unknown argument {other}").into()),
        }
        index += 1;
    }

    // Checked here, on the flags alone: once they are applied below each one clears the other two,
    // so the last would win and the check after them could never see two. One named twice is as
    // ambiguous as two kinds.
    if cli_databases > 1 {
        return Err(ONE_DATABASE.into());
    }

    let file_path = discover_config_path(config_path.as_deref());
    let mut unknown_sections = Vec::new();
    let mut file_notes = Vec::new();
    if let Some(path) = &file_path {
        let file = load_file(path)?;
        cfg.apply_file(&file)?;
        unknown_sections = file.unknown.keys().cloned().collect();
        file_notes = file_warnings(path, &file);
    }
    apply_env(&mut cfg)?;

    if let Some(v) = cli_sqlite {
        cfg.sqlite = v;
        cfg.memory = false;
        cfg.postgres = None;
    }
    if cli_memory {
        cfg.memory = true;
        cfg.sqlite = None;
        cfg.postgres = None;
    }
    if let Some(v) = cli_postgres {
        cfg.postgres = v;
        cfg.memory = false;
        cfg.sqlite = None;
    }
    if !cli_packages.is_empty() {
        cfg.packages = match cfg.packages {
            PackagePlan::Bundled(release, mut igs) => {
                igs.extend(cli_packages);
                PackagePlan::Bundled(release, igs)
            }
        };
    }
    if let Some(v) = cli_bind {
        cfg.bind = v;
    }
    if let Some(v) = cli_references {
        cfg.references = v;
    }
    if cli_auth {
        cfg.auth = true;
    }
    if let Some(v) = cli_public_url {
        cfg.public_url = v;
    }
    if let Some(v) = cli_smart_patient {
        cfg.smart_patient = v;
    }
    if let Some(v) = cli_smart_encounter {
        cfg.smart_encounter = v;
    }
    if let Some(v) = cli_smart_fhir_user {
        cfg.smart_fhir_user = v;
    }
    if let Some(v) = cli_smart_dcr_token {
        cfg.smart_dcr_token = v;
    }
    if let Some(v) = cli_smart_confidential_secret {
        cfg.smart_confidential_secret = v;
    }
    if cli_demo_login {
        cfg.smart_demo_login = true;
    }
    if cli_oidc_issuer.is_some() || cli_oidc_client_id.is_some() {
        let oidc = cfg
            .oidc
            .get_or_insert_with(|| refhir_server::OidcConfig::new("", ""));
        if let Some(v) = cli_oidc_issuer {
            oidc.issuer = v;
        }
        if let Some(v) = cli_oidc_client_id {
            oidc.client_id = v;
        }
    }
    if let Some(v) = cli_export_dir {
        cfg.export_dir = v;
    }
    if let Some(urls) = cli_terminology_urls {
        cfg.terminology_urls = urls;
    }
    if cli_trace_engine {
        cfg.trace_engine = true;
    }
    if cli_sdc_archiver {
        cfg.sdc_archiver = true;
    }
    if cli_update_as_create {
        cfg.update_as_create = true;
    }
    if let Some(role) = cli_role {
        cfg.role = role;
    }
    if cli_primary_url.is_some() {
        cfg.primary_url = cli_primary_url;
    }
    if cli_postgres_read.is_some() {
        cfg.postgres_read = cli_postgres_read;
    }
    if cli_db_pool.is_some() {
        cfg.db_pool = cli_db_pool;
    }
    if cli_tenant.is_some() {
        cfg.tenant = cli_tenant;
    }
    if cli_all_tenants {
        cfg.tenants.serve_all = true;
    }
    if let Some(prefix) = cli_tenant_path_prefix {
        cfg.tenants.path_prefix = (!prefix.is_empty()).then_some(prefix);
    }
    if let Some(domain) = cli_tenant_domain {
        cfg.tenants.domain = (!domain.is_empty()).then_some(domain);
    }
    if cli_admin_bind.is_some() {
        cfg.tenants.admin_bind = cli_admin_bind;
    }

    // A limit that cannot work is refused now, and not discovered by the first caller to hit it.
    cfg.governance.validate(cfg.auth)?;
    // A backstop. Every source clears the other two kinds when it sets one, so none leaves two set
    // today: a settings file that names two quietly resolves to one (Postgres over SQLite, and
    // `kind = "memory"` over a path). This catches a new setter that forgets to clear them.
    if cfg.postgres.is_some() && (cfg.sqlite.is_some() || cfg.memory) {
        return Err(ONE_DATABASE.into());
    }
    if cfg.sqlite.is_some() && cfg.memory {
        return Err(ONE_DATABASE.into());
    }
    let runtime = build_runtime(&cfg)?;
    let _enter = runtime.enter();

    let default_filter = if cfg.trace_engine {
        "info,refhir_server=info,refhir_engine=debug"
    } else {
        "info,refhir_server=info"
    };
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(default_filter)),
        )
        .init();
    if let Some(path) = &file_path {
        tracing::info!("loaded config {}", path.display());
    }
    for section in unknown_sections {
        tracing::warn!(
            "config section [{section}] is not one this server reads and is ignored; \
             check its spelling"
        );
    }
    for note in file_notes {
        tracing::warn!("{note}");
    }
    if cfg.trace_engine {
        tracing::info!("reactive engine tracing enabled (target refhir_engine=debug)");
    }

    check_tenant(&cfg)?;
    check_open_access(&cfg)?;
    check_oidc_needs_smart(&cfg)?;
    check_proxy_peers(&cfg)?;
    check_signing_key_passphrase(&cfg, env_value("REFHIR_SIGNING_KEY_PASSPHRASE").is_some())?;
    if cfg.auth && !cfg.tenants.serve_all {
        // Settings that can be checked up front are, before any package install.
        let loopback = cfg.bind.parse::<SocketAddr>()?.ip().is_loopback();
        check_login(&cfg, loopback)?;
        if cfg.public_url.is_none() && !loopback {
            return Err("--smart on a non-loopback bind requires --public-url".into());
        }
    }

    let health_cards = if cfg.tenants.serve_all {
        None
    } else {
        load_health_cards_key(&cfg)?
    };
    check_role(&cfg)?;
    check_commit_bus(&cfg)?;
    check_postgres_read(&cfg)?;
    if cfg.search.backend == refhir_server::SearchBackend::Tantivy {
        tracing::warn!("search.backend = \"tantivy\" is experimental");
    }
    // A tenant's files are its own: another tenant's process on this host must not write in them.
    if let Some(tenant) = &cfg.tenant {
        if cfg.export_dir == "export" {
            cfg.export_dir = format!("export/{tenant}");
        }
        tracing::info!("serving tenant {tenant}");
    }
    ensure_package_cache_env(&cfg);
    tracing::info!("{}", cfg.describe_governance());
    if cfg.governance.audit.enabled && cfg.governance.audit.chain_key.is_none() {
        tracing::warn!(
            "the audit trail is hash-chained but the chain has no key (REFHIR_AUDIT_KEY): it \
             catches mistakes, and proves nothing against someone who can write the database. \
             Set a key (`openssl rand -hex 32`) kept outside the database"
        );
    }
    if cfg.memory && cfg.governance.audit.enabled {
        tracing::warn!(
            "audit is on but the database is in memory, so the audit trail ends with this process"
        );
    }

    let role = cfg.role;
    let addr: SocketAddr = cfg.bind.parse()?;
    // Every role starts answering at once, on the port the real server will use: `/livez` says
    // the process is up, and `/readyz` and `/healthz` say 503 until it can take traffic. A
    // primary would otherwise refuse connections while it installs packages and backfills, which
    // a probe cannot tell from a crash.
    let std_listener = std::net::TcpListener::bind(addr)?;
    std_listener.set_nonblocking(true)?;
    let probe = std_listener.try_clone()?;
    let detail = match role {
        Role::Primary => "opening the database, installing packages and backfilling search indexes",
        Role::Standby => "waiting for the writer lease",
        Role::Replica => "waiting for the primary's schema and catalog",
    };
    let bootstrap = refhir_server::serve_bootstrap(probe, role.name(), detail)?;
    let listener = TcpListener::from_std(std_listener)?;
    tracing::info!("{} listening on http://{addr}, not ready yet", role.name());
    if open_to_anyone(&cfg, addr) {
        let what = if cfg.tenants.serve_all {
            "a tenant without SMART"
        } else {
            "it"
        };
        tracing::warn!(
            "SMART authorization is off and the server listens on {addr} (allow_unauthenticated): \
             anyone who can reach {what} can read, change and delete every resource, so a gateway \
             in front must decide who gets through"
        );
    }
    if let Some(tokens) = &cfg.gateway_tokens {
        tracing::info!(
            "a request needs a gateway token ({}), of which {} accepted",
            refhir_server::GATEWAY_HEADER,
            match tokens.count() {
                1 => "1 is".to_string(),
                count => format!("{count} are"),
            }
        );
    }
    if cfg.tenants.serve_all {
        return host::run(cfg, &runtime, listener, bootstrap);
    }

    let request_limit = cfg.request_limit(pool_size(&cfg));
    match &request_limit {
        Some(limit) => tracing::info!(
            "at most {} requests in flight, {} of them kept for writes",
            limit.max(),
            limit.reserved_for_writes()
        ),
        None => tracing::info!("no limit on requests in flight"),
    }
    let (persistence, store, auth_store, job_store, governance_store) = open_stores(
        &cfg,
        cfg.db_pool.unwrap_or(DEFAULT_DB_POOL),
        role != Role::Replica,
    )?;
    let objects = match &cfg.objects {
        Some(objects) => Some(objects.for_tenant(cfg.tenant.as_deref())?),
        None => None,
    };
    let persistence = match &objects {
        Some(objects) => objects.wrap(persistence),
        None => persistence,
    };

    // A standby loads the catalog now, while it waits, and keeps it current. Loading the full
    // R4 catalog takes seconds, and doing that only after the lease is won would leave the
    // service without a writer for all of them.
    let warm = if role == Role::Standby {
        // The latest revision, not the stable version a replica follows: after a takeover this
        // process may have to finish a backfill, so it needs the pending parameters too.
        match Catalog::open_consistent(store.as_ref(), CatalogClock::Latest) {
            Ok((loaded, version)) => {
                let catalog = Arc::new(RwLock::new(loaded));
                let watcher = refhir_fhir::watch_catalog(
                    store.clone(),
                    &catalog,
                    version,
                    CATALOG_POLL,
                    CatalogClock::Latest,
                );
                Some((catalog, watcher))
            }
            Err(err) => {
                tracing::warn!("standby could not load the catalog while waiting: {err}");
                None
            }
        }
    } else {
        None
    };

    let (db, catalog, smart_tables) = if role == Role::Replica {
        start_replica(&cfg, &runtime, persistence, store.clone(), auth_store)?
    } else {
        // Becoming the writer comes first: `Database::open` reads the newest timestamp, which
        // is only final once no other process can still commit.
        loop {
            match persistence.try_acquire_writer_lease()? {
                Lease::Held { epoch } => {
                    tracing::info!("{} holds the writer lease (epoch {epoch})", role.name());
                    break;
                }
                Lease::Busy if role == Role::Standby => {
                    std::thread::sleep(STANDBY_POLL);
                }
                Lease::Busy => {
                    return Err(
                        "another process holds the writer lease. Start this one with \
                                --role standby to wait for it, or stop the other primary"
                            .into(),
                    );
                }
            }
        }
        import::refuse_unfinished(persistence.as_ref())?;
        let started = std::time::Instant::now();
        let db = Arc::new(Database::open(persistence)?);
        db.set_transaction_limits(cfg.transaction_limits);
        if let Some(limit) = cfg.commit_limit(pool_size(&cfg)) {
            tracing::info!("at most {} commits in progress", limit.max());
            db.set_commit_limit(limit);
        }
        let opened = started.elapsed();
        let catalog = match warm {
            // The previous primary may have changed the catalog after the last poll: catch up,
            // which costs nothing when it did not.
            Some((catalog, watcher)) => {
                let version = watcher.stop();
                refhir_fhir::reload_catalog(
                    store.as_ref(),
                    &catalog,
                    version,
                    CatalogClock::Latest,
                )?;
                catalog
            }
            None => Arc::new(RwLock::new(Catalog::open(store.as_ref())?)),
        };
        let loaded = started.elapsed();
        let (packages, backfills, repair) =
            install_and_backfill(&cfg.packages, store.as_ref(), &db, &catalog)?;
        tracing::info!(
            "startup after the lease: {:.1?} (database {opened:.1?}, catalog {:.1?}, \
             packages {packages:.1?}, backfills {backfills:.1?}, repair {repair:.1?})",
            started.elapsed(),
            loaded.saturating_sub(opened),
        );
        (db, catalog, auth_store)
    };
    if let Some(objects) = &objects {
        db.set_before_commit(Arc::new(refhir_fhir::OffloadBinaries(objects.clone())));
    }
    let unexpandable = refhir_fhir::unexpandable_value_sets(&catalog);
    if !unexpandable.is_empty() {
        tracing::info!(
            target: "refhir",
            count = unexpandable.len(),
            "value sets cannot be expanded with the installed terminology; POST ValueSet/$expandability lists them with the reason for each"
        );
    }
    let policy = refhir_fhir::ReferencePolicy::parse(&cfg.references)
        .ok_or_else(|| "--references must be strict or fhir".to_string())?;
    {
        let mut current = catalog.write().expect("catalog");
        current.set_reference_policy(policy);
        current.set_update_create(cfg.update_as_create);
    }
    refhir_fhir::start_text_rows(&db, &catalog, cfg.text_rows, role != Role::Replica)?;

    let mut smart_dcr_token = cfg.smart_dcr_token;
    let mut smart_confidential_secret = cfg.smart_confidential_secret;
    let mut smart = None;
    if cfg.auth {
        fill_smart_credentials(&mut smart_dcr_token, &mut smart_confidential_secret)?;
        // OAuth clients, codes, tokens and the signing key live in the database.
        let tables = if role == Role::Replica {
            // The primary owns the built-in clients and the signing key; wait for the key.
            let tables = refhir_server::SmartStore::open_reader(smart_tables);
            wait_for_signing_key(&tables);
            tables
        } else {
            let secret = smart_confidential_secret.clone().unwrap_or_default();
            let tables = refhir_server::SmartStore::try_open(smart_tables, secret)?;
            tables.init_signing_key()?;
            tables
        };
        smart = Some(Arc::new(tables));
    }
    // The primary streams each commit to the replicas that follow it.
    let commit_stream =
        (role != Role::Replica && cfg.commit_bus == CommitBusKind::Primary).then(|| {
            let stream =
                refhir_server::CommitStream::new(cfg.cluster_secret.as_deref().unwrap_or_default());
            let _enter = runtime.enter();
            stream.attach(cfg.tenant.clone(), &db);
            tracing::info!(
                "streaming commits to replicas on {}",
                refhir_server::commit_stream::PATH
            );
            stream.router()
        });
    runtime.block_on(bootstrap.stop());
    let local = listener.local_addr()?;
    tracing::info!("listening on http://{local}");
    let config = refhir_server::ServerConfig {
        auth: cfg.auth,
        export_dir: cfg.export_dir,
        terminology_urls: cfg.terminology_urls,
        sdc_archiver: cfg.sdc_archiver,
        public_url: cfg.public_url,
        smart_patient: cfg.smart_patient,
        smart_encounter: cfg.smart_encounter,
        smart_fhir_user: cfg.smart_fhir_user,
        smart_dcr_token,
        smart_confidential_secret,
        smart_public_client_scopes: cfg.smart_public_client_scopes.clone(),
        oidc: cfg.oidc,
        smart_demo_login: cfg.smart_demo_login,
        health_cards,
        smart,
        primary_url: cfg.primary_url,
        tenant: cfg.tenant,
        max_staleness: Duration::from_secs(5),
        ready_timeout: Duration::from_secs(2),
        ready_cache: Duration::from_secs(1),
        min_ts_wait: Duration::from_millis(250),
        sync_token_recheck: Duration::from_secs(30),
        default_page_size: cfg.default_page_size,
        max_request_bytes: cfg.max_request_bytes,
        gateway_tokens: cfg.gateway_tokens,
        max_assumptions: cfg.max_assumptions,
        subscription_private_endpoints: cfg.subscription_private_endpoints,
        subscription_allowed_endpoints: cfg.subscription_allowed_endpoints,
        subscription_retry: cfg.subscription_retry,
        deidentify: cfg.deidentify,
        mcp: cfg.mcp,
        events: cfg.events,
        search: cfg.search,
        request_limit,
        smart_trust: None,
        // Export jobs are rows in the same database, so they outlive a restart.
        jobs: Some(refhir_server::SharedJobStore::new(job_store)),
        objects,
        // So are usage, the request log and the audit trail.
        governance: cfg.governance,
        governance_store: Some(refhir_server::SharedGovernanceStore::new(governance_store)),
    };
    runtime.block_on(async move {
        match commit_stream {
            Some(routes) => {
                refhir_server::serve_with_routes(db, catalog, store, listener, config, routes).await
            }
            None => refhir_server::serve(db, catalog, store, listener, config).await,
        }
    })?;
    Ok(())
}

/// A read URL is for a replica on Postgres that hears of commits from the database.
fn check_postgres_read(cfg: &ResolvedConfig) -> Result<(), Box<dyn std::error::Error>> {
    if cfg.postgres_read.is_none() {
        return Ok(());
    }
    if cfg.role != Role::Replica || cfg.postgres.is_none() {
        return Err("--postgres-read is only for a replica with --postgres".into());
    }
    if cfg.commit_bus == CommitBusKind::Primary {
        return Err(
            "--postgres-read needs commit_bus = \"database\": a commit note can name \
                    rows that the standby does not have yet"
                .into(),
        );
    }
    if cfg.tenants.serve_all {
        return Err("--postgres-read does not work with --all-tenants".into());
    }
    Ok(())
}

/// The commit stream needs Postgres, the cluster secret, and on a replica the primary's address.
fn check_commit_bus(cfg: &ResolvedConfig) -> Result<(), Box<dyn std::error::Error>> {
    if cfg.commit_bus != CommitBusKind::Primary {
        return Ok(());
    }
    if cfg.postgres.is_none() {
        return Err(
            "commit_bus = \"primary\" streams commits to replicas, which need --postgres".into(),
        );
    }
    let secret = cfg.cluster_secret.as_deref().unwrap_or_default();
    if secret.is_empty() {
        return Err("commit_bus = \"primary\" needs the cluster secret: set \
                    REFHIR_CLUSTER_SECRET to the same value on every process"
            .into());
    }
    refhir_server::commit_stream::check_secret(secret)?;
    if cfg.role == Role::Replica && cfg.primary_url.is_none() {
        return Err("a replica with commit_bus = \"primary\" needs --primary-url".into());
    }
    Ok(())
}

/// The connections of the pool that `open_stores` opens: Postgres's, or SQLite's readers.
fn pool_size(cfg: &ResolvedConfig) -> usize {
    match (&cfg.postgres, cfg.memory) {
        (Some(_), _) | (None, true) => cfg.db_pool.unwrap_or(DEFAULT_DB_POOL),
        (None, false) => cfg
            .db_pool
            .unwrap_or(SqliteOptions::default().read_connections),
    }
}

/// Opens the database `cfg` names. `create_schema` is false for a replica, which waits for the
/// primary to create the tables.
fn open_stores(
    cfg: &ResolvedConfig,
    pool_size: usize,
    create_schema: bool,
) -> Result<Stores, Box<dyn std::error::Error>> {
    let stores: Stores = if let Some(url) = &cfg.postgres {
        let options = ConnectOptions {
            pool_size,
            // A replica never runs DDL: it waits for the primary to have created the tables.
            create_schema,
            tenant: cfg.tenant.clone(),
            ..ConnectOptions::default()
        };
        let mut persistence = PostgresPersistence::connect_with(url, &options)?;
        if let Some(read) = &cfg.postgres_read {
            persistence = persistence.with_read_url(read, &options)?;
        }
        let persistence = Arc::new(persistence);
        (
            persistence.clone(),
            persistence.clone(),
            persistence.clone(),
            persistence.clone(),
            persistence,
        )
    } else if cfg.memory {
        let persistence = Arc::new(SqlitePersistence::open_in_memory()?);
        (
            persistence.clone(),
            persistence.clone(),
            persistence.clone(),
            persistence.clone(),
            persistence,
        )
    } else {
        let path = cfg
            .sqlite
            .clone()
            .unwrap_or_else(|| "refhir.sqlite".to_string());
        let options = SqliteOptions {
            read_connections: cfg
                .db_pool
                .unwrap_or(SqliteOptions::default().read_connections),
        };
        let persistence = Arc::new(SqlitePersistence::open_with(Path::new(&path), &options)?);
        (
            persistence.clone(),
            persistence.clone(),
            persistence.clone(),
            persistence.clone(),
            persistence,
        )
    };
    Ok(stores)
}

/// The key that signs SMART Health Cards, read before anything else starts so a key that cannot
/// be used stops the server with the reason, not the first request for a card. A card names where
/// its key is published, so the server has to know the address it is reached at.
fn load_health_cards_key(
    cfg: &ResolvedConfig,
) -> Result<Option<std::sync::Arc<refhir_server::IssuerKey>>, Box<dyn std::error::Error>> {
    let Some(path) = &cfg.health_cards_key_file else {
        for (set, name) in [
            (&cfg.health_cards_issuer, "issuer"),
            (&cfg.health_cards_extra_keys_file, "extra_keys_file"),
        ] {
            if set.is_some() {
                return Err(format!(
                    "[health_cards] {name} is set but there is no key_file: nothing is signed, \
                     so it would do nothing"
                )
                .into());
            }
        }
        return Ok(None);
    };
    let loopback = cfg.bind.parse::<SocketAddr>()?.ip().is_loopback();
    let warning = health_cards_address(cfg.public_url.as_deref(), loopback)?;
    let mut key = refhir_server::IssuerKey::from_file(path)
        .map_err(|err| format!("[health_cards] key_file {path}: {err}"))?;
    if readable_by_others(Path::new(path)) {
        tracing::warn!(
            "[health_cards] key_file {path} holds a private key and other users can read it: run \
             chmod 600 on it"
        );
    }
    // A card names the issuer set, so the warning about the address it would name does not apply.
    // The links in an answer are still addresses of this server, which needs `public_url` to say.
    match &cfg.health_cards_issuer {
        Some(issuer) => {
            key = key
                .with_issuer(issuer)
                .map_err(|err| format!("[health_cards] issuer: {err}"))?;
            tracing::info!(
                "SMART Health Cards name {} as their issuer",
                key.issuer().unwrap_or_default()
            );
            if cfg.public_url.is_none() {
                tracing::warn!(
                    "the resource links in a $health-cards-issue answer name http://127.0.0.1 (the \
                     address a request arrives at), which no one else can reach: set --public-url \
                     to the https address the server is reached at"
                );
            }
        }
        None => {
            if let Some(warning) = warning {
                tracing::warn!("{warning}");
            }
        }
    }
    if let Some(extra) = &cfg.health_cards_extra_keys_file {
        key = key
            .with_retired_keys_file(extra)
            .map_err(|err| format!("[health_cards] extra_keys_file {extra}: {err}"))?;
    }
    tracing::info!("SMART Health Cards are signed with key {}", key.kid());
    Ok(Some(std::sync::Arc::new(key)))
}

/// What there is to say about the address SMART Health Cards name as their issuer: an error when
/// they cannot be issued, a warning when they can but no verifier will accept them, or nothing.
fn health_cards_address(
    public_url: Option<&str>,
    loopback: bool,
) -> Result<Option<String>, String> {
    match public_url {
        None if !loopback => Err("[health_cards] on a non-loopback bind requires --public-url: a card says where its key is published".into()),
        // A proxy on this machine is the usual reason for a loopback bind, and the address a request
        // names is then the proxy's way to the server, not the one a verifier has to use.
        None => Ok(Some("SMART Health Cards name http://127.0.0.1 (the address a request arrives at) as their issuer, which no verifier can use: set --public-url to the https address the server is reached at, as it is behind a proxy".into())),
        Some(url) if !url.starts_with("https://") => Ok(Some(format!(
            "SMART Health Cards name {url} as their issuer, and a verifier accepts only an https address"
        ))),
        Some(_) => Ok(None),
    }
}

/// A tenant is a part of a Postgres database that many tenants share: nothing else holds one.
fn check_tenant(cfg: &ResolvedConfig) -> Result<(), Box<dyn std::error::Error>> {
    if cfg.tenants.serve_all {
        if cfg.tenant.is_some() {
            return Err(
                "pass --tenant to serve one tenant or --all-tenants to serve every one, not both"
                    .into(),
            );
        }
        if cfg.postgres.is_none() {
            return Err(
                "--all-tenants needs --postgres: tenants share one Postgres database".into(),
            );
        }
        if cfg
            .objects
            .as_ref()
            .is_some_and(|objects| !objects.options.prefix.contains("{tenant}"))
        {
            return Err(
                "--all-tenants needs {tenant} in objects.prefix, so tenants keep apart objects"
                    .into(),
            );
        }
        return Ok(());
    }
    let Some(name) = &cfg.tenant else {
        return Ok(());
    };
    refhir_postgres::validate_tenant_name(name).map_err(|err| err.to_string())?;
    if cfg.postgres.is_none() {
        return Err(
            "--tenant needs --postgres: tenants share one Postgres database (SQLite and --memory \
             hold one deployment)"
                .into(),
        );
    }
    Ok(())
}

/// Settings that make no sense for a role, or that would make several processes disagree.
fn check_role(cfg: &ResolvedConfig) -> Result<(), Box<dyn std::error::Error>> {
    let role = cfg.role;
    if role == Role::Primary {
        return Ok(());
    }
    let name = role.name();
    if cfg.memory {
        return Err(
            format!("--memory is private to one process, so it cannot run as a {name}").into(),
        );
    }
    if role == Role::Replica && cfg.postgres.is_none() {
        return Err(
            "a replica reads the database the primary writes from another process, which needs \
             --postgres (SQLite can only be shared on one machine, by a standby)"
                .into(),
        );
    }
    if cfg.auth {
        // Each process would otherwise invent its own, and a process that restarts would
        // replace the confidential secret every other process is using.
        let pinned = |value: &Option<String>| value.as_deref().is_some_and(|text| !text.is_empty());
        if !pinned(&cfg.smart_dcr_token) || !pinned(&cfg.smart_confidential_secret) {
            return Err(format!(
                "a {name} needs --smart-dcr-token and --smart-confidential-secret (or \
                 REFHIR_SMART_DCR_TOKEN and REFHIR_SMART_CONFIDENTIAL_SECRET) set to the same \
                 values on every process, so they agree on the built-in client and the \
                 registration token"
            )
            .into());
        }
    }
    if role == Role::Replica && cfg.primary_url.is_none() {
        tracing::warn!(
            "no --primary-url: this replica cannot forward writes, and answers them with 503"
        );
    }
    Ok(())
}

type ReplicaParts = (Arc<Database>, Arc<RwLock<Catalog>>, Arc<dyn AuthStore>);

/// A replica has no committer. It waits until the primary has published a timestamp and
/// installed its packages, then follows the primary's watermark and catalog version.
fn start_replica(
    cfg: &ResolvedConfig,
    runtime: &tokio::runtime::Runtime,
    persistence: Arc<dyn Persistence>,
    store: Arc<dyn ConformanceStore>,
    auth_store: Arc<dyn AuthStore>,
) -> Result<ReplicaParts, Box<dyn std::error::Error>> {
    let persistence_notifies = persistence.publishes_notifications();
    let mut attempts = 0u64;
    let db = loop {
        let waiting_for = match Database::open_read_only(persistence.clone()) {
            Ok(db) => {
                if store.load_packages()?.is_empty() {
                    "the primary to install its packages".to_string()
                } else {
                    break Arc::new(db);
                }
            }
            Err(err) => err.to_string(),
        };
        if attempts % 10 == 0 {
            tracing::info!("replica waiting for {waiting_for}");
        }
        attempts += 1;
        std::thread::sleep(Duration::from_secs(1));
    };
    check_release_matches_database(release_from_plan(&cfg.packages), store.as_ref())?;
    // A replica follows the stable version: it never loads a parameter that is still pending.
    let (loaded, version) = Catalog::open_consistent(store.as_ref(), CatalogClock::Stable)?;
    let catalog = Arc::new(RwLock::new(loaded));
    if cfg.commit_bus == CommitBusKind::Primary {
        let follower = refhir_server::CommitFollower::new(
            cfg.primary_url.as_deref().unwrap_or_default(),
            cfg.cluster_secret.as_deref().unwrap_or_default(),
            cfg.gateway_tokens.clone(),
            false,
        )?;
        let _enter = runtime.enter();
        let source = follower.source(cfg.tenant.clone(), persistence.clone());
        db.start_follower(source, REPLICA_NOTIFIED_REFRESH);
    } else {
        // With a notification channel the refresher wakes the moment the writer publishes, so the
        // timer is only a safety net for a missed notice.
        // A notice from the primary can come before the standby replays the commit, so a
        // replica that reads a standby polls as if it had no notice.
        db.start_refresher(if cfg.postgres_read.is_some() {
            cfg.postgres_read_poll
        } else if persistence_notifies {
            REPLICA_NOTIFIED_REFRESH
        } else {
            REPLICA_REFRESH
        });
    }
    refhir_fhir::watch_catalog(store, &catalog, version, CATALOG_POLL, CatalogClock::Stable);
    Ok((db, catalog, auth_store))
}

/// The primary creates the signing key. A replica that starts first waits for it.
fn wait_for_signing_key(tables: &refhir_server::SmartStore) {
    let mut attempts = 0u64;
    loop {
        match tables.init_signing_key() {
            Ok(()) => return,
            Err(err) => {
                if attempts % 10 == 0 {
                    tracing::info!("replica waiting for the signing key: {err}");
                }
                attempts += 1;
                std::thread::sleep(Duration::from_secs(1));
            }
        }
    }
}

/// Whether this process serves without SMART on an address other than loopback, to requests that
/// need no gateway token either: every one may read and change everything. On a host of many
/// tenants, SMART off is the default of a new tenant.
fn open_to_anyone(cfg: &ResolvedConfig, addr: SocketAddr) -> bool {
    !cfg.auth && cfg.gateway_tokens.is_none() && !addr.ip().is_loopback()
}

/// Without SMART, a server reachable from other machines lets anyone read, change and delete
/// every resource. That is right only behind a gateway that decides who gets through. The gateway
/// proves itself with a token (`gateway_tokens`), or it has to be said that the network keeps
/// everyone else away: `allow_unauthenticated`.
fn check_open_access(cfg: &ResolvedConfig) -> Result<(), Box<dyn std::error::Error>> {
    let addr = cfg.bind.parse::<SocketAddr>()?;
    if open_to_anyone(cfg, addr) && !cfg.allow_unauthenticated {
        let what = if cfg.tenants.serve_all {
            "a tenant created without SMART is open, so anyone could read, change and delete its \
             resources"
        } else {
            "anyone could read, change and delete every resource"
        };
        return Err(format!(
            "SMART authorization is off and --bind {addr} is reachable from other machines, so \
             {what}. Turn SMART on (--smart, or [smart] enabled = true), bind 127.0.0.1, or, if a \
             gateway in front decides who gets through, give the server a token that only the \
             gateway sends ([server] gateway_tokens, REFHIR_GATEWAY_TOKENS). Where the network \
             alone keeps everyone else away, set [server] allow_unauthenticated = true \
             (REFHIR_ALLOW_UNAUTHENTICATED=1)"
        )
        .into());
    }
    Ok(())
}

/// Why a host of many tenants must not create a tenant with SMART `smart`, if it must not.
pub(crate) fn open_tenant_refusal(cfg: &ResolvedConfig, smart: bool) -> Option<String> {
    let addr = cfg.bind.parse::<SocketAddr>().ok()?;
    let guarded = cfg.gateway_tokens.is_some() || cfg.allow_unauthenticated;
    (!smart && !addr.ip().is_loopback() && !guarded).then(|| {
        format!(
            "a tenant without SMART on {addr} lets anyone who reaches it read, change and delete \
             its resources: create it with \"smart\": true, or, if a gateway in front decides who \
             gets through, start the host with a token that only the gateway sends ([server] \
             gateway_tokens, REFHIR_GATEWAY_TOKENS) or with [server] allow_unauthenticated = true \
             (REFHIR_ALLOW_UNAUTHENTICATED=1)"
        )
    })
}

/// `[smart.oidc]` restricts who signs in to SMART. With SMART off nobody signs in, so a process
/// that names a provider and does not use it would leave its operator believing access is limited.
/// A host of many tenants uses it for the tenants that have SMART.
fn check_oidc_needs_smart(cfg: &ResolvedConfig) -> Result<(), Box<dyn std::error::Error>> {
    if cfg.oidc.is_some() && !cfg.auth && !cfg.tenants.serve_all {
        return Err(
            "[smart.oidc] (or REFHIR_OIDC_*) is set but SMART is off, so no one signs \
                    in and the server is not protected by it: set [smart] enabled = true \
                    (--smart), or remove [smart.oidc]"
                .into(),
        );
    }
    Ok(())
}

/// A client that reaches the server directly can write `X-Forwarded-For` itself unless the proxies
/// are named. On loopback only a proxy on this machine connects.
fn check_proxy_peers(cfg: &ResolvedConfig) -> Result<(), Box<dyn std::error::Error>> {
    let proxy = &cfg.governance.proxy;
    if proxy.trusted_hops == 0 || !proxy.trusted_peers.is_empty() {
        return Ok(());
    }
    if cfg.bind.parse::<SocketAddr>()?.ip().is_loopback() {
        tracing::warn!(
            "[server] trusted_proxy_hops is set without trusted_proxy_peers, so X-Forwarded-For \
             is believed on every connection to this loopback address"
        );
        return Ok(());
    }
    Err(
        "[server] trusted_proxy_hops is set without trusted_proxy_peers on an address other \
         machines reach, so a client that connects directly could choose, or frame, an address. \
         List the networks your proxies connect from in trusted_proxy_peers (to believe every \
         connection, list [\"0.0.0.0/0\", \"::/0\"])"
            .into(),
    )
}

/// Signing keys that live in the database (the SMART key, and a tenant's Health Cards keys) are
/// stored in the clear without a passphrase, where a copy of the database is a copy of the keys.
fn check_signing_key_passphrase(
    cfg: &ResolvedConfig,
    passphrase: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let keys_in_database = cfg.auth || cfg.tenants.serve_all;
    if !keys_in_database || passphrase || cfg.allow_unencrypted_signing_key {
        return Ok(());
    }
    if cfg.bind.parse::<SocketAddr>()?.ip().is_loopback() {
        return Ok(());
    }
    Err(
        "signing keys are kept in the database, and without REFHIR_SIGNING_KEY_PASSPHRASE they \
         are stored unencrypted: set REFHIR_SIGNING_KEY_PASSPHRASE (or \
         REFHIR_SIGNING_KEY_PASSPHRASE_FILE), or set [smart] allow_unencrypted_signing_key = true \
         (REFHIR_ALLOW_UNENCRYPTED_SIGNING_KEY=1) to store them so"
            .into(),
    )
}

/// SMART needs a way to sign users in: an OpenID Connect provider, or explicit demo login.
fn check_login(cfg: &ResolvedConfig, loopback: bool) -> Result<(), Box<dyn std::error::Error>> {
    match (&cfg.oidc, cfg.smart_demo_login) {
        (Some(_), true) => Err("choose one login: [smart.oidc] or --smart-demo-login, not both".into()),
        (Some(oidc), false) => {
            oidc.validate()?;
            if cfg.public_url.is_none() && oidc.redirect_uri.is_none() && !loopback {
                return Err("[smart.oidc] on a non-loopback bind requires --public-url or oidc.redirect_uri".into());
            }
            Ok(())
        }
        (None, true) => {
            if loopback {
                tracing::warn!("SMART demo login is on: any username is accepted with no credential check");
            } else if env_flag("REFHIR_ALLOW_REMOTE_DEMO_LOGIN") {
                tracing::error!(
                    "SMART demo login is on and the server is reachable beyond loopback (REFHIR_ALLOW_REMOTE_DEMO_LOGIN): anyone who can connect can sign in as any user and read patient data"
                );
            } else {
                return Err("SMART demo login accepts any username, so it is only allowed on a loopback bind. Configure [smart.oidc], or set REFHIR_ALLOW_REMOTE_DEMO_LOGIN=1 for a throwaway test server".into());
            }
            Ok(())
        }
        (None, false) => Err(
            "SMART is enabled but no login is configured: set [smart.oidc] (issuer, client_id, client_secret) \
             for real sign-in, or pass --smart-demo-login for testing only"
                .into(),
        ),
    }
}

fn ensure_package_cache_env(cfg: &ResolvedConfig) {
    if env::var("REFHIR_PACKAGE_CACHE")
        .ok()
        .is_some_and(|value| !value.is_empty())
    {
        return;
    }
    let cache = if cfg.memory || cfg.postgres.is_some() {
        let shared = Path::new(".refhir").join("packages");
        match &cfg.tenant {
            // Two processes must not fill one cache at once, and a tenant's are on one host.
            Some(tenant) => shared.join(tenant),
            None => shared,
        }
    } else {
        let file = cfg
            .sqlite
            .clone()
            .unwrap_or_else(|| "refhir.sqlite".to_string());
        Path::new(&file)
            .parent()
            .map(|parent| parent.join("package-cache"))
            .unwrap_or_else(|| Path::new("package-cache").to_path_buf())
    };
    env::set_var("REFHIR_PACKAGE_CACHE", cache);
}

fn env_value(name: &str) -> Option<String> {
    env::var(name).ok().filter(|value| !value.is_empty())
}

fn env_flag(name: &str) -> bool {
    env::var(name)
        .ok()
        .is_some_and(|value| value == "1" || value.eq_ignore_ascii_case("true"))
}

/// Where the prepared packages are.
enum Prepared {
    Found(PathBuf),
    /// `REFHIR_PACKAGE_BUNDLE=off`: do not look.
    Off,
    Absent,
}

/// The file of prepared packages: where `REFHIR_PACKAGE_BUNDLE` (or `[conformance].package_bundle`)
/// says, else beside the binary, else in `../share/refhir/` from it, which is where a container
/// image or a system package puts it. A file that is named and is not there is an error.
fn prepared_bundle() -> Result<Prepared, String> {
    if let Ok(path) = env::var("REFHIR_PACKAGE_BUNDLE") {
        match path.trim() {
            "" => {}
            "off" => return Ok(Prepared::Off),
            path if Path::new(path).is_file() => return Ok(Prepared::Found(PathBuf::from(path))),
            path => {
                return Err(format!(
                    "[conformance].package_bundle (REFHIR_PACKAGE_BUNDLE) names {path}, which is not a file"
                ))
            }
        }
    }
    let Some(directory) = env::current_exe()
        .ok()
        .and_then(|binary| binary.parent().map(Path::to_path_buf))
    else {
        return Ok(Prepared::Absent);
    };
    let found = [
        directory.join(BUNDLE_FILE),
        directory
            .join("..")
            .join("share")
            .join("refhir")
            .join(BUNDLE_FILE),
    ]
    .into_iter()
    .find(|path| path.is_file());
    Ok(found.map_or(Prepared::Absent, Prepared::Found))
}

fn skip_release_defaults() -> bool {
    env_flag("REFHIR_SKIP_DEFAULT_PACKAGES")
}

fn install_release_defaults(
    store: &dyn ConformanceStore,
    db: &Database,
    catalog: &Arc<RwLock<Catalog>>,
    release: FhirRelease,
) -> Result<(), Box<dyn std::error::Error>> {
    if skip_release_defaults() {
        tracing::debug!(target: "refhir", "skipping release default packages (REFHIR_SKIP_DEFAULT_PACKAGES)");
        return Ok(());
    }
    match release {
        FhirRelease::R4 => {
            let specs = refhir_fhir::default_r4_registry_specs();
            // A database that already has this release's packages is not a fresh service:
            // no registry or cache access at all.
            if refhir_fhir::packages_installed(store, &specs)? {
                tracing::info!(target: "refhir", "FHIR R4 release packages already installed");
                return Ok(());
            }
            // The release's packages come from the file prepared ahead of time: no registry to
            // reach, and none of the work of reading them. A file that is there and cannot be
            // used stops the start rather than being worked around, because a server that quietly
            // fetched its packages from somewhere else would not be the one that was deployed.
            // Only a server that was told it may download goes to the registry, and only when
            // there is no file.
            match prepared_bundle()? {
                Prepared::Found(path) => {
                    let installed = refhir_fhir::install_prepared(
                        store, db, catalog, &path, &specs,
                    )
                    .map_err(|err| {
                        format!("cannot install the packages in {}: {err}", path.display())
                    })?;
                    let Some(count) = installed else {
                        return Err(format!(
                            "{} does not hold {}: it was made for another release. Make one for \
                             this release with `refhir package-bundle`, or name the right file in \
                             [conformance].package_bundle (REFHIR_PACKAGE_BUNDLE)",
                            path.display(),
                            specs.join(" and ")
                        )
                        .into());
                    };
                    tracing::info!(
                        target: "refhir",
                        "installed {count} FHIR packages from {}",
                        path.display()
                    );
                    return Ok(());
                }
                Prepared::Off | Prepared::Absent if refhir_fhir::package_downloads_allowed() => {}
                Prepared::Off => {
                    return Err(format!(
                        "REFHIR_PACKAGE_BUNDLE is off and this server does not download \
                         packages, so there is nowhere to install {} from. Name a file made by \
                         `refhir package-bundle`, or set [conformance].package_download = true",
                        specs.join(" and ")
                    )
                    .into());
                }
                Prepared::Absent => {
                    return Err(format!(
                        "there is no prepared file of this release's FHIR packages \
                         ({BUNDLE_FILE}, beside the binary or in ../share/refhir/ from it), and this \
                         server does not download packages, so there is nowhere to install {} \
                         from. A release archive or container image has the file; for a binary you \
                         built, make one with `refhir package-bundle`, or set \
                         [conformance].package_download = true to let this server download them",
                        specs.join(" and ")
                    )
                    .into());
                }
            }
            for spec in specs {
                if let Err(err) = refhir_fhir::install_package(store, db, catalog, spec) {
                    // Only a failed download is fixed by changing the source; any other error
                    // (a conflict, an invalid package, the database) is reported as it is.
                    if !is_download_error(&err) {
                        return Err(err.into());
                    }
                    // There is no bundled copy to fall back on: say where it looked.
                    let source = refhir_fhir::NpmRegistry::from_env()
                        .map(|registry| registry.base_url)
                        .unwrap_or_else(|_| "the configured package registry".into());
                    return Err(format!(
                        "cannot install the default FHIR packages ({spec}) from {source}: {err}. \
                         Point [conformance].package_registry (or REFHIR_PACKAGE_REGISTRY) at a \
                         reachable registry, an HTTPS mirror, or s3://bucket/prefix"
                    )
                    .into());
                }
            }
        }
    }
    Ok(())
}

/// A package that could not be fetched: not found, refused, or unreachable.
fn is_download_error(err: &refhir_fhir::FhirError) -> bool {
    use refhir_fhir::FhirError;
    match err {
        FhirError::NotFound(message) => message.starts_with("package not found at "),
        FhirError::Storage(message) | FhirError::Invalid(message) => {
            message.starts_with("download ")
        }
        _ => false,
    }
}

/// What a primary does once it holds the lease and has opened the database and the catalog:
/// installs the packages and finishes the backfills. Returns the time each of the three steps took.
fn install_and_backfill(
    plan: &PackagePlan,
    store: &dyn ConformanceStore,
    db: &Database,
    catalog: &Arc<RwLock<Catalog>>,
) -> Result<(Duration, Duration, Duration), Box<dyn std::error::Error>> {
    // Nothing serves from the catalog yet, so rebuilding it need not keep the old one alive.
    catalog.write().expect("catalog").set_rebuild_in_place(true);
    let started = std::time::Instant::now();
    check_release_matches_database(release_from_plan(plan), store)?;
    // What an earlier start or install replaced goes now, before this one replaces more.
    refhir_fhir::collect_superseded(store, db, catalog);
    install_packages(store, db, catalog, plan)?;
    let installed = started.elapsed();
    refhir_fhir::run_backfills(store, db, catalog)?;
    let backfilled = started.elapsed();
    refhir_fhir::repair_conformance(store, db, catalog)?;
    let repaired = started.elapsed();
    catalog
        .write()
        .expect("catalog")
        .set_rebuild_in_place(false);
    Ok((
        installed,
        backfilled.saturating_sub(installed),
        repaired.saturating_sub(backfilled),
    ))
}

fn install_packages(
    store: &dyn ConformanceStore,
    db: &Database,
    catalog: &Arc<RwLock<Catalog>>,
    plan: &PackagePlan,
) -> Result<(), Box<dyn std::error::Error>> {
    let PackagePlan::Bundled(release, extra) = plan;
    install_release_defaults(store, db, catalog, *release)?;
    install_extra_packages(store, db, catalog, extra)?;
    Ok(())
}

/// Installs `specs` beyond the release's packages, then what the packages refer to and none of
/// them holds (ISO 4217 for `currencies`): what a server's start installs after the release's
/// packages, and what a tenant given packages later installs. A database that had the packages
/// before this server carried that terminology gets it here too.
fn install_extra_packages(
    store: &dyn ConformanceStore,
    db: &Database,
    catalog: &RwLock<Catalog>,
    specs: &[String],
) -> Result<(), refhir_fhir::FhirError> {
    refhir_fhir::install_packages(store, db, catalog, specs)?;
    refhir_fhir::install_builtin_terminology(store, db, catalog)
}

fn print_help() {
    println!(
        "refhir [--config path] [--sqlite path | --memory | --postgres url | --postgres-file path]\n\
         [--bind 127.0.0.1:8080] [--package dir|name@version] [--references strict|fhir] [--smart]\n\
         [--public-url url] [--smart-patient id] [--smart-encounter id]\n\
         [--smart-fhir-user Resource/id] [--smart-dcr-token token | --smart-dcr-token-file path]\n\
         [--smart-confidential-secret secret | --smart-confidential-secret-file path]\n\
         [--update-as-create]\n\
         [--oidc-issuer url --oidc-client-id id] [--smart-demo-login]\n\
         [--export-dir path] [--terminology url] [--trace-engine] [--sdc-archiver]\n\
         [--role primary|standby|replica] [--standby] [--primary-url url] [--postgres-read url] [--db-pool n]\n\
         [--tenant name | --all-tenants [--tenant-path-prefix /t] [--tenant-domain domain]\n\
         [--admin-bind host:port]]\n\
         refhir migrate --status | --dry-run   (schema versions; see refhir migrate --help)\n\
         refhir tenant create|list|delete      (tenants of a shared Postgres database; see --help)\n\
         refhir import DIR|FILE...             (load an empty database in bulk; see --help)\n\
         refhir package-bundle [--out file]    (prepare the packages ahead of time; see --help)\n\
         refhir --version | -V                 (print the version and exit)\n\
         \n\
         Config file (optional): refhir.toml in the working directory, /etc/refhir/refhir.toml,\n\
         or REFHIR_CONFIG. CLI flags override the file. See refhir.toml.example.\n\
         \n\
         Default database is refhir.sqlite. --memory uses SQLite in RAM and leaves no file.\n\
         [fhir].version selects release defaults (r4: hl7.fhir.r4.core@4.0.1, hl7.fhir.uv.sdc@4.0.0\n\
         and what they depend on). A first start installs them from a file made by\n\
         `refhir package-bundle`, found beside the binary or at [conformance].package_bundle, and\n\
         reaches no registry; a file that is there and unusable stops the start. Nothing is\n\
         downloaded unless [conformance].package_download is true (then from\n\
         [conformance].package_registry: packages.fhir.org by default, or a mirror URL or\n\
         s3://bucket/prefix). With no usable file and no download the server does not start.\n\
         --package may be repeated to add IGs (directory, .tgz,\n\
         or name@version). --references defaults to strict.\n\
         --smart enables SMART App Launch 2.2. --public-url is required when\n\
         --smart is used with a non-loopback --bind. Generated DCR and confidential\n\
         secrets print once to stderr in a terminal and are never written to logs.\n\
         Other users of this machine can see flags in the process list: pass a secret with a\n\
         --...-file flag, or in its environment variable (or that name with _FILE added, which\n\
         names a file that holds it).\n\
         --sdc-archiver stores QuestionnaireResponse without allowing a later read.\n\
         \n\
         Rate limits, quotas, the audit trail and the request log are set in the config file\n\
         ([rate_limit], [quota], [audit], [request_log], [metering]). Usage, the request log and\n\
         the audit trail are on by default; nothing is limited until a limit is configured.\n\
         GET /_audit, /_usage and /_requests read them back (system/AuditEvent.read with --smart).\n\
         \n\
         Several processes on one database: exactly one primary writes and holds a lease on the\n\
         database. --standby (--role standby) waits for that lease and takes over when the\n\
         primary is gone. --role replica reads what the primary publishes and sends writes, and\n\
         reads that need a newer snapshot, to --primary-url. /healthz is 200 when a process can\n\
         take traffic and 503 when it cannot.\n\
         \n\
         Probes, open under --smart: GET /livez is 200 while the process is up (use it for\n\
         liveness; /healthz is 503 on a standby). GET /readyz is 200 when startup is over and the\n\
         database answers, and 503 {{\"status\":\"starting\"|\"unavailable\",\"reason\":...}} otherwise.\n\
         \n\
         --db-pool sets the most Postgres connections (default 8), or, on SQLite, the read\n\
         connections next to the one writer (default: the CPU count, from 4 to 16).\n\
         \n\
         Tenants: one Postgres database can hold many, each a separate FHIR server sharing its\n\
         tables. `refhir tenant create NAME` adds one, and --tenant NAME (or REFHIR_TENANT, or\n\
         [database] tenant) makes this process serve it. Each tenant has its own writer, and\n\
         its own standbys and replicas. A database made without tenants cannot hold them.\n\
         --all-tenants (or [tenants] serve_all) serves every tenant of the database from this\n\
         process instead, at /t/NAME/... (--tenant-path-prefix) or NAME.DOMAIN (--tenant-domain),\n\
         and creates, lists and deletes them over HTTP at /admin/tenants with the bearer token\n\
         REFHIR_ADMIN_TOKEN ([tenants] admin_token), on --admin-bind if given."
    );
}

fn fill_smart_credentials(
    dcr: &mut Option<String>,
    confidential: &mut Option<String>,
) -> Result<(), Box<dyn std::error::Error>> {
    let generated_dcr = dcr.as_deref().is_none_or(str::is_empty);
    let generated_secret = confidential.as_deref().is_none_or(str::is_empty);
    if generated_dcr {
        *dcr = Some(uuid::Uuid::new_v4().to_string());
    }
    if generated_secret {
        *confidential = Some(uuid::Uuid::new_v4().to_string());
    }
    if !generated_dcr && !generated_secret {
        return Ok(());
    }
    // `--role primary` is also the single-process default, so this is a warning and not a refusal.
    // A standby refuses to start without pinned values, because the one that takes over writes its
    // own over the stored ones: generated here, they stop working at the first failover.
    tracing::warn!(
        "the SMART DCR token or confidential client secret was generated at startup and changes on          every restart. Before running a standby or replica, set REFHIR_SMART_DCR_TOKEN and          REFHIR_SMART_CONFIDENTIAL_SECRET to the same values on every process, this one included"
    );
    if !std::io::stderr().is_terminal() {
        return Ok(());
    }
    if generated_dcr {
        eprintln!(
            "SMART DCR initial access token (Authorization: Bearer on POST /oauth/register): {}",
            dcr.as_deref().unwrap_or("")
        );
    }
    if generated_secret {
        eprintln!(
            "SMART confidential client_id=confidential secret={}",
            confidential.as_deref().unwrap_or("")
        );
    }
    Ok(())
}

/// The secret in the file a `--...-file` flag names.
fn secret_flag(args: &[String], index: usize, flag: &str) -> Result<String, String> {
    let path = database_value(flag, required(args, index, flag)?)?;
    read_secret_file(flag, &path)
}

fn required(args: &[String], index: usize, flag: &str) -> Result<String, String> {
    args.get(index)
        .cloned()
        .ok_or_else(|| format!("{flag} needs a value"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use refhir_fhir::FhirError;

    fn config(role: Role) -> ResolvedConfig {
        let mut cfg = ResolvedConfig::defaults();
        cfg.role = role;
        cfg.postgres = Some("postgres://example/db".into());
        cfg
    }

    /// A P-256 key made for these tests; it protects nothing.
    const TEST_CARD_KEY: &str = "-----BEGIN PRIVATE KEY-----\n\
        MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgGQ71895c1lVoehTa\n\
        B1VwaWIKjbXLqwG/6mjKOnviptGhRANCAATOMOX15ky//N49Jep/p5N+1OTcOSdZ\n\
        OdtaYZL5LyQC3qalZKiV4khBioMtj0BBLf9o5CpB3hErTElWUbiUWeJn\n\
        -----END PRIVATE KEY-----\n";

    #[test]
    fn an_unauthenticated_server_reachable_from_elsewhere_must_be_allowed() {
        let mut cfg = ResolvedConfig::defaults();
        // The default bind is this machine only.
        assert!(check_open_access(&cfg).is_ok());
        cfg.bind = "0.0.0.0:8080".into();
        let refused = check_open_access(&cfg).unwrap_err().to_string();
        assert!(refused.contains("allow_unauthenticated"), "{refused}");
        cfg.bind = "[::]:8080".into();
        assert!(check_open_access(&cfg).is_err());
        cfg.allow_unauthenticated = true;
        assert!(check_open_access(&cfg).is_ok());
        cfg.allow_unauthenticated = false;
        // A gateway that proves itself is enough.
        let token = refhir_server::GatewayTokens::new(&["a-token-of-the-gateway"]);
        cfg.gateway_tokens = Some(token.unwrap());
        assert!(check_open_access(&cfg).is_ok());
        cfg.gateway_tokens = None;
        cfg.auth = true;
        assert!(check_open_access(&cfg).is_ok());
        cfg.auth = false;
        cfg.bind = "[::1]:8080".into();
        assert!(check_open_access(&cfg).is_ok());
        // A host of many tenants creates a tenant without SMART unless told otherwise.
        cfg.bind = "0.0.0.0:8080".into();
        cfg.tenants.serve_all = true;
        let refused = check_open_access(&cfg).unwrap_err().to_string();
        assert!(
            refused.contains("a tenant created without SMART"),
            "{refused}"
        );
        cfg.allow_unauthenticated = true;
        assert!(check_open_access(&cfg).is_ok());
        cfg.allow_unauthenticated = false;
        let token = refhir_server::GatewayTokens::new(&["a-token-of-the-gateway"]).unwrap();
        cfg.gateway_tokens = Some(token);
        assert!(check_open_access(&cfg).is_ok());
        cfg.gateway_tokens = None;
        cfg.auth = true;
        assert!(check_open_access(&cfg).is_ok());
        cfg.auth = false;
        cfg.bind = "127.0.0.1:8080".into();
        assert!(check_open_access(&cfg).is_ok());
    }

    #[test]
    fn a_host_creates_a_tenant_without_smart_elsewhere_only_when_allowed() {
        let mut cfg = ResolvedConfig::defaults();
        cfg.tenants.serve_all = true;
        cfg.auth = true;
        cfg.bind = "0.0.0.0:8080".into();
        let refused = open_tenant_refusal(&cfg, false).expect("refused");
        assert!(refused.contains("allow_unauthenticated"), "{refused}");
        assert_eq!(open_tenant_refusal(&cfg, true), None);
        cfg.allow_unauthenticated = true;
        assert_eq!(open_tenant_refusal(&cfg, false), None);
        cfg.allow_unauthenticated = false;
        let token = refhir_server::GatewayTokens::new(&["a-token-of-the-gateway"]).unwrap();
        cfg.gateway_tokens = Some(token);
        assert_eq!(open_tenant_refusal(&cfg, false), None);
        cfg.gateway_tokens = None;
        cfg.bind = "[::1]:8080".into();
        assert_eq!(open_tenant_refusal(&cfg, false), None);
    }

    #[test]
    fn a_sign_in_provider_without_smart_is_refused() {
        let mut cfg = ResolvedConfig::defaults();
        assert!(check_oidc_needs_smart(&cfg).is_ok());
        cfg.oidc = Some(refhir_server::OidcConfig::new(
            "https://idp.example",
            "refhir",
        ));
        let refused = check_oidc_needs_smart(&cfg).unwrap_err().to_string();
        assert!(refused.contains("SMART is off"), "{refused}");
        cfg.auth = true;
        assert!(check_oidc_needs_smart(&cfg).is_ok());
        // A host signs in the users of its tenants that have SMART.
        cfg.auth = false;
        cfg.tenants.serve_all = true;
        assert!(check_oidc_needs_smart(&cfg).is_ok());
    }

    #[test]
    fn proxy_hops_without_proxy_networks_are_refused_where_others_connect() {
        let mut cfg = ResolvedConfig::defaults();
        cfg.governance.proxy.trusted_hops = 1;
        assert!(check_proxy_peers(&cfg).is_ok(), "loopback only warns");
        cfg.bind = "0.0.0.0:8080".into();
        let refused = check_proxy_peers(&cfg).unwrap_err().to_string();
        assert!(refused.contains("trusted_proxy_peers"), "{refused}");
        cfg.governance.proxy.trusted_peers =
            vec![refhir_server::Cidr::parse("10.0.0.0/8").unwrap()];
        assert!(check_proxy_peers(&cfg).is_ok());
        cfg.governance.proxy.trusted_peers.clear();
        cfg.governance.proxy.trusted_hops = 0;
        assert!(check_proxy_peers(&cfg).is_ok());
    }

    #[test]
    fn signing_keys_in_the_database_need_a_passphrase_where_others_connect() {
        let mut cfg = ResolvedConfig::defaults();
        cfg.bind = "0.0.0.0:8080".into();
        assert!(
            check_signing_key_passphrase(&cfg, false).is_ok(),
            "no SMART, no key"
        );
        cfg.auth = true;
        let refused = check_signing_key_passphrase(&cfg, false)
            .unwrap_err()
            .to_string();
        assert!(
            refused.contains("REFHIR_SIGNING_KEY_PASSPHRASE"),
            "{refused}"
        );
        assert!(check_signing_key_passphrase(&cfg, true).is_ok());
        cfg.allow_unencrypted_signing_key = true;
        assert!(check_signing_key_passphrase(&cfg, false).is_ok());
        cfg.allow_unencrypted_signing_key = false;
        cfg.bind = "127.0.0.1:8080".into();
        assert!(check_signing_key_passphrase(&cfg, false).is_ok());
        // Each tenant of a host may keep keys of its own.
        cfg.auth = false;
        cfg.tenants.serve_all = true;
        cfg.bind = "0.0.0.0:8080".into();
        assert!(check_signing_key_passphrase(&cfg, false).is_err());
    }

    #[test]
    fn a_card_issuer_or_retired_key_that_cannot_be_used_stops_the_server_with_the_reason() {
        let dir = std::env::temp_dir().join(format!("refhir-cards-main-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let write = |name: &str, text: &str| {
            let path = dir.join(name);
            std::fs::write(&path, text).unwrap();
            path.to_string_lossy().into_owned()
        };
        let key_file = write("signing.pem", TEST_CARD_KEY);
        let cards = |issuer: Option<&str>, extra: Option<&str>| {
            let mut cfg = ResolvedConfig::defaults();
            cfg.health_cards_key_file = Some(key_file.clone());
            cfg.health_cards_issuer = issuer.map(str::to_string);
            cfg.health_cards_extra_keys_file = extra.map(str::to_string);
            load_health_cards_key(&cfg).map_err(|err| err.to_string())
        };

        // Without either setting, cards name the server's own address.
        let plain = cards(None, None).unwrap().expect("a key");
        assert_eq!(plain.issuer(), None);
        // An issuer is kept as given, less the slash.
        let own = cards(Some("https://health.clinic.example/"), None)
            .unwrap()
            .expect("a key");
        assert_eq!(
            own.issuer().as_deref(),
            Some("https://health.clinic.example")
        );

        for bad in [
            "http://health.clinic.example",
            "https://health.clinic.example/?a=1",
            "https://health.clinic.example/#top",
            "",
            "   ",
        ] {
            let err = cards(Some(bad), None).unwrap_err();
            assert!(err.contains("[health_cards] issuer"), "{bad:?}: {err}");
        }

        // A retired-key file that holds a private member is refused, and so is one that is not there.
        let private = write(
            "private.json",
            r#"{"keys": [{"kty": "EC", "crv": "P-256", "x": "AAAA", "y": "AAAA", "d": "AAAA"}]}"#,
        );
        let err = cards(None, Some(&private)).unwrap_err();
        assert!(
            err.contains("extra_keys_file") && err.contains("private member"),
            "{err}"
        );
        let err = cards(None, Some(&format!("{}/missing.json", dir.display()))).unwrap_err();
        assert!(err.contains("cannot read"), "{err}");
        let good = write("retired.json", r#"{"keys": []}"#);
        assert!(cards(None, Some(&good)).is_ok());

        // Either setting with no key to sign with does nothing, so the server says so.
        let mut keyless = ResolvedConfig::defaults();
        keyless.health_cards_issuer = Some("https://health.clinic.example".into());
        let err = load_health_cards_key(&keyless).expect_err("refused");
        assert!(err.to_string().contains("no key_file"), "{err}");
        let mut keyless = ResolvedConfig::defaults();
        keyless.health_cards_extra_keys_file = Some(good);
        assert!(load_health_cards_key(&keyless).is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn health_cards_are_issued_for_an_address_a_verifier_can_use_or_the_server_says_not() {
        // No address on a bind that anyone can reach is an error: the card says where its key is.
        assert!(health_cards_address(None, false)
            .unwrap_err()
            .contains("--public-url"));
        // No address on a loopback bind, the usual one behind a proxy on this machine, is a card that
        // names http://127.0.0.1, which the server says at start.
        let loopback = health_cards_address(None, true)
            .unwrap()
            .expect("a warning");
        assert!(loopback.contains("http://127.0.0.1") && loopback.contains("--public-url"));
        // An address that is not https is a card no verifier accepts.
        let plain = health_cards_address(Some("http://links.example"), false).unwrap();
        assert!(plain.expect("a warning").contains("https"));
        // An https address is what they need.
        assert_eq!(
            health_cards_address(Some("https://refhir.example/fhir"), false),
            Ok(None)
        );
        assert_eq!(
            health_cards_address(Some("https://refhir.example/fhir"), true),
            Ok(None)
        );
    }

    #[test]
    fn a_tenant_needs_postgres_and_a_name_the_registry_accepts() {
        let mut cfg = config(Role::Primary);
        assert!(check_tenant(&cfg).is_ok(), "no tenant needs nothing");

        cfg.tenant = Some("acme".into());
        assert!(check_tenant(&cfg).is_ok());
        cfg.tenant = Some("st-marys-2".into());
        assert!(check_tenant(&cfg).is_ok());

        for bad in ["", "Acme", "has space", "_base", "-x", "a/b"] {
            cfg.tenant = Some(bad.into());
            assert!(check_tenant(&cfg).is_err(), "{bad:?} was accepted");
        }

        // Tenants share one Postgres database: SQLite and memory hold one deployment.
        cfg.tenant = Some("acme".into());
        cfg.postgres = None;
        cfg.sqlite = Some("refhir.sqlite".into());
        let err = check_tenant(&cfg).unwrap_err().to_string();
        assert!(err.contains("--postgres"), "{err}");
        cfg.sqlite = None;
        cfg.memory = true;
        assert!(check_tenant(&cfg).is_err());
    }

    #[test]
    fn roles_parse_and_unknown_ones_are_refused() {
        assert_eq!(Role::parse("primary").unwrap(), Role::Primary);
        assert_eq!(Role::parse(" Standby ").unwrap(), Role::Standby);
        assert_eq!(Role::parse("REPLICA").unwrap(), Role::Replica);
        let err = Role::parse("leader").unwrap_err();
        assert!(err.contains("primary, standby or replica"), "{err}");
    }

    #[test]
    fn a_primary_is_never_refused_by_the_role_checks() {
        let mut cfg = config(Role::Primary);
        cfg.memory = true;
        cfg.postgres = None;
        cfg.auth = true;
        assert!(check_role(&cfg).is_ok());
    }

    #[test]
    fn roles_that_share_a_database_need_one_that_can_be_shared() {
        let mut memory = config(Role::Standby);
        memory.postgres = None;
        memory.memory = true;
        let err = check_role(&memory).unwrap_err().to_string();
        assert!(err.contains("private to one process"), "{err}");

        // A standby can share a SQLite file on one machine; a replica needs Postgres.
        let mut sqlite = config(Role::Standby);
        sqlite.postgres = None;
        sqlite.sqlite = Some("shared.sqlite".into());
        assert!(check_role(&sqlite).is_ok());
        let mut replica = config(Role::Replica);
        replica.postgres = None;
        replica.sqlite = Some("shared.sqlite".into());
        let err = check_role(&replica).unwrap_err().to_string();
        assert!(err.contains("--postgres"), "{err}");
    }

    #[test]
    fn processes_that_serve_smart_must_agree_on_its_secrets() {
        for role in [Role::Standby, Role::Replica] {
            let mut cfg = config(role);
            cfg.auth = true;
            let err = check_role(&cfg).unwrap_err().to_string();
            assert!(err.contains("--smart-dcr-token"), "{err}");
            cfg.smart_dcr_token = Some("token".into());
            assert!(
                check_role(&cfg).is_err(),
                "the confidential secret is still unset"
            );
            cfg.smart_confidential_secret = Some("secret".into());
            assert!(check_role(&cfg).is_ok());
        }
    }

    #[test]
    fn only_download_failures_get_the_registry_advice() {
        let download = [
            FhirError::NotFound("package not found at http://x/a/1".into()),
            FhirError::Storage("download http://x/a/1: Connection refused".into()),
            FhirError::Invalid("download http://x/a/1: HTTP 403 (access denied)".into()),
        ];
        assert!(download.iter().all(is_download_error));
        let other = [
            FhirError::Invalid("search parameter Patient.x is defined twice".into()),
            FhirError::Invalid("version conflict: a needs b@2".into()),
            FhirError::Storage("database is locked".into()),
            FhirError::NotFound("resource Patient/1".into()),
        ];
        assert!(!other.iter().any(is_download_error));
    }
}
