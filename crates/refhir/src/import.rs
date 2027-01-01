//! `refhir import`: loads FHIR data into an empty database in large commits.
//!
//! Each Bundle goes through the code that `POST /` runs (`refhir_fhir::stage_transaction`), so it
//! is validated, given ids and indexed as the API would. Many Bundles share one engine
//! transaction, each commit is written with `Persistence::write_bulk`, and the published
//! watermark moves once, at the end. Commits run one after another on one thread: the engine
//! checks a commit against every commit made since its transaction began, and that check grows
//! with the product of their sizes. Other threads read and parse the files ahead of it.
//!
//! While it runs, the global `ImportInProgress` holds the watermark it started from, and a
//! primary refuses to open the database. Run again after an interruption, the import removes
//! every row above that watermark and starts from the first file.
//!
//! With `[objects] backend = "s3"`, large `Binary` content goes to the store before each commit,
//! as it does for the server.

use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};

use refhir_database::{Database, Transaction};
use refhir_fhir::{Catalog, ConformanceStore};
use refhir_persistence::{
    ConflictStrategy, DocumentLogEntry, IndexScanEntry, IndexScanRow, Lease, LogFilter,
    PersistError, Persistence, PersistenceGlobalKey, PersistenceIndexEntry, PersistenceReader,
    PoolStats, TimestampRange,
};
use refhir_types::{DocumentId, IndexId, Interval, Order, Timestamp};
use serde_json::{json, Value};

use crate::config::{
    apply_env, database_value, discover_config_path, load_file, PackagePlan, ResolvedConfig,
};

pub const HELP: &str = "\
refhir import [--config path] [--sqlite path | --postgres url] [--tenant name]
              [--package dir|name@version] [--references strict|fhir]
              [--batch n] [--jobs n] DIR|FILE...

Loads transaction and batch Bundles (.json), single resources (.json) and NDJSON files
(.ndjson) into an empty database. Stop the server first: the import holds the writer lease.

  --batch n   resources in one commit (default 10000)
  --jobs n    files read and parsed at the same time (default: the cores, at most 8)

The database, the packages and the reference policy come from the same file, environment and
flags as `refhir`. Directories are read recursively. If an import stops, run the same command
again: it removes what the stopped import wrote and starts again.";

/// The refusal for a database named twice.
const ONE_DATABASE: &str = "pass only one of --sqlite or --postgres";
const DEFAULT_BATCH: usize = 10_000;
const MAX_DEFAULT_JOBS: usize = 8;
const PROGRESS_EVERY: Duration = Duration::from_secs(5);
/// Files or NDJSON chunks read ahead of the commit, for each parsing thread.
const AHEAD_PER_JOB: usize = 2;

/// Synthea writes the hospitals and the practitioners in files of their own, which the patients'
/// Bundles refer to. In NDJSON, the types most others refer to come first.
const FIRST: &[&str] = &[
    "hospitalInformation",
    "practitionerInformation",
    "Organization.",
    "Location.",
    "Practitioner.",
    "PractitionerRole.",
    "Patient.",
];

pub fn run(args: &[String]) -> ExitCode {
    let options = match parse(args) {
        Ok(Some(options)) => options,
        Ok(None) => {
            println!("{HELP}");
            return ExitCode::SUCCESS;
        }
        Err(err) => {
            eprintln!("refhir import: {err}");
            return ExitCode::from(2);
        }
    };
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .init();
    match import(options) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("refhir import: {err}");
            ExitCode::from(1)
        }
    }
}

/// A primary does not open a database that `refhir import` did not finish loading: opening it
/// would publish the part that was loaded.
pub fn refuse_unfinished(persistence: &dyn Persistence) -> Result<(), String> {
    match unfinished(persistence).map_err(|err| err.to_string())? {
        Some(_) => Err("an import into this database did not finish. Run the same \
             `refhir import` command again to load the data from the start"
            .into()),
        None => Ok(()),
    }
}

/// The watermark an unfinished import started from.
fn unfinished(persistence: &dyn Persistence) -> Result<Option<Timestamp>, PersistError> {
    let Some(value) = persistence.get_persistence_global(PersistenceGlobalKey::ImportInProgress)?
    else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    value
        .as_u64()
        .and_then(|ts| Timestamp::from_u64(ts).ok())
        .map(Some)
        .ok_or_else(|| PersistError::Definite(format!("bad import_in_progress value {value}")))
}

struct Options {
    cfg: ResolvedConfig,
    inputs: Vec<PathBuf>,
    batch: usize,
    jobs: usize,
}

/// The options, or `None` for `--help`.
fn parse(args: &[String]) -> Result<Option<Options>, Box<dyn std::error::Error>> {
    let mut config_path = None;
    let mut sqlite = None;
    let mut postgres = None;
    let mut databases = 0;
    let mut tenant = None;
    let mut packages = Vec::new();
    let mut references = None;
    let mut batch = DEFAULT_BATCH;
    let mut jobs = std::thread::available_parallelism()
        .map(|cores| cores.get())
        .unwrap_or(1)
        .min(MAX_DEFAULT_JOBS);
    let mut inputs = Vec::new();
    let mut index = 0;
    while index < args.len() {
        let flag = args[index].as_str();
        let mut value = || -> Result<String, String> {
            index += 1;
            args.get(index)
                .cloned()
                .ok_or_else(|| format!("{flag} needs a value"))
        };
        match flag {
            "--help" | "-h" => return Ok(None),
            "--config" => config_path = Some(PathBuf::from(value()?)),
            "--sqlite" => {
                sqlite = Some(database_value("--sqlite", value()?)?);
                databases += 1;
            }
            "--postgres" => {
                postgres = Some(database_value("--postgres", value()?)?);
                databases += 1;
            }
            "--tenant" => tenant = Some(value()?),
            "--package" => packages.push(value()?),
            "--references" => references = Some(value()?),
            "--batch" => batch = positive("--batch", &value()?)?,
            "--jobs" => jobs = positive("--jobs", &value()?)?,
            other if other.starts_with('-') => {
                return Err(format!("unknown argument {other}").into())
            }
            other => inputs.push(PathBuf::from(other)),
        }
        index += 1;
    }
    if databases > 1 {
        return Err(ONE_DATABASE.into());
    }
    if inputs.is_empty() {
        return Err("name the files or directories to import".into());
    }
    let mut cfg = ResolvedConfig::defaults();
    if let Some(path) = discover_config_path(config_path.as_deref()) {
        cfg.apply_file(&load_file(&path)?)?;
    }
    apply_env(&mut cfg)?;
    if let Some(path) = sqlite {
        cfg.sqlite = Some(path);
        cfg.memory = false;
        cfg.postgres = None;
    }
    if let Some(url) = postgres {
        cfg.postgres = Some(url);
        cfg.memory = false;
        cfg.sqlite = None;
    }
    if tenant.is_some() {
        cfg.tenant = tenant;
    }
    if !packages.is_empty() {
        let PackagePlan::Bundled(release, mut extra) = cfg.packages;
        extra.extend(packages);
        cfg.packages = PackagePlan::Bundled(release, extra);
    }
    if let Some(references) = references {
        cfg.references = references;
    }
    if cfg.memory {
        return Err(
            "an in-memory database ends with the import: use --sqlite or --postgres".into(),
        );
    }
    if cfg.tenants.serve_all && cfg.tenant.is_none() {
        return Err("name the tenant to load with --tenant".into());
    }
    if refhir_fhir::ReferencePolicy::parse(&cfg.references).is_none() {
        return Err("--references must be strict or fhir".into());
    }
    crate::check_tenant(&cfg)?;
    Ok(Some(Options {
        cfg,
        inputs,
        batch,
        jobs,
    }))
}

fn positive(flag: &str, text: &str) -> Result<usize, String> {
    text.parse::<usize>()
        .ok()
        .filter(|value| *value > 0)
        .ok_or_else(|| format!("{flag} must be a positive number, not `{text}`"))
}

fn import(options: Options) -> Result<(), Box<dyn std::error::Error>> {
    let files = collect(&options.inputs)?;
    if files.is_empty() {
        return Err("found no .json or .ndjson file to import".into());
    }
    let cfg = &options.cfg;
    crate::ensure_package_cache_env(cfg);
    let (persistence, store, _, _, _) = crate::open_stores(cfg, options.jobs + 2, true)?;
    let objects = match &cfg.objects {
        Some(objects) => Some(objects.for_tenant(cfg.tenant.as_deref())?),
        None => None,
    };
    let persistence = match &objects {
        Some(objects) => objects.wrap(persistence),
        None => persistence,
    };
    match persistence.try_acquire_writer_lease()? {
        Lease::Held { .. } => {}
        Lease::Busy => {
            return Err("another process holds the writer lease: stop the server first".into())
        }
    }
    if let Some(published) = unfinished(persistence.as_ref())? {
        eprintln!("refhir import: removing what an unfinished import wrote");
        persistence.discard_after(published)?;
    }
    if persistence.has_documents()? {
        return Err("the database already holds resources. Import into an empty database".into());
    }

    // As a primary starts: the packages the server would install, then their backfills.
    let catalog = {
        let db = Database::open(persistence.clone())?;
        let catalog = Arc::new(RwLock::new(Catalog::open(store.as_ref())?));
        crate::install_and_backfill(&cfg.packages, store.as_ref(), &db, &catalog)?;
        refhir_fhir::start_text_rows(&db, &catalog, cfg.text_rows, true)?;
        catalog
    };
    {
        let mut current = catalog.write().expect("catalog");
        current.set_reference_policy(
            refhir_fhir::ReferencePolicy::parse(&cfg.references).expect("checked when parsed"),
        );
        current.set_update_create(cfg.update_as_create);
    }

    let start = persistence.max_ts()?.unwrap_or(Timestamp::ZERO);
    persistence.write_persistence_global(
        PersistenceGlobalKey::ImportInProgress,
        &json!(start.as_u64()),
    )?;
    persistence.begin_bulk_load()?;
    let bulk = Arc::new(BulkLoad::new(persistence.clone()));
    let db = Database::open(bulk.clone())?;
    if let Some(objects) = objects {
        db.set_before_commit(Arc::new(refhir_fhir::OffloadBinaries(objects)));
    }
    let started = Instant::now();
    load(&db, store.as_ref(), &catalog, &files, &options, &bulk)?;
    persistence.end_bulk_load()?;
    persistence.advance_published_ts(db.latest_ts())?;
    persistence.write_persistence_global(PersistenceGlobalKey::ImportInProgress, &Value::Null)?;
    let seconds = started.elapsed().as_secs_f64();
    let resources = bulk.documents();
    println!(
        "imported {resources} resources from {} files in {seconds:.1} s ({:.0} resources/s)",
        files.len(),
        resources as f64 / seconds.max(0.001)
    );
    Ok(())
}

/// The files under `inputs`, in the order they load.
fn collect(inputs: &[PathBuf]) -> Result<Vec<PathBuf>, String> {
    let mut files = Vec::new();
    for input in inputs {
        let meta = std::fs::metadata(input).map_err(|err| format!("{}: {err}", input.display()))?;
        if meta.is_dir() {
            walk(input, &mut files)?;
        } else if wanted(input) {
            files.push(input.clone());
        } else {
            return Err(format!("{}: not a .json or .ndjson file", input.display()));
        }
    }
    files.sort_by_cached_key(|path| (rank(path), path.clone()));
    files.dedup();
    Ok(files)
}

fn walk(dir: &Path, files: &mut Vec<PathBuf>) -> Result<(), String> {
    let entries = std::fs::read_dir(dir).map_err(|err| format!("{}: {err}", dir.display()))?;
    for entry in entries {
        let path = entry
            .map_err(|err| format!("{}: {err}", dir.display()))?
            .path();
        let hidden = path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with('.'));
        if hidden {
            continue;
        }
        if path.is_dir() {
            walk(&path, files)?;
        } else if wanted(&path) {
            files.push(path);
        }
    }
    Ok(())
}

fn wanted(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|extension| extension.to_str()),
        Some("json" | "ndjson")
    )
}

fn rank(path: &Path) -> usize {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    FIRST
        .iter()
        .position(|prefix| name.starts_with(prefix))
        .unwrap_or(FIRST.len())
}

/// Where a unit came from, for messages: the file, and the line of an NDJSON file.
#[derive(Clone)]
struct Source {
    path: Arc<Path>,
    line: Option<usize>,
}

impl std::fmt::Display for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.line {
            Some(line) => write!(f, "{}:{line}", self.path.display()),
            None => write!(f, "{}", self.path.display()),
        }
    }
}

enum Kind {
    Bundle(Value),
    /// A batch Bundle: each entry commits by itself, as `POST /` does it.
    Batch(Value),
    Resource(Value),
}

struct Unit {
    source: Source,
    kind: Kind,
    resources: usize,
    /// Committed by itself, through the API's own path: it changes the conformance tables, or
    /// an entry is conditional or not a create, so it may read or change what a Bundle before it
    /// wrote.
    alone: bool,
}

/// What a parsing thread makes of one file, or of a chunk of an NDJSON file.
struct Item {
    seq: u64,
    units: Result<Vec<Unit>, String>,
    ends_file: bool,
}

enum Raw {
    Json {
        seq: u64,
        path: Arc<Path>,
        read: Result<Vec<u8>, String>,
    },
    Lines {
        seq: u64,
        path: Arc<Path>,
        first: usize,
        lines: Result<Vec<String>, String>,
        ends_file: bool,
    },
}

/// Bounds how many items are read and not yet committed.
struct Permits {
    taken: Mutex<usize>,
    freed: Condvar,
    max: usize,
}

impl Permits {
    fn take(&self) {
        let mut taken = self.taken.lock().expect("permits");
        while *taken >= self.max {
            taken = self.freed.wait(taken).expect("permits");
        }
        *taken += 1;
    }

    fn give(&self) {
        *self.taken.lock().expect("permits") -= 1;
        self.freed.notify_one();
    }
}

/// Reads the files in order on one thread and parses them on `jobs` threads. The items come back
/// out of order, with their sequence numbers.
fn start_reading(
    files: Vec<PathBuf>,
    batch: usize,
    jobs: usize,
) -> (mpsc::Receiver<Item>, Arc<Permits>) {
    let permits = Arc::new(Permits {
        taken: Mutex::new(0),
        freed: Condvar::new(),
        max: jobs * AHEAD_PER_JOB,
    });
    let (raw_tx, raw_rx) = mpsc::sync_channel::<Raw>(jobs);
    let raw_rx = Arc::new(Mutex::new(raw_rx));
    let (item_tx, item_rx) = mpsc::channel::<Item>();
    let reader_permits = permits.clone();
    std::thread::Builder::new()
        .name("refhir-import-read".into())
        .spawn(move || read_files(files, batch, &raw_tx, &reader_permits))
        .expect("start the reading thread");
    for n in 0..jobs {
        let raw_rx = raw_rx.clone();
        let item_tx = item_tx.clone();
        std::thread::Builder::new()
            .name(format!("refhir-import-parse-{n}"))
            .spawn(move || loop {
                let raw = match raw_rx.lock().expect("raw").recv() {
                    Ok(raw) => raw,
                    Err(_) => return,
                };
                if item_tx.send(parse_raw(raw)).is_err() {
                    return;
                }
            })
            .expect("start a parsing thread");
    }
    (item_rx, permits)
}

fn read_files(
    files: Vec<PathBuf>,
    batch: usize,
    raw_tx: &mpsc::SyncSender<Raw>,
    permits: &Permits,
) {
    let mut seq = 0;
    let send = |raw: Raw| raw_tx.send(raw).is_ok();
    for path in files {
        let path: Arc<Path> = Arc::from(path);
        let ndjson = path.extension().and_then(|extension| extension.to_str()) == Some("ndjson");
        if !ndjson {
            permits.take();
            let read = std::fs::read(&path).map_err(|err| format!("{}: {err}", path.display()));
            if !send(Raw::Json { seq, path, read }) {
                return;
            }
            seq += 1;
            continue;
        }
        let mut lines = match File::open(&path) {
            Ok(file) => BufReader::new(file).lines(),
            Err(err) => {
                permits.take();
                let lines = Err(format!("{}: {err}", path.display()));
                let raw = Raw::Lines {
                    seq,
                    path,
                    first: 1,
                    lines,
                    ends_file: true,
                };
                let _ = send(raw);
                return;
            }
        };
        let mut first = 1;
        loop {
            permits.take();
            let mut chunk = Vec::new();
            let mut failed = None;
            for line in lines.by_ref() {
                match line {
                    Ok(line) => chunk.push(line),
                    Err(err) => {
                        failed = Some(format!("{}:{}: {err}", path.display(), first + chunk.len()));
                        break;
                    }
                }
                if chunk.len() == batch {
                    break;
                }
            }
            let ends_file = failed.is_some() || chunk.len() < batch;
            let count = chunk.len();
            let lines = match failed {
                Some(message) => Err(message),
                None => Ok(chunk),
            };
            let stop = lines.is_err();
            let raw = Raw::Lines {
                seq,
                path: path.clone(),
                first,
                lines,
                ends_file,
            };
            if !send(raw) || stop {
                return;
            }
            seq += 1;
            first += count;
            if ends_file {
                break;
            }
        }
    }
}

fn parse_raw(raw: Raw) -> Item {
    match raw {
        Raw::Json { seq, path, read } => Item {
            seq,
            units: read.and_then(|bytes| parse_json_file(&path, &bytes).map(|unit| vec![unit])),
            ends_file: true,
        },
        Raw::Lines {
            seq,
            path,
            first,
            lines,
            ends_file,
        } => Item {
            seq,
            units: lines.and_then(|lines| parse_lines(&path, first, &lines)),
            ends_file,
        },
    }
}

fn parse_json_file(path: &Arc<Path>, bytes: &[u8]) -> Result<Unit, String> {
    let source = Source {
        path: path.clone(),
        line: None,
    };
    let value: Value =
        serde_json::from_slice(bytes).map_err(|err| format!("{source}: not JSON: {err}"))?;
    let Some(type_name) = value.get("resourceType").and_then(Value::as_str) else {
        return Err(format!(
            "{source}: not a FHIR resource: it has no resourceType"
        ));
    };
    if type_name != "Bundle" {
        return Ok(resource_unit(source, value));
    }
    let batch = match value.get("type").and_then(Value::as_str) {
        Some("transaction") => false,
        Some("batch") => true,
        other => {
            return Err(format!(
                "{source}: a Bundle of type {}: import reads transaction and batch Bundles, \
                 single resources and NDJSON",
                other.unwrap_or("(none)")
            ))
        }
    };
    let entries = value
        .get("entry")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let resources = entries.len();
    if batch {
        return Ok(Unit {
            source,
            resources,
            alone: true,
            kind: Kind::Batch(value),
        });
    }
    let alone = entries.iter().any(entry_alone);
    Ok(Unit {
        source,
        resources,
        alone,
        kind: Kind::Bundle(value),
    })
}

fn parse_lines(path: &Arc<Path>, first: usize, lines: &[String]) -> Result<Vec<Unit>, String> {
    let mut units = Vec::with_capacity(lines.len());
    for (offset, line) in lines.iter().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let source = Source {
            path: path.clone(),
            line: Some(first + offset),
        };
        let value: Value =
            serde_json::from_str(line).map_err(|err| format!("{source}: not JSON: {err}"))?;
        if value.get("resourceType").and_then(Value::as_str).is_none() {
            return Err(format!(
                "{source}: not a FHIR resource: it has no resourceType"
            ));
        }
        units.push(resource_unit(source, value));
    }
    Ok(units)
}

fn resource_unit(source: Source, value: Value) -> Unit {
    let alone = value
        .get("resourceType")
        .and_then(Value::as_str)
        .is_some_and(refhir_fhir::is_conformance_type);
    Unit {
        source,
        resources: 1,
        alone,
        kind: Kind::Resource(value),
    }
}

/// Whether an entry needs its Bundle committed by itself: anything but a plain create of a
/// resource that is not a conformance resource.
fn entry_alone(entry: &Value) -> bool {
    let request = entry.get("request");
    let field = |name: &str| request.and_then(|request| request.get(name));
    let method = field("method").and_then(Value::as_str).unwrap_or("");
    let url = field("url").and_then(Value::as_str).unwrap_or("");
    let conditional = ["ifNoneExist", "ifMatch", "ifNoneMatch", "ifModifiedSince"]
        .iter()
        .any(|name| field(name).is_some());
    let type_name = entry
        .pointer("/resource/resourceType")
        .and_then(Value::as_str)
        .unwrap_or_else(|| url.split(['/', '?']).next().unwrap_or(""));
    method != "POST"
        || conditional
        || url.contains('?')
        || refhir_fhir::is_conformance_type(type_name)
}

/// The resources staged and not yet committed.
struct Batch<'a> {
    db: &'a Database,
    tx: Option<Transaction>,
    resources: usize,
}

impl Batch<'_> {
    fn stage(&mut self, catalog: &RwLock<Catalog>, unit: &Unit) -> Result<(), String> {
        let tx = self.tx.get_or_insert_with(|| self.db.begin());
        let guard = catalog.read().expect("catalog");
        let staged = match &unit.kind {
            Kind::Bundle(bundle) => refhir_fhir::stage_transaction(tx, &guard, bundle),
            Kind::Resource(resource) => refhir_fhir::stage_import(tx, &guard, resource),
            Kind::Batch(_) => unreachable!("a batch Bundle commits alone"),
        };
        staged.map_err(|err| format!("{}: {err}", unit.source))?;
        self.resources += unit.resources;
        Ok(())
    }

    fn commit(&mut self) -> Result<(), String> {
        self.resources = 0;
        let Some(tx) = self.tx.take() else {
            return Ok(());
        };
        if !tx.has_writes() {
            return Ok(());
        }
        let ts = self
            .db
            .commit_with(tx, refhir_fhir::stamp_stored_json)
            .map_err(|err| format!("commit failed: {err}"))?;
        self.db.forget_writes_through(ts);
        Ok(())
    }
}

fn commit_alone(
    db: &Database,
    store: &dyn ConformanceStore,
    catalog: &RwLock<Catalog>,
    unit: &Unit,
) -> Result<(), String> {
    let result = match &unit.kind {
        Kind::Bundle(bundle) => refhir_fhir::commit_operation(
            store,
            db,
            catalog,
            "Bundle/transaction",
            &json!({ "resource": bundle }),
        ),
        Kind::Batch(bundle) => refhir_fhir::commit_operation(
            store,
            db,
            catalog,
            "Bundle/batch",
            &json!({ "resource": bundle }),
        ),
        Kind::Resource(resource) => refhir_fhir::import_operation(store, db, catalog, resource),
    };
    let result = result.map_err(|err| format!("{}: {err}", unit.source))?;
    db.forget_writes_through(db.latest_ts());
    if let Kind::Batch(_) = unit.kind {
        refused_entry(&result.value)
            .map_or(Ok(()), |refused| Err(format!("{}: {refused}", unit.source)))?;
    }
    Ok(())
}

/// The first entry of a batch response that is not a success, as `entry N: status: diagnostics`.
fn refused_entry(response: &Value) -> Option<String> {
    let entries = response.get("entry").and_then(Value::as_array)?;
    entries.iter().enumerate().find_map(|(index, entry)| {
        let status = entry
            .pointer("/response/status")
            .and_then(Value::as_str)
            .unwrap_or("");
        if status.starts_with('2') {
            return None;
        }
        let diagnostics = entry
            .pointer("/response/outcome/issue/0/diagnostics")
            .and_then(Value::as_str)
            .unwrap_or("");
        Some(format!("entry {index}: {status}: {diagnostics}"))
    })
}

fn load(
    db: &Database,
    store: &dyn ConformanceStore,
    catalog: &RwLock<Catalog>,
    files: &[PathBuf],
    options: &Options,
    bulk: &BulkLoad,
) -> Result<(), String> {
    let (items, permits) = start_reading(files.to_vec(), options.batch, options.jobs);
    let mut progress = Progress::new(files.len());
    let mut batch = Batch {
        db,
        tx: None,
        resources: 0,
    };
    let mut waiting: BTreeMap<u64, Item> = BTreeMap::new();
    let mut next = 0;
    let mut files_done = 0;
    while files_done < files.len() {
        let item = match waiting.remove(&next) {
            Some(item) => item,
            None => {
                let item = items
                    .recv()
                    .map_err(|_| "the threads that read the files stopped".to_string())?;
                waiting.insert(item.seq, item);
                continue;
            }
        };
        next += 1;
        for unit in item.units? {
            if unit.alone {
                batch.commit()?;
                commit_alone(db, store, catalog, &unit)?;
                continue;
            }
            batch.stage(catalog, &unit)?;
            if batch.resources >= options.batch {
                batch.commit()?;
                progress.report(bulk.documents(), files_done);
            }
        }
        permits.give();
        if item.ends_file {
            files_done += 1;
        }
        progress.report(bulk.documents(), files_done);
    }
    batch.commit()?;
    Ok(())
}

struct Progress {
    files: usize,
    started: Instant,
    last: Instant,
    last_count: u64,
}

impl Progress {
    fn new(files: usize) -> Self {
        let now = Instant::now();
        Self {
            files,
            started: now,
            last: now,
            last_count: 0,
        }
    }

    fn report(&mut self, resources: u64, files_done: usize) {
        let now = Instant::now();
        let since = now.duration_since(self.last);
        if since < PROGRESS_EVERY {
            return;
        }
        let overall = resources as f64 / now.duration_since(self.started).as_secs_f64();
        let recent = (resources - self.last_count) as f64 / since.as_secs_f64();
        eprintln!(
            "refhir import: {resources} resources, {files_done} of {} files, {recent:.0} \
             resources/s now, {overall:.0} resources/s overall",
            self.files
        );
        self.last = now;
        self.last_count = resources;
    }
}

/// The backend as the import's engine sees it: each commit is written with `write_bulk`, and the
/// published watermark stays where it was until the import ends.
#[derive(Clone)]
struct BulkLoad {
    inner: Arc<dyn Persistence>,
    documents: Arc<AtomicU64>,
    /// The indexes whose rows the backend made readable, so later reads skip the call.
    revealed: Arc<RwLock<HashSet<IndexId>>>,
    all_revealed: Arc<AtomicBool>,
}

impl BulkLoad {
    fn new(inner: Arc<dyn Persistence>) -> Self {
        Self {
            inner,
            documents: Arc::new(AtomicU64::new(0)),
            revealed: Arc::new(RwLock::new(HashSet::new())),
            all_revealed: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Documents written so far.
    fn documents(&self) -> u64 {
        self.documents.load(Ordering::Relaxed)
    }

    fn reveal<'a>(&self, ids: impl IntoIterator<Item = &'a IndexId>) -> Result<(), PersistError> {
        if self.all_revealed.load(Ordering::Acquire) {
            return Ok(());
        }
        let new: Vec<IndexId> = {
            let revealed = self.revealed.read().expect("revealed");
            ids.into_iter()
                .filter(|id| !revealed.contains(*id))
                .cloned()
                .collect()
        };
        if new.is_empty() {
            return Ok(());
        }
        self.inner.reveal_bulk_rows(Some(&new))?;
        self.revealed.write().expect("revealed").extend(new);
        Ok(())
    }

    fn reveal_all(&self) -> Result<(), PersistError> {
        if !self.all_revealed.load(Ordering::Acquire) {
            self.inner.reveal_bulk_rows(None)?;
            self.all_revealed.store(true, Ordering::Release);
        }
        Ok(())
    }
}

impl PersistenceReader for BulkLoad {
    fn load_documents(
        &self,
        range: TimestampRange,
        order: Order,
    ) -> Result<Vec<DocumentLogEntry>, PersistError> {
        self.inner.load_documents(range, order)
    }

    fn latest_document(
        &self,
        id: &DocumentId,
        snapshot: Timestamp,
    ) -> Result<Option<DocumentLogEntry>, PersistError> {
        self.inner.latest_document(id, snapshot)
    }

    fn latest_documents(
        &self,
        ids: &[DocumentId],
        snapshot: Timestamp,
    ) -> Result<Vec<Option<DocumentLogEntry>>, PersistError> {
        self.inner.latest_documents(ids, snapshot)
    }

    fn previous_revision(
        &self,
        id: &DocumentId,
        at: Timestamp,
    ) -> Result<Option<DocumentLogEntry>, PersistError> {
        self.inner.previous_revision(id, at)
    }

    fn exact_revision(
        &self,
        id: &DocumentId,
        ts: Timestamp,
    ) -> Result<Option<DocumentLogEntry>, PersistError> {
        self.inner.exact_revision(id, ts)
    }

    fn document_history(
        &self,
        id: &DocumentId,
        snapshot: Timestamp,
    ) -> Result<Vec<DocumentLogEntry>, PersistError> {
        self.inner.document_history(id, snapshot)
    }

    fn document_history_page(
        &self,
        id: &DocumentId,
        snapshot: Timestamp,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<DocumentLogEntry>, PersistError> {
        self.inner
            .document_history_page(id, snapshot, offset, limit)
    }

    fn load_documents_page(
        &self,
        range: TimestampRange,
        filter: LogFilter<'_>,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<DocumentLogEntry>, PersistError> {
        self.inner.load_documents_page(range, filter, offset, limit)
    }

    fn index_scan(
        &self,
        index_id: &IndexId,
        read_timestamp: Timestamp,
        interval: &Interval,
        order: Order,
    ) -> Result<Vec<IndexScanRow>, PersistError> {
        self.reveal([index_id])?;
        self.inner
            .index_scan(index_id, read_timestamp, interval, order)
    }

    fn index_scan_ranges(
        &self,
        index_id: &IndexId,
        read_timestamp: Timestamp,
        intervals: &[Interval],
    ) -> Result<Vec<Vec<IndexScanRow>>, PersistError> {
        self.reveal([index_id])?;
        self.inner
            .index_scan_ranges(index_id, read_timestamp, intervals)
    }

    fn index_scan_page(
        &self,
        index_id: &IndexId,
        read_timestamp: Timestamp,
        interval: &Interval,
        limit: usize,
    ) -> Result<Option<Vec<IndexScanRow>>, PersistError> {
        self.reveal([index_id])?;
        self.inner
            .index_scan_page(index_id, read_timestamp, interval, limit)
    }

    fn ranges_per_statement(&self) -> usize {
        self.inner.ranges_per_statement()
    }

    fn index_sizes(
        &self,
        read_timestamp: Timestamp,
        ranges: &[(IndexId, Interval)],
        limit: usize,
    ) -> Result<Vec<usize>, PersistError> {
        self.reveal(ranges.iter().map(|(id, _)| id))?;
        self.inner.index_sizes(read_timestamp, ranges, limit)
    }

    fn index_scan_ids(
        &self,
        index_id: &IndexId,
        read_timestamp: Timestamp,
        interval: &Interval,
        order: Order,
        limit: Option<usize>,
    ) -> Result<Vec<IndexScanEntry>, PersistError> {
        self.reveal([index_id])?;
        self.inner
            .index_scan_ids(index_id, read_timestamp, interval, order, limit)
    }

    fn index_scan_ids_counted(
        &self,
        index_id: &IndexId,
        read_timestamp: Timestamp,
        interval: &Interval,
        limit: usize,
    ) -> Result<Option<(Vec<IndexScanEntry>, usize)>, PersistError> {
        self.reveal([index_id])?;
        self.inner
            .index_scan_ids_counted(index_id, read_timestamp, interval, limit)
    }

    fn get_persistence_global(
        &self,
        key: PersistenceGlobalKey,
    ) -> Result<Option<Value>, PersistError> {
        self.inner.get_persistence_global(key)
    }

    fn max_ts(&self) -> Result<Option<Timestamp>, PersistError> {
        self.inner.max_ts()
    }

    fn load_index_writes(
        &self,
        range: TimestampRange,
    ) -> Result<Vec<PersistenceIndexEntry>, PersistError> {
        self.reveal_all()?;
        self.inner.load_index_writes(range)
    }
}

impl Persistence for BulkLoad {
    fn is_fresh(&self) -> bool {
        self.inner.is_fresh()
    }

    fn try_acquire_writer_lease(&self) -> Result<Lease, PersistError> {
        self.inner.try_acquire_writer_lease()
    }

    /// The import publishes once, when every commit is written.
    fn advance_published_ts(&self, _ts: Timestamp) -> Result<(), PersistError> {
        Ok(())
    }

    fn pool_stats(&self) -> Option<PoolStats> {
        self.inner.pool_stats()
    }

    /// Itself, so that every index read makes the held rows readable first.
    fn reader(&self) -> Arc<dyn PersistenceReader> {
        Arc::new(self.clone())
    }

    fn write(
        &self,
        documents: &[DocumentLogEntry],
        indexes: &[PersistenceIndexEntry],
        _conflict_strategy: ConflictStrategy,
    ) -> Result<(), PersistError> {
        self.inner.write_bulk(documents, indexes)?;
        self.documents
            .fetch_add(documents.len() as u64, Ordering::Relaxed);
        Ok(())
    }

    fn write_persistence_global(
        &self,
        key: PersistenceGlobalKey,
        value: &Value,
    ) -> Result<(), PersistError> {
        self.inner.write_persistence_global(key, value)
    }

    fn has_documents(&self) -> Result<bool, PersistError> {
        self.inner.has_documents()
    }

    fn set_announcing(&self, on: bool) {
        self.inner.set_announcing(on)
    }

    fn load_feed_checkpoints(
        &self,
        prefix: &str,
    ) -> Result<Vec<(String, Timestamp)>, PersistError> {
        self.inner.load_feed_checkpoints(prefix)
    }

    fn write_feed_checkpoints(
        &self,
        set: &[(String, Timestamp)],
        remove: &[String],
    ) -> Result<(), PersistError> {
        self.inner.write_feed_checkpoints(set, remove)
    }

    fn load_binary_objects(&self) -> Result<Vec<(String, u64)>, PersistError> {
        self.inner.load_binary_objects()
    }

    fn write_binary_objects(
        &self,
        set: &[(String, u64)],
        remove: &[String],
    ) -> Result<(), PersistError> {
        self.inner.write_binary_objects(set, remove)
    }
}
