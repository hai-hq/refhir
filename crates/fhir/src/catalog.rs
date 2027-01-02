//! Resource catalog loaded from conformance tables.
//!
//! Resource instances stay on the document log. This model is the compiled
//! package: which types exist, which references they enforce, and which search
//! parameters writers and search may use.

use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, RwLock};

use refhir_fhirpath::{Host, Model, ModelBuilder};
use refhir_persistence::{
    ConformanceStore, ParamStatus, PersistError, SharedCatalog, StoredSearchParameter,
    StoredStructureDefinition,
};
use refhir_types::{exact_key, valid_id, IndexId, TabletId};
use refhir_validate::{
    DefinitionSource, MemoryTerminology, Schema, SchemaBuilder, TermSource, TerminologyBuilder,
};
use serde_json::{json, Value};

use crate::compartment::{self, Compartment};
use crate::error::FhirError;
use crate::extract::{self, Extractor, SearchKind};
use crate::lazy::StoreSource;
use crate::package::parameter_kinds;

/// Parse `rows` into JSON values, in order, spread over the available cores.
fn parse_all<T: Sync>(
    rows: &[T],
    text: impl Fn(&T) -> &str + Sync,
    what: &str,
) -> Result<Vec<Value>, PersistError> {
    let workers = std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(1)
        .min(rows.len() / 32 + 1);
    let parse = |chunk: &[T]| -> Result<Vec<Value>, PersistError> {
        chunk
            .iter()
            .map(|row| {
                serde_json::from_str(text(row))
                    .map_err(|err| PersistError::Definite(format!("{what}: {err}")))
            })
            .collect()
    };
    if workers <= 1 {
        return parse(rows);
    }
    let size = rows.len().div_ceil(workers);
    let parsed = std::thread::scope(|scope| {
        let handles: Vec<_> = rows
            .chunks(size)
            .map(|chunk| scope.spawn(|| parse(chunk)))
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().expect("json parse"))
            .collect::<Vec<_>>()
    });
    let mut values = Vec::with_capacity(rows.len());
    for chunk in parsed {
        values.extend(chunk?);
    }
    Ok(values)
}

/// How reference targets are checked on write.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ReferencePolicy {
    /// Relative `Type/id` only, and the target must exist in the snapshot.
    #[default]
    Strict,
    /// Allow absolute URLs and targets that are not in this server.
    /// A type that is not in `targetProfile` is still rejected.
    Fhir,
}

impl ReferencePolicy {
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "strict" => Some(ReferencePolicy::Strict),
            "fhir" => Some(ReferencePolicy::Fhir),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct ReferenceElement {
    pub path: String,
    pub min: u32,
    pub targets: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct SearchParam {
    pub name: String,
    pub kind: SearchKind,
    pub status: ParamStatus,
    pub extractor: Extractor,
    /// `<Type>/<name>`, the index its rows go to, made once (see [`ResourceModel::search_index`]).
    pub index: IndexId,
}

#[derive(Clone, Debug)]
pub struct ResourceModel {
    pub name: String,
    pub references: Vec<ReferenceElement>,
    pub params: Vec<SearchParam>,
    /// The table and the by-id index, made once: every read and write of the type names them.
    ids: (TabletId, IndexId),
}

impl ResourceModel {
    pub fn new(name: String) -> Self {
        let ids = (
            TabletId::new(name.clone()),
            IndexId::new(format!("{name}/by_id")),
        );
        Self {
            name,
            references: Vec::new(),
            params: Vec::new(),
            ids,
        }
    }

    pub fn tablet(&self) -> TabletId {
        self.ids.0.clone()
    }

    pub fn by_id(&self) -> IndexId {
        self.ids.1.clone()
    }

    pub fn search_index(&self, name: &str) -> IndexId {
        IndexId::new(format!("{}/{}", self.name, name))
    }

    pub fn ready_param(&self, name: &str) -> Option<&SearchParam> {
        self.params
            .iter()
            .find(|param| param.name == name && param.status == ParamStatus::Ready)
    }

    pub fn writer_params(&self) -> impl Iterator<Item = &SearchParam> {
        self.params.iter().filter(|param| {
            param.status == ParamStatus::Ready || param.status == ParamStatus::Pending
        })
    }

    pub fn pending_params(&self) -> impl Iterator<Item = &SearchParam> {
        self.params
            .iter()
            .filter(|param| param.status == ParamStatus::Pending)
    }
}

/// Which counter a process follows to know its catalog is out of date.
///
/// A catalog change that leaves search parameters pending (their index is still being built)
/// moves only `Latest`. `Stable` moves once the backfill has completed and every parameter is
/// ready. A replica never writes, so it follows `Stable` and never loads a parameter whose index
/// is incomplete. A standby may have to finish the backfill when it takes over, so it follows
/// `Latest` and already knows about the pending parameters.
///
/// Either also follows the terminology counter, which a change to the terminology alone moves
/// instead of these. See [`CatalogStamp`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CatalogClock {
    Stable,
    Latest,
}

impl CatalogClock {
    pub fn read(self, store: &dyn ConformanceStore) -> Result<u64, PersistError> {
        match self {
            CatalogClock::Stable => store.catalog_version(),
            CatalogClock::Latest => store.catalog_revision(),
        }
    }

    /// Both counters a process that follows this clock compares with what it loaded at.
    pub fn stamp(self, store: &dyn ConformanceStore) -> Result<CatalogStamp, PersistError> {
        Ok(CatalogStamp {
            clock: self.read(store)?,
            terminology: store.terminology_version()?,
        })
    }
}

/// What a catalog was loaded at, or what the database says now: the value of the clock a process
/// follows and the terminology counter.
///
/// If `clock` moved, the whole catalog is loaded again. If only `terminology` moved, a change was
/// made to the terminology alone, and loading that again is enough: the structure definitions and
/// search parameters are as they were, and none is loaded, so a replica cannot pick up a
/// parameter whose index is incomplete.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CatalogStamp {
    pub clock: u64,
    pub terminology: u64,
}

/// What a catalog has read from the store lately and still keeps.
#[derive(Clone, Debug, Default)]
pub(crate) struct Warmth {
    structures: Vec<String>,
    terminology: refhir_validate::Resident,
}

/// What a catalog is compiled from the conformance tables: the part that is the same for every
/// tenant that holds the same definitions, and so can be held once by all of them (see
/// [`Catalog::open`]). A change to it makes a copy first, for the catalog that makes it.
#[derive(Clone, Debug)]
struct Core {
    fhir_version: Option<String>,
    types: BTreeMap<String, ResourceModel>,
    path_model: Model,
    schema: Schema,
    terms: MemoryTerminology,
    compartments: BTreeMap<String, Compartment>,
    /// The Questionnaires the installed packages define, which `QuestionnaireResponse` resolves
    /// by canonical.
    questionnaires: Vec<Value>,
    /// Whether any stored expansion was made under other rules than the current ones, so that it
    /// may be wrong and the stored expansions need rebuilding.
    stale_expansions: bool,
    /// Whether what the terminology and definitions read when used (see [`Catalog::open`]) is read
    /// from the rows every tenant shares, and not from one tenant's own. A write of a tenant's
    /// own terminology makes that wrong (see [`Catalog::detach_from_shared`]).
    reads_shared_rows: bool,
    /// The catalog tenants share that this one was made from by adding what a tenant has of its
    /// own (see [`Catalog::open_beside`]). Holding it keeps it from being let go, and compiled
    /// again for the next tenant, while the tenants there are all have something of their own.
    _beside: Option<Arc<Core>>,
    /// The CapabilityStatement, by `update_create`.
    capability: CapabilityCache,
}

/// Built on first use, and empty in a copy, which is made to be changed.
#[derive(Default)]
struct CapabilityCache([std::sync::OnceLock<Arc<Value>>; 2]);

impl Clone for CapabilityCache {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl std::fmt::Debug for CapabilityCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CapabilityCache")
    }
}

/// The compiled catalogs that tenants of this process hold in common, by what they are made of.
/// They are not kept alive by being here: one is let go when the last catalog that holds it is,
/// unless the process asked for the recent ones to be kept (see [`retain_shared_catalogs`]).
struct SharedCores;

/// How long [`SharedCores`] keeps the catalogs it handed out lately, in seconds; none by default.
static RETAIN_SECS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// How many catalogs this process has compiled for its tenants to share, since it started.
static COMPILED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// How many catalogs this process has compiled for tenants to share (see [`Catalog::open`]). A
/// tenant made after the first that is given the packages every tenant has compiles none: it finds
/// the one a tenant made before it started from, so a count that grows with the tenants made is a
/// regression, and it is what the tests watch.
pub fn shared_catalogs_compiled() -> u64 {
    COMPILED.load(std::sync::atomic::Ordering::SeqCst)
}

/// The window that never ends: what [`std::time::Duration::MAX`] is once stored as whole seconds.
const FOREVER: std::time::Duration = std::time::Duration::from_secs(u64::MAX);

/// How many catalogs that no tenant holds are kept at most: the one a tenant starts from and the
/// one it has after its packages differ. One that a tenant holds costs nothing to keep, so it does
/// not count.
const RETAINED_CORES: usize = 2;

/// The catalogs kept, and whether a thread is waiting to let them go.
#[derive(Default)]
struct Retained {
    cores: Vec<(std::time::Instant, Arc<Core>)>,
    sweeping: bool,
}

impl Retained {
    /// Keep `core`, asked for at `now`, and what was asked for within `window` before it. Of the
    /// others that nothing else holds, at most [`RETAINED_CORES`] stay: the ones asked for longest
    /// ago go first.
    fn admit(&mut self, core: &Arc<Core>, window: std::time::Duration, now: std::time::Instant) {
        self.cores
            .retain(|(at, held)| !Arc::ptr_eq(held, core) && now.duration_since(*at) < window);
        self.cores.push((now, core.clone()));
        let unheld = |(_, held): &(std::time::Instant, Arc<Core>)| Arc::strong_count(held) == 1;
        let mut over = self
            .cores
            .iter()
            .filter(|kept| unheld(kept))
            .count()
            .saturating_sub(RETAINED_CORES);
        self.cores.retain(|kept| {
            let drop = over > 0 && unheld(kept);
            over -= usize::from(drop);
            !drop
        });
    }

    /// Let go of what was asked for `window` ago or longer.
    fn expire(&mut self, window: std::time::Duration, now: std::time::Instant) {
        self.cores
            .retain(|(at, _)| now.duration_since(*at) < window);
    }
}

/// Keep the shared catalogs this process builds or hands out for `window` after they were last
/// asked for (at most two), even when no tenant holds them. A process that serves many tenants
/// makes a tenant by giving it the packages and then building the catalog it starts from, which
/// is the catalog the tenant made just before it holds, and that one is let go as soon as the tenant
/// that held it moves on: without this each new tenant compiles it again, which is most of the
/// time it takes to be made. The cost is the memory of those catalogs for `window`. A window of zero
/// (the default) keeps nothing, and [`std::time::Duration::MAX`] keeps them for as long as the
/// process runs.
pub fn retain_shared_catalogs(window: std::time::Duration) {
    RETAIN_SECS.store(window.as_secs(), std::sync::atomic::Ordering::SeqCst);
    if window.is_zero() {
        SharedCores::retained()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .cores
            .clear();
    }
}

impl SharedCores {
    fn cores() -> &'static std::sync::Mutex<std::collections::HashMap<String, std::sync::Weak<Core>>>
    {
        static CORES: std::sync::OnceLock<
            std::sync::Mutex<std::collections::HashMap<String, std::sync::Weak<Core>>>,
        > = std::sync::OnceLock::new();
        CORES.get_or_init(Default::default)
    }

    fn retained() -> &'static std::sync::Mutex<Retained> {
        static RETAINED: std::sync::OnceLock<std::sync::Mutex<Retained>> =
            std::sync::OnceLock::new();
        RETAINED.get_or_init(Default::default)
    }

    /// Remember `core` as one asked for just now, if the process keeps them.
    fn retain(core: &Arc<Core>) {
        let window =
            std::time::Duration::from_secs(RETAIN_SECS.load(std::sync::atomic::Ordering::SeqCst));
        if window.is_zero() {
            return;
        }
        let mut kept = Self::retained()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        kept.admit(core, window, std::time::Instant::now());
        // A window that never ends has nothing to sweep.
        if !kept.sweeping && window < FOREVER {
            kept.sweeping = true;
            let spawned = std::thread::Builder::new()
                .name("refhir-catalog-retention".into())
                .spawn(Self::sweep);
            if spawned.is_err() {
                kept.sweeping = false;
            }
        }
    }

    /// Lets go of the catalogs kept for longer than the window, until there are none.
    fn sweep() {
        loop {
            std::thread::sleep(std::time::Duration::from_secs(2));
            let window = std::time::Duration::from_secs(
                RETAIN_SECS.load(std::sync::atomic::Ordering::SeqCst),
            );
            let mut kept = Self::retained()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            kept.expire(window, std::time::Instant::now());
            if kept.cores.is_empty() {
                kept.sweeping = false;
                return;
            }
        }
    }

    fn find(key: &str) -> Option<Arc<Core>> {
        Self::cores()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(key)
            .and_then(std::sync::Weak::upgrade)
    }

    /// The core for `key`, built by `build` if no catalog holds one. One is built at a time, so
    /// tenants that start together and share one build it once, and the process never holds a
    /// load's peak for each of them. `build` gives `None` for a core that is not what `key` says
    /// (the rows changed while it was read), which is not kept for others.
    fn get_or_build(
        key: &str,
        build: impl FnOnce() -> Result<Option<Arc<Core>>, PersistError>,
    ) -> Result<Option<Arc<Core>>, PersistError> {
        if let Some(core) = Self::find(key) {
            Self::retain(&core);
            return Ok(Some(core));
        }
        static BUILDING: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _one_at_a_time = BUILDING
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(core) = Self::find(key) {
            Self::retain(&core);
            return Ok(Some(core));
        }
        let started = std::time::Instant::now();
        let Some(core) = build()? else {
            return Ok(None);
        };
        COMPILED.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        tracing::info!(
            target: "refhir_engine",
            "compiled a catalog for tenants to share, in {:.1?}",
            started.elapsed()
        );
        let mut cores = Self::cores()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cores.retain(|_, held| held.strong_count() > 0);
        cores.insert(key.to_string(), Arc::downgrade(&core));
        drop(cores);
        Self::retain(&core);
        Ok(Some(core))
    }
}

#[derive(Clone, Debug)]
pub struct Catalog {
    core: Arc<Core>,
    reference_policy: ReferencePolicy,
    /// Form Archiver: store QuestionnaireResponse, never return one.
    sdc_archiver: bool,
    /// Whether a PUT to an id that does not exist creates it under that id. Off by default: the
    /// server assigns ids.
    update_create: bool,
    /// Whether a rebuild of this catalog lets go of it before it builds the new one, instead of
    /// holding both. See [`Catalog::set_rebuild_in_place`].
    rebuild_in_place: bool,
    /// Whether a change to the tenant's own terminology is applied without first making the catalog
    /// one that reads the tenant's own rows. See [`Catalog::set_detach_deferred`].
    detach_deferred: bool,
    /// What the de-identified view hides, and how. See [`crate::DeidentifyPolicy`].
    deidentify: Arc<crate::DeidentifyPolicy>,
    /// Whether text rows are written and read. See [`crate::text`].
    text_rows: crate::TextRows,
}

impl Catalog {
    fn core_mut(&mut self) -> &mut Core {
        let core = Arc::make_mut(&mut self.core);
        core.capability = CapabilityCache::default();
        core
    }

    /// Whether any search parameter is still waiting for its backfill.
    pub fn has_pending_parameters(&self) -> bool {
        self.core
            .types
            .values()
            .any(|model| model.pending_params().next().is_some())
    }

    /// The search parameters [`Catalog::open`] would attach to the resource types this catalog
    /// has, for `parameters` as they are stored now. A backfill that completes changes the status
    /// of stored parameters and nothing else, and these are all it changes in a catalog, so the
    /// schema and the terminology, which are most of what a load builds, need not be built again.
    /// The result is made under a read lock; [`Catalog::set_parameters`] applies it.
    pub fn compiled_parameters(
        &self,
        parameters: &[StoredSearchParameter],
    ) -> BTreeMap<String, Vec<SearchParam>> {
        let mut types: BTreeMap<String, ResourceModel> = self
            .core
            .types
            .iter()
            .map(|(name, model)| {
                let bare = ResourceModel {
                    references: model.references.clone(),
                    ..ResourceModel::new(model.name.clone())
                };
                (name.clone(), bare)
            })
            .collect();
        add_parameters(&mut types, parameters);
        types
            .into_iter()
            .map(|(name, model)| (name, model.params))
            .collect()
    }

    /// Replace the search parameters of the types in `compiled`, which
    /// [`Catalog::compiled_parameters`] made. A type the catalog gained since is left as it is.
    pub fn set_parameters(&mut self, compiled: BTreeMap<String, Vec<SearchParam>>) {
        for (name, params) in compiled {
            if let Some(model) = self.core_mut().types.get_mut(&name) {
                model.params = params;
            }
        }
    }

    /// [`Self::compiled_parameters`] and [`Self::set_parameters`] in one step, for a catalog
    /// nothing is answering from: the parameters it has are let go before the new ones are built,
    /// so the two sets are not held at once. That is a server that is starting; see
    /// [`Self::rebuild_in_place`].
    pub fn recompile_parameters(&mut self, parameters: &[StoredSearchParameter]) {
        let core = self.core_mut();
        for model in core.types.values_mut() {
            model.params = Vec::new();
        }
        add_parameters(&mut core.types, parameters);
    }

    pub fn empty() -> Self {
        Self {
            core: Arc::new(Core {
                fhir_version: None,
                types: BTreeMap::new(),
                path_model: Model::new(),
                schema: Schema::default(),
                terms: MemoryTerminology::default(),
                compartments: compartment::load(&[]),
                questionnaires: Vec::new(),
                stale_expansions: false,
                reads_shared_rows: false,
                _beside: None,
                capability: CapabilityCache::default(),
            }),
            reference_policy: ReferencePolicy::Strict,
            sdc_archiver: false,
            update_create: false,
            rebuild_in_place: false,
            detach_deferred: false,
            deidentify: Arc::new(crate::DeidentifyPolicy::builtin()),
            text_rows: crate::TextRows::default(),
        }
    }

    /// The catalog and the counters it reflects. `open` reads five tables one after another, so a
    /// change made in between could give a catalog that mixes two states; this reads the clock
    /// before and after and tries again if it moved. If it never holds still the catalog is
    /// returned with the *older* reading, so a caller that watches the clock sees it differ and
    /// loads again, rather than trusting a catalog that may mix two states.
    ///
    /// Only the clock decides. A terminology write that lands during the load leaves that counter
    /// ahead of the stamp returned, which is read before the load, so whoever watches it loads the
    /// terminology again: much cheaper than loading everything again here.
    pub fn open_consistent(
        store: &dyn ConformanceStore,
        clock: CatalogClock,
    ) -> Result<(Self, CatalogStamp), PersistError> {
        let mut attempts = 0;
        loop {
            let before = clock.stamp(store)?;
            let catalog = Self::open(store)?;
            let after = clock.read(store)?;
            attempts += 1;
            if before.clock == after || attempts >= 5 {
                return Ok((catalog, before));
            }
        }
    }

    /// What the terminology and expansion tables hold now, for a process that was told only the
    /// terminology changed. Nothing else is read, and the counters are not: the caller read them
    /// before this, so that a change made during the load is found by the next poll (see
    /// [`crate::package::reload_catalog`]).
    pub(crate) fn open_terminology(
        store: &dyn ConformanceStore,
    ) -> Result<CompiledTerminology, PersistError> {
        let fhir_version = store
            .load_packages()?
            .first()
            .map(|package| package.fhir_version.clone());
        let source = store
            .shared()
            .map(|shared| Arc::new(StoreSource::new(shared)) as Arc<dyn TermSource>);
        CompiledTerminology::open(store, fhir_version.as_deref(), source, None)
    }

    /// Make terminology read by [`Self::open_terminology`] ready to replace this catalog's own: it
    /// holds what a full load holds of it and has read what this catalog's terminology has been
    /// asked for lately. This reads from the store, so it is done under a read lock, while the
    /// catalog being replaced is still answering; [`Self::replace_terminology`] then only swaps.
    /// What is held depends on the definitions, which a terminology-only reload does not change.
    pub(crate) fn prepare_terminology(&self, part: &mut CompiledTerminology) {
        part.terms.hold(&self.core.schema.checked_value_sets());
        part.terms.warm(&self.core.terms.resident());
        crate::memory::release_unused_memory();
    }

    /// Put terminology read by [`Self::open_terminology`] in place of this catalog's own.
    pub(crate) fn replace_terminology(&mut self, part: CompiledTerminology) {
        let core = self.core_mut();
        core.terms = part.terms;
        core.compartments = part.compartments;
        core.questionnaires = part.questionnaires;
        core.stale_expansions = part.stale_expansions;
    }

    /// Read the conformance tables and compile them.
    ///
    /// The tables are read a page at a time and each page is compiled and dropped before the next
    /// is read. A parsed StructureDefinition or code system is several times the size of its
    /// text, and the catalog keeps only a fraction of it; holding every table's rows and parsed
    /// JSON at once is what made loading the R4 packages take several times the memory the
    /// finished catalog uses. The terminology goes first because it has the most to hold while
    /// it is built: loaded before the schema exists, its peak does not sit on top of the schema.
    ///
    /// A store that can give a handle to itself (see [`ConformanceStore::shared`]) gets a catalog
    /// that keeps an index of its definitions and reads each from the store when it is first
    /// used; any other is read whole, as [`Self::open_whole`] does.
    ///
    /// A store whose catalog is made of what its tenants share (see
    /// [`ConformanceStore::shared_catalog`]) gets the compiled catalog the other tenants of the
    /// process hold, if there is one, without reading the tables, and makes it for them to share if
    /// there is not. What the tenant wrote through the API is added to a copy of it, so a tenant
    /// that has some reads that much more, and not everything again. A change to a catalog that
    /// shares makes it a copy of its own first, so one tenant's definitions never reach another.
    pub fn open(store: &dyn ConformanceStore) -> Result<Self, PersistError> {
        match store.shared_catalog() {
            Ok(Some(shared)) => {
                if let Some(catalog) = Self::open_shared(store, shared)? {
                    return Ok(catalog);
                }
            }
            Ok(None) => {}
            // Whether a catalog can be shared is only a saving, and the tables are read in any
            // case: a catalog that cannot be asked about is read as the tenant's own.
            Err(err) => tracing::warn!(
                target: "refhir_engine",
                "could not tell whether the catalog can be shared, loading one of its own: {err}"
            ),
        }
        Self::open_own(store)
    }

    /// [`Self::open`] for a catalog that is not shared with other tenants: it reads what it holds
    /// no more than an index of from this store's own rows. It costs the same however little the
    /// store has of its own, so it is said in the log, as a catalog compiled to share is.
    pub(crate) fn open_own(store: &dyn ConformanceStore) -> Result<Self, PersistError> {
        let started = std::time::Instant::now();
        let source = store
            .shared()
            .map(|shared| Arc::new(StoreSource::new(shared)));
        let catalog = Self::open_from(store, source)?;
        if !catalog.core.types.is_empty() {
            tracing::info!(
                target: "refhir_engine",
                "compiled a catalog that is not shared, in {:.1?}",
                started.elapsed()
            );
        }
        Ok(catalog)
    }

    /// The catalog of a store that says `shared`: the one its tenants share, with what the store
    /// has of its own added to a copy. `None` if the rows changed while it was being made, so that
    /// it is not what the key says, or if what the store has of its own cannot just be added.
    fn open_shared(
        store: &dyn ConformanceStore,
        shared: SharedCatalog,
    ) -> Result<Option<Self>, PersistError> {
        let Some(core) = Self::shared_core(store, &shared)? else {
            return Ok(None);
        };
        match shared.own {
            Some(_) => Self::open_beside(store, core, shared.own),
            None => Ok(Some(Self::from_core(core))),
        }
    }

    /// The compiled catalog of what `shared` is the key of, without what the store has of its own.
    fn shared_core(
        store: &dyn ConformanceStore,
        shared: &SharedCatalog,
    ) -> Result<Option<Arc<Core>>, PersistError> {
        SharedCores::get_or_build(&shared.key, || {
            let source = Arc::new(StoreSource::new(shared.source.clone()));
            let mut catalog = Self::open_without(store, Some(source), shared.own)?;
            // The key was made before the tables were read. A core built from rows another writer
            // changed since would be kept for every tenant with the old key.
            match store.shared_catalog() {
                Ok(Some(again)) if again.key == shared.key => {}
                _ => return Ok(None),
            }
            let core = Arc::get_mut(&mut catalog.core).expect("a catalog just built is not shared");
            core.reads_shared_rows = true;
            Ok(Some(catalog.core))
        })
    }

    /// A catalog of `base` and the rows of `own`, the package that holds what was written through
    /// the API, which reads what it does not hold from `store`'s own rows: what
    /// [`Self::open_own`] gives, for the cost of the tenant's rows and not of everything its
    /// packages hold. `None` if it might not be, and everything has to be read: what the tenant
    /// wrote is under a canonical URL that a package has too, say.
    fn open_beside(
        store: &dyn ConformanceStore,
        base: Arc<Core>,
        own: Option<i64>,
    ) -> Result<Option<Self>, PersistError> {
        let Some(reader) = store.shared() else {
            return Ok(None);
        };
        let packages = store.load_packages()?;
        if packages.first().map(|package| &package.fhir_version) != base.fhir_version.as_ref() {
            return Ok(None);
        }
        let order: Vec<i64> = packages.iter().map(|package| package.id).collect();
        let source: Arc<dyn TermSource> = Arc::new(StoreSource::new(reader));
        let mut compiler = TerminologyCompiler::new(base.fhir_version.as_deref(), Some(source));
        let mut types = base.types.clone();
        if let Some(own) = own {
            compiler.add_resources(&store.load_terminology_of(own)?)?;
            compiler.add_expansions(&store.load_expansions_of(own)?)?;
            if !store.load_search_parameters_of(own)?.is_empty() {
                for model in types.values_mut() {
                    model.params = Vec::new();
                }
                add_parameters(&mut types, &store.load_search_parameters()?);
            }
        }
        if !compiler.compartment_definitions.is_empty() || !compiler.questionnaires.is_empty() {
            return Ok(None);
        }
        let added = compiler.finish();
        let Some(mut terms) = base.terms.with_own(added.terms, &order) else {
            return Ok(None);
        };
        terms.hold(&base.schema.checked_value_sets());
        Ok(Some(Self::from_core(Arc::new(Core {
            fhir_version: base.fhir_version.clone(),
            types,
            path_model: base.path_model.clone(),
            schema: base.schema.clone(),
            terms,
            compartments: base.compartments.clone(),
            questionnaires: base.questionnaires.clone(),
            stale_expansions: base.stale_expansions || added.stale_expansions,
            reads_shared_rows: false,
            capability: CapabilityCache::default(),
            _beside: Some(base),
        }))))
    }

    /// The catalog of this store, reading from its own rows whether or not it has any: made from
    /// the one its tenants share if it can be, and by reading everything if not.
    fn open_reading_own(store: &dyn ConformanceStore) -> Result<Self, PersistError> {
        match store.shared_catalog() {
            Ok(Some(shared)) => {
                if let Some(base) = Self::shared_core(store, &shared)? {
                    if let Some(catalog) = Self::open_beside(store, base, shared.own)? {
                        return Ok(catalog);
                    }
                }
            }
            Ok(None) => {}
            Err(err) => tracing::warn!(
                target: "refhir_engine",
                "could not tell whether the catalog can be shared, loading one of its own: {err}"
            ),
        }
        Self::open_own(store)
    }

    /// Whether this catalog reads what it does not hold from rows that tenants share, which a
    /// tenant's own terminology is not among.
    pub fn reads_shared_rows(&self) -> bool {
        self.core.reads_shared_rows
    }

    /// Make this catalog one that reads from `store`'s own rows, keeping its settings, before a
    /// change of the tenant's own terminology is applied to it: the shared rows it read from do
    /// not have what the tenant wrote, so what it read afterwards would answer as if it were absent.
    pub(crate) fn detach_from_shared(
        catalog: &RwLock<Self>,
        store: &dyn ConformanceStore,
    ) -> Result<(), PersistError> {
        if !catalog.read().expect("catalog").reads_shared_rows() {
            return Ok(());
        }
        let own = Self::open_reading_own(store)?;
        let mut guard = catalog.write().expect("catalog");
        if guard.reads_shared_rows() {
            guard.take_definitions_of(own);
        }
        Ok(())
    }

    /// [`Self::open`] with every definition read and compiled now, whatever the store can do. It
    /// answers what `open` answers, and is what that is checked against.
    pub fn open_whole(store: &dyn ConformanceStore) -> Result<Self, PersistError> {
        Self::open_from(store, None)
    }

    pub(crate) fn open_from(
        store: &dyn ConformanceStore,
        source: Option<Arc<StoreSource>>,
    ) -> Result<Self, PersistError> {
        Self::open_without(store, source, None)
    }

    /// [`Self::open_from`], passing over the rows of the package `without`.
    fn open_without(
        store: &dyn ConformanceStore,
        source: Option<Arc<StoreSource>>,
        without: Option<i64>,
    ) -> Result<Self, PersistError> {
        let lazy = source.is_some();
        let fhir_version = store
            .load_packages()?
            .into_iter()
            .find(|package| Some(package.id) != without)
            .map(|package| package.fhir_version);
        let terminology = CompiledTerminology::open(
            store,
            fhir_version.as_deref(),
            source.clone().map(|source| source as Arc<dyn TermSource>),
            without,
        )?;
        let mut definitions =
            DefinitionsCompiler::new(source.map(|source| source as Arc<dyn DefinitionSource>));
        store.visit_structure_definitions(&mut |rows| definitions.add(&rows))?;
        let mut definitions = definitions.finish();
        let mut parameters = store.load_search_parameters()?;
        parameters.retain(|row| Some(row.package_id) != without);
        add_parameters(&mut definitions.types, &parameters);
        drop(parameters);
        let mut catalog = Self::assemble(fhir_version, definitions, terminology);
        if lazy {
            // The base types are held, and so is what they bind: the value sets a code is checked
            // against and the code systems behind them. A request of any common kind finds all of
            // it in memory. What it uses beyond that (a profile, an extension, a table nothing
            // binds) is read when it is first used.
            let core = Arc::get_mut(&mut catalog.core).expect("a catalog just built is not shared");
            let checked = core.schema.checked_value_sets();
            core.terms.hold(&checked);
        }
        // The load parsed several times what the catalog keeps; do not let the process stay at
        // that peak.
        crate::memory::release_unused_memory();
        Ok(catalog)
    }

    fn assemble(
        fhir_version: Option<String>,
        definitions: CompiledDefinitions,
        terminology: CompiledTerminology,
    ) -> Self {
        Self::from_core(Arc::new(Core {
            fhir_version,
            types: definitions.types,
            path_model: definitions.path_model,
            schema: definitions.schema,
            terms: terminology.terms,
            compartments: terminology.compartments,
            questionnaires: terminology.questionnaires,
            stale_expansions: terminology.stale_expansions,
            reads_shared_rows: false,
            _beside: None,
            capability: CapabilityCache::default(),
        }))
    }

    /// A catalog of `core`, with every setting at its default.
    fn from_core(core: Arc<Core>) -> Self {
        Self {
            core,
            reference_policy: ReferencePolicy::Strict,
            sdc_archiver: false,
            update_create: false,
            rebuild_in_place: false,
            detach_deferred: false,
            deidentify: Arc::new(crate::DeidentifyPolicy::builtin()),
            text_rows: crate::TextRows::default(),
        }
    }

    /// What this catalog has read from the store lately and still keeps, which a catalog that
    /// replaces it can be told to read at once (see [`Self::warm`]).
    pub(crate) fn warmth(&self) -> Warmth {
        Warmth {
            structures: self.core.schema.resident(),
            terminology: self.core.terms.resident(),
        }
    }

    /// Read what `warmth` lists, so that a reload does not send the requests that were being
    /// answered back to waiting for reads. It is done before the catalog is put in place, while
    /// the one it replaces is still answering.
    pub(crate) fn warm(&self, warmth: &Warmth) {
        self.core.schema.warm(&warmth.structures);
        self.core.terms.warm(&warmth.terminology);
    }

    /// Whether any stored expansion was made under other rules than the current ones. A database
    /// the previous version rebuilt has expansions read from one pool for every package, and
    /// nothing else would ever correct them.
    pub fn expansions_stale(&self) -> bool {
        self.core.stale_expansions
    }

    /// The catalog that tenants with the same definitions hold, if this store's are such and it has
    /// nothing of its own, and `None` if not.
    pub(crate) fn open_if_shared(
        store: &dyn ConformanceStore,
    ) -> Result<Option<Self>, PersistError> {
        match store.shared_catalog()? {
            Some(shared) if shared.own.is_none() => Self::open_shared(store, shared),
            _ => Ok(None),
        }
    }

    /// Take the compiled definitions of `other`, a catalog opened from the same store, and keep
    /// every setting this one has.
    pub(crate) fn take_definitions_of(&mut self, other: Catalog) {
        self.core = other.core;
    }

    /// Whether both catalogs hold the one compiled copy of the definitions that tenants with the
    /// same definitions share (see [`Catalog::open`]), and so the memory of one.
    pub fn shares_definitions_with(&self, other: &Catalog) -> bool {
        Arc::ptr_eq(&self.core, &other.core)
    }

    pub fn reference_policy(&self) -> ReferencePolicy {
        self.reference_policy
    }

    pub fn set_reference_policy(&mut self, policy: ReferencePolicy) {
        self.reference_policy = policy;
    }

    pub fn sdc_archiver(&self) -> bool {
        self.sdc_archiver
    }

    pub fn set_sdc_archiver(&mut self, enabled: bool) {
        self.sdc_archiver = enabled;
    }

    /// Update-as-create: `PUT [type]/[id]` creates the resource when `id` is not in use. FHIR
    /// leaves it to the deployment, so it is a setting, and the capability statement reports it.
    pub fn update_create(&self) -> bool {
        self.update_create
    }

    /// Whether a rebuild of this catalog lets go of it first.
    pub fn rebuild_in_place(&self) -> bool {
        self.rebuild_in_place
    }

    /// Let a rebuild of this catalog release it before the new one is built, so that two are not
    /// held at once (a whole catalog's memory, at the moment a starting server needs the most).
    /// Only a server that is still starting may ask for it: until it serves, nothing reads the
    /// catalog, so nothing can find it empty. A rebuild that then fails leaves it empty.
    pub fn set_rebuild_in_place(&mut self, enabled: bool) {
        self.rebuild_in_place = enabled;
    }

    /// Whether expanding the value sets that wait for a package leaves the catalog one that reads
    /// the rows tenants share (see [`Catalog::set_detach_deferred`]).
    pub fn detach_deferred(&self) -> bool {
        self.detach_deferred
    }

    /// Put off making the catalog one of the tenant's own when it expands the value sets that waited
    /// for a package, until [`crate::share_catalog`] settles which catalog the tenant holds. A
    /// tenant that is about to hold the shared catalog does not need one of its own: what it
    /// changed is kept in the copy of the catalog it changed, and what the store then says it holds
    /// decides the catalog it ends with. Only a server that is still starting may ask for it, since a
    /// catalog that answers requests must read what it was changed by. Terminology that is
    /// written is never put off: expanding it reads it.
    pub fn set_detach_deferred(&mut self, deferred: bool) {
        self.detach_deferred = deferred;
    }

    pub fn set_update_create(&mut self, enabled: bool) {
        self.update_create = enabled;
    }

    /// Whether text rows are written and read.
    pub fn text_rows(&self) -> crate::TextRows {
        self.text_rows
    }

    pub fn set_text_rows(&mut self, text_rows: crate::TextRows) {
        self.text_rows = text_rows;
    }

    /// What the de-identified view hides, and how.
    pub fn deidentify_policy(&self) -> &crate::DeidentifyPolicy {
        &self.deidentify
    }

    /// The policy shared by reference, to hand to a catalog that replaces this one.
    pub fn deidentify_policy_shared(&self) -> Arc<crate::DeidentifyPolicy> {
        self.deidentify.clone()
    }

    pub fn set_deidentify_policy(&mut self, policy: Arc<crate::DeidentifyPolicy>) {
        self.deidentify = policy;
    }

    /// Form Archiver may store a QuestionnaireResponse and must not return one.
    pub fn deny_response_read(&self, type_name: &str) -> Result<(), FhirError> {
        if self.sdc_archiver && type_name == "QuestionnaireResponse" {
            Err(FhirError::Forbidden(
                "form archiver does not read QuestionnaireResponse".into(),
            ))
        } else {
            Ok(())
        }
    }

    /// Names this catalog's search definitions while it is held: a change to them makes a new
    /// one. The search index compares it to the catalog it was built with.
    pub fn search_id(&self) -> usize {
        Arc::as_ptr(&self.core) as usize
    }

    /// A hash of the search parameters and compartments, and of how values become keys, the same for
    /// two catalogs that search alike.
    pub fn search_fingerprint(&self) -> u64 {
        use std::fmt::Write;
        use std::hash::Hasher;
        struct Feed(std::collections::hash_map::DefaultHasher);
        impl Write for Feed {
            fn write_str(&mut self, text: &str) -> std::fmt::Result {
                self.0.write(text.as_bytes());
                Ok(())
            }
        }
        let mut feed = Feed(std::collections::hash_map::DefaultHasher::new());
        let _ = write!(feed, "{}", crate::extract::KEYS);
        for model in self.core.types.values() {
            let _ = write!(feed, "{}", model.name);
            for param in &model.params {
                let _ = write!(
                    feed,
                    "|{}|{:?}|{:?}|{:?}",
                    param.name, param.kind, param.status, param.extractor
                );
            }
        }
        let _ = write!(feed, "{:?}", self.core.compartments);
        feed.0.finish()
    }

    pub fn compartment_codes(&self) -> impl Iterator<Item = &str> {
        self.core.compartments.keys().map(String::as_str)
    }

    pub fn compartment(&self, code: &str) -> Option<&Compartment> {
        self.core.compartments.get(code)
    }

    /// The resources of `type_name` with this `url` that the installed packages define, every
    /// version of them. Only Questionnaires are held this way.
    pub fn package_resources(&self, type_name: &str, url: &str) -> Vec<Value> {
        if type_name != "Questionnaire" {
            return Vec::new();
        }
        self.core
            .questionnaires
            .iter()
            .filter(|item| item.get("url").and_then(Value::as_str) == Some(url))
            .cloned()
            .collect()
    }

    pub fn resource_models(&self) -> impl Iterator<Item = &ResourceModel> {
        self.core.types.values()
    }

    pub fn path_model(&self) -> &Model {
        &self.core.path_model
    }

    pub fn schema(&self) -> &Schema {
        &self.core.schema
    }

    pub fn terms(&self) -> &MemoryTerminology {
        &self.core.terms
    }

    /// For a change to terminology alone, applied in place rather than by rebuilding the whole
    /// catalog from the store.
    pub(crate) fn terms_mut(&mut self) -> &mut MemoryTerminology {
        &mut self.core_mut().terms
    }

    pub fn get(&self, name: &str) -> Result<&ResourceModel, FhirError> {
        self.core
            .types
            .get(name)
            .ok_or_else(|| FhirError::UnknownResource(format!("unknown resource type {name}")))
    }

    pub fn contains(&self, name: &str) -> bool {
        self.core.types.contains_key(name)
    }

    /// The resource types that resources can have: none of them is abstract.
    pub(crate) fn resource_types(&self) -> Vec<String> {
        self.core.types.keys().cloned().collect()
    }

    pub fn fhir_version(&self) -> &str {
        self.core.fhir_version.as_deref().unwrap_or("4.0.1")
    }

    pub fn capability_statement(&self) -> Arc<Value> {
        self.core.capability.0[usize::from(self.update_create)]
            .get_or_init(|| Arc::new(self.build_capability_statement()))
            .clone()
    }

    fn build_capability_statement(&self) -> Value {
        let resources: Vec<Value> = self
            .core
            .types
            .values()
            .map(|model| {
                json!({
                    "type": model.name,
                    "interaction": [
                        {"code": "create"},
                        {"code": "read"},
                        {"code": "vread"},
                        {"code": "update"},
                        {"code": "patch"},
                        {"code": "delete"},
                        {"code": "search-type"},
                        {"code": "history-instance"},
                        {"code": "history-type"}
                    ],
                    "searchInclude": model.params.iter().filter(|param| param.status == ParamStatus::Ready && param.kind == SearchKind::Reference).map(|param| format!("{}:{}", model.name, param.name)).collect::<Vec<_>>(),
                    "searchRevInclude": model.params.iter().filter(|param| param.status == ParamStatus::Ready && param.kind == SearchKind::Reference).map(|param| format!("{}:{}", model.name, param.name)).collect::<Vec<_>>(),
                    "searchParam": model.params.iter().filter(|param| param.status == ParamStatus::Ready).map(|param| {
                        json!({
                            "name": param.name,
                            "type": param.kind.fhir_type()
                        })
                    }).collect::<Vec<_>>(),
                    "versioning": "versioned",
                    "readHistory": true,
                    // `If-None-Match` on a read answers 304; `If-Modified-Since` is not read.
                    "conditionalRead": "not-match",
                    // The server assigns ids. A PUT to an id that does not exist is a 405 unless
                    // the deployment turned update-as-create on. The conditional interactions
                    // are implemented (`If-None-Exist`, `PUT [type]?query`, `DELETE [type]?query`
                    // matching at most one resource).
                    "updateCreate": self.update_create,
                    "conditionalCreate": true,
                    "conditionalUpdate": true,
                    "conditionalDelete": "single"
                })
            })
            .collect();
        let mut statement = json!({
            "resourceType": "CapabilityStatement",
            "status": "active",
            "kind": "instance",
            "fhirVersion": self.fhir_version(),
            "format": ["json", "application/fhir+json", "xml", "application/fhir+xml"],
            "rest": [{
                "mode": "server",
                "documentation": crate::search::capability_notes(),
                "resource": resources,
                "interaction": [
                    {"code": "transaction"},
                    {"code": "batch"},
                    {"code": "history-system"},
                    {"code": "search-system"}
                ]
            }]
        });
        refhir_sdc::annotate_capability(&mut statement);
        annotate_install(&mut statement);
        annotate_patient_operations(&mut statement);
        crate::patient_match::annotate_capability(&mut statement);
        crate::submit::annotate_capability(&mut statement);
        crate::apply::annotate_capability(&mut statement);
        statement
    }
}

/// The operations of a Patient this server runs besides the interactions: its International
/// Patient Summary.
fn annotate_patient_operations(statement: &mut Value) {
    let Some(resources) = statement
        .pointer_mut("/rest/0/resource")
        .and_then(|value| value.as_array_mut())
    else {
        return;
    };
    for resource in resources {
        if resource.get("type").and_then(|value| value.as_str()) == Some("Patient") {
            resource["operation"] = json!([{
                "name": "summary",
                "definition": "http://hl7.org/fhir/uv/ips/OperationDefinition/summary"
            }]);
        }
    }
}

fn annotate_install(statement: &mut Value) {
    let Some(resources) = statement
        .pointer_mut("/rest/0/resource")
        .and_then(|value| value.as_array_mut())
    else {
        return;
    };
    for resource in resources {
        if resource.get("type").and_then(|value| value.as_str()) == Some("ImplementationGuide") {
            resource["operation"] = json!([{
                "name": "install",
                "definition": "https://refhir.dev/OperationDefinition/ImplementationGuide-install"
            }]);
        }
    }
}

/// Say in a CapabilityStatement that `resource_type` has the operation `name`, whose definition is
/// `definition`, besides any it already lists.
pub(crate) fn add_operation(
    statement: &mut Value,
    resource_type: &str,
    name: &str,
    definition: &str,
) {
    let Some(resources) = statement
        .pointer_mut("/rest/0/resource")
        .and_then(|value| value.as_array_mut())
    else {
        return;
    };
    for resource in resources {
        if resource.get("type").and_then(|value| value.as_str()) != Some(resource_type) {
            continue;
        }
        let operation = json!({"name": name, "definition": definition});
        match resource
            .get_mut("operation")
            .and_then(|value| value.as_array_mut())
        {
            Some(operations) => operations.push(operation),
            None => resource["operation"] = json!([operation]),
        }
    }
}

pub fn index_keys(
    path_model: &Model,
    model: &ResourceModel,
    resource: &Value,
    host: &dyn Host,
) -> Result<Vec<(IndexId, Vec<u8>)>, FhirError> {
    let id = resource_id(resource)?;
    let mut keys = vec![(model.by_id(), exact_key(id))];
    for param in model.writer_params() {
        keys.extend(
            param
                .extractor
                .keys(resource, id, &param.index, path_model, host),
        );
    }
    Ok(dedup_keys(keys))
}

/// [`index_keys`], and the text rows when the catalog writes them.
pub fn document_keys(
    catalog: &Catalog,
    model: &ResourceModel,
    resource: &Value,
    host: &dyn Host,
) -> Result<Vec<(IndexId, Vec<u8>)>, FhirError> {
    let mut keys = index_keys(catalog.path_model(), model, resource, host)?;
    if catalog.text_rows.on {
        let id = resource_id(resource)?;
        keys.extend(crate::text::text_keys(
            model,
            model.writer_params(),
            resource,
            id,
            catalog.path_model(),
            host,
        ));
    }
    Ok(keys)
}

pub fn pending_index_keys(
    path_model: &Model,
    model: &ResourceModel,
    resource: &Value,
    host: &dyn Host,
) -> Result<Vec<(IndexId, Vec<u8>)>, FhirError> {
    let id = resource_id(resource)?;
    let mut keys = Vec::new();
    for param in model.pending_params() {
        keys.extend(
            param
                .extractor
                .keys(resource, id, &param.index, path_model, host),
        );
    }
    Ok(dedup_keys(keys))
}

fn resource_id(resource: &Value) -> Result<&str, FhirError> {
    let id = resource
        .get("id")
        .and_then(|value| value.as_str())
        .ok_or_else(|| FhirError::Invalid("resource id is required to index".into()))?;
    if !valid_id(id) {
        return Err(FhirError::Invalid(format!("invalid id {id}")));
    }
    Ok(id)
}

/// The keys, each once, in the order they first came.
fn dedup_keys(mut keys: Vec<(IndexId, Vec<u8>)>) -> Vec<(IndexId, Vec<u8>)> {
    let keep: Vec<bool> = {
        let mut seen = HashSet::with_capacity(keys.len());
        keys.iter().map(|key| seen.insert(key)).collect()
    };
    let mut keep = keep.into_iter();
    keys.retain(|_| keep.next().unwrap_or(true));
    keys
}

/// The resource type a `Reference` target profile allows. Only a core definition URL names its
/// type; any other profile's id says nothing about it, so it leaves the element unrestricted
/// (`Resource`) and the validator, which can resolve the profile, decides.
fn target_name(profile: &str) -> String {
    match profile.strip_prefix("http://hl7.org/fhir/StructureDefinition/") {
        Some(name) if !name.is_empty() && !name.contains('/') => name.to_string(),
        _ => "Resource".to_string(),
    }
}

/// Stored JSON is parsed this much text at a time. A parsed document is several times the size of
/// its text and the catalog keeps a fraction of it, so the batch is what bounds the memory loading
/// takes: about eight times this much. It is by size rather than by count because a code system
/// can be thousands of times the size of another. A catalog that keeps only an index of what it
/// loads keeps none of the parse, so its peak is this.
const PARSE_BATCH_BYTES: usize = 1024 * 1024;

/// `rows` in runs of about [`PARSE_BATCH_BYTES`] of text, at least one row each.
fn batches<'a, T>(
    rows: &'a [T],
    text_len: impl Fn(&T) -> usize + 'a,
) -> impl Iterator<Item = &'a [T]> + 'a {
    let mut start = 0;
    std::iter::from_fn(move || {
        if start >= rows.len() {
            return None;
        }
        let mut end = start;
        let mut bytes = 0;
        while end < rows.len() {
            let next = text_len(&rows[end]);
            if end > start && bytes + next > PARSE_BATCH_BYTES {
                break;
            }
            bytes += next;
            end += 1;
        }
        let batch = &rows[start..end];
        start = end;
        Some(batch)
    })
}

struct CompiledDefinitions {
    types: BTreeMap<String, ResourceModel>,
    path_model: Model,
    schema: Schema,
}

/// Compiles StructureDefinitions handed over a page at a time into the schema, the FHIRPath type
/// model and the reference elements of each resource type. Only one batch of them is parsed at
/// any moment.
struct DefinitionsCompiler {
    schema: SchemaBuilder,
    path_model: ModelBuilder,
    types: BTreeMap<String, ResourceModel>,
}

impl DefinitionsCompiler {
    /// With a `source`, the schema keeps an index and reads each structure from it when used.
    fn new(source: Option<Arc<dyn DefinitionSource>>) -> Self {
        Self {
            schema: match source {
                Some(source) => SchemaBuilder::lazy(source),
                None => SchemaBuilder::default(),
            },
            path_model: ModelBuilder::default(),
            types: BTreeMap::new(),
        }
    }

    fn add(&mut self, rows: &[StoredStructureDefinition]) -> Result<(), PersistError> {
        for batch in batches(rows, |row| row.json.len()) {
            let parsed = parse_all(batch, |row| &row.json, "structure definition json")?;
            for (definition, json) in batch.iter().zip(&parsed) {
                self.schema.add_stored(definition.package_id, json);
                if json.get("derivation").and_then(|value| value.as_str()) == Some("constraint") {
                    continue;
                }
                self.path_model.add(json);
                if definition.kind != "resource" || definition.is_abstract {
                    continue;
                }
                let model = self
                    .types
                    .entry(definition.type_name.clone())
                    .or_insert_with(|| ResourceModel::new(definition.type_name.clone()));
                for reference in references_from(&definition.type_name, json) {
                    if !model
                        .references
                        .iter()
                        .any(|item| item.path == reference.path)
                    {
                        model.references.push(reference);
                    }
                }
            }
        }
        Ok(())
    }

    fn finish(self) -> CompiledDefinitions {
        CompiledDefinitions {
            types: self.types,
            path_model: self.path_model.finish(),
            schema: self.schema.finish(),
        }
    }
}

/// Attach the search parameters to the resource types they are defined for.
fn add_parameters(
    types: &mut BTreeMap<String, ResourceModel>,
    parameters: &[StoredSearchParameter],
) {
    let component_types = parameter_kinds(parameters);
    let resource_types: HashSet<String> = types.keys().cloned().collect();
    for parameter in parameters {
        if parameter.status == ParamStatus::Unsupported {
            continue;
        }
        let Some(model) = types.get_mut(&parameter.base) else {
            continue;
        };
        let Ok(json) = serde_json::from_str::<Value>(&parameter.json) else {
            continue;
        };
        let Some(mut extractor) = extract::compile_parameter(&json, &component_types) else {
            continue;
        };
        // What the parameter can point at in this type, not in every type it is defined for.
        extractor.narrow_targets(&parameter.base, |path| {
            model
                .references
                .iter()
                .find(|element| element.path == path)
                .map(|element| element.targets.as_slice())
        });
        extractor.specialize(&parameter.base, |name| resource_types.contains(name));
        if model
            .params
            .iter()
            .any(|param| param.name == parameter.code)
        {
            continue;
        }
        let index = model.search_index(&parameter.code);
        model.params.push(SearchParam {
            name: parameter.code.clone(),
            kind: extractor.kind(),
            status: parameter.status,
            extractor,
            index,
        });
    }
    for model in types.values_mut() {
        model
            .params
            .sort_by(|left, right| left.name.cmp(&right.name));
    }
}

/// What a catalog derives from the terminology and expansion tables, and from nothing else.
///
/// A full load builds it with everything else, and a change to the terminology alone builds just
/// this and swaps it in, so the two cannot disagree about what these tables mean.
pub(crate) struct CompiledTerminology {
    terms: MemoryTerminology,
    compartments: BTreeMap<String, Compartment>,
    questionnaires: Vec<Value>,
    stale_expansions: bool,
}

impl CompiledTerminology {
    /// The tables read a page at a time and compiled, the code systems indexed and dropped as
    /// they are parsed. With a `source`, what is not needed to answer a question is left in the
    /// store. The rows of the package `without` are passed over.
    fn open(
        store: &dyn ConformanceStore,
        fhir_version: Option<&str>,
        source: Option<Arc<dyn TermSource>>,
        without: Option<i64>,
    ) -> Result<Self, PersistError> {
        let mut compiler = TerminologyCompiler::new(fhir_version, source);
        store.visit_terminology(&mut |mut rows| {
            rows.retain(|row| Some(row.package_id) != without);
            compiler.add_resources(&rows)
        })?;
        store.visit_expansions(&mut |mut rows| {
            rows.retain(|row| Some(row.package_id) != without);
            compiler.add_expansions(&rows)
        })?;
        Ok(compiler.finish())
    }
}

/// Compiles terminology handed over a page at a time. Each resource goes in with the package it
/// came from, so a value set reads the code systems of its own package first, as installing the
/// package expanded it; each stored expansion goes in with the package that stored it, so that a
/// value set more than one package defines is answered by the definition in use, not by the
/// package installed last. Code systems are indexed and dropped as they are parsed; see
/// [`TerminologyBuilder`]. Resources go in before expansions.
struct TerminologyCompiler {
    builder: TerminologyBuilder,
    compartment_definitions: Vec<Value>,
    questionnaires: Vec<Value>,
    stale_expansions: bool,
    /// Set when terminology is to be read from the store when used: then the builder is told
    /// what each row is stored under, and keeps no more than an index.
    stored: bool,
}

impl TerminologyCompiler {
    /// With a `source`, nothing of a code system, value set or expansion is kept but what answers
    /// a question without reading it; the rest is read from the source when used.
    fn new(fhir_version: Option<&str>, source: Option<Arc<dyn TermSource>>) -> Self {
        Self {
            stored: source.is_some(),
            builder: match source {
                Some(source) => TerminologyBuilder::for_source(fhir_version, source),
                None => TerminologyBuilder::for_stored(fhir_version),
            },
            compartment_definitions: Vec::new(),
            questionnaires: Vec::new(),
            stale_expansions: false,
        }
    }

    fn add_resources(
        &mut self,
        rows: &[refhir_persistence::StoredTerminology],
    ) -> Result<(), PersistError> {
        for batch in batches(rows, |row| row.json.len()) {
            let parsed = parse_all(batch, |row| &row.json, "terminology json")?;
            for (row, json) in batch.iter().zip(parsed) {
                let resource_type = json.get("resourceType").and_then(|value| value.as_str());
                if resource_type == Some("CompartmentDefinition") {
                    self.compartment_definitions.push(json);
                } else if resource_type == Some("Questionnaire") {
                    self.questionnaires.push(json);
                } else {
                    self.builder
                        .add_stored_resource(row.package_id, &row.url, json);
                }
            }
        }
        Ok(())
    }

    fn add_expansions(
        &mut self,
        rows: &[refhir_persistence::StoredExpansion],
    ) -> Result<(), PersistError> {
        for batch in batches(rows, |row| row.json.len()) {
            let parsed = parse_all(batch, |row| &row.json, "value set expansion json")?;
            for (row, document) in batch.iter().zip(&parsed) {
                self.stale_expansions |=
                    !self.builder.expansion_is_current(row.package_id, document);
                if self.stored {
                    self.builder
                        .add_stored_expansion(row.package_id, &row.url, document);
                } else {
                    self.builder.add_expansion(row.package_id, document);
                }
            }
        }
        Ok(())
    }

    fn finish(self) -> CompiledTerminology {
        CompiledTerminology {
            terms: self.builder.finish(),
            compartments: compartment::load(&self.compartment_definitions),
            questionnaires: self.questionnaires,
            stale_expansions: self.stale_expansions,
        }
    }
}

fn references_from(type_name: &str, json: &Value) -> Vec<ReferenceElement> {
    let Some(list) = json
        .pointer("/snapshot/element")
        .and_then(|value| value.as_array())
    else {
        return Vec::new();
    };
    let prefix = format!("{type_name}.");
    let mut references = Vec::new();
    for element in list {
        let Some(path) = element.get("path").and_then(|value| value.as_str()) else {
            continue;
        };
        let Some(relative) = path.strip_prefix(&prefix) else {
            continue;
        };
        // A choice (`product[x]`) is stored under the name of the type it holds, so a Reference
        // in one is `productReference`. Only the last segment of a path can be a choice.
        let choice = relative.strip_suffix("[x]");
        let spelled;
        let relative = match choice {
            Some(name) => {
                spelled = format!("{name}Reference");
                spelled.as_str()
            }
            None => relative,
        };
        if relative.is_empty() || relative.contains("[x]") {
            continue;
        }
        let nested = relative.contains('.');
        let Some(types) = element.get("type").and_then(|value| value.as_array()) else {
            continue;
        };
        let reference = types
            .iter()
            .find(|item| item.get("code").and_then(|code| code.as_str()) == Some("Reference"));
        let Some(reference) = reference else {
            continue;
        };
        let targets = reference
            .get("targetProfile")
            .and_then(|value| value.as_array())
            .map(|profiles| {
                profiles
                    .iter()
                    .filter_map(|profile| profile.as_str())
                    .map(target_name)
                    .collect()
            })
            .unwrap_or_default();
        // `min` is the element's own: at least one value *if its parent is present*. That is
        // only a requirement of the resource for a top-level element, and never one for a choice,
        // whose other types can fill it instead.
        let min = if nested || choice.is_some() {
            0
        } else {
            element
                .get("min")
                .and_then(|value| value.as_u64())
                .unwrap_or(0) as u32
        };
        references.push(ReferenceElement {
            path: relative.to_string(),
            min,
            targets,
        });
    }
    references
}

#[cfg(test)]
mod tests {
    use super::*;

    fn some_core() -> Arc<Core> {
        Catalog::empty().core
    }

    #[test]
    fn the_catalogs_kept_are_the_two_no_tenant_holds_asked_for_last_and_only_within_the_window() {
        use std::time::{Duration, Instant};
        let window = Duration::from_secs(60);
        let t0 = Instant::now();
        let mut kept = Retained::default();
        // A catalog that only the process keeps, asked for `at` seconds in.
        let admit = |kept: &mut Retained, at: u64| {
            let core = some_core();
            kept.admit(&core, window, t0 + Duration::from_secs(at));
            Arc::downgrade(&core)
        };
        let is = |held: &(Instant, Arc<Core>), core: &std::sync::Weak<Core>| {
            std::ptr::eq(Arc::as_ptr(&held.1), core.as_ptr())
        };
        let (a, b, c) = (
            admit(&mut kept, 0),
            admit(&mut kept, 1),
            admit(&mut kept, 2),
        );
        // The one just asked for is still held by whoever asked, so three are kept.
        assert_eq!(kept.cores.len(), 3);
        // The next lets go of the one asked for longest ago, and the process holds it no more.
        let d = admit(&mut kept, 3);
        assert!(a.upgrade().is_none());
        assert_eq!(kept.cores.len(), 3);
        // Asking for one again makes it the newest, and keeps it once.
        let again = b.upgrade().unwrap();
        kept.admit(&again, window, t0 + Duration::from_secs(4));
        drop(again);
        assert_eq!(kept.cores.len(), 3);
        assert!(is(&kept.cores[0], &c) && is(&kept.cores[1], &d) && is(&kept.cores[2], &b));
        // One that a tenant holds takes no place, however many are asked for after it.
        let held = some_core();
        kept.admit(&held, window, t0 + Duration::from_secs(5));
        let (_, last) = (admit(&mut kept, 6), admit(&mut kept, 7));
        assert!(c.upgrade().is_none() && d.upgrade().is_none());
        let unheld = |kept: &Retained| {
            kept.cores
                .iter()
                .filter(|(_, core)| Arc::strong_count(core) == 1)
                .count()
        };
        // The two kept, and the one asked for last, which nobody took.
        assert_eq!(unheld(&kept), RETAINED_CORES + 1);
        assert!(kept.cores.iter().any(|kept| is(kept, &last)));
        assert!(kept.cores.iter().any(|(_, core)| Arc::ptr_eq(core, &held)));
        // What was asked for `window` ago is let go, what was asked for after it is not.
        kept.expire(window, t0 + Duration::from_secs(64));
        assert_eq!(kept.cores.len(), 3);
        assert!(b.upgrade().is_none());
        kept.expire(window, t0 + Duration::from_secs(70));
        assert!(kept.cores.is_empty());
        assert_eq!(Arc::strong_count(&held), 1);
    }

    #[test]
    fn a_window_that_never_ends_has_no_sweeper_and_a_window_of_zero_lets_everything_go() {
        let core = some_core();
        retain_shared_catalogs(std::time::Duration::MAX);
        SharedCores::retain(&core);
        {
            let kept = SharedCores::retained().lock().unwrap();
            assert!(kept.cores.iter().any(|(_, held)| Arc::ptr_eq(held, &core)));
            assert!(!kept.sweeping, "nothing is swept when nothing expires");
        }
        retain_shared_catalogs(std::time::Duration::ZERO);
        assert!(SharedCores::retained().lock().unwrap().cores.is_empty());
        assert_eq!(Arc::strong_count(&core), 1);
    }

    fn batched(sizes: &[usize]) -> Vec<Vec<usize>> {
        batches(sizes, |size| *size)
            .map(|batch| batch.to_vec())
            .collect()
    }

    #[test]
    fn rows_are_batched_by_the_text_they_hold() {
        assert!(batched(&[]).is_empty());
        let budget = PARSE_BATCH_BYTES;
        // Small rows share a batch, in order, until the next would pass the budget.
        assert_eq!(
            batched(&[budget / 2, budget / 2, 1, 1]),
            vec![vec![budget / 2, budget / 2], vec![1, 1]]
        );
        // A row over the budget on its own is a batch of its own: never dropped, never split.
        assert_eq!(
            batched(&[1, budget * 3, 1]),
            vec![vec![1], vec![budget * 3], vec![1]]
        );
        // Whatever the sizes, every row is in exactly one batch and the order is kept.
        let sizes: Vec<usize> = (1..500).map(|n| n * 997).collect();
        assert_eq!(batched(&sizes).concat(), sizes);
    }

    /// What a type's parameters come to, for comparing two catalogs.
    fn parameters_of(catalog: &Catalog) -> BTreeMap<String, String> {
        catalog
            .core
            .types
            .iter()
            .map(|(name, model)| (name.clone(), format!("{:?}", model.params)))
            .collect()
    }

    #[test]
    fn the_parameters_of_a_catalog_are_what_a_fresh_load_gives_once_a_backfill_is_done() {
        use std::sync::{Arc, RwLock};

        use refhir_database::Database;
        use refhir_sqlite::SqlitePersistence;

        use crate::backfill::run_backfills;
        use crate::package::{
            extra_dir, install_package_dir, minir4_dir, publish, stage_package_deferred,
        };

        let store = SqlitePersistence::open_in_memory().unwrap();
        let db = Database::open(Arc::new(store.clone())).unwrap();
        let catalog = RwLock::new(Catalog::empty());
        install_package_dir(&store, &db, &catalog, minir4_dir()).unwrap();
        let pending = stage_package_deferred(&store, &db, &catalog, extra_dir())
            .unwrap()
            .expect("the package has pending search parameters");
        publish(&store, &catalog).unwrap();
        pending.create(&store, &db).unwrap();
        assert!(catalog.read().unwrap().has_pending_parameters());

        // The backfill refreshes the parameters in the catalog it is given.
        run_backfills(&store, &db, &catalog).unwrap();
        let kept = catalog.read().unwrap();
        assert!(!kept.has_pending_parameters());
        let fresh = Catalog::open(&store).unwrap();
        assert_eq!(parameters_of(&kept), parameters_of(&fresh));
        assert!(
            kept.get("Patient")
                .unwrap()
                .ready_param("birthdate")
                .is_some(),
            "the parameter the package added is searchable"
        );
    }
}

#[cfg(test)]
mod shared_core_tests {
    use super::*;

    #[test]
    fn a_change_to_a_catalog_that_shares_its_definitions_makes_a_copy_for_that_catalog_only() {
        let first = Catalog::empty();
        let second = first.clone();
        assert!(first.shares_definitions_with(&second));
        // Settings are the catalog's own, and are not part of what is shared.
        let mut configured = first.clone();
        configured.set_update_create(true);
        configured.set_reference_policy(ReferencePolicy::Fhir);
        configured.set_sdc_archiver(true);
        assert!(configured.shares_definitions_with(&first));
        assert!(!first.update_create() && first.reference_policy() == ReferencePolicy::Strict);
        // A change to the definitions copies them first, for the one that makes it.
        let mut terminology = first.clone();
        terminology.terms_mut();
        assert!(!terminology.shares_definitions_with(&first));
        assert!(first.shares_definitions_with(&second));
        let mut parameters = first.clone();
        parameters.recompile_parameters(&[]);
        assert!(!parameters.shares_definitions_with(&first));
        let mut replaced = first.clone();
        replaced.replace_terminology(CompiledTerminology {
            terms: MemoryTerminology::default(),
            compartments: compartment::load(&[]),
            questionnaires: Vec::new(),
            stale_expansions: true,
        });
        assert!(!replaced.shares_definitions_with(&first));
        assert!(replaced.expansions_stale() && !first.expansions_stale());
    }
}
