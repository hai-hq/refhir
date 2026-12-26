//! Load a FHIR package directory into the conformance tables, then backfill
//! search indexes for parameters that were not indexed yet.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::RwLock;

use refhir_database::{CommitError, Database, IndexPut};
use refhir_persistence::{
    compare_versions, same_expression, ConformanceStore, ExpansionChange, InstallError,
    InstallOutcome, NewExpansion, NewPackage, NewSearchParameter, NewStructureDefinition,
    NewTerminology, PackageRows, ParamStatus, RetiredParam, StoredBackfill, StoredPackage,
};
use refhir_types::{IndexId, Interval, Order, Timestamp};
use refhir_validate::TerminologyBuilder;
use serde_json::Value;

use crate::catalog::{pending_index_keys, Catalog};
use crate::catalog::{CatalogClock, CatalogStamp};
use crate::conform::tombstone_index;
use crate::error::FhirError;
use crate::extract;
use crate::prepared::feed_package;
use crate::run::MAX_OCC_FAILURES;

const BATCH: usize = 16;

// The `*_dir` fixtures below are for the test suites only. The server binary carries no packages:
// it installs the release defaults from a prepared file (see `prepared.rs`) or, without one,
// downloads them from `[conformance].package_registry` (see `npm.rs`).

pub fn minir4_dir() -> &'static Path {
    Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/minir4"))
}

pub fn r4_dir() -> &'static Path {
    Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/r4"))
}

pub fn extra_dir() -> &'static Path {
    Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/extra"))
}

/// A small `Patient` for `$match`: the elements it compares (identifier, name, birth date, gender,
/// telecom, contact, link), the `managingOrganization` that scopes it (with a bare `Organization`
/// for it to point at), and the search parameters that find a candidate (`identifier`, `name`,
/// `active`, `birthdate`), and the `RelatedPerson` that `RelatedPerson/$match` compares, with the
/// search parameters that find one (`identifier`, `name`, `phone`, `email`, `active`, `patient`;
/// `phone` and `email` filter `telecom` by `system`, so the small `ContactPoint` is here too).
/// It stands alone, so it is not installed with
/// `minir4_dir`, which has its own `Patient`. A test that does not need the whole release loads
/// this instead.
pub fn patient_match_dir() -> &'static Path {
    Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/fixtures/patient-match"
    ))
}

pub fn version_clash_dir() -> &'static Path {
    Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/fixtures/version-clash"
    ))
}

/// A package for the same FHIR release as `r4_dir` that carries another release's copy of one of
/// its code systems: `hl7.fhir.uv.xver-r5.r4`, which holds `5.0.0` of R4's `encounter-status`.
pub fn cross_version_dir() -> &'static Path {
    Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/fixtures/cross-version"
    ))
}

/// A package for the same FHIR release as `r4_dir` that carries a newer copy of a code system
/// the R4 package also carries: `hl7.terminology.r4`, with `v3-MaritalStatus` 4.0.0 (adds `C`).
pub fn newer_terminology_dir() -> &'static Path {
    Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/fixtures/newer-terminology"
    ))
}

/// A package for the same FHIR release as `r4_dir` that carries R5-style copies of its value sets:
/// `hl7.fhir.uv.extensions.r4`, whose `allerg-intol-substance-exp-risk` is another version over
/// another code system URL.
pub fn extension_copies_dir() -> &'static Path {
    Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/fixtures/extension-copies"
    ))
}

/// A package named `hl7.fhir.r4.examples` that holds two of `r4_dir`'s resources, a value set and
/// the code system it includes, as the published package carries them: the same, with generated
/// narrative text that core does not have.
pub fn r4_examples_dir() -> &'static Path {
    Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/r4-examples"))
}

pub fn expression_clash_dir() -> &'static Path {
    Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/fixtures/expression-clash"
    ))
}

/// The International Patient Summary package as the registry serves it: `hl7.fhir.uv.ips` 2.0.1
/// for R4, with its profiles, value sets, `$summary` definition and example summaries.
pub fn ips_package() -> &'static Path {
    Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/fixtures/ips/hl7.fhir.uv.ips-2.0.1.tgz"
    ))
}

/// A tiny package for the tests of SMART Health Cards over HTTP: a Patient and an Immunization,
/// with the search a card needs. The whole R4 release holds far more than such a test uses, and
/// loading it is most of what the test costs.
pub fn cards_dir() -> &'static Path {
    Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/cards"))
}

pub fn sdc_dir() -> &'static Path {
    Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/sdc"))
}

/// Default FHIR NPM specs for a release (`packages.fhir.org`), selected by
/// `[fhir].version`. Skipped when already in the conformance store; tarballs
/// are cached under `REFHIR_PACKAGE_CACHE`.
pub const R4_CORE_PACKAGE: &str = "hl7.fhir.r4.core@4.0.1";
pub const SDC_PACKAGE: &str = "hl7.fhir.uv.sdc@4.0.0";

pub fn default_r4_registry_specs() -> [&'static str; 2] {
    [R4_CORE_PACKAGE, SDC_PACKAGE]
}

pub fn install_package_dir(
    store: &dyn ConformanceStore,
    db: &Database,
    catalog: &RwLock<Catalog>,
    path: &Path,
) -> Result<(), FhirError> {
    stage_package_dir(store, db, catalog, path)?;
    let started = std::time::Instant::now();
    run_backfills(store, db, catalog)?;
    tracing::debug!(target: "refhir_engine", "backfills took {:.1?}", started.elapsed());
    Ok(())
}

pub fn stage_package_dir(
    store: &dyn ConformanceStore,
    db: &Database,
    catalog: &RwLock<Catalog>,
    path: &Path,
) -> Result<(), FhirError> {
    stage_package(store, db, catalog, path, true).map(|_| ())
}

/// Backfill work for a package whose search parameters are stored but not yet searchable.
pub(crate) struct PendingBackfill {
    package_id: i64,
    bases: BTreeSet<String>,
}

impl PendingBackfill {
    /// Queue the backfill jobs. Call this after the catalog that writers use has been published:
    /// the watermark is read here, and backfill leaves documents newer than it to writers, which
    /// only index a parameter once the catalog knows it. A process that stops before this leaves
    /// parameters pending without a job, which [`run_backfills`] queues at the next start.
    pub(crate) fn create(
        &self,
        store: &dyn ConformanceStore,
        db: &Database,
    ) -> Result<(), FhirError> {
        let watermark = db
            .latest_ts()
            .to_i64()
            .map_err(|_| FhirError::Storage("watermark timestamp does not fit".into()))?;
        let bases: Vec<String> = self.bases.iter().cloned().collect();
        store
            .insert_backfills(self.package_id, watermark, &bases)
            .map_err(FhirError::from)?;
        Ok(())
    }
}

/// Remove the packages that newer versions replaced, which a store keeps out of every list but
/// leaves stored until now (see `ConformanceStore::collect_superseded`), after clearing the index
/// of each search parameter that only they defined.
///
/// Call it once, when the process starts and before its installs, and nowhere else: a replica
/// serves from the catalog it loaded until the search parameters of the install that replaced the
/// packages have their index and it loads the next, and reads what the catalog it has points at,
/// so what is removed must have been replaced a whole process lifetime ago, not by the install
/// before this one. It does nothing while a search parameter still waits for its index, for the
/// same reason.
///
/// Nothing that is left stored is in force, so a failure is no reason to stop what the caller is
/// doing: it is said, and the same removal is tried at the next start, with the packages still
/// there to say what it was.
pub fn collect_superseded(store: &dyn ConformanceStore, db: &Database, catalog: &RwLock<Catalog>) {
    if catalog.read().expect("catalog").has_pending_parameters() {
        return;
    }
    let retired = match store.retired_parameters() {
        Ok(retired) => retired,
        Err(err) => {
            tracing::warn!(
                target: "refhir_engine",
                "could not tell which packages that newer versions replaced can be removed: {err}"
            );
            return;
        }
    };
    let mut cleared = true;
    for RetiredParam { base, code } in retired {
        if let Err(err) = tombstone_index(db, &base, &code) {
            tracing::warn!(
                target: "refhir_engine",
                "could not clear the index of search parameter {base}.{code}, which is no longer \
                 defined; the package that defined it is kept until it can be: {err}"
            );
            cleared = false;
        }
    }
    if cleared {
        if let Err(err) = store.collect_superseded() {
            tracing::warn!(
                target: "refhir_engine",
                "could not remove the packages that newer versions replaced; they are kept until \
                 the next start: {err}"
            );
        }
    }
}

/// The newest version of `name` in `installed` that is newer than `version`, if there is one.
/// The newest version of a package is the one in force, so installing an older one changes
/// nothing.
pub(crate) fn newer_version<'a>(
    installed: &'a [StoredPackage],
    name: &str,
    version: &str,
) -> Option<&'a str> {
    installed
        .iter()
        .filter(|package| package.name == name)
        .map(|package| package.version.as_str())
        .filter(|held| compare_versions(held, version).is_gt())
        .max_by(|left, right| compare_versions(left, right))
}

/// Whether `installed` holds `name` at `version` or a newer one, so that installing it adds nothing.
pub(crate) fn held_at_least(installed: &[StoredPackage], name: &str, version: &str) -> bool {
    installed
        .iter()
        .any(|package| package.name == name && compare_versions(&package.version, version).is_ge())
}

/// What is said when a package is not installed because a newer version of it is.
pub(crate) fn note_newer_installed(name: &str, version: &str, newer: &str) {
    tracing::warn!(
        target: "refhir_engine",
        "not installing {name}@{version}: {name}@{newer} is installed, and the newest version of a \
         package is the one in force"
    );
}

/// Store a package without rebuilding the catalog, for installing several in a row. The caller
/// must [`publish`], then [`PendingBackfill::create`] each returned item and run the backfills.
pub(crate) fn stage_package_deferred(
    store: &dyn ConformanceStore,
    db: &Database,
    catalog: &RwLock<Catalog>,
    path: &Path,
) -> Result<Option<PendingBackfill>, FhirError> {
    stage_package(store, db, catalog, path, false)
}

fn stage_package(
    store: &dyn ConformanceStore,
    db: &Database,
    catalog: &RwLock<Catalog>,
    path: &Path,
    publish_now: bool,
) -> Result<Option<PendingBackfill>, FhirError> {
    let (name, version) = package_identity(path)?;
    let installed = store.load_packages().map_err(FhirError::from)?;
    if let Some(package) = installed
        .iter()
        .find(|package| package.name == name && package.version == version)
    {
        reopen_unsupported(store, db, package.id)?;
        if publish_now {
            publish(store, catalog)?;
        }
        return Ok(None);
    }
    if let Some(newer) = newer_version(&installed, &name, &version) {
        note_newer_installed(&name, &version, newer);
        if publish_now {
            publish(store, catalog)?;
        }
        return Ok(None);
    }
    // A store that keeps one copy of what its tenants have in common gives the package from it
    // when another tenant installed the same files, and the package is not read.
    let content = package_digest(path)?;
    if let Some(pending) =
        stage_given_package(store, db, catalog, (&name, &version), &content, publish_now)?
    {
        return Ok(pending);
    }
    let started = std::time::Instant::now();
    let package = read_package(path)?;
    let read = started.elapsed();
    let head = PackageHead {
        name: package.name.clone(),
        version: package.version.clone(),
        fhir_version: package.fhir_version.clone(),
    };
    // Taken by the feed, so that the rows are not kept alive under the catalog rebuild.
    let mut package = Some(package);
    stage_package_in_pieces(
        store,
        db,
        catalog,
        &head,
        Some(&content),
        &mut |rows| match package.take() {
            Some(package) => feed_package(&package, rows),
            None => Ok(()),
        },
        Some(read),
        publish_now,
    )
}

/// Names the content of the package at `path`: the [`content_identity`] of a digest of every file
/// that [`read_package`] reads. Two directories with the same digest give the
/// same rows, so a store that keeps one copy of what its tenants have in common may keep one for
/// both.
pub(crate) fn package_digest(path: &Path) -> Result<String, FhirError> {
    use sha2::{Digest, Sha256};
    let root = package_root(path)?;
    let mut files = Vec::new();
    for entry in fs::read_dir(&root).map_err(|err| FhirError::Invalid(err.to_string()))? {
        let file = entry
            .map_err(|err| FhirError::Invalid(err.to_string()))?
            .path();
        if file.extension().and_then(|ext| ext.to_str()) == Some("json") {
            files.push(file);
        }
    }
    files.sort();
    let mut digest = Sha256::new();
    digest.update(b"refhir package files\0");
    for file in files {
        let bytes = fs::read(&file)
            .map_err(|err| FhirError::Invalid(format!("{}: {err}", file.display())))?;
        let name = file
            .file_name()
            .map(|name| name.as_encoded_bytes())
            .unwrap_or_default();
        digest.update((name.len() as u64).to_le_bytes());
        digest.update(name);
        digest.update((bytes.len() as u64).to_le_bytes());
        digest.update(&bytes);
    }
    let hex: String = digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Ok(content_identity(&format!("files:{hex}")))
}

/// The name and version a package is stored under, and the release it is for.
pub(crate) struct PackageHead {
    pub(crate) name: String,
    pub(crate) version: String,
    pub(crate) fhir_version: String,
}

/// How many rows of each kind a package brought, counted as they pass.
struct Counting<'a> {
    rows: &'a mut dyn PackageRows,
    definitions: usize,
    parameters: usize,
    terminology: usize,
    questionnaires: usize,
}

impl PackageRows for Counting<'_> {
    fn structure_definitions(
        &mut self,
        rows: &[NewStructureDefinition],
    ) -> Result<(), InstallError> {
        self.definitions += rows.len();
        self.rows.structure_definitions(rows)
    }

    fn search_parameters(&mut self, rows: &[NewSearchParameter]) -> Result<(), InstallError> {
        self.parameters += rows.len();
        self.rows.search_parameters(rows)
    }

    fn terminology(&mut self, rows: &[NewTerminology]) -> Result<(), InstallError> {
        let questionnaires = rows
            .iter()
            .filter(|row| row.resource_type == "Questionnaire")
            .count();
        self.questionnaires += questionnaires;
        self.terminology += rows.len() - questionnaires;
        self.rows.terminology(rows)
    }

    fn expansions(&mut self, rows: &[NewExpansion]) -> Result<(), InstallError> {
        self.rows.expansions(rows)
    }
}

/// Store a package and (unless `publish_now` is false) publish it: `feed` hands its rows over a
/// few at a time as the store asks for them, so storing the largest package takes the memory of a
/// few rows and not of the package. The package is stored in one transaction, so it is there whole
/// or not at all. `read` is how long reading it took before, for the log line.
///
/// With `content` (a digest of the package's source), a store that shares what its tenants have in
/// common may give the package from the copy it holds, and then `feed` is not called at all:
/// whoever feeds from a stream must pass over what `feed` would have read.
#[allow(clippy::too_many_arguments)]
pub(crate) fn stage_package_in_pieces(
    store: &dyn ConformanceStore,
    db: &Database,
    catalog: &RwLock<Catalog>,
    head: &PackageHead,
    content: Option<&str>,
    feed: &mut (dyn FnMut(&mut dyn PackageRows) -> Result<(), InstallError> + Send),
    read: Option<std::time::Duration>,
    publish_now: bool,
) -> Result<Option<PendingBackfill>, FhirError> {
    let started = std::time::Instant::now();
    let mut counts = (0, 0, 0, 0);
    let mut counting_feed = |rows: &mut dyn PackageRows| {
        let mut counting = Counting {
            rows,
            definitions: 0,
            parameters: 0,
            terminology: 0,
            questionnaires: 0,
        };
        let fed = feed(&mut counting);
        counts = (
            counting.definitions,
            counting.parameters,
            counting.terminology,
            counting.questionnaires,
        );
        fed
    };
    let outcome = match content {
        Some(content) => store.install_shared_package_in_pieces(
            &head.name,
            &head.version,
            &head.fhir_version,
            content,
            &mut counting_feed,
        ),
        None => store.install_package_in_pieces(
            &head.name,
            &head.version,
            &head.fhir_version,
            &mut counting_feed,
        ),
    }
    .map_err(install_error)?;
    let stored = started.elapsed();
    crate::memory::release_unused_memory();
    finish_staging(
        store,
        db,
        catalog,
        (&head.name, &head.version),
        counts,
        &match read {
            Some(read) => format!("read {read:.1?}, store {stored:.1?}"),
            None => format!("read and store {stored:.1?}"),
        },
        (started, stored),
        outcome,
        publish_now,
    )
}

/// Give the tenant package `name@version` from the copy its store keeps for all its tenants, if
/// there is one made from `content`, without the package having to be read from anywhere. The
/// outer `None` says there is no such copy, and the package is to be installed with
/// [`stage_package_in_pieces`]; the inner is what that gives.
pub(crate) fn stage_given_package(
    store: &dyn ConformanceStore,
    db: &Database,
    catalog: &RwLock<Catalog>,
    (name, version): (&str, &str),
    content: &str,
    publish_now: bool,
) -> Result<Option<Option<PendingBackfill>>, FhirError> {
    let started = std::time::Instant::now();
    let Some(outcome) = store
        .give_shared_package(name, version, content)
        .map_err(install_error)?
    else {
        return Ok(None);
    };
    let stored = started.elapsed();
    finish_staging(
        store,
        db,
        catalog,
        (name, version),
        (0, 0, 0, 0),
        &format!("linked {stored:.1?}"),
        (started, stored),
        outcome,
        publish_now,
    )
    .map(Some)
}

/// What follows storing a package, whichever way it was stored: publish it, say where the time
/// went, and note the search parameters that still need their index built.
#[allow(clippy::too_many_arguments)]
fn finish_staging(
    store: &dyn ConformanceStore,
    db: &Database,
    catalog: &RwLock<Catalog>,
    (name, version): (&str, &str),
    counts: (usize, usize, usize, usize),
    stored_note: &str,
    (started, stored): (std::time::Instant, std::time::Duration),
    outcome: InstallOutcome,
    publish_now: bool,
) -> Result<Option<PendingBackfill>, FhirError> {
    if publish_now {
        publish(store, catalog)?;
        if outcome.inserted {
            expand_waiting(store, catalog);
        }
    }
    // Installing a large package takes a while; say where the time went. The readings are taken
    // in quick succession, and a monotonic clock on a virtual machine can read slightly earlier
    // the second time, so the differences saturate at zero instead of panicking over a log line.
    let catalog_time = if publish_now {
        format!(", catalog {:.1?}", started.elapsed().saturating_sub(stored))
    } else {
        String::new()
    };
    if outcome.shared {
        tracing::info!(
            target: "refhir_engine",
            "installed {name}@{version} from the catalog the tenants share, without reading it; \
             {stored_note}{catalog_time}",
        );
    } else {
        tracing::info!(
            target: "refhir_engine",
            "installed {name}@{version}: {} definitions, {} search parameters, {} terminology resources, {} questionnaires; {stored_note}{catalog_time}",
            counts.0,
            counts.1,
            counts.2,
            counts.3,
        );
    }
    if !outcome.inserted {
        return Ok(None);
    }
    let pending = PendingBackfill {
        package_id: outcome.package_id,
        bases: outcome
            .newly_pending
            .iter()
            .map(|param| param.base.clone())
            .collect(),
    };
    if publish_now {
        pending.create(store, db)?;
        return Ok(None);
    }
    Ok(Some(pending))
}

pub fn run_backfills(
    store: &dyn ConformanceStore,
    db: &Database,
    catalog: &RwLock<Catalog>,
) -> Result<(), FhirError> {
    let mut jobs = store.load_backfills().map_err(FhirError::from)?;
    if requeue_stranded_backfills(store, db, &jobs)? {
        jobs = store.load_backfills().map_err(FhirError::from)?;
    }
    let mut refreshed = false;
    // A resource type with no document has nothing to index, and installing a package into a
    // database that holds no resources yet leaves a job for every type it adds parameters to.
    // Those are finished together. The documents that exist now are all the ones the backfill
    // is for: one written after the job was queued is indexed by the writer, which already
    // knows the parameter. A job that has begun is not looked at this way: its cursor says where
    // it stands.
    let mut empty = Vec::new();
    let mut busy = Vec::new();
    for job in jobs.into_iter().filter(|job| !job.done) {
        if job.cursor_id.is_none() && !holds_documents(db, &job.tablet)? {
            empty.push(job);
        } else {
            busy.push(job);
        }
    }
    if !empty.is_empty() {
        store
            .complete_empty_backfills(&empty)
            .map_err(FhirError::from)?;
        refreshed = true;
    }
    for job in busy {
        // This writer owns the job from here. If an earlier writer died with it half done, the
        // claim moves to this one and the cursor tells where to resume; if a newer writer has
        // already claimed it, this process is the stale one and is refused.
        if !store.claim_backfill(job.id).map_err(FhirError::from)? {
            continue;
        }
        let watermark = Timestamp::from_i64(job.watermark_ts)
            .map_err(|_| FhirError::Storage("bad backfill watermark".into()))?;
        let old_keys = index_keys_for_pending(db, catalog, &job.tablet)?;
        let mut ids = live_ids(db, &job.tablet)?;
        if let Some(cursor) = &job.cursor_id {
            ids.retain(|id| id.as_str() > cursor.as_str());
        }
        let mut start = 0;
        while start < ids.len() {
            let end = (start + BATCH).min(ids.len());
            let batch = &ids[start..end];
            match backfill_batch(db, catalog, &job.tablet, batch, watermark, &old_keys) {
                Ok(()) => {}
                Err(CommitError::Occ(_)) => {
                    for id in batch {
                        backfill_id(db, catalog, &job.tablet, id, watermark, &old_keys)?;
                    }
                }
                Err(err) => return Err(FhirError::Storage(err.to_string())),
            }
            store
                .update_backfill(job.id, Some(batch[batch.len() - 1].as_str()), false)
                .map_err(FhirError::from)?;
            start = end;
        }
        store
            .complete_backfill(job.id, job.package_id, &job.tablet)
            .map_err(FhirError::from)?;
        let cursor = ids.last().map(String::as_str).or(job.cursor_id.as_deref());
        store
            .update_backfill(job.id, cursor, true)
            .map_err(FhirError::from)?;
        refreshed = true;
    }
    if refreshed {
        publish_parameters(store, catalog)?;
    }
    Ok(())
}

/// Queue a backfill for each search parameter that is pending and has no unfinished job, and say
/// whether any was queued. An install stores a package before it queues the jobs (they follow the
/// publish), so one that stopped in between, killed while the catalog was rebuilt, leaves its
/// parameters pending for good: the package is there, so installing it again does nothing. Where
/// the old parameter was replaced by a new one, as when an expression changed, the parameter would
/// not be searchable at all.
fn requeue_stranded_backfills(
    store: &dyn ConformanceStore,
    db: &Database,
    jobs: &[StoredBackfill],
) -> Result<bool, FhirError> {
    let mut stranded: BTreeMap<i64, BTreeSet<String>> = BTreeMap::new();
    for parameter in store.load_search_parameters().map_err(FhirError::from)? {
        if parameter.status != ParamStatus::Pending {
            continue;
        }
        let covered = jobs.iter().any(|job| {
            !job.done && job.package_id == parameter.package_id && job.tablet == parameter.base
        });
        if !covered {
            stranded
                .entry(parameter.package_id)
                .or_default()
                .insert(parameter.base);
        }
    }
    if stranded.is_empty() {
        return Ok(false);
    }
    let watermark = db
        .latest_ts()
        .to_i64()
        .map_err(|_| FhirError::Storage("watermark timestamp does not fit".into()))?;
    for (package_id, bases) in stranded {
        let bases: Vec<String> = bases.into_iter().collect();
        tracing::warn!(
            target: "refhir_engine",
            "search parameters of package {package_id} on {} were waiting for an index with no job to build it; queueing one",
            bases.join(", ")
        );
        store
            .insert_backfills(package_id, watermark, &bases)
            .map_err(FhirError::from)?;
    }
    Ok(true)
}

/// [`publish`] for a change that only moved search parameters from pending to ready, which is all
/// a backfill changes: the parameters are read and compiled again, and the rest of the catalog,
/// which is what takes the time to build, is kept.
fn publish_parameters(
    store: &dyn ConformanceStore,
    catalog: &RwLock<Catalog>,
) -> Result<(), FhirError> {
    let parameters = store.load_search_parameters()?;
    let stable = if catalog.read().expect("catalog").rebuild_in_place() {
        // Nothing is answering, so the old parameters need not stay while the new are built.
        let mut current = catalog.write().expect("catalog");
        current.recompile_parameters(&parameters);
        !current.has_pending_parameters()
    } else {
        let compiled = catalog
            .read()
            .expect("catalog")
            .compiled_parameters(&parameters);
        let mut current = catalog.write().expect("catalog");
        current.set_parameters(compiled);
        !current.has_pending_parameters()
    };
    store.bump_catalog_revision()?;
    if stable {
        store.bump_catalog_version()?;
    }
    Ok(())
}

/// Publish what was stored, queue the backfills for it, and run them. `result` is how storing the
/// packages went: what was stored reaches the catalog and gets its backfills even when a later
/// package failed, or its search parameters stay pending until the next restart, and then the
/// failure is returned. The backfill jobs are queued only after the publish, so the watermark they
/// record is not older than the catalog writers use.
pub(crate) fn finish_install(
    store: &dyn ConformanceStore,
    db: &Database,
    catalog: &RwLock<Catalog>,
    pending: &[PendingBackfill],
    result: Result<(), FhirError>,
) -> Result<(), FhirError> {
    let finish = || -> Result<(), FhirError> {
        let started = std::time::Instant::now();
        publish(store, catalog)?;
        tracing::info!(
            target: "refhir_engine",
            "rebuilt the catalog in {:.1?}",
            started.elapsed()
        );
        expand_waiting(store, catalog);
        for backfill in pending {
            backfill.create(store, db)?;
        }
        run_backfills(store, db, catalog)
    };
    let finished = finish();
    result?;
    finished
}

/// After packages are installed and the catalog is loaded again: give an expansion to the value
/// sets that had none and now can have, because a package brought what they waited on, and store
/// each under the package whose definition it is of. A package stores the expansions of its own
/// value sets only, so without this a value set in one package that includes a code system of
/// another would stay unexpandable, whichever of the two came first, until the next full rebuild.
///
/// The packages are installed whether or not this succeeds, so a failure is logged and not
/// returned: the value sets stay as they were, and the next install tries them again.
pub(crate) fn expand_waiting(store: &dyn ConformanceStore, catalog: &RwLock<Catalog>) {
    // Nothing waiting is the usual case, and asking must not make a catalog that tenants share a
    // copy of its own.
    if !catalog.read().expect("catalog").terms().has_unexpanded() {
        return;
    }
    // The expansions made are stored under the tenant's own rows.
    if let Err(err) = Catalog::detach_from_shared(catalog, store) {
        tracing::warn!(
            target: "refhir_engine",
            "could not expand the value sets that were waiting for a package: {err}"
        );
        return;
    }
    let started = std::time::Instant::now();
    let updates = catalog
        .write()
        .expect("catalog")
        .terms_mut()
        .expand_waiting();
    let changes: Vec<ExpansionChange> = updates
        .into_iter()
        .filter_map(|update| {
            Some(ExpansionChange {
                package_id: update.scope?,
                url: update.url,
                json: Some(update.document?.to_string()),
            })
        })
        .collect();
    if changes.is_empty() {
        return;
    }
    let stored = store
        .apply_expansions(&changes)
        .map_err(FhirError::from)
        .and_then(|()| announce_terminology(store));
    match stored {
        Ok(()) => tracing::info!(
            target: "refhir_engine",
            "expanded {} value sets that were waiting for a package, in {:.1?}",
            changes.len(),
            started.elapsed()
        ),
        Err(err) => tracing::warn!(
            target: "refhir_engine",
            error = %err,
            "expanded {} value sets that were waiting for a package, but could not store them",
            changes.len()
        ),
    }
}

/// Put `catalog` with the one that the tenants of this process with the same definitions hold, if
/// its store says its definitions are of that kind (see [`ConformanceStore::shared_catalog`]), so
/// that it does not keep a copy of its own. A catalog is made one by an install, which changes it
/// in place and leaves it a copy; this is done once a server has finished starting. Returns
/// whether it is shared now. What the catalog reads and what it says are the same either way.
///
/// A catalog that was told to put off reading the tenant's own rows (see
/// [`Catalog::set_detach_deferred`]) stops putting it off here, and if it does not end up shared it
/// reads them now, so that it is what the store holds.
pub fn share_catalog(
    store: &dyn ConformanceStore,
    catalog: &RwLock<Catalog>,
) -> Result<bool, FhirError> {
    let was_deferred = {
        let mut current = catalog.write().expect("catalog");
        let deferred = current.detach_deferred();
        current.set_detach_deferred(false);
        deferred
    };
    let shared = match Catalog::open_if_shared(store) {
        Ok(shared) => shared,
        Err(err) => {
            if was_deferred {
                // The tenant keeps a catalog of its own, as one that could not be shared does; what
                // is an error is a catalog that cannot be made one.
                Catalog::detach_from_shared(catalog, store)?;
                tracing::warn!("a catalog is not shared: {err}");
                return Ok(false);
            }
            return Err(err.into());
        }
    };
    let Some(shared) = shared else {
        if was_deferred {
            Catalog::detach_from_shared(catalog, store)?;
        }
        return Ok(false);
    };
    catalog
        .write()
        .expect("catalog")
        .take_definitions_of(shared);
    Ok(true)
}

pub(crate) fn publish(
    store: &dyn ConformanceStore,
    catalog: &RwLock<Catalog>,
) -> Result<(), FhirError> {
    let text_rows;
    let (policy, archiver, update_create, in_place, detach_deferred, warmth, deidentify) = {
        let current = catalog.read().expect("catalog");
        text_rows = current.text_rows();
        (
            current.reference_policy(),
            current.sdc_archiver(),
            current.update_create(),
            current.rebuild_in_place(),
            current.detach_deferred(),
            // Nothing is being answered while a server starts, so there is nothing to keep warm.
            (!current.rebuild_in_place()).then(|| current.warmth()),
            current.deidentify_policy_shared(),
        )
    };
    if in_place {
        *catalog.write().expect("catalog") = Catalog::empty();
    }
    // The tables are read a page at a time, so a write that lands in between would give a catalog
    // that mixes two states; the revision is checked before and after, and the load repeated.
    let (mut loaded, _) = Catalog::open_consistent(store, CatalogClock::Latest)?;
    loaded.set_rebuild_in_place(in_place);
    loaded.set_detach_deferred(detach_deferred);
    loaded.set_reference_policy(policy);
    loaded.set_sdc_archiver(archiver);
    loaded.set_deidentify_policy(deidentify);
    let stable = !loaded.has_pending_parameters();
    loaded.set_update_create(update_create);
    loaded.set_text_rows(text_rows);
    // The requests that are being answered used definitions and terminology beyond what every
    // catalog holds. The new catalog reads them before it takes the old one's place.
    if let Some(warmth) = &warmth {
        loaded.warm(warmth);
    }
    *catalog.write().expect("catalog") = loaded;
    announce(store, stable)
}

/// Tell the other processes that the terminology changed in a way this one has already applied
/// to its own catalog in place (a value set, code system or concept map written through the API),
/// so a replica and a standby load the terminology again instead of answering from what they
/// loaded before. Nothing else changed, so they load nothing else, and a search parameter that is
/// still waiting for its backfill cannot reach a replica this way: there is no need to wait for
/// the backfill, as a change to the version has to.
///
/// Call it once the change is fully in the store: a process that reloads on seeing the counter
/// move must find all of it. A change that is applied by loading the catalog again goes through
/// [`publish`] instead.
pub(crate) fn announce_terminology(store: &dyn ConformanceStore) -> Result<(), FhirError> {
    store.bump_terminology_version()?;
    Ok(())
}

/// Tell the other processes that something may have changed that they have not been told of, so
/// each loads the whole catalog again. For a repair that published nothing: what made it
/// necessary may have been the announcement itself.
pub(crate) fn announce_all(
    store: &dyn ConformanceStore,
    catalog: &RwLock<Catalog>,
) -> Result<(), FhirError> {
    let stable = !catalog.read().expect("catalog").has_pending_parameters();
    announce(store, stable)
}

/// Every change that loads the catalog again moves the revision, which a standby follows. The
/// version, which replicas follow, moves only when no search parameter is waiting for its
/// backfill: while one is, the change is announced to standbys only, and the publish that follows
/// the backfill's completion bumps the version. So a replica never loads a parameter whose index
/// is not complete.
fn announce(store: &dyn ConformanceStore, stable: bool) -> Result<(), FhirError> {
    store.bump_catalog_revision()?;
    if stable {
        store.bump_catalog_version()?;
    }
    Ok(())
}

/// Bring `catalog` up to date with the store if what the process follows moved since it was
/// loaded at `loaded`, keeping the settings that are not stored (reference policy, archiver mode).
/// Returns what the catalog now reflects. A replica calls this when another process changed the
/// catalog, and a standby calls it once more when it takes over.
///
/// If the clock moved, the whole catalog is loaded again. If only the terminology counter moved,
/// a change was made to the terminology alone, and only that is loaded again: the structure
/// definitions and search parameters are neither read nor compiled, so it takes a fraction of the
/// time, and it cannot bring in a search parameter whose index is incomplete.
pub fn reload_catalog(
    store: &dyn ConformanceStore,
    catalog: &RwLock<Catalog>,
    loaded: CatalogStamp,
    clock: CatalogClock,
) -> Result<CatalogStamp, FhirError> {
    // Nothing to do, and nothing worth the seconds a full load takes, if both stand.
    let now = clock.stamp(store)?;
    if now == loaded {
        return Ok(loaded);
    }
    if now.clock == loaded.clock {
        let mut terminology = Catalog::open_terminology(store)?;
        // Read what a request would otherwise wait for now, while the catalog being replaced is
        // still answering. The definitions it holds are the ones these hold terminology for.
        catalog
            .read()
            .expect("catalog")
            .prepare_terminology(&mut terminology);
        catalog
            .write()
            .expect("catalog")
            .replace_terminology(terminology);
        // `now` was read before the load, and it is what is recorded: a write that lands during
        // the load moves a counter past it, so the next call loads again. A publish that lands
        // during it is found the same way, not recorded as loaded when only terminology was read.
        return Ok(now);
    }
    let (fresh, stamp) = Catalog::open_consistent(store, clock)?;
    let mut fresh = fresh;
    {
        let current = catalog.read().expect("catalog");
        fresh.set_reference_policy(current.reference_policy());
        fresh.set_sdc_archiver(current.sdc_archiver());
        fresh.set_deidentify_policy(current.deidentify_policy_shared());
        fresh.set_update_create(current.update_create());
        fresh.set_text_rows(current.text_rows());
        fresh.set_rebuild_in_place(current.rebuild_in_place());
        // What the requests being answered use beyond what every catalog holds is read now, while
        // the old catalog is still answering them, and not by the first request after the swap.
        fresh.warm(&current.warmth());
    }
    *catalog.write().expect("catalog") = fresh;
    Ok(stamp)
}

/// The thread that keeps a catalog in step with another process. See [`watch_catalog`].
pub struct CatalogWatcher {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    loaded: std::sync::Arc<std::sync::Mutex<CatalogStamp>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl CatalogWatcher {
    /// Stops watching and returns what the catalog was last loaded at. A standby that is about to
    /// become the primary does this, then reloads once, so from then on only its own changes
    /// touch the catalog.
    pub fn stop(mut self) -> CatalogStamp {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        *self.loaded.lock().expect("catalog stamp")
    }
}

/// Keep `catalog` in step with changes another process makes: poll the counters and reload in the
/// background when they move (the whole catalog, or only the terminology if that is all that
/// changed; see [`reload_catalog`]). The thread stops when the catalog is dropped or the returned
/// watcher is stopped.
pub fn watch_catalog(
    store: std::sync::Arc<dyn ConformanceStore>,
    catalog: &std::sync::Arc<RwLock<Catalog>>,
    loaded: CatalogStamp,
    interval: std::time::Duration,
    clock: CatalogClock,
) -> CatalogWatcher {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    let weak = Arc::downgrade(catalog);
    let stop = Arc::new(AtomicBool::new(false));
    let loaded = Arc::new(Mutex::new(loaded));
    let (stopped, tracked) = (stop.clone(), loaded.clone());
    let spawned = std::thread::Builder::new()
        .name("refhir-catalog".into())
        .spawn(move || loop {
            // Sleep in slices so a stop request is honoured promptly.
            let mut slept = std::time::Duration::ZERO;
            while slept < interval {
                if stopped.load(Ordering::SeqCst) {
                    return;
                }
                let slice = std::time::Duration::from_millis(25).min(interval);
                std::thread::sleep(slice);
                slept += slice;
            }
            let Some(catalog) = weak.upgrade() else {
                return;
            };
            let known = *tracked.lock().expect("catalog stamp");
            match clock.stamp(store.as_ref()) {
                Ok(stamp) if stamp != known => {
                    match reload_catalog(store.as_ref(), &catalog, known, clock) {
                        Ok(now) => {
                            if now.clock == known.clock {
                                tracing::info!(
                                    target: "refhir",
                                    "terminology reloaded at terminology version {} (was {})",
                                    now.terminology,
                                    known.terminology
                                );
                            } else {
                                tracing::info!(
                                    target: "refhir",
                                    "catalog reloaded at version {} (was {})",
                                    now.clock,
                                    known.clock
                                );
                            }
                            *tracked.lock().expect("catalog stamp") = now;
                        }
                        Err(err) => {
                            tracing::warn!(target: "refhir", "catalog reload failed: {err}")
                        }
                    }
                }
                Ok(_) => {}
                Err(err) => {
                    tracing::warn!(target: "refhir", "catalog {clock:?} clock unreadable: {err}")
                }
            }
        });
    let thread = match spawned {
        Ok(thread) => Some(thread),
        Err(err) => {
            tracing::error!(target: "refhir", "could not start the catalog watcher: {err}");
            None
        }
    };
    CatalogWatcher {
        stop,
        loaded,
        thread,
    }
}

/// Whether any document of `type_name` is live: the first row of its id index, read without the
/// documents.
fn holds_documents(db: &Database, type_name: &str) -> Result<bool, FhirError> {
    let index = IndexId::new(format!("{type_name}/by_id"));
    let first = db.reader().index_scan_ids(
        &index,
        db.latest_ts(),
        &Interval::all(),
        Order::Asc,
        Some(1),
    )?;
    Ok(!first.is_empty())
}

pub(crate) fn live_ids(db: &Database, type_name: &str) -> Result<Vec<String>, FhirError> {
    let index = IndexId::new(format!("{type_name}/by_id"));
    let rows = db
        .reader()
        .index_scan(&index, db.latest_ts(), &Interval::all(), Order::Asc)?;
    let mut ids = Vec::new();
    for row in rows {
        if let Some(id) = row.document.id.id_str() {
            ids.push(id.to_string());
        }
    }
    ids.sort();
    ids.dedup();
    Ok(ids)
}

/// The keys in `new` and not in `old`, and the keys in `old` and not in `new`.
fn changed_keys(new: &[(IndexId, Vec<u8>)], old: &[(IndexId, Vec<u8>)]) -> IndexKeyChanges {
    let new: BTreeSet<_> = new.iter().cloned().collect();
    let old: BTreeSet<_> = old.iter().cloned().collect();
    (
        new.difference(&old).cloned().collect(),
        old.difference(&new).cloned().collect(),
    )
}

type IndexKeyChanges = (Vec<(IndexId, Vec<u8>)>, Vec<(IndexId, Vec<u8>)>);

/// The index keys of each document of one type, by document id.
type KeysByDocument = HashMap<String, Vec<(IndexId, Vec<u8>)>>;

/// The stored keys of the pending parameters of `type_name`, read without the documents: a type
/// of hundreds of thousands of resources has millions of rows here.
fn index_keys_for_pending(
    db: &Database,
    catalog: &RwLock<Catalog>,
    type_name: &str,
) -> Result<KeysByDocument, FhirError> {
    let guard = catalog.read().expect("catalog");
    let Ok(model) = guard.get(type_name) else {
        return Ok(HashMap::new());
    };
    let mut map: HashMap<String, Vec<(IndexId, Vec<u8>)>> = HashMap::new();
    for param in model.pending_params() {
        let mut indexes = vec![model.search_index(&param.name)];
        if guard.text_rows().on {
            indexes.extend(crate::text::text_index(model, param));
        }
        for index in indexes {
            let rows = db.reader().index_scan_ids(
                &index,
                db.latest_ts(),
                &Interval::all(),
                Order::Asc,
                None,
            )?;
            for row in rows {
                let Some(id) = row.id.id_str() else {
                    continue;
                };
                map.entry(id.to_string())
                    .or_default()
                    .push((index.clone(), row.key));
            }
        }
    }
    Ok(map)
}

fn backfill_batch(
    db: &Database,
    catalog: &RwLock<Catalog>,
    type_name: &str,
    ids: &[String],
    watermark: Timestamp,
    old_by_id: &HashMap<String, Vec<(IndexId, Vec<u8>)>>,
) -> Result<(), CommitError> {
    let mut tx = db.begin();
    let guard = catalog.read().expect("catalog");
    let model = guard
        .get(type_name)
        .map_err(|err| CommitError::Invalid(err.to_string()))?;
    let mut staged = false;
    for id in ids {
        let Some(stored) = tx
            .get(&model.tablet(), id, &model.by_id())
            .map_err(|err| CommitError::Invalid(err.to_string()))?
        else {
            continue;
        };
        let Some(ts) = stored.ts else {
            continue;
        };
        let keys = {
            let host = crate::resolve::TxHost::new(&mut tx, &guard);
            let mut keys = pending_index_keys(guard.path_model(), model, &stored.json, &host)
                .unwrap_or_default();
            if guard.text_rows().on {
                keys.extend(crate::text::text_keys(
                    model,
                    model.pending_params(),
                    &stored.json,
                    id,
                    guard.path_model(),
                    &host,
                ));
            }
            keys
        };
        let old_keys = old_by_id.get(id).cloned().unwrap_or_default();
        if ts > watermark && old_keys.is_empty() {
            continue;
        }
        let (added, removed) = changed_keys(&keys, &old_keys);
        if added.is_empty() && removed.is_empty() {
            continue;
        }
        // A key the resource keeps keeps its row. Written again, it would be a second row.
        tx.stage_index(IndexPut {
            tablet: model.tablet(),
            id: id.clone(),
            keys: added,
            old_keys: removed,
        })
        .map_err(|err| CommitError::Invalid(err.to_string()))?;
        staged = true;
    }
    drop(guard);
    if staged {
        db.commit(tx)?;
    }
    Ok(())
}

fn backfill_id(
    db: &Database,
    catalog: &RwLock<Catalog>,
    type_name: &str,
    id: &str,
    watermark: Timestamp,
    old_by_id: &HashMap<String, Vec<(IndexId, Vec<u8>)>>,
) -> Result<(), FhirError> {
    for attempt in 0..=MAX_OCC_FAILURES {
        match backfill_batch(
            db,
            catalog,
            type_name,
            &[id.to_string()],
            watermark,
            old_by_id,
        ) {
            Ok(()) => return Ok(()),
            Err(CommitError::Occ(_)) if attempt < MAX_OCC_FAILURES => continue,
            Err(CommitError::Occ(err)) => return Err(FhirError::Conflict(format!("{err:?}"))),
            Err(err) => return Err(FhirError::Storage(err.to_string())),
        }
    }
    Err(FhirError::Conflict("backfill OCC retries exhausted".into()))
}

pub(crate) fn read_manifest(root: &Path) -> Result<Value, FhirError> {
    let manifest_text = fs::read_to_string(root.join("package.json"))
        .map_err(|err| FhirError::Invalid(format!("package.json: {err}")))?;
    serde_json::from_str(&manifest_text)
        .map_err(|err| FhirError::Invalid(format!("package.json: {err}")))
}

pub(crate) fn package_identity(path: &Path) -> Result<(String, String), FhirError> {
    let root = package_root(path)?;
    let manifest = read_manifest(&root)?;
    let name = manifest
        .get("name")
        .and_then(|value| value.as_str())
        .ok_or_else(|| FhirError::Invalid("package.json name is required".into()))?
        .to_string();
    let version = manifest
        .get("version")
        .and_then(|value| value.as_str())
        .ok_or_else(|| FhirError::Invalid("package.json version is required".into()))?
        .to_string();
    Ok((name, version))
}

/// The resource types a package contributes to the conformance tables.
fn is_kept(resource_type: Option<&str>) -> bool {
    matches!(
        resource_type,
        Some("StructureDefinition")
            | Some("SearchParameter")
            | Some("CodeSystem")
            | Some("ValueSet")
            | Some("ConceptMap")
            | Some("CompartmentDefinition")
            | Some("Questionnaire")
    )
}

/// `StructureDefinition-patient.json` and the like: the name says the file is kept. The type
/// inside the file still decides where it goes.
fn conventional_name(file: &Path) -> bool {
    file.file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.split_once('-'))
        .is_some_and(|(prefix, _)| is_kept(Some(prefix)))
}

/// Just the type of a resource; every other field is skipped without being stored.
#[derive(serde::Deserialize)]
struct ResourceKind {
    #[serde(rename = "resourceType")]
    resource_type: Option<Value>,
}

/// The version of what [`read_package`] makes of a package's files. Bump it when the rows change:
/// a shared copy is matched by [`content_identity`], so a copy an older release read is not reused.
/// 1: 0.1.1 and before. 2: keeps Questionnaires.
pub(crate) const ROWS: u32 = 2;

/// What a store keeps one copy of a package by: the digest of its source, the prepared format, and
/// [`ROWS`].
pub(crate) fn content_identity(source: &str) -> String {
    format!("{source}:{}:{ROWS}", crate::prepared::FORMAT)
}

pub(crate) fn read_package(path: &Path) -> Result<NewPackage, FhirError> {
    let root = package_root(path)?;
    let manifest = read_manifest(&root)?;
    let name = manifest
        .get("name")
        .and_then(|value| value.as_str())
        .ok_or_else(|| FhirError::Invalid("package.json name is required".into()))?
        .to_string();
    let version = manifest
        .get("version")
        .and_then(|value| value.as_str())
        .ok_or_else(|| FhirError::Invalid("package.json version is required".into()))?
        .to_string();
    // A parsed file is several times the size of its text and a package holds thousands, so each
    // StructureDefinition and each piece of terminology is reduced to its row, and to what is read
    // from it later, as soon as it is parsed. Search parameters are kept parsed: they are small,
    // and read together below.
    let mut structure_definitions = Vec::new();
    let mut scope = SearchScope::default();
    let mut definition_version = None;
    let mut definition_error = None;
    let mut parameters = Vec::new();
    let mut terminology_rows = Vec::new();
    let mut terminology_error = None;
    let mut questionnaire_keys = BTreeSet::new();
    let mut expanded = TerminologyBuilder::for_package(None);
    for entry in fs::read_dir(&root).map_err(|err| FhirError::Invalid(err.to_string()))? {
        let entry = entry.map_err(|err| FhirError::Invalid(err.to_string()))?;
        let file = entry.path();
        if file.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        if file.file_name().and_then(|name| name.to_str()) == Some("package.json") {
            continue;
        }
        let text = fs::read_to_string(&file)
            .map_err(|err| FhirError::Invalid(format!("{}: {err}", file.display())))?;
        let parse = |text: &str| {
            serde_json::from_str::<Value>(text)
                .map_err(|err| FhirError::Invalid(format!("{}: {err}", file.display())))
        };
        // Most files in a package are examples. Files named `<Type>-<id>.json` for a type that
        // is kept are parsed once; any other file is first checked for its type without
        // building a value, so examples are skipped cheaply.
        let value = if conventional_name(&file) {
            parse(&text)?
        } else {
            match serde_json::from_str::<ResourceKind>(&text) {
                Ok(kind) if is_kept(kind.resource_type.as_ref().and_then(Value::as_str)) => {
                    parse(&text)?
                }
                Ok(_) => continue,
                // Not an object (an array, a number, null): never a resource. Invalid JSON is
                // still an error.
                Err(_) => {
                    parse(&text)?;
                    continue;
                }
            }
        };
        let bucket = match value.get("resourceType").and_then(Value::as_str) {
            Some("StructureDefinition") => {
                scope.note_definition(&value);
                if definition_version.is_none() {
                    definition_version = value
                        .get("fhirVersion")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                }
                match structure_row(&value) {
                    Ok(row) => structure_definitions.push(row),
                    Err(err) => {
                        definition_error.get_or_insert(err);
                    }
                }
                continue;
            }
            Some("SearchParameter") => &mut parameters,
            Some("CodeSystem")
            | Some("ValueSet")
            | Some("ConceptMap")
            | Some("CompartmentDefinition") => {
                match terminology_row(&value) {
                    Ok(row) => terminology_rows.push(row),
                    Err(err) => {
                        terminology_error.get_or_insert(err);
                    }
                }
                expanded.add_resource(0, value);
                continue;
            }
            // Kept with the terminology, which is stored per package and per tenant, but never
            // compiled into it: the catalog holds them for `QuestionnaireResponse.questionnaire`.
            // One with no url cannot be named, and a second with the same url and version is
            // never chosen; neither stops the install, as an unkept resource never did.
            Some("Questionnaire") => {
                if let Some(row) = questionnaire_row(&value) {
                    if questionnaire_keys.insert(row.url.clone()) {
                        terminology_rows.push(row);
                    }
                }
                continue;
            }
            _ => continue,
        };
        bucket.push(value);
    }
    let fhir_version = fhir_version(&manifest, definition_version)?;
    if let Some(err) = definition_error {
        return Err(err);
    }
    for parameter in &parameters {
        scope.note_parameter(parameter);
    }
    let mut search_parameters = Vec::new();
    // Non-experimental parameters go first and win: the R4 core package ships a sample
    // `_id` parameter (`SearchParameter/example`) that disagrees with the real `Resource-id`.
    let is_experimental =
        |parameter: &Value| parameter.get("experimental").and_then(Value::as_bool) == Some(true);
    let mut ordered: Vec<&Value> = parameters.iter().collect();
    ordered.sort_by_key(|parameter| is_experimental(parameter));
    let mut defined: BTreeMap<(String, String), (String, bool)> = BTreeMap::new();
    for parameter in ordered {
        // The same package ships draft `*-extensions-*` parameters with no `base`. They
        // belong to no resource type, so there is nothing to index or search.
        if parameter.get("base").is_none() {
            continue;
        }
        let experimental = is_experimental(parameter);
        for row in parameter_rows(parameter, &scope)? {
            let key = (row.base.clone(), row.code.clone());
            let expression = row.expression.clone().unwrap_or_default();
            if let Some((first, first_experimental)) = defined.get(&key) {
                if !same_expression(&row.base, first, &expression) && experimental {
                    if !first_experimental {
                        // A draft or sample yields to the real definition.
                        continue;
                    }
                    return Err(FhirError::Invalid(format!(
                        "search parameter {}.{} is defined twice with different expressions",
                        row.base, row.code
                    )));
                }
            }
            defined.entry(key).or_insert((expression, experimental));
            search_parameters.push(row);
        }
    }
    if let Some(err) = terminology_error {
        return Err(err);
    }
    // Read for the release the package is for, as the catalog and a rebuild read it, so that what a
    // rebuild gives is what is stored here.
    expanded.set_release(Some(fhir_version.as_str()));
    let expansions = expanded
        .expansion_documents()
        .filter_map(|document| {
            let url = document.get("url")?.as_str()?.to_string();
            Some(NewExpansion {
                url,
                json: document.to_string(),
            })
        })
        .collect();
    Ok(NewPackage {
        name,
        version,
        fhir_version,
        structure_definitions,
        search_parameters,
        terminology: terminology_rows,
        expansions,
    })
}

pub(crate) fn package_root(path: &Path) -> Result<PathBuf, FhirError> {
    let nested = path.join("package").join("package.json");
    if nested.is_file() {
        return Ok(path.join("package"));
    }
    if path.join("package.json").is_file() {
        return Ok(path.to_path_buf());
    }
    Err(FhirError::Invalid(format!(
        "no package.json in {}",
        path.display()
    )))
}

/// The release a package is for: what its manifest says, or else what its first definition that
/// says (`definition_version`) does.
fn fhir_version(manifest: &Value, definition_version: Option<String>) -> Result<String, FhirError> {
    if let Some(version) = manifest.get("fhirVersion").and_then(|value| value.as_str()) {
        return Ok(version.to_string());
    }
    if let Some(version) = manifest
        .get("fhirVersions")
        .and_then(|value| value.as_array())
        .and_then(|items| items.first())
        .and_then(|value| value.as_str())
    {
        return Ok(version.to_string());
    }
    definition_version.ok_or_else(|| FhirError::Invalid("package fhirVersion is required".into()))
}

pub(crate) fn terminology_row(resource: &Value) -> Result<NewTerminology, FhirError> {
    Ok(NewTerminology {
        resource_type: required_str(resource, "resourceType")?,
        url: required_str(resource, "url")?,
        json: resource.to_string(),
    })
}

/// A Questionnaire's row, under `url|version` when it has a version, so that a package may carry
/// more than one version of a form.
fn questionnaire_row(resource: &Value) -> Option<NewTerminology> {
    let mut row = terminology_row(resource).ok()?;
    if let Some(version) = resource.get("version").and_then(Value::as_str) {
        row.url = format!("{}|{version}", row.url);
    }
    Some(row)
}

fn structure_row(definition: &Value) -> Result<NewStructureDefinition, FhirError> {
    let url = required_str(definition, "url")?;
    let kind = required_str(definition, "kind")?;
    let type_name = definition
        .get("type")
        .and_then(|value| value.as_str())
        .or_else(|| definition.get("name").and_then(|value| value.as_str()))
        .ok_or_else(|| FhirError::Invalid("StructureDefinition type is required".into()))?
        .to_string();
    Ok(NewStructureDefinition {
        url,
        type_name,
        kind,
        is_abstract: definition
            .get("abstract")
            .and_then(|value| value.as_bool())
            .unwrap_or(false),
        json: definition.to_string(),
    })
}

fn reopen_unsupported(
    store: &dyn ConformanceStore,
    db: &Database,
    package_id: i64,
) -> Result<(), FhirError> {
    let parameters = store.load_search_parameters().map_err(FhirError::from)?;
    let scope = SearchScope::from_store(store)?;
    let mut bases = BTreeSet::new();
    for parameter in parameters.iter().filter(|parameter| {
        parameter.package_id == package_id && parameter.status == ParamStatus::Unsupported
    }) {
        let json = serde_json::from_str(&parameter.json).unwrap_or(Value::Null);
        if extract::compile_parameter(&json, &scope.kinds).is_none() {
            continue;
        }
        store
            .set_search_parameter_status(
                package_id,
                &parameter.url,
                &parameter.base,
                ParamStatus::Pending,
            )
            .map_err(FhirError::from)?;
        bases.insert(parameter.base.clone());
    }
    if bases.is_empty() {
        return Ok(());
    }
    let watermark = db
        .latest_ts()
        .to_i64()
        .map_err(|_| FhirError::Storage("watermark timestamp does not fit".into()))?;
    for base in bases {
        store
            .insert_backfill(package_id, watermark, &base, &[])
            .map_err(FhirError::from)?;
    }
    Ok(())
}

#[derive(Clone, Debug, Default)]
pub(crate) struct SearchScope {
    pub(crate) kinds: BTreeMap<String, String>,
    parents: BTreeMap<String, String>,
    concrete: Vec<String>,
}

impl SearchScope {
    pub(crate) fn from_store(store: &dyn ConformanceStore) -> Result<Self, FhirError> {
        let mut scope = Self::default();
        for definition in store
            .load_structure_definitions()
            .map_err(FhirError::from)?
        {
            if definition.kind != "resource" {
                continue;
            }
            let json = serde_json::from_str(&definition.json).unwrap_or(Value::Null);
            scope.note_definition(&json);
        }
        for parameter in store.load_search_parameters().map_err(FhirError::from)? {
            scope
                .kinds
                .entry(parameter.url)
                .or_insert(parameter.param_type);
        }
        Ok(scope)
    }

    pub(crate) fn with_parameters(mut self, parameters: &[Value]) -> Self {
        for parameter in parameters {
            self.note_parameter(parameter);
        }
        self
    }

    fn note_parameter(&mut self, parameter: &Value) {
        let Some(url) = parameter.get("url").and_then(|value| value.as_str()) else {
            return;
        };
        let Some(param_type) = parameter.get("type").and_then(|value| value.as_str()) else {
            return;
        };
        self.kinds
            .entry(url.to_string())
            .or_insert_with(|| param_type.to_string());
    }

    fn note_definition(&mut self, definition: &Value) {
        if definition.get("kind").and_then(|value| value.as_str()) != Some("resource") {
            return;
        }
        let Some(name) = definition
            .get("type")
            .and_then(|value| value.as_str())
            .or_else(|| definition.get("name").and_then(|value| value.as_str()))
        else {
            return;
        };
        let constraint = definition
            .get("derivation")
            .and_then(|value| value.as_str())
            == Some("constraint");
        // A profile has the type of the resource it constrains, so it must not set that type's parent.
        if let Some(parent) = definition
            .get("baseDefinition")
            .and_then(|value| value.as_str())
            .and_then(|url| url.rsplit('/').next())
            .filter(|_| !constraint)
        {
            if parent != name {
                self.parents
                    .entry(name.to_string())
                    .or_insert_with(|| parent.to_string());
            }
        }
        let abstract_type = definition
            .get("abstract")
            .and_then(|value| value.as_bool())
            .unwrap_or(false);
        if abstract_type || constraint {
            return;
        }
        if !self.concrete.iter().any(|item| item == name) {
            self.concrete.push(name.to_string());
        }
    }

    fn bases(&self, base: &str) -> Vec<String> {
        if self.concrete.is_empty() {
            return vec![base.to_string()];
        }
        let found: Vec<String> = self
            .concrete
            .iter()
            .filter(|name| inherits(name, base, &self.parents))
            .cloned()
            .collect();
        if found.is_empty() {
            vec![base.to_string()]
        } else {
            found
        }
    }
}

fn inherits(name: &str, target: &str, parents: &BTreeMap<String, String>) -> bool {
    let mut current = name.to_string();
    for _ in 0..24 {
        if current == target {
            return true;
        }
        match parents.get(&current) {
            Some(parent) => current = parent.clone(),
            None => return false,
        }
    }
    false
}

pub(crate) fn parameter_rows(
    parameter: &Value,
    scope: &SearchScope,
) -> Result<Vec<NewSearchParameter>, FhirError> {
    let url = required_str(parameter, "url")?;
    let code = required_str(parameter, "code")?;
    let param_type = required_str(parameter, "type")?;
    let expression = parameter
        .get("expression")
        .and_then(|value| value.as_str())
        .map(|value| value.to_string());
    let bases = parameter
        .get("base")
        .and_then(|value| value.as_array())
        .ok_or_else(|| FhirError::Invalid(format!("SearchParameter {code} base is required")))?;
    let status = if extract::compile_parameter(parameter, &scope.kinds).is_some() {
        ParamStatus::Pending
    } else {
        ParamStatus::Unsupported
    };
    let mut seen = BTreeSet::new();
    let mut rows = Vec::new();
    for base in bases {
        let Some(base) = base.as_str() else {
            continue;
        };
        for base in scope.bases(base) {
            if !seen.insert(base.clone()) {
                continue;
            }
            rows.push(NewSearchParameter {
                url: url.clone(),
                base,
                code: code.clone(),
                param_type: param_type.clone(),
                expression: expression.clone(),
                status,
                json: parameter.to_string(),
            });
        }
    }
    Ok(rows)
}

fn required_str(value: &Value, field: &str) -> Result<String, FhirError> {
    value
        .get(field)
        .and_then(|item| item.as_str())
        .map(|item| item.to_string())
        .ok_or_else(|| FhirError::Invalid(format!("{field} is required")))
}

fn install_error(err: InstallError) -> FhirError {
    match err {
        InstallError::FhirVersion { existing, incoming } => FhirError::Invalid(format!(
            "package fhirVersion {incoming} does not match {existing}"
        )),
        InstallError::Expression { base, code } => FhirError::Invalid(format!(
            "search parameter {base}.{code} expression conflicts with an installed package"
        )),
        InstallError::Persist(err) => FhirError::Storage(err.to_string()),
    }
}

#[cfg(test)]
mod rows_tests {
    use std::path::Path;

    use refhir_persistence::NewPackage;
    use sha2::{Digest, Sha256};

    use super::{read_package, ROWS};

    /// The digest of what `read_package` makes of `fixtures/rows-format`, for each value of
    /// [`ROWS`], oldest first. Add an entry for each bump, and keep the old ones.
    const ROWS_DIGESTS: &[(u32, &str)] = &[(
        2,
        "5da61e5c88537e85b1ed8a76370738d21286f4f3c5828dd527afd8d8c0a64a2e",
    )];

    fn rows_digest(mut package: NewPackage) -> String {
        package
            .structure_definitions
            .sort_by(|a, b| a.url.cmp(&b.url));
        package
            .search_parameters
            .sort_by(|a, b| (&a.base, &a.code, &a.url).cmp(&(&b.base, &b.code, &b.url)));
        package
            .terminology
            .sort_by(|a, b| (&a.resource_type, &a.url).cmp(&(&b.resource_type, &b.url)));
        package.expansions.sort_by(|a, b| a.url.cmp(&b.url));
        Sha256::digest(serde_json::to_vec(&package).unwrap())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    #[test]
    fn a_change_to_read_package_needs_a_bump_of_rows() {
        let fixture = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/rows-format"));
        let package = read_package(fixture).unwrap();
        assert!(
            package
                .terminology
                .iter()
                .any(|row| row.resource_type == "Questionnaire"),
            "the fixture has a Questionnaire"
        );
        assert!(!package.expansions.is_empty());
        let digest = rows_digest(package);
        assert!(
            ROWS_DIGESTS.windows(2).all(|pair| pair[0].0 < pair[1].0),
            "each value of ROWS has one digest"
        );
        let next = ROWS + 1;
        match ROWS_DIGESTS.iter().find(|(_, known)| *known == digest) {
            Some((rows, _)) => assert_eq!(
                *rows, ROWS,
                "read_package makes the rows of ROWS = {rows} again: bump ROWS to {next} \
                 and add ({next}, \"{digest}\") to ROWS_DIGESTS"
            ),
            None => panic!(
                "read_package makes other rows: bump ROWS to {next} and add \
                 ({next}, \"{digest}\") to ROWS_DIGESTS"
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::package_digest;

    fn package(dir: &std::path::Path, files: &[(&str, &str)]) {
        let _ = std::fs::remove_dir_all(dir);
        std::fs::create_dir_all(dir).unwrap();
        for (name, text) in files {
            std::fs::write(dir.join(name), text).unwrap();
        }
    }

    #[test]
    fn a_package_digest_names_the_files_that_are_read_and_nothing_else() {
        let scratch =
            std::env::temp_dir().join(format!("refhir-package-digest-{}", std::process::id()));
        let manifest = r#"{"name":"example.terms","version":"1.0.0"}"#;
        let files = [
            ("package.json", manifest),
            (
                "CodeSystem-a.json",
                r#"{"resourceType":"CodeSystem","url":"a"}"#,
            ),
            (
                "ValueSet-b.json",
                r#"{"resourceType":"ValueSet","url":"b"}"#,
            ),
        ];
        let reversed: Vec<(&str, &str)> = files.iter().rev().copied().collect();
        let digest_of = |name: &str, files: &[(&str, &str)]| {
            let dir = scratch.join(name);
            package(&dir, files);
            package_digest(&dir).unwrap()
        };
        let first = digest_of("first", &files);
        assert_eq!(digest_of("reversed", &reversed), first);
        // The nested layout of a tarball holds the same files under `package/`.
        let nested = scratch.join("nested");
        package(&nested.join("package"), &files);
        assert_eq!(package_digest(&nested).unwrap(), first);
        // A file that is not read changes nothing; one byte of a file that is changes it.
        let mut with_readme = files.to_vec();
        with_readme.push(("README.md", "notes"));
        assert_eq!(digest_of("readme", &with_readme), first);
        let mut changed = files.to_vec();
        changed[1].1 = r#"{"resourceType":"CodeSystem","url":"A"}"#;
        assert_ne!(digest_of("changed", &changed), first);
        // Content that moves from one file to another is other content.
        let mut renamed = files.to_vec();
        renamed[1].0 = "CodeSystem-c.json";
        assert_ne!(digest_of("renamed", &renamed), first);
        let _ = std::fs::remove_dir_all(scratch);
    }

    #[test]
    fn a_profile_read_before_its_type_does_not_change_the_type_bases() {
        use serde_json::json;
        let mut scope = super::SearchScope::default();
        for definition in [
            json!({"kind": "resource", "type": "Observation", "derivation": "constraint",
                "baseDefinition": "http://hl7.org/fhir/StructureDefinition/vitalsigns"}),
            json!({"kind": "resource", "type": "Observation", "derivation": "specialization",
                "baseDefinition": "http://hl7.org/fhir/StructureDefinition/DomainResource"}),
            json!({"kind": "resource", "type": "DomainResource", "abstract": true,
                "baseDefinition": "http://hl7.org/fhir/StructureDefinition/Resource"}),
        ] {
            scope.note_definition(&definition);
        }
        assert_eq!(scope.bases("Resource"), vec!["Observation".to_string()]);
    }
}
