//! Object storage for `$export` files and large `Binary` content (`[objects]`).
//!
//! [`BlobStore`] is the interface. [`LocalBlobStore`] keeps objects in a directory.
//! [`S3BlobStore`] uses any store that accepts the S3 API with AWS Signature V4.
//!
//! [`Objects`] is one tenant's view of a store. For `Binary`:
//!
//! - Before a commit (see [`refhir_database::BeforeCommit`]), content larger than the inline
//!   limit goes to the store under its SHA-256. The stored `Binary` keeps the hash in an
//!   extension on `data` instead of the content.
//! - The persistence wrapper from [`Objects::wrap`] puts the content back on every read, so
//!   everything above it sees the `Binary` as it was written.
//! - [`Objects::sweep`] deletes the objects that no version of a `Binary` refers to.
//! - The table `binary_objects` has the size of each object in the store, so that what a tenant
//!   keeps there is known without a listing. Its row is written after the upload and before the
//!   commit, and removed when the sweep deletes the object. The sweep also puts the table right
//!   with what it listed, and [`Objects::record_existing`] does so once for the objects that were
//!   there before the table.

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use base64::Engine as _;
use refhir_database::{BeforeCommit, CommitError, Transaction};
use refhir_persistence::{
    ConflictStrategy, DocumentLogEntry, IndexScanEntry, IndexScanRow, Lease, LogFilter,
    PersistError, Persistence, PersistenceGlobalKey, PersistenceIndexEntry, PersistenceReader,
    PoolStats, TimestampRange,
};
use refhir_types::{DocumentId, IndexId, Interval, Order, Timestamp};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::error::FhirError;
use crate::npm::hex;
use crate::s3::{Bucket, S3Client, Settings};

/// The extension on `Binary.data` that holds the SHA-256 (hex) of content kept in the store.
pub const OBJECT_EXTENSION: &str = "https://refhir.dev/StructureDefinition/object-sha256";

/// How a read error from the store starts, so that the server answers it with `503`.
pub const UNAVAILABLE: &str = "object store unavailable";

/// How long a signed URL for `Binary` content works.
pub const BINARY_URL_TTL: Duration = Duration::from_secs(5 * 60);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlobError {
    NotFound,
    Unavailable(String),
}

impl std::fmt::Display for BlobError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BlobError::NotFound => f.write_str("object not found"),
            BlobError::Unavailable(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for BlobError {}

/// The key of an object in the store, prefix included.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct BlobKey(String);

impl BlobKey {
    pub fn new(key: impl Into<String>) -> Self {
        Self(key.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// One object of a listing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listed {
    pub key: String,
    /// Unix seconds.
    pub modified: u64,
    /// The size, if the store gave it.
    pub bytes: Option<u64>,
}

pub trait BlobStore: Send + Sync {
    /// Stores the bytes under `key`. Idempotent.
    fn put(&self, key: &BlobKey, bytes: &mut dyn Read, content_type: &str)
        -> Result<(), BlobError>;
    fn get(&self, key: &BlobKey) -> Result<Box<dyn Read + Send>, BlobError>;
    /// A URL that gives read access for `ttl`, if the store can make one.
    fn signed_url(&self, key: &BlobKey, ttl: Duration) -> Option<String>;
    /// A URL like [`signed_url`](Self::signed_url) whose answer is a download of type
    /// `content_type`, whatever the object was stored as. `None` where the store cannot say so.
    fn signed_download(
        &self,
        _key: &BlobKey,
        _ttl: Duration,
        _content_type: &str,
    ) -> Option<String> {
        None
    }
    /// [`put`](Self::put) of content whose SHA-256 (in hex) the caller has worked out already.
    fn put_hashed(
        &self,
        key: &BlobKey,
        bytes: &[u8],
        content_type: &str,
        _sha256: &str,
    ) -> Result<(), BlobError> {
        self.put(key, &mut &bytes[..], content_type)
    }
    /// Deleting an object that is not there succeeds.
    fn delete(&self, key: &BlobKey) -> Result<(), BlobError>;
    /// Every object whose key starts with `prefix`.
    fn list(&self, prefix: &str) -> Result<Vec<Listed>, BlobError>;
}

/// Objects as files under a directory. A key is a path below it.
#[derive(Debug, Clone)]
pub struct LocalBlobStore {
    root: PathBuf,
}

impl LocalBlobStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    fn path(&self, key: &BlobKey) -> Result<PathBuf, BlobError> {
        let safe = key
            .as_str()
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..");
        if !safe {
            return Err(BlobError::Unavailable(format!(
                "`{}` is not a key for a local store",
                key.as_str()
            )));
        }
        Ok(self.root.join(key.as_str()))
    }
}

fn io_error(err: std::io::Error) -> BlobError {
    if err.kind() == std::io::ErrorKind::NotFound {
        BlobError::NotFound
    } else {
        BlobError::Unavailable(err.to_string())
    }
}

impl BlobStore for LocalBlobStore {
    fn put(
        &self,
        key: &BlobKey,
        bytes: &mut dyn Read,
        _content_type: &str,
    ) -> Result<(), BlobError> {
        let path = self.path(key)?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(io_error)?;
        }
        // Written whole beside the target, then moved into place.
        let part = path.with_extension(format!("{}.part", uuid::Uuid::new_v4()));
        let written = (|| {
            let mut file = std::fs::File::create(&part)?;
            std::io::copy(bytes, &mut file)?;
            file.sync_all()?;
            std::fs::rename(&part, &path)
        })();
        if written.is_err() {
            let _ = std::fs::remove_file(&part);
        }
        written.map_err(io_error)
    }

    fn get(&self, key: &BlobKey) -> Result<Box<dyn Read + Send>, BlobError> {
        let file = std::fs::File::open(self.path(key)?).map_err(io_error)?;
        Ok(Box::new(file))
    }

    fn signed_url(&self, _key: &BlobKey, _ttl: Duration) -> Option<String> {
        None
    }

    fn delete(&self, key: &BlobKey) -> Result<(), BlobError> {
        match std::fs::remove_file(self.path(key)?) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(io_error(err)),
        }
    }

    fn list(&self, prefix: &str) -> Result<Vec<Listed>, BlobError> {
        let mut listed = Vec::new();
        let mut dirs = vec![self.root.clone()];
        while let Some(dir) = dirs.pop() {
            let entries = match std::fs::read_dir(&dir) {
                Ok(entries) => entries,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) => return Err(io_error(err)),
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let Ok(meta) = entry.metadata() else {
                    continue;
                };
                if meta.is_dir() {
                    dirs.push(path);
                    continue;
                }
                let Some(key) = relative_key(&self.root, &path) else {
                    continue;
                };
                if !key.starts_with(prefix) || key.ends_with(".part") {
                    continue;
                }
                let modified = meta
                    .modified()
                    .ok()
                    .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                    .map_or(0, |elapsed| elapsed.as_secs());
                listed.push(Listed {
                    key,
                    modified,
                    bytes: Some(meta.len()),
                });
            }
        }
        listed.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(listed)
    }
}

fn relative_key(root: &Path, path: &Path) -> Option<String> {
    let relative = path.strip_prefix(root).ok()?;
    let parts: Option<Vec<&str>> = relative.iter().map(|part| part.to_str()).collect();
    Some(parts?.join("/"))
}

/// Objects in a bucket of any S3-compatible store.
pub struct S3BlobStore {
    client: S3Client,
    part_size: usize,
}

/// The size of each part of a multipart upload. S3 needs at least 5 MiB for every part but the
/// last.
pub const PART_SIZE: usize = 8 * 1024 * 1024;

impl S3BlobStore {
    /// A store for `bucket`. The endpoint and the region come from `REFHIR_S3_ENDPOINT` and
    /// `REFHIR_S3_REGION`, then from these arguments, then from the `AWS_*` names. The keys come
    /// only from the environment.
    pub fn from_env(
        bucket: &str,
        endpoint: Option<&str>,
        region: Option<&str>,
    ) -> Result<Self, FhirError> {
        let settings = Settings::resolve(&|name| std::env::var(name).ok(), endpoint, region)?;
        Ok(Self::with_settings(bucket, settings))
    }

    pub(crate) fn with_settings(bucket: &str, settings: Settings) -> Self {
        Self {
            client: S3Client::new(Bucket::new(bucket, settings)),
            part_size: PART_SIZE,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_part_size(mut self, size: usize) -> Self {
        self.part_size = size;
        self
    }
}

/// Reads up to `size` bytes, fewer only at the end.
fn read_chunk(reader: &mut dyn Read, size: usize) -> Result<Vec<u8>, BlobError> {
    let mut chunk = Vec::with_capacity(size.min(1 << 20));
    reader
        .take(size as u64)
        .read_to_end(&mut chunk)
        .map_err(|err| BlobError::Unavailable(format!("reading the content: {err}")))?;
    Ok(chunk)
}

impl BlobStore for S3BlobStore {
    fn put(
        &self,
        key: &BlobKey,
        bytes: &mut dyn Read,
        content_type: &str,
    ) -> Result<(), BlobError> {
        let first = read_chunk(bytes, self.part_size)?;
        if first.len() < self.part_size {
            return self.client.put_object(key.as_str(), &first, content_type);
        }
        let size = self.part_size;
        let mut next = || {
            let chunk = read_chunk(bytes, size)?;
            Ok((!chunk.is_empty()).then_some(chunk))
        };
        self.client
            .put_parts(key.as_str(), content_type, first, &mut next)
    }

    fn get(&self, key: &BlobKey) -> Result<Box<dyn Read + Send>, BlobError> {
        let reader = self.client.get_object(key.as_str())?;
        Ok(Box::new(reader))
    }

    fn signed_url(&self, key: &BlobKey, ttl: Duration) -> Option<String> {
        self.client.presign_get(key.as_str(), ttl)
    }

    fn signed_download(&self, key: &BlobKey, ttl: Duration, content_type: &str) -> Option<String> {
        self.client
            .presign_download(key.as_str(), ttl, content_type)
    }

    fn put_hashed(
        &self,
        key: &BlobKey,
        bytes: &[u8],
        content_type: &str,
        sha256: &str,
    ) -> Result<(), BlobError> {
        if bytes.len() >= self.part_size {
            return self.put(key, &mut &bytes[..], content_type);
        }
        self.client
            .put_object_hashed(key.as_str(), bytes, content_type, sha256)
    }

    fn delete(&self, key: &BlobKey) -> Result<(), BlobError> {
        self.client.delete_object(key.as_str())
    }

    fn list(&self, prefix: &str) -> Result<Vec<Listed>, BlobError> {
        self.client.list_objects(prefix)
    }
}

/// Which writes are between their upload and their commit, so the sweep leaves their objects.
#[derive(Default)]
struct Gate {
    in_flight: HashMap<String, usize>,
    /// While a sweep runs: every key a write put since it started, or had in flight then.
    seen: Option<HashSet<String>>,
}

impl Gate {
    /// Whether a write put `key` since the listing began, or is putting it.
    fn busy(&self, key: &str) -> bool {
        self.in_flight.contains_key(key)
            || self.seen.as_ref().is_some_and(|seen| seen.contains(key))
    }
}

/// How a tenant uses its store (`[objects]`).
#[derive(Debug, Clone)]
pub struct ObjectsOptions {
    /// Put before each key. `{tenant}` in it becomes the tenant's name.
    pub prefix: String,
    /// `Binary` content larger than this many bytes goes to the store.
    pub binary_inline_limit: usize,
    /// Whether a read of a `Binary`'s file is sent to a signed URL when the store can make one.
    pub redirect: bool,
    /// How often the primary deletes orphaned `Binary` objects, and how old one must be first.
    /// `None` runs no sweep.
    pub sweep: Option<(Duration, Duration)>,
}

impl Default for ObjectsOptions {
    fn default() -> Self {
        Self {
            prefix: "{tenant}/".into(),
            binary_inline_limit: 256 * 1024,
            redirect: true,
            sweep: Some((Duration::from_secs(24 * 3_600), Duration::from_secs(3_600))),
        }
    }
}

/// One tenant's objects in a store.
pub struct Objects {
    store: Arc<dyn BlobStore>,
    /// Ends with `/`, or is empty.
    prefix: String,
    inline_limit: usize,
    redirect: bool,
    sweep: Option<(Duration, Duration)>,
    gate: Mutex<Gate>,
    /// Held by whoever goes through a listing, since `Gate::seen` is for one at a time.
    listing: Mutex<()>,
    /// The persistence under the wrapper: what the sweep reads, with no content put back, and
    /// what holds `binary_objects`.
    raw: OnceLock<Arc<dyn Persistence>>,
}

impl std::fmt::Debug for Objects {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Objects")
            .field("prefix", &self.prefix)
            .field("inline_limit", &self.inline_limit)
            .finish()
    }
}

/// How many objects of a removed tenant are deleted at the same time.
const REMOVALS_AT_ONCE: usize = 16;

/// What a sweep found and did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Swept {
    pub listed: usize,
    pub referenced: usize,
    pub deleted: usize,
}

impl Objects {
    pub fn new(store: Arc<dyn BlobStore>, options: &ObjectsOptions, tenant: &str) -> Self {
        let mut prefix = options.prefix.replace("{tenant}", tenant);
        if !prefix.is_empty() && !prefix.ends_with('/') {
            prefix.push('/');
        }
        Self {
            store,
            prefix,
            inline_limit: options.binary_inline_limit,
            redirect: options.redirect,
            sweep: options.sweep,
            gate: Mutex::new(Gate::default()),
            listing: Mutex::new(()),
            raw: OnceLock::new(),
        }
    }

    /// How often to sweep, and the grace period, if the sweep runs.
    pub fn sweep_schedule(&self) -> Option<(Duration, Duration)> {
        self.sweep
    }

    pub fn store(&self) -> &Arc<dyn BlobStore> {
        &self.store
    }

    pub fn prefix(&self) -> &str {
        &self.prefix
    }

    /// Whether a read of a `Binary`'s file is sent to a signed URL when the store can make one.
    pub fn redirects(&self) -> bool {
        self.redirect
    }

    pub fn binary_key(&self, sha256: &str) -> BlobKey {
        BlobKey(format!("{}binary/{sha256}", self.prefix))
    }

    pub fn export_key(&self, file: &str) -> BlobKey {
        BlobKey(format!("{}export/{file}", self.prefix))
    }

    /// Wraps `inner` so that every read of a `Binary` gets its content back from the store.
    pub fn wrap(self: &Arc<Self>, inner: Arc<dyn Persistence>) -> Arc<dyn Persistence> {
        let _ = self.raw.set(inner.clone());
        let direct = ObjectsReader {
            inner: inner.clone(),
            objects: self.clone(),
        };
        Arc::new(ObjectsPersistence { inner, direct })
    }

    /// Stores the file at `path` under `key`.
    pub fn put_file(
        &self,
        key: &BlobKey,
        path: &Path,
        content_type: &str,
    ) -> Result<(), BlobError> {
        let mut file = std::fs::File::open(path).map_err(io_error)?;
        self.store.put(key, &mut file, content_type)
    }

    /// Deletes the export files older than `age`.
    pub fn remove_old_exports(&self, age: Duration) -> Result<usize, BlobError> {
        let now = unix_now();
        let mut removed = 0;
        for listed in self.store.list(&format!("{}export/", self.prefix))? {
            if now.saturating_sub(listed.modified) > age.as_secs() {
                self.store.delete(&BlobKey(listed.key))?;
                removed += 1;
            }
        }
        Ok(removed)
    }

    /// Deletes every object of the tenant, `Binary` content and export files, and returns how many
    /// there were. For a tenant that is being removed: nothing may be writing to it.
    pub fn remove_all(&self) -> Result<usize, BlobError> {
        let mut keys = Vec::new();
        for kind in ["binary/", "export/"] {
            keys.extend(self.store.list(&format!("{}{kind}", self.prefix))?);
        }
        // A request for each, several at a time: a tenant can have a great many.
        let next = AtomicUsize::new(0);
        let work = || {
            while let Some(object) = keys.get(next.fetch_add(1, Ordering::Relaxed)) {
                self.store.delete(&BlobKey(object.key.clone()))?;
            }
            Ok(())
        };
        std::thread::scope(|scope| {
            let workers: Vec<_> = (0..REMOVALS_AT_ONCE.min(keys.len()))
                .map(|_| scope.spawn(work))
                .collect();
            workers
                .into_iter()
                .try_for_each(|worker| worker.join().expect("removing objects"))
        })?;
        Ok(keys.len())
    }

    /// `Binary` content over this many bytes goes to the store.
    pub fn inline_limit(&self) -> usize {
        self.inline_limit
    }

    /// Moves the content of each `Binary` that `tx` writes and that is larger than the inline
    /// limit to the store. The guard keeps the sweep away from the new objects until it drops.
    fn offload(&self, tx: &mut Transaction) -> Result<InFlight<'_>, CommitError> {
        let mut flight = InFlight {
            objects: self,
            keys: Vec::new(),
        };
        let mut raw = RAW_BINARY.with(|slot| slot.borrow().clone());
        for value in tx.documents_mut("Binary") {
            // Base64 is longer than the bytes, so short data is no large content.
            let data_len = value
                .get("data")
                .and_then(Value::as_str)
                .map_or(0, str::len);
            if raw.is_none() && data_len <= self.inline_limit && !has_reference(value) {
                continue;
            }
            // Only the server sets the extension: every copy a client sent is removed.
            strip_references(value);
            let sent = match value.get("data") {
                None => raw.take(),
                Some(_) => None,
            };
            let decoded;
            let content: &[u8] = match &sent {
                Some(sent) => (**sent).as_ref(),
                None => {
                    decoded = match value.get("data").and_then(Value::as_str) {
                        Some(data) => decode(data).map_err(|_| {
                            CommitError::Invalid("Binary.data is not base64".into())
                        })?,
                        None => Vec::new(),
                    };
                    &decoded
                }
            };
            if content.len() <= self.inline_limit {
                if sent.is_some() && !content.is_empty() {
                    if let Some(object) = value.as_object_mut() {
                        object.insert(
                            "data".into(),
                            json!(base64::engine::general_purpose::STANDARD.encode(content)),
                        );
                    }
                }
                continue;
            }
            let sha256 = hex(&Sha256::digest(content));
            let key = self.binary_key(&sha256);
            flight.enter(&key);
            let content_type = value
                .get("contentType")
                .and_then(Value::as_str)
                .unwrap_or("application/octet-stream")
                .to_string();
            self.store
                .put_hashed(&key, content, &content_type, &sha256)
                .map_err(|err| {
                    tracing::error!(key = key.as_str(), error = %err, "could not store Binary content");
                    CommitError::Unavailable(format!(
                        "{UNAVAILABLE}: the Binary content could not be stored"
                    ))
                })?;
            // Before the commit, so that no version refers to an object that is not counted. If
            // the commit fails, the object is still there, and counted, until the sweep.
            self.database()
                .and_then(|raw| {
                    raw.write_binary_objects(&[(sha256.clone(), content.len() as u64)], &[])
                })
                .map_err(|err| CommitError::Persist(err.to_string()))?;
            set_reference(value, &sha256);
        }
        Ok(flight)
    }

    /// The `Binary` in `text` with its content back in `data`, or `None` when it holds no
    /// reference.
    fn rehydrate(&self, text: &str) -> Result<Option<String>, PersistError> {
        let unavailable = |what: String| PersistError::Definite(format!("{UNAVAILABLE}: {what}"));
        let mut value: Value = serde_json::from_str(text)
            .map_err(|err| PersistError::Definite(format!("Binary json: {err}")))?;
        let Some(sha256) = take_reference(&mut value) else {
            return Ok(None);
        };
        let key = self.binary_key(&sha256);
        let mut content = Vec::new();
        self.store
            .get(&key)
            .and_then(|mut reader| {
                reader
                    .read_to_end(&mut content)
                    .map_err(|err| BlobError::Unavailable(err.to_string()))
            })
            .map_err(|err| {
                tracing::error!(key = key.as_str(), error = %err, "could not read Binary content");
                unavailable("the Binary content could not be read".to_string())
            })?;
        if let Some(object) = value.as_object_mut() {
            object.insert(
                "data".into(),
                json!(base64::engine::general_purpose::STANDARD.encode(&content)),
            );
        }
        serde_json::to_string(&value)
            .map(Some)
            .map_err(|err| PersistError::Definite(format!("Binary json: {err}")))
    }

    fn rehydrate_entry(&self, entry: &mut DocumentLogEntry) -> Result<(), PersistError> {
        match entry.value.as_mut() {
            Some(text) => self.rehydrate_text(&entry.id, text),
            None => Ok(()),
        }
    }

    /// [`rehydrate_text`](Self::rehydrate_text), or on failure the document without its content
    /// and without the reference.
    fn rehydrate_or_omit(&self, id: &DocumentId, text: &mut String) {
        let Err(err) = self.rehydrate_text(id, text) else {
            return;
        };
        tracing::warn!(id = %id.id_str().unwrap_or(""), error = %err, "Binary content left out of a read");
        if let Ok(mut value) = serde_json::from_str::<Value>(text) {
            strip_references(&mut value);
            if let Ok(stripped) = serde_json::to_string(&value) {
                *text = stripped;
            }
        }
    }

    fn rehydrate_text(&self, id: &DocumentId, text: &mut String) -> Result<(), PersistError> {
        if references_only() || id.tablet.as_str() != "Binary" || !text.contains(OBJECT_EXTENSION) {
            return Ok(());
        }
        let budget = CONTENT_BUDGET.get();
        if budget == Some(0) {
            leave_out_content(text);
            return Ok(());
        }
        if let Some(whole) = self.rehydrate(text)? {
            if let Some(left) = budget {
                CONTENT_BUDGET.set(Some(left.saturating_sub(whole.len() as u64)));
            }
            *text = whole;
        }
        Ok(())
    }

    fn database(&self) -> Result<&Arc<dyn Persistence>, PersistError> {
        self.raw
            .get()
            .ok_or_else(|| PersistError::Definite("objects are not attached to a database".into()))
    }

    /// Deletes each `Binary` object older than `grace` that no version of any `Binary` refers
    /// to, and makes `binary_objects` hold what is left. Run it on the primary only.
    pub fn sweep(&self, grace: Duration) -> Result<Swept, FhirError> {
        self.with_listing(|raw, listed| self.sweep_listed(raw, listed, grace))
    }

    /// Makes `binary_objects` hold every object that is in the store, unless that was done
    /// before: for content that was stored before the table was. Deletes nothing. Run it on the
    /// primary only.
    pub fn record_existing(&self) -> Result<(), FhirError> {
        let done = self
            .database()?
            .get_persistence_global(PersistenceGlobalKey::ObjectsRecorded)?;
        if done.is_some() {
            return Ok(());
        }
        self.with_listing(|raw, listed| self.record_listed(raw, &listed))
    }

    /// Runs `body` with the `Binary` objects in the store. While it runs, the gate notes each
    /// object that a write puts, since the listing may lack it.
    fn with_listing<T>(
        &self,
        body: impl FnOnce(&dyn Persistence, Vec<Listed>) -> Result<T, FhirError>,
    ) -> Result<T, FhirError> {
        let raw = self.database()?;
        let _one = self
            .listing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        {
            let mut gate = self.gate.lock().expect("objects gate");
            let seen = gate.in_flight.keys().cloned().collect();
            gate.seen = Some(seen);
        }
        let result = self
            .store
            .list(&format!("{}binary/", self.prefix))
            .map_err(store_error)
            .and_then(|listed| body(raw.as_ref(), listed));
        self.gate.lock().expect("objects gate").seen = None;
        result
    }

    /// Makes `binary_objects` hold `listed`, the objects in the store, and no others.
    fn record_listed(&self, raw: &dyn Persistence, listed: &[Listed]) -> Result<(), FhirError> {
        let prefix = self.binary_key("");
        let kept: HashMap<&str, Option<u64>> = listed
            .iter()
            .filter_map(|object| {
                let sha256 = object.key.strip_prefix(prefix.as_str())?;
                is_sha256(sha256).then_some((sha256, object.bytes))
            })
            .collect();
        let recorded: HashMap<String, u64> = raw.load_binary_objects()?.into_iter().collect();
        let missing: Vec<(String, u64)> = kept
            .iter()
            .filter_map(|(sha256, bytes)| {
                let bytes = (*bytes)?;
                (recorded.get(*sha256) != Some(&bytes)).then(|| (sha256.to_string(), bytes))
            })
            .collect();
        raw.write_binary_objects(&missing, &[])?;
        let gone: Vec<String> = recorded
            .into_keys()
            .filter(|sha256| !kept.contains_key(sha256.as_str()))
            .collect();
        if !gone.is_empty() {
            // Under the gate, so no write can put one of these between the check and the removal.
            let gate = self.gate.lock().expect("objects gate");
            let gone: Vec<String> = gone
                .into_iter()
                .filter(|sha256| !gate.busy(self.binary_key(sha256).as_str()))
                .collect();
            raw.write_binary_objects(&[], &gone)?;
        }
        let key = PersistenceGlobalKey::ObjectsRecorded;
        if raw.get_persistence_global(key)?.is_none() {
            raw.write_persistence_global(key, &json!(true))?;
        }
        Ok(())
    }

    fn sweep_listed(
        &self,
        raw: &dyn Persistence,
        mut listed: Vec<Listed>,
        grace: Duration,
    ) -> Result<Swept, FhirError> {
        let cutoff = unix_now().saturating_sub(grace.as_secs());
        let mut swept = Swept {
            listed: listed.len(),
            ..Swept::default()
        };
        if !listed.iter().any(|object| object.modified < cutoff) {
            self.record_listed(raw, &listed)?;
            return Ok(swept);
        }
        // Read after the listing: an object listed as old that a commit refers to by now is kept.
        let referenced = self.referenced(raw)?;
        swept.referenced = referenced.len();
        let mut deleted = HashSet::new();
        for object in listed.iter().filter(|object| object.modified < cutoff) {
            let Some(sha256) = object.key.rsplit('/').next() else {
                continue;
            };
            if referenced.contains(sha256) {
                continue;
            }
            // Under the gate, so no write can put this key between the check and the delete.
            let gate = self.gate.lock().expect("objects gate");
            if gate.busy(&object.key) {
                continue;
            }
            self.store
                .delete(&BlobKey(object.key.clone()))
                .map_err(store_error)?;
            raw.write_binary_objects(&[], &[sha256.to_string()])?;
            drop(gate);
            deleted.insert(object.key.clone());
        }
        swept.deleted = deleted.len();
        listed.retain(|object| !deleted.contains(&object.key));
        self.record_listed(raw, &listed)?;
        Ok(swept)
    }

    /// The hash of every object any version of any `Binary` refers to.
    fn referenced(&self, reader: &dyn Persistence) -> Result<HashSet<String>, FhirError> {
        let end = reader
            .max_ts()?
            .unwrap_or(Timestamp::ZERO)
            .succ()
            .map_err(|_| FhirError::Storage("timestamp overflow".into()))?;
        let mut referenced = HashSet::new();
        let mut start = Timestamp::ZERO;
        while start < end {
            let stop = Timestamp::from_u64(start.as_u64().saturating_add(SWEEP_SLICE))
                .map_or(end, |next| next.min(end));
            let rows = reader.load_documents(
                TimestampRange {
                    start_inclusive: start,
                    end_exclusive: stop,
                },
                Order::Asc,
            )?;
            for row in rows {
                if row.id.tablet.as_str() != "Binary" {
                    continue;
                }
                let Some(text) = row
                    .value
                    .as_deref()
                    .filter(|text| text.contains(OBJECT_EXTENSION))
                else {
                    continue;
                };
                if let Ok(mut value) = serde_json::from_str::<Value>(text) {
                    if let Some(sha256) = take_reference(&mut value) {
                        referenced.insert(sha256);
                    }
                }
            }
            start = stop;
        }
        Ok(referenced)
    }
}

/// How many timestamps the sweep reads at once.
const SWEEP_SLICE: u64 = 4_096;

/// The keys a commit put, held from before the upload until the commit is persisted.
struct InFlight<'a> {
    objects: &'a Objects,
    keys: Vec<String>,
}

impl InFlight<'_> {
    fn enter(&mut self, key: &BlobKey) {
        let mut gate = self.objects.gate.lock().expect("objects gate");
        *gate.in_flight.entry(key.0.clone()).or_default() += 1;
        if let Some(seen) = gate.seen.as_mut() {
            seen.insert(key.0.clone());
        }
        self.keys.push(key.0.clone());
    }
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        if self.keys.is_empty() {
            return;
        }
        let mut gate = self.objects.gate.lock().expect("objects gate");
        for key in &self.keys {
            if let Some(count) = gate.in_flight.get_mut(key) {
                *count -= 1;
                if *count == 0 {
                    gate.in_flight.remove(key);
                }
            }
        }
    }
}

/// The hook a database runs before each commit.
pub struct OffloadBinaries(pub Arc<Objects>);

impl BeforeCommit for OffloadBinaries {
    fn before_commit(&self, tx: &mut Transaction) -> Result<Box<dyn Send + '_>, CommitError> {
        Ok(Box::new(self.0.offload(tx)?))
    }
}

/// The detail goes to the log: it names the store's endpoint, bucket, and keys.
fn store_error(err: BlobError) -> FhirError {
    tracing::error!(error = %err, "object store request failed");
    FhirError::Storage(UNAVAILABLE.to_string())
}

fn is_sha256(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// What the validator accepts: whitespace anywhere, and padding or none.
fn decode(data: &str) -> Result<Vec<u8>, base64::DecodeError> {
    const LENIENT: base64::engine::GeneralPurpose = base64::engine::GeneralPurpose::new(
        &base64::alphabet::STANDARD,
        base64::engine::GeneralPurposeConfig::new()
            .with_decode_padding_mode(base64::engine::DecodePaddingMode::Indifferent)
            .with_decode_allow_trailing_bits(true),
    );
    if data.bytes().any(|byte| byte.is_ascii_whitespace()) {
        let compact: String = data.chars().filter(|c| !c.is_ascii_whitespace()).collect();
        LENIENT.decode(compact)
    } else {
        LENIENT.decode(data)
    }
}

/// Replaces `data` with the extension that names `sha256`.
fn set_reference(value: &mut Value, sha256: &str) {
    let Some(object) = value.as_object_mut() else {
        return;
    };
    object.remove("data");
    let element = object.entry("_data").or_insert_with(|| json!({}));
    if !element.is_object() {
        *element = json!({});
    }
    let extensions = element
        .as_object_mut()
        .expect("an object")
        .entry("extension")
        .or_insert_with(|| json!([]));
    if !extensions.is_array() {
        *extensions = json!([]);
    }
    extensions
        .as_array_mut()
        .expect("an array")
        .push(json!({"url": OBJECT_EXTENSION, "valueString": sha256}));
}

/// Whether `_data` holds the extension.
fn has_reference(value: &Value) -> bool {
    value
        .pointer("/_data/extension")
        .and_then(Value::as_array)
        .is_some_and(|extensions| {
            extensions
                .iter()
                .any(|item| item.get("url").and_then(Value::as_str) == Some(OBJECT_EXTENSION))
        })
}

/// Removes the extension from `_data` and returns the hash it named.
fn take_reference(value: &mut Value) -> Option<String> {
    strip_references(value).1
}

/// Removes every copy of the extension from `_data`. Says whether there was one, and the hash
/// the last one named: the server adds its own after whatever else is there.
fn strip_references(value: &mut Value) -> (bool, Option<String>) {
    let Some(object) = value.as_object_mut() else {
        return (false, None);
    };
    let Some(element) = object.get_mut("_data").and_then(Value::as_object_mut) else {
        return (false, None);
    };
    let Some(extensions) = element.get_mut("extension").and_then(Value::as_array_mut) else {
        return (false, None);
    };
    let mut found = false;
    let mut hash = None;
    extensions.retain(|item| {
        if item.get("url").and_then(Value::as_str) != Some(OBJECT_EXTENSION) {
            return true;
        }
        found = true;
        hash = item
            .get("valueString")
            .and_then(Value::as_str)
            .filter(|hash| is_sha256(hash))
            .map(str::to_string);
        false
    });
    if extensions.is_empty() {
        element.remove("extension");
    }
    if element.is_empty() {
        object.remove("_data");
    }
    (found, hash)
}

/// The SHA-256 a stored `Binary` names, if its content is in the store.
pub fn binary_reference(value: &Value) -> Option<String> {
    take_reference(&mut value.clone())
}

thread_local! {
    static REFERENCES_ONLY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static CONTENT_BUDGET: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

/// The bytes of a `Binary` a client sent as its content alone, for [`with_raw_binary`].
pub type RawBinary = Arc<dyn AsRef<[u8]> + Send + Sync>;

thread_local! {
    static RAW_BINARY: std::cell::RefCell<Option<RawBinary>> = const { std::cell::RefCell::new(None) };
}

/// Runs `body`, whose commit writes one `Binary` with no `data`, with `content` as that
/// `Binary`'s content. The commit puts it in the store, or in `data` when it is under the inline
/// limit, so it is never encoded as base64 and decoded again on its way there.
pub fn with_raw_binary<T>(content: RawBinary, body: impl FnOnce() -> T) -> T {
    struct Restore(Option<RawBinary>);
    impl Drop for Restore {
        fn drop(&mut self) {
            let previous = self.0.take();
            RAW_BINARY.with(|slot| *slot.borrow_mut() = previous);
        }
    }
    let _restore = Restore(RAW_BINARY.with(|slot| slot.replace(Some(content))));
    body()
}

/// Runs `body` with at most about `bytes` of `Binary` content read from the store, or less when
/// an outer call allows less. A `Binary` read after that has no `data`, and is tagged
/// `SUBSETTED`: it is read again by its id.
pub fn with_content_budget<T>(bytes: u64, body: impl FnOnce() -> T) -> T {
    struct Restore(Option<u64>);
    impl Drop for Restore {
        fn drop(&mut self) {
            CONTENT_BUDGET.set(self.0);
        }
    }
    let outer = CONTENT_BUDGET.get();
    let _restore =
        Restore(CONTENT_BUDGET.replace(Some(outer.map_or(bytes, |left| left.min(bytes)))));
    body()
}

/// `text` without its content reference, and tagged `SUBSETTED`.
fn leave_out_content(text: &mut String) {
    let Ok(mut value) = serde_json::from_str::<Value>(text) else {
        return;
    };
    strip_references(&mut value);
    if let Some(object) = value.as_object_mut() {
        let meta = object.entry("meta").or_insert_with(|| json!({}));
        if let Some(meta) = meta.as_object_mut() {
            crate::deidentify::add_coding(meta, "tag", "SUBSETTED", "subsetted");
        }
    }
    if let Ok(left) = serde_json::to_string(&value) {
        *text = left;
    }
}

fn references_only() -> bool {
    REFERENCES_ONLY.get()
}

/// Runs `body` with reads that leave a `Binary`'s content in the store: a `Binary` read in it
/// carries the reference instead of `data`. For a read that redirects to a signed URL.
pub fn with_object_references<T>(body: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            REFERENCES_ONLY.set(self.0);
        }
    }
    let _restore = Restore(REFERENCES_ONLY.replace(true));
    body()
}

/// A persistence whose reads put `Binary` content back from the store. Every other call goes
/// to the inner persistence unchanged.
///
/// It forwards every method of both traits, the ones with a default too: a method left out
/// would use the default instead of the inner persistence's own.
struct ObjectsPersistence {
    inner: Arc<dyn Persistence>,
    /// The inner persistence's own reads, wrapped.
    direct: ObjectsReader,
}

struct ObjectsReader {
    inner: Arc<dyn PersistenceReader>,
    objects: Arc<Objects>,
}

impl ObjectsReader {
    fn entries(
        &self,
        mut entries: Vec<DocumentLogEntry>,
    ) -> Result<Vec<DocumentLogEntry>, PersistError> {
        for entry in &mut entries {
            self.objects.rehydrate_entry(entry)?;
        }
        Ok(entries)
    }

    /// A scan of the log: delivery, the change feed, replication. Content that cannot be fetched
    /// leaves its row without `data`, so that one missing object does not stop the scan.
    fn scanned(&self, mut entries: Vec<DocumentLogEntry>) -> Vec<DocumentLogEntry> {
        for entry in &mut entries {
            if let Some(text) = entry.value.as_mut() {
                self.objects.rehydrate_or_omit(&entry.id, text);
            }
        }
        entries
    }

    fn entry(
        &self,
        entry: Option<DocumentLogEntry>,
    ) -> Result<Option<DocumentLogEntry>, PersistError> {
        entry
            .map(|mut entry| {
                self.objects.rehydrate_entry(&mut entry)?;
                Ok(entry)
            })
            .transpose()
    }

    fn rows(&self, mut rows: Vec<IndexScanRow>) -> Result<Vec<IndexScanRow>, PersistError> {
        for row in &mut rows {
            let document = &mut row.document;
            self.objects
                .rehydrate_text(&document.id, &mut document.value)?;
        }
        Ok(rows)
    }
}

impl PersistenceReader for ObjectsReader {
    fn load_documents(
        &self,
        range: TimestampRange,
        order: Order,
    ) -> Result<Vec<DocumentLogEntry>, PersistError> {
        Ok(self.scanned(self.inner.load_documents(range, order)?))
    }

    fn latest_document(
        &self,
        id: &DocumentId,
        snapshot: Timestamp,
    ) -> Result<Option<DocumentLogEntry>, PersistError> {
        self.entry(self.inner.latest_document(id, snapshot)?)
    }

    fn latest_documents(
        &self,
        ids: &[DocumentId],
        snapshot: Timestamp,
    ) -> Result<Vec<Option<DocumentLogEntry>>, PersistError> {
        self.inner
            .latest_documents(ids, snapshot)?
            .into_iter()
            .map(|entry| self.entry(entry))
            .collect()
    }

    fn previous_revision(
        &self,
        id: &DocumentId,
        at: Timestamp,
    ) -> Result<Option<DocumentLogEntry>, PersistError> {
        self.entry(self.inner.previous_revision(id, at)?)
    }

    fn exact_revision(
        &self,
        id: &DocumentId,
        ts: Timestamp,
    ) -> Result<Option<DocumentLogEntry>, PersistError> {
        self.entry(self.inner.exact_revision(id, ts)?)
    }

    fn document_history(
        &self,
        id: &DocumentId,
        snapshot: Timestamp,
    ) -> Result<Vec<DocumentLogEntry>, PersistError> {
        self.entries(self.inner.document_history(id, snapshot)?)
    }

    fn document_history_page(
        &self,
        id: &DocumentId,
        snapshot: Timestamp,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<DocumentLogEntry>, PersistError> {
        self.entries(
            self.inner
                .document_history_page(id, snapshot, offset, limit)?,
        )
    }

    fn load_documents_page(
        &self,
        range: TimestampRange,
        filter: LogFilter<'_>,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<DocumentLogEntry>, PersistError> {
        self.entries(
            self.inner
                .load_documents_page(range, filter, offset, limit)?,
        )
    }

    fn index_scan(
        &self,
        index_id: &IndexId,
        read_timestamp: Timestamp,
        interval: &Interval,
        order: Order,
    ) -> Result<Vec<IndexScanRow>, PersistError> {
        self.rows(
            self.inner
                .index_scan(index_id, read_timestamp, interval, order)?,
        )
    }

    fn index_scan_ranges(
        &self,
        index_id: &IndexId,
        read_timestamp: Timestamp,
        intervals: &[Interval],
    ) -> Result<Vec<Vec<IndexScanRow>>, PersistError> {
        self.inner
            .index_scan_ranges(index_id, read_timestamp, intervals)?
            .into_iter()
            .map(|rows| self.rows(rows))
            .collect()
    }

    fn index_scan_page(
        &self,
        index_id: &IndexId,
        read_timestamp: Timestamp,
        interval: &Interval,
        limit: usize,
    ) -> Result<Option<Vec<IndexScanRow>>, PersistError> {
        self.inner
            .index_scan_page(index_id, read_timestamp, interval, limit)?
            .map(|rows| self.rows(rows))
            .transpose()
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
        self.inner.load_index_writes(range)
    }
}

impl PersistenceReader for ObjectsPersistence {
    fn load_documents(
        &self,
        range: TimestampRange,
        order: Order,
    ) -> Result<Vec<DocumentLogEntry>, PersistError> {
        self.direct.load_documents(range, order)
    }

    fn latest_document(
        &self,
        id: &DocumentId,
        snapshot: Timestamp,
    ) -> Result<Option<DocumentLogEntry>, PersistError> {
        self.direct.latest_document(id, snapshot)
    }

    fn latest_documents(
        &self,
        ids: &[DocumentId],
        snapshot: Timestamp,
    ) -> Result<Vec<Option<DocumentLogEntry>>, PersistError> {
        self.direct.latest_documents(ids, snapshot)
    }

    fn previous_revision(
        &self,
        id: &DocumentId,
        at: Timestamp,
    ) -> Result<Option<DocumentLogEntry>, PersistError> {
        self.direct.previous_revision(id, at)
    }

    fn exact_revision(
        &self,
        id: &DocumentId,
        ts: Timestamp,
    ) -> Result<Option<DocumentLogEntry>, PersistError> {
        self.direct.exact_revision(id, ts)
    }

    fn document_history(
        &self,
        id: &DocumentId,
        snapshot: Timestamp,
    ) -> Result<Vec<DocumentLogEntry>, PersistError> {
        self.direct.document_history(id, snapshot)
    }

    fn document_history_page(
        &self,
        id: &DocumentId,
        snapshot: Timestamp,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<DocumentLogEntry>, PersistError> {
        self.direct
            .document_history_page(id, snapshot, offset, limit)
    }

    fn load_documents_page(
        &self,
        range: TimestampRange,
        filter: LogFilter<'_>,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<DocumentLogEntry>, PersistError> {
        self.direct
            .load_documents_page(range, filter, offset, limit)
    }

    fn index_scan(
        &self,
        index_id: &IndexId,
        read_timestamp: Timestamp,
        interval: &Interval,
        order: Order,
    ) -> Result<Vec<IndexScanRow>, PersistError> {
        self.direct
            .index_scan(index_id, read_timestamp, interval, order)
    }

    fn index_scan_ranges(
        &self,
        index_id: &IndexId,
        read_timestamp: Timestamp,
        intervals: &[Interval],
    ) -> Result<Vec<Vec<IndexScanRow>>, PersistError> {
        self.direct
            .index_scan_ranges(index_id, read_timestamp, intervals)
    }

    fn index_scan_page(
        &self,
        index_id: &IndexId,
        read_timestamp: Timestamp,
        interval: &Interval,
        limit: usize,
    ) -> Result<Option<Vec<IndexScanRow>>, PersistError> {
        self.direct
            .index_scan_page(index_id, read_timestamp, interval, limit)
    }

    fn ranges_per_statement(&self) -> usize {
        self.direct.ranges_per_statement()
    }

    fn index_sizes(
        &self,
        read_timestamp: Timestamp,
        ranges: &[(IndexId, Interval)],
        limit: usize,
    ) -> Result<Vec<usize>, PersistError> {
        self.direct.index_sizes(read_timestamp, ranges, limit)
    }

    fn index_scan_ids(
        &self,
        index_id: &IndexId,
        read_timestamp: Timestamp,
        interval: &Interval,
        order: Order,
        limit: Option<usize>,
    ) -> Result<Vec<IndexScanEntry>, PersistError> {
        self.direct
            .index_scan_ids(index_id, read_timestamp, interval, order, limit)
    }

    fn index_scan_ids_counted(
        &self,
        index_id: &IndexId,
        read_timestamp: Timestamp,
        interval: &Interval,
        limit: usize,
    ) -> Result<Option<(Vec<IndexScanEntry>, usize)>, PersistError> {
        self.direct
            .index_scan_ids_counted(index_id, read_timestamp, interval, limit)
    }

    fn get_persistence_global(
        &self,
        key: PersistenceGlobalKey,
    ) -> Result<Option<Value>, PersistError> {
        self.direct.get_persistence_global(key)
    }

    fn max_ts(&self) -> Result<Option<Timestamp>, PersistError> {
        self.direct.max_ts()
    }

    fn load_index_writes(
        &self,
        range: TimestampRange,
    ) -> Result<Vec<PersistenceIndexEntry>, PersistError> {
        self.direct.load_index_writes(range)
    }
}

impl Persistence for ObjectsPersistence {
    fn is_fresh(&self) -> bool {
        self.inner.is_fresh()
    }

    fn try_acquire_writer_lease(&self) -> Result<Lease, PersistError> {
        self.inner.try_acquire_writer_lease()
    }

    fn advance_published_ts(&self, ts: Timestamp) -> Result<(), PersistError> {
        self.inner.advance_published_ts(ts)
    }

    fn pool_stats(&self) -> Option<PoolStats> {
        self.inner.pool_stats()
    }

    fn max_concurrent_writes(&self) -> usize {
        self.inner.max_concurrent_writes()
    }

    fn caches_reads(&self) -> bool {
        false
    }

    fn wait_for_publish(&self, timeout: Duration) -> bool {
        self.inner.wait_for_publish(timeout)
    }

    fn publishes_notifications(&self) -> bool {
        self.inner.publishes_notifications()
    }

    fn set_announcing(&self, on: bool) {
        self.inner.set_announcing(on)
    }

    fn reader(&self) -> Arc<dyn PersistenceReader> {
        Arc::new(ObjectsReader {
            inner: self.inner.reader(),
            objects: self.direct.objects.clone(),
        })
    }

    fn write(
        &self,
        documents: &[DocumentLogEntry],
        indexes: &[PersistenceIndexEntry],
        conflict_strategy: ConflictStrategy,
    ) -> Result<(), PersistError> {
        self.inner.write(documents, indexes, conflict_strategy)
    }

    fn write_persistence_global(
        &self,
        key: PersistenceGlobalKey,
        value: &serde_json::Value,
    ) -> Result<(), PersistError> {
        self.inner.write_persistence_global(key, value)
    }

    fn has_documents(&self) -> Result<bool, PersistError> {
        self.inner.has_documents()
    }

    fn begin_bulk_load(&self) -> Result<(), PersistError> {
        self.inner.begin_bulk_load()
    }

    fn write_bulk(
        &self,
        documents: &[DocumentLogEntry],
        indexes: &[PersistenceIndexEntry],
    ) -> Result<(), PersistError> {
        self.inner.write_bulk(documents, indexes)
    }

    fn reveal_bulk_rows(&self, index_ids: Option<&[IndexId]>) -> Result<(), PersistError> {
        self.inner.reveal_bulk_rows(index_ids)
    }

    fn end_bulk_load(&self) -> Result<(), PersistError> {
        self.inner.end_bulk_load()
    }

    fn discard_after(&self, ts: Timestamp) -> Result<(), PersistError> {
        self.inner.discard_after(ts)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake_s3::FakeS3;

    fn scratch(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("refhir-objects-{name}-{}", uuid::Uuid::new_v4()))
    }

    fn read_all(store: &dyn BlobStore, key: &BlobKey) -> Vec<u8> {
        let mut bytes = Vec::new();
        store.get(key).unwrap().read_to_end(&mut bytes).unwrap();
        bytes
    }

    #[test]
    fn a_local_store_keeps_objects_as_files() {
        let root = scratch("local");
        let store = LocalBlobStore::new(&root);
        let key = BlobKey::new("t/binary/abc");
        store.put(&key, &mut &b"hello"[..], "text/plain").unwrap();
        assert_eq!(read_all(&store, &key), b"hello");
        store.put(&key, &mut &b"again"[..], "text/plain").unwrap();
        assert_eq!(read_all(&store, &key), b"again");
        assert_eq!(store.signed_url(&key, BINARY_URL_TTL), None);
        let listed = store.list("t/binary/").unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].bytes, Some(5));
        assert_eq!(listed[0].key, "t/binary/abc");
        assert!(store.list("u/").unwrap().is_empty());
        store.delete(&key).unwrap();
        store.delete(&key).unwrap();
        assert!(matches!(store.get(&key), Err(BlobError::NotFound)));
        assert!(store.put(&BlobKey::new("../x"), &mut &b""[..], "").is_err());
        assert!(store.get(&BlobKey::new("t//x")).is_err());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_removed_tenants_objects_all_go_and_no_others() {
        let fake = FakeS3::start();
        fake.set_page_size(7);
        for at in 0..40 {
            fake.insert(&format!("acme/binary/{at}"), b"x");
        }
        fake.insert("acme/export/job.ndjson", b"x");
        let kept = ["acme-2/binary/1", "acme/notes.txt", "other/binary/1"];
        for key in kept {
            fake.insert(key, b"x");
        }
        let store = Arc::new(fake.store());
        let objects = Objects::new(store, &ObjectsOptions::default(), "acme");
        fake.set_down(true);
        assert!(objects.remove_all().is_err());
        fake.set_down(false);
        assert_eq!(objects.remove_all(), Ok(41));
        assert_eq!(fake.keys(), kept);
        assert_eq!(objects.remove_all(), Ok(0));
    }

    #[test]
    fn an_s3_store_puts_gets_lists_and_deletes() {
        let fake = FakeS3::start();
        let store = fake.store();
        let key = BlobKey::new("t/binary/one");
        store.put(&key, &mut &b"small"[..], "text/plain").unwrap();
        assert_eq!(fake.object("t/binary/one").as_deref(), Some(&b"small"[..]));
        assert_eq!(read_all(&store, &key), b"small");
        assert!(matches!(
            store.get(&BlobKey::new("t/binary/none")),
            Err(BlobError::NotFound)
        ));
        fake.set_page_size(2);
        for name in ["a", "b", "c", "d", "e"] {
            fake.insert(&format!("t/export/{name}"), name.as_bytes());
        }
        let listed = store.list("t/export/").unwrap();
        assert!(listed.iter().all(|object| object.bytes == Some(1)));
        let listed: Vec<String> = listed.into_iter().map(|object| object.key).collect();
        assert_eq!(
            listed,
            [
                "t/export/a",
                "t/export/b",
                "t/export/c",
                "t/export/d",
                "t/export/e"
            ]
        );
        store.delete(&key).unwrap();
        store.delete(&key).unwrap();
        assert_eq!(fake.object("t/binary/one"), None);
    }

    #[test]
    fn every_copy_of_a_client_sent_reference_is_removed() {
        let forged = "a".repeat(64);
        let mut value = json!({"resourceType": "Binary", "contentType": "text/plain"});
        set_reference(&mut value, &forged);
        set_reference(&mut value, &forged);
        let extensions = value["_data"]["extension"].as_array().unwrap().len();
        assert_eq!(extensions, 2);
        assert_eq!(strip_references(&mut value), (true, Some(forged)));
        assert_eq!(value.get("_data"), None, "{value}");
        assert_eq!(binary_reference(&value), None);
    }

    #[test]
    fn a_large_object_goes_up_in_parts() {
        let fake = FakeS3::start();
        let store = fake.store().with_part_size(4);
        let key = BlobKey::new("t/export/big.ndjson");
        store
            .put(&key, &mut &b"0123456789"[..], "application/fhir+ndjson")
            .unwrap();
        assert_eq!(
            fake.object(key.as_str()).as_deref(),
            Some(&b"0123456789"[..])
        );
        let log = fake.log();
        assert!(
            log.iter().any(|line| line.ends_with("?uploads=")),
            "{log:?}"
        );
        assert_eq!(
            log.iter()
                .filter(|line| line.contains("partNumber="))
                .count(),
            3,
            "{log:?}"
        );
        // Exactly one part's size is still one upload of one part.
        let exact = BlobKey::new("t/export/exact");
        store.put(&exact, &mut &b"abcd"[..], "text/plain").unwrap();
        assert_eq!(fake.object(exact.as_str()).as_deref(), Some(&b"abcd"[..]));
    }

    #[test]
    fn a_failed_upload_is_aborted_and_reported() {
        let fake = FakeS3::start();
        fake.set_down(true);
        let store = fake.store();
        let err = store
            .put(&BlobKey::new("t/x"), &mut &b"x"[..], "text/plain")
            .unwrap_err();
        assert!(
            matches!(&err, BlobError::Unavailable(text) if text.contains("503")),
            "{err}"
        );
        // Each failed request is sent three times in all.
        assert_eq!(fake.log().len(), 3);
    }

    #[test]
    fn an_s3_store_signs_urls() {
        let fake = FakeS3::start();
        let store = fake.store();
        let key = BlobKey::new("t/binary/one");
        store.put(&key, &mut &b"signed"[..], "text/plain").unwrap();
        let url = store.signed_url(&key, Duration::from_secs(300)).unwrap();
        assert!(
            url.starts_with(&format!("{}/refhir/t/binary/one?", fake.endpoint)),
            "{url}"
        );
        assert!(url.contains("X-Amz-Expires=300"), "{url}");
        let body = ureq::get(&url).call().unwrap().into_string().unwrap();
        assert_eq!(body, "signed");
    }

    fn objects(fake: &FakeS3, limit: usize) -> Objects {
        Objects::new(
            Arc::new(fake.store()),
            &ObjectsOptions {
                binary_inline_limit: limit,
                ..ObjectsOptions::default()
            },
            "acme",
        )
    }

    #[test]
    fn keys_carry_the_tenant() {
        let fake = FakeS3::start();
        let objects = objects(&fake, 4);
        assert_eq!(objects.binary_key("ab").as_str(), "acme/binary/ab");
        assert_eq!(
            objects.export_key("j.ndjson").as_str(),
            "acme/export/j.ndjson"
        );
        let flat = Objects::new(
            Arc::new(fake.store()),
            &ObjectsOptions {
                prefix: "fhir".into(),
                ..ObjectsOptions::default()
            },
            "acme",
        );
        assert_eq!(flat.binary_key("ab").as_str(), "fhir/binary/ab");
    }

    #[test]
    fn a_reference_replaces_data_and_comes_back_out() {
        let mut value =
            json!({"resourceType": "Binary", "contentType": "text/plain", "data": "aGk="});
        let hash = "a".repeat(64);
        set_reference(&mut value, &hash);
        assert_eq!(value.get("data"), None);
        assert_eq!(binary_reference(&value), Some(hash.clone()));
        assert_eq!(take_reference(&mut value), Some(hash));
        assert_eq!(
            value,
            json!({"resourceType": "Binary", "contentType": "text/plain"})
        );
        // A value that is not a hash names nothing.
        let mut odd =
            json!({"_data": {"extension": [{"url": OBJECT_EXTENSION, "valueString": "../x"}]}});
        assert_eq!(take_reference(&mut odd), None);
    }

    #[test]
    fn content_is_put_back_and_a_missing_object_is_unavailable() {
        let fake = FakeS3::start();
        let objects = objects(&fake, 4);
        let content = b"hello, world";
        let hash = hex(&Sha256::digest(content));
        fake.insert(&format!("acme/binary/{hash}"), content);
        let mut value = json!({"resourceType": "Binary", "id": "b", "contentType": "text/plain"});
        set_reference(&mut value, &hash);
        let whole = objects.rehydrate(&value.to_string()).unwrap().unwrap();
        let whole: Value = serde_json::from_str(&whole).unwrap();
        assert_eq!(
            whole["data"],
            base64::engine::general_purpose::STANDARD.encode(content)
        );
        assert_eq!(whole.get("_data"), None);
        let mut gone = json!({"resourceType": "Binary"});
        set_reference(&mut gone, &"0".repeat(64));
        let err = objects
            .rehydrate(&gone.to_string())
            .unwrap_err()
            .to_string();
        assert!(err.starts_with(UNAVAILABLE), "{err}");
        assert!(matches!(
            FhirError::from(objects.rehydrate(&gone.to_string()).unwrap_err()),
            FhirError::Unavailable(_)
        ));
    }

    #[test]
    fn the_wrapper_passes_the_persistence_conformance_checks() {
        use refhir_persistence::conformance;
        let fake = FakeS3::start();
        let objects = Arc::new(objects(&fake, 4));
        let wrapped = objects.wrap(Arc::new(
            refhir_sqlite::SqlitePersistence::open_in_memory().unwrap(),
        ));
        let p = wrapped.as_ref();
        conformance::exercise(p);
        conformance::exercise_index_scan_ids(p);
        conformance::exercise_index_sizes(p);
        conformance::exercise_index_scan_ranges(p);
        conformance::exercise_index_scan_page(p);
        conformance::exercise_older_snapshots(p);
        conformance::exercise_index_scan_ids_counted(p);

        let at = Timestamp::from_u64(1_000_000).unwrap();
        let counted = p
            .index_scan_ids_counted(&IndexId::new("scan_ids/by_name"), at, &Interval::all(), 10)
            .unwrap();
        assert!(counted.is_some(), "the counted scan reaches SQLite");
        let counted = p
            .reader()
            .index_scan_ids_counted(&IndexId::new("scan_ids/by_name"), at, &Interval::all(), 10)
            .unwrap();
        assert!(
            counted.is_some(),
            "the reader's counted scan reaches SQLite"
        );

        let before = p.max_ts().unwrap().unwrap();
        let stub = json!({"resourceType": "Binary", "id": "gone",
            "_data": {"extension": [{"url": OBJECT_EXTENSION, "valueString": "c".repeat(64)}]}});
        let after = before.succ().unwrap();
        p.write(
            &[DocumentLogEntry {
                ts: after,
                id: DocumentId::new(refhir_types::TabletId::new("Binary"), b"gone"),
                value: Some(stub.to_string()),
                prev_ts: None,
            }],
            &[],
            ConflictStrategy::Error,
        )
        .unwrap();
        fake.set_down(true);
        assert!(p.has_documents().unwrap(), "answered without the store");
        fake.set_down(false);
        p.discard_after(before).unwrap();
        let range = TimestampRange {
            start_inclusive: after,
            end_exclusive: after.succ().unwrap(),
        };
        assert!(p.load_documents(range, Order::Asc).unwrap().is_empty());

        p.write_feed_checkpoints(&[("subscriptions/a".into(), at)], &[])
            .unwrap();
        assert_eq!(
            p.load_feed_checkpoints("subscriptions/").unwrap(),
            [("subscriptions/a".to_string(), at)]
        );
    }

    #[test]
    fn the_sweep_leaves_objects_whose_commit_is_still_on_its_way() {
        let fake = FakeS3::start();
        let objects = Arc::new(objects(&fake, 4));
        let persistence = Arc::new(refhir_sqlite::SqlitePersistence::open_in_memory().unwrap());
        let _wrapped = objects.wrap(persistence);
        let key = objects.binary_key(&"b".repeat(64));
        fake.insert(key.as_str(), b"on its way");
        fake.age(key.as_str(), 7_200);
        let grace = Duration::from_secs(3_600);
        {
            let mut flight = InFlight {
                objects: &objects,
                keys: Vec::new(),
            };
            flight.enter(&key);
            let swept = objects.sweep(grace).unwrap();
            assert_eq!(swept.deleted, 0);
            assert!(fake.object(key.as_str()).is_some());
        }
        let swept = objects.sweep(grace).unwrap();
        assert_eq!((swept.listed, swept.deleted), (1, 1));
        assert!(fake.keys().is_empty());
    }

    #[test]
    fn a_write_during_a_sweep_keeps_its_row() {
        let fake = FakeS3::start();
        let objects = Arc::new(objects(&fake, 4));
        let raw = Arc::new(refhir_sqlite::SqlitePersistence::open_in_memory().unwrap());
        let _wrapped = objects.wrap(raw.clone());
        let (arriving, gone) = ("d".repeat(64), "e".repeat(64));
        raw.write_binary_objects(&[(arriving.clone(), 5), (gone, 6)], &[])
            .unwrap();
        // The listing has neither: one was put after it, the other is not in the store.
        objects
            .with_listing(|raw, listed| {
                assert!(listed.is_empty());
                let mut flight = InFlight {
                    objects: &objects,
                    keys: Vec::new(),
                };
                flight.enter(&objects.binary_key(&arriving));
                drop(flight);
                objects.record_listed(raw, &listed)
            })
            .unwrap();
        assert_eq!(raw.load_binary_objects().unwrap(), [(arriving, 5)]);
    }

    #[test]
    fn a_write_during_a_sweep_keeps_its_object() {
        let fake = FakeS3::start();
        let objects = Arc::new(objects(&fake, 4));
        let key = objects.binary_key(&"c".repeat(64));
        objects.gate.lock().unwrap().seen = Some(HashSet::new());
        let mut flight = InFlight {
            objects: &objects,
            keys: Vec::new(),
        };
        flight.enter(&key);
        drop(flight);
        let gate = objects.gate.lock().unwrap();
        assert!(gate.in_flight.is_empty());
        assert!(gate.seen.as_ref().unwrap().contains(key.as_str()));
    }

    /// Every operation against a real S3-compatible store. It runs only when
    /// `REFHIR_TEST_S3_ENDPOINT` and `REFHIR_TEST_S3_BUCKET` are set, with the keys in
    /// `REFHIR_S3_ACCESS_KEY_ID` and `REFHIR_S3_SECRET_ACCESS_KEY`. See docs/development.md.
    #[test]
    fn a_real_store_accepts_every_operation() {
        let (Ok(endpoint), Ok(bucket)) = (
            std::env::var("REFHIR_TEST_S3_ENDPOINT"),
            std::env::var("REFHIR_TEST_S3_BUCKET"),
        ) else {
            eprintln!("skipped: REFHIR_TEST_S3_ENDPOINT and REFHIR_TEST_S3_BUCKET are not set");
            return;
        };
        let region = std::env::var("REFHIR_TEST_S3_REGION").unwrap_or_else(|_| "us-east-1".into());
        let store = S3BlobStore::from_env(&bucket, Some(&endpoint), Some(&region)).unwrap();
        let prefix = format!("refhir-test-{}/", uuid::Uuid::new_v4());
        let small = BlobKey::new(format!("{prefix}binary/small"));
        store
            .put(&small, &mut &b"small object"[..], "text/plain")
            .unwrap();
        assert_eq!(read_all(&store, &small), b"small object");
        let url = store.signed_url(&small, Duration::from_secs(60)).unwrap();
        let fetched = ureq::get(&url).call().unwrap().into_string().unwrap();
        assert_eq!(fetched, "small object");
        // Two whole parts and one byte: a multipart upload with parts of the real size.
        let big: Vec<u8> = (0..2 * PART_SIZE + 1)
            .map(|index| (index % 251) as u8)
            .collect();
        let large = BlobKey::new(format!("{prefix}export/large.ndjson"));
        store
            .put(&large, &mut big.as_slice(), "application/fhir+ndjson")
            .unwrap();
        assert_eq!(read_all(&store, &large), big);
        let mut listed: Vec<String> = store
            .list(&prefix)
            .unwrap()
            .into_iter()
            .map(|object| object.key)
            .collect();
        listed.sort();
        assert_eq!(listed, [small.as_str(), large.as_str()]);
        store.delete(&small).unwrap();
        store.delete(&large).unwrap();
        store.delete(&large).unwrap();
        assert!(matches!(store.get(&small), Err(BlobError::NotFound)));
        assert!(store.list(&prefix).unwrap().is_empty());
    }
}
