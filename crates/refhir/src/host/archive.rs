//! Writing a tenant out as an archive, and making a tenant from one.
//!
//! A tenant that is being loaded is in the registry as such, so its name is taken and no process
//! serves it, and this one holds its writer lease. Only once the archive's last line has shown that
//! it is whole, and every index is built, does the registry say that it is a tenant. Whatever stops
//! it before that, its rows and files are removed: here, or if this process is gone, by whoever
//! looks for tenants to remove, which takes one that is being loaded and whose lease is free.

use std::collections::BTreeSet;
use std::io::{self, Read, Write};

use refhir_persistence::{ChainedRow, ConflictStrategy, DocumentLogEntry, PersistenceIndexEntry};
use refhir_postgres::{ArchivedDocument, AuditLoad, ReadError};
use refhir_server::tenancy::WriteArchive;
use refhir_types::{DocumentId, IndexId, TabletId, Timestamp};

use super::*;
use crate::archive::{self, Counts, Entry, Manifest, Reader, Refused};

/// Versions of resources written at once, and the most of their text.
const DOCUMENTS_PER_WRITE: usize = 1_000;
const BYTES_PER_WRITE: usize = 8 * 1024 * 1024;
const AUDIT_ROWS_PER_WRITE: usize = 1_000;

impl Manager {
    /// See [`TenantAdmin::archive`].
    pub(super) fn archive_tenant(&self, name: &str) -> Result<WriteArchive, AdminError> {
        let mut snapshot = self
            .shared
            .tenant_snapshot(name)
            .map_err(Self::admin_error)?
            .ok_or_else(|| AdminError::not_found(name))?;
        let packages = snapshot.packages().map_err(Self::admin_error)?;
        let fhir_version = crate::config::canonical_stored_fhir_version(
            packages.iter().map(|(_, _, fhir)| fhir.as_str()).collect(),
        )
        .map_err(AdminError::internal)?
        // One that was never opened has no package yet.
        .unwrap_or_else(|| self.fhir_version().to_string());
        let objects = match &self.cfg.objects {
            Some(objects) => Some(
                objects
                    .for_tenant(Some(name))
                    .map_err(AdminError::internal)?,
            ),
            None => None,
        };
        let manifest = Manifest {
            kind: "manifest".into(),
            format: archive::FORMAT.into(),
            version: archive::VERSION,
            tenant: name.to_string(),
            refhir_version: env!("CARGO_PKG_VERSION").into(),
            taken_at: refhir_types::rfc3339(now_ms()),
            fhir_version,
            last_version_id: snapshot.last_version().to_string(),
            settings: serde_json::to_value(Self::settings_of(snapshot.tenant()))
                .expect("settings json"),
            packages: packages
                .iter()
                // ReFHIR's own, which each version of it brings with it and nobody can get.
                .filter(|(name, ..)| !refhir_fhir::BUILTIN_PACKAGE.starts_with(&format!("{name}@")))
                .map(|(name, version, _)| format!("{name}@{version}"))
                .collect(),
        };
        // After the snapshot, so an archive does not hold the record of itself.
        if self.opened(name).is_some() {
            self.record_admin(name, "tenant-archive", "R", &json!({"tenant": name}));
        } else {
            tracing::info!(
                tenant = name,
                remote = refhir_server::tenancy::admin_peer().map(|ip| ip.to_string()),
                "admin tenant-archive"
            );
        }
        let name = name.to_string();
        Ok(Box::new(move |out: &mut (dyn Write + Send)| {
            let started = Instant::now();
            let mut writer = archive::Writer::new(out, &manifest)?;
            let mut files = BTreeSet::new();
            snapshot
                .documents(|document| {
                    files.extend(stored_file(&document));
                    writer.document(&document)
                })
                .map_err(stopped)?;
            if let Some(first) = files.first().filter(|_| objects.is_none()) {
                return Err(io::Error::other(format!(
                    "Binary content {first} is in an object store, and none is configured \
                     ([objects])"
                )));
            }
            for sha256 in &files {
                let objects = objects.as_ref().expect("checked above");
                let mut content = objects
                    .store()
                    .get(&objects.binary_key(sha256))
                    .map_err(|err| io::Error::other(format!("Binary content {sha256}: {err}")))?;
                writer.object(sha256, &mut content)?;
            }
            snapshot.audit(|row| writer.audit(&row)).map_err(stopped)?;
            let counts = writer.finish()?;
            tracing::info!(
                "wrote an archive of tenant {name} in {:.1?}: {} versions, {} files, {} audit rows",
                started.elapsed(),
                counts.documents,
                counts.objects,
                counts.audit_rows
            );
            Ok(())
        }))
    }

    /// See [`TenantAdmin::load_archive`].
    pub(super) fn load_tenant(
        &self,
        name: &str,
        read_only: Option<bool>,
        body: &mut (dyn Read + Send),
    ) -> Result<Value, AdminError> {
        refhir_postgres::validate_tenant_name(name)
            .map_err(|err| AdminError::invalid(err.to_string()))?;
        let started = Instant::now();
        // Before a byte of the archive is asked for, unless a loader that is gone left this one.
        if let Some(taken) = self.shared.get_tenant(name).map_err(Self::admin_error)? {
            if taken.phase != Some(Phase::Loading) || taken.primary_running {
                return Err(Self::name_is_taken(&taken));
            }
        }
        let (manifest, reader) = Reader::open(body).map_err(not_loaded)?;
        let settings = self.settings_to_load(name, read_only, &manifest)?;
        let wanted = serde_json::to_value(&settings).expect("settings json");
        let files = |name: &str, recorded: u64| self.remove_files(name, recorded);
        let tenant = self
            .shared
            .begin_load(name, &wanted, &files)
            .map_err(Self::admin_error)?
            .map_err(|taken| Self::name_is_taken(&taken))?;
        tracing::info!(
            "loading tenant {name} from an archive of `{}`",
            manifest.tenant
        );
        let mut load = Load {
            manager: self,
            persistence: PostgresPersistence::open_loading(
                &self.shared,
                &tenant,
                self.default_share,
            ),
            tenant,
            finished: false,
        };
        let loaded = load.run(&manifest, settings, reader)?;

        let this = self.arc();
        if let Some(entry) = self.entries.lock().expect("entries").get_mut(name) {
            entry.cancelled.store(false, Ordering::SeqCst);
        }
        if let Err(err) = this.ensure_open(name, &loaded.tenant) {
            // It is whole, and nobody has written to it: taken back, the same archive can be sent
            // again once what keeps it from being served is put right.
            this.stop(name, TenantState::Deleted);
            if let Err(err) = refhir_postgres::delete_tenant_with(&self.url, name, &files) {
                tracing::error!("tenant `{name}` was loaded, not opened, and not removed: {err}");
            }
            this.host.remove(name);
            this.entries.lock().expect("entries").remove(name);
            return Err(AdminError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                format!("tenant `{name}` could not be opened, and was not loaded: {err}"),
            ));
        }
        let counts = json!(loaded.counts);
        self.record_admin(
            name,
            "tenant-load",
            "C",
            &json!({
                "tenant": name,
                "archive_of": manifest.tenant,
                "taken_at": manifest.taken_at,
                "loaded": counts,
                "missing_packages": loaded.missing_packages,
            }),
        );
        tracing::info!(
            "loaded tenant {name} in {:.1?}: {counts}",
            started.elapsed()
        );
        let tenant = self
            .shared
            .get_tenant(name)
            .map_err(Self::admin_error)?
            .unwrap_or(loaded.tenant);
        let mut body = self.describe(&tenant);
        if Self::settings_of(&tenant).smart {
            body["smart"] = self.credentials(name);
        }
        body["loaded"] = counts;
        body["missing_packages"] = json!(loaded.missing_packages);
        Ok(body)
    }

    /// The settings a tenant loaded as `name` starts with: the archive's, held to what `create`
    /// holds its request to.
    fn settings_to_load(
        &self,
        name: &str,
        read_only: Option<bool>,
        manifest: &Manifest,
    ) -> Result<TenantSettings, AdminError> {
        let release = release_from_plan(&self.cfg.packages);
        if manifest.fhir_version != self.fhir_version() {
            crate::config::check_stored_release(Some(&manifest.fhir_version), release).map_err(
                |_| {
                    AdminError::invalid(format!(
                        "the archive is of a tenant for FHIR {}, and this host serves FHIR {}",
                        manifest.fhir_version,
                        self.fhir_version()
                    ))
                },
            )?;
        }
        let mut settings: TenantSettings = serde_json::from_value(manifest.settings.clone())
            .map_err(|err| {
                AdminError::invalid(format!("the settings in the archive cannot be read: {err}"))
            })?;
        if let Some(read_only) = read_only {
            settings.read_only = read_only;
        }
        // Where the tenant was reached and who signed its cards are that tenant's, which may be
        // served beside this one.
        let another_has_it = self
            .refuse_taken_address(name, settings.public_url.as_deref())
            .is_err();
        if name != manifest.tenant || another_has_it {
            settings.public_url = None;
            settings.health_cards.issuer = None;
        }
        if settings.smart && !self.login {
            return Err(AdminError::invalid(SMART_NEEDS_LOGIN));
        }
        if let Some(refusal) = crate::open_tenant_refusal(&self.cfg, settings.smart) {
            return Err(AdminError::invalid(refusal));
        }
        settings.limits.validate().map_err(AdminError::invalid)?;
        checked_smart_trust(settings.smart_trust.as_ref())?;
        settings.public_url = checked_public_url(settings.public_url.as_deref())?;
        Ok(settings)
    }

    fn fhir_version(&self) -> &'static str {
        crate::config::fhir_version_for_release(release_from_plan(&self.cfg.packages))
    }

    fn name_is_taken(tenant: &Tenant) -> AdminError {
        if tenant.is_deleted() {
            return Self::name_is_kept(tenant);
        }
        AdminError::new(
            StatusCode::CONFLICT,
            format!("there is a tenant `{}` already", tenant.name),
        )
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}

/// The SHA-256 of the file `document` has in the object store, if it has one.
fn stored_file(document: &ArchivedDocument) -> Option<String> {
    let json = document.json.as_deref()?;
    if document.resource_type != "Binary" || !json.contains(refhir_fhir::OBJECT_EXTENSION) {
        return None;
    }
    refhir_fhir::binary_reference(&serde_json::from_str(json).ok()?)
}

fn stopped(err: ReadError<io::Error>) -> io::Error {
    match err {
        ReadError::Database(err) => io::Error::other(err.to_string()),
        ReadError::Taker(err) => err,
    }
}

fn not_loaded(why: Refused) -> AdminError {
    AdminError::invalid(format!("nothing was loaded: {why}"))
}

fn failed(err: impl std::fmt::Display) -> AdminError {
    AdminError::internal(format!("nothing was loaded: {err}"))
}

/// A tenant that is being loaded. Dropped before it is finished, it is removed.
struct Load<'a> {
    manager: &'a Manager,
    persistence: PostgresPersistence,
    tenant: Tenant,
    finished: bool,
}

struct Loaded {
    tenant: Tenant,
    counts: Counts,
    missing_packages: Vec<String>,
}

impl Drop for Load<'_> {
    fn drop(&mut self) {
        self.persistence.release_writer_lease();
        if self.finished {
            return;
        }
        let name = &self.tenant.name;
        let files = |name: &str, recorded: u64| self.manager.remove_files(name, recorded);
        // The lease was given back on a session that others use, so it may still be seen as held.
        for _ in 0..50 {
            match self.manager.shared.abandon_load(&self.tenant, &files) {
                Ok(()) => return tracing::info!("removed what was loaded of tenant {name}"),
                Err(err) if refhir_postgres::is_busy(&err) => {
                    std::thread::sleep(Duration::from_millis(100));
                }
                Err(err) => {
                    return tracing::warn!(
                        "what was loaded of tenant `{name}` is not removed yet: {err}"
                    )
                }
            }
        }
        tracing::warn!("what was loaded of tenant `{name}` is not removed yet: it is in use");
    }
}

impl Load<'_> {
    fn run<R: Read>(
        &mut self,
        manifest: &Manifest,
        mut settings: TenantSettings,
        reader: Reader<R>,
    ) -> Result<Loaded, AdminError> {
        match self
            .persistence
            .try_acquire_writer_lease()
            .map_err(failed)?
        {
            Lease::Held { .. } => {}
            Lease::Busy => return Err(failed("another process holds the tenant")),
        }
        self.manager
            .shared
            .loading_held(&self.tenant)
            .map_err(failed)?;
        let last =
            archive::version(&manifest.last_version_id, "last_version_id").map_err(not_loaded)?;
        let counts = self.fill(reader, last)?;
        let missing_packages = self.index(manifest, &mut settings)?;
        let settings = serde_json::to_value(&settings).expect("settings json");
        let tenant = self
            .manager
            .shared
            .finish_load(&self.tenant, &settings)
            .map_err(failed)?;
        self.finished = true;
        Ok(Loaded {
            tenant,
            counts,
            missing_packages,
        })
    }

    /// Writes what the archive holds, and returns once its last line has shown it to be whole.
    fn fill<R: Read>(&self, mut reader: Reader<R>, last: u64) -> Result<Counts, AdminError> {
        let cfg = &self.manager.cfg;
        let objects = match &cfg.objects {
            Some(objects) => Some(
                objects
                    .for_tenant(Some(&self.tenant.name))
                    .map_err(failed)?,
            ),
            None => None,
        };
        let mut documents = Documents::new(&self.persistence, last);
        let mut audit: Option<AuditLoad> = None;
        let mut rows: Vec<ChainedRow> = Vec::new();
        loop {
            match reader.next().map_err(not_loaded)? {
                Entry::Document(document) => documents.add(document)?,
                Entry::Object(first) => {
                    let Some(objects) = &objects else {
                        return Err(AdminError::invalid(
                            "nothing was loaded: the archive holds files that belong in an object \
                             store, and this host has none ([objects])",
                        ));
                    };
                    let sha256 = first.sha256.clone();
                    let mut content = reader.object(first);
                    let put = objects.store().put(
                        &objects.binary_key(&sha256),
                        &mut content,
                        "application/octet-stream",
                    );
                    // What is wrong with the archive is why the store was given no more of it.
                    match (content.finish(), put) {
                        (Err(refused), _) => return Err(not_loaded(refused)),
                        (Ok(_), Err(err)) => {
                            return Err(AdminError::new(
                                StatusCode::SERVICE_UNAVAILABLE,
                                format!("nothing was loaded: the object store: {err}"),
                            ))
                        }
                        (Ok(bytes), Ok(())) => self
                            .persistence
                            .write_binary_objects(&[(sha256, bytes)], &[])
                            .map_err(failed)?,
                    }
                }
                Entry::Audit(row) => {
                    rows.push(*row);
                    if rows.len() == AUDIT_ROWS_PER_WRITE {
                        self.write_audit(&mut audit, &mut rows)?;
                    }
                }
                Entry::End(counts) => {
                    documents.finish()?;
                    self.write_audit(&mut audit, &mut rows)?;
                    if let Some(audit) = audit {
                        audit.commit().map_err(failed)?;
                    }
                    let last = timestamp(last).map_err(not_loaded)?;
                    if last > Timestamp::ZERO {
                        self.persistence
                            .advance_published_ts(last)
                            .map_err(failed)?;
                    }
                    return Ok(counts);
                }
            }
        }
    }

    fn write_audit(
        &self,
        audit: &mut Option<AuditLoad>,
        rows: &mut Vec<ChainedRow>,
    ) -> Result<(), AdminError> {
        if rows.is_empty() {
            return Ok(());
        }
        let load = match audit {
            Some(load) => load,
            None => audit.insert(
                self.manager
                    .shared
                    .load_audit(&self.tenant)
                    .map_err(failed)?,
            ),
        };
        load.append(rows).map_err(failed)?;
        rows.clear();
        Ok(())
    }

    /// Installs the packages that can be had and builds every index over what was loaded. Answers
    /// the packages that could not be, which are taken out of `settings` too: the tenant would
    /// not open with them.
    fn index(
        &self,
        manifest: &Manifest,
        settings: &mut TenantSettings,
    ) -> Result<Vec<String>, AdminError> {
        let manager = self.manager;
        let opening = manager.opens.acquire();
        let store: Arc<dyn ConformanceStore> = Arc::new(self.persistence.clone());
        let store = store.as_ref();
        let db = Arc::new(Database::open(Arc::new(self.persistence.clone())).map_err(failed)?);
        let catalog = Arc::new(RwLock::new(Catalog::open(store).map_err(failed)?));
        {
            let mut starting = catalog.write().expect("catalog");
            starting.set_rebuild_in_place(true);
            starting.set_detach_deferred(true);
        }
        crate::install_packages(store, &db, &catalog, &manager.cfg.packages).map_err(failed)?;
        let install = |spec: &String| -> bool {
            let installed = refhir_fhir::check_install(store, spec).and_then(|check| {
                if check.installs {
                    let spec = std::slice::from_ref(spec);
                    crate::install_extra_packages(store, &db, &catalog, spec)?;
                }
                Ok(())
            });
            if let Err(err) = &installed {
                tracing::warn!(
                    "tenant `{}` is loaded without package `{spec}`: {err}",
                    self.tenant.name
                );
            }
            installed.is_ok()
        };
        settings.packages.retain(&install);
        for package in &manifest.packages {
            if !is_in_force(&in_force(store)?, package) {
                install(package);
            }
        }
        let have = in_force(store)?;
        let missing = manifest
            .packages
            .iter()
            .filter(|package| !is_in_force(&have, package))
            .cloned()
            .collect();
        // What follows takes as long as the tenant is large, and others wait to be opened.
        drop(opening);
        refhir_fhir::run_backfills(store, &db, &catalog).map_err(failed)?;
        refhir_fhir::repair_conformance(store, &db, &catalog).map_err(failed)?;
        // A parameter the tenant wrote itself, which the line before put in force.
        refhir_fhir::run_backfills(store, &db, &catalog).map_err(failed)?;
        refhir_fhir::start_text_rows(&db, &catalog, manager.cfg.text_rows, true).map_err(failed)?;
        Ok(missing)
    }
}

/// Whether `have` (`name@version`) holds `package`, or a newer version of it, which replaces it.
fn is_in_force(have: &[String], package: &str) -> bool {
    let split = |package: &str| match package.rsplit_once('@') {
        Some((name, version)) => (name.to_string(), version.to_string()),
        None => (package.to_string(), String::new()),
    };
    let (name, version) = split(package);
    have.iter().map(|have| split(have)).any(|(other, its)| {
        other == name && refhir_persistence::compare_versions(&its, &version).is_ge()
    })
}

fn timestamp(version: u64) -> Result<Timestamp, Refused> {
    Timestamp::from_u64(version).map_err(|_| Refused(format!("`{version}` is not a version id")))
}

/// Writes documents in the order an archive has them: every version of a resource after the other.
/// The newest version of one that is there gets its row in the index of ids, from which every other
/// index is built.
struct Documents<'a> {
    persistence: &'a PostgresPersistence,
    last: u64,
    /// Not written yet: whether it is the newest of its resource shows with the next one.
    held: Option<ArchivedDocument>,
    documents: Vec<DocumentLogEntry>,
    indexes: Vec<PersistenceIndexEntry>,
    bytes: usize,
}

impl<'a> Documents<'a> {
    fn new(persistence: &'a PostgresPersistence, last: u64) -> Self {
        Self {
            persistence,
            last,
            held: None,
            documents: Vec::new(),
            indexes: Vec::new(),
            bytes: 0,
        }
    }

    fn add(&mut self, document: ArchivedDocument) -> Result<(), AdminError> {
        let Some(before) = self.held.replace(document) else {
            return Ok(());
        };
        let next = self.held.as_ref().expect("just put there");
        let newest = before.resource_type != next.resource_type || before.id != next.id;
        self.push(before, newest)
    }

    fn push(&mut self, document: ArchivedDocument, newest: bool) -> Result<(), AdminError> {
        if document.version > self.last {
            return Err(not_loaded(Refused(format!(
                "{}/{} has version {}, newer than the newest the tenant had given out",
                document.resource_type, document.id, document.version
            ))));
        }
        let ts = timestamp(document.version).map_err(not_loaded)?;
        let prev_ts = document
            .previous
            .map(timestamp)
            .transpose()
            .map_err(not_loaded)?;
        let id = DocumentId::new(
            TabletId::new(&document.resource_type),
            document.id.as_bytes(),
        );
        if newest && document.json.is_some() {
            self.indexes.push(PersistenceIndexEntry {
                ts,
                index_id: IndexId::new(format!("{}/by_id", document.resource_type)),
                key: refhir_types::exact_key(&document.id),
                value: Some(id.clone()),
            });
        }
        self.bytes += document.json.as_ref().map_or(0, String::len);
        self.documents.push(DocumentLogEntry {
            ts,
            id,
            value: document.json,
            prev_ts,
        });
        if self.documents.len() >= DOCUMENTS_PER_WRITE || self.bytes >= BYTES_PER_WRITE {
            self.write()?;
        }
        Ok(())
    }

    fn write(&mut self) -> Result<(), AdminError> {
        if self.documents.is_empty() {
            return Ok(());
        }
        self.persistence
            .write(&self.documents, &self.indexes, ConflictStrategy::Error)
            .map_err(failed)?;
        self.documents.clear();
        self.indexes.clear();
        self.bytes = 0;
        Ok(())
    }

    fn finish(mut self) -> Result<(), AdminError> {
        if let Some(held) = self.held.take() {
            self.push(held, true)?;
        }
        self.write()
    }
}
