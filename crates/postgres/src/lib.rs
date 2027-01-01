//! Postgres `Persistence` implementation.
//!
//! It implements the same `Persistence` trait as SQLite. The schema is the versioned
//! migrations in `migrations/` (see `docs/migrations.md`).
//! SQLite stays the default for local runs.

use std::sync::Arc;

use postgres::fallible_iterator::FallibleIterator;
use postgres::types::ToSql;
use postgres::{Client, NoTls, Row, Transaction};
use refhir_persistence::{
    document_from_parts, index_target, spread_rows, ConflictStrategy, DocumentLogEntry,
    IndexScanEntry, IndexScanRow, LatestDocument, Lease, LiveEntries, LogFilter, PersistError,
    Persistence, PersistenceGlobalKey, PersistenceIndexEntry, PersistenceReader, Pool, PoolStats,
    TimestampRange,
};
use refhir_types::{DocumentId, IndexId, Interval, Order, TabletId, Timestamp};

mod announce;
mod archive;
mod bulk;
mod disk;
mod lease;
mod listen;
mod migrate;
mod overlay;
mod scope;
mod shared;
mod tenant;
#[doc(hidden)]
pub mod test_support;
mod tls;

pub use archive::{ArchivedDocument, AuditLoad, ReadError, TenantSnapshot};
pub use disk::DiskUsage;
pub use listen::Subscription;
pub use migrate::{apply_migrations, migration_report};
use scope::Scope;
use serde_json::Value as JsonValue;
use shared::Connections;
pub use shared::{SharedConnections, SharedOptions};
pub use tenant::{
    create_tenant, create_tenant_with, delete_tenant, delete_tenant_with, get_tenant,
    holds_tenants, is_busy, keep_deleted_tenant, list_tenants, purge_due_tenants, restore_tenant,
    soft_delete_tenant, validate_tenant_name, Created, Keep, Phase, RemoveFiles, Tenant,
    WARM_TENANT,
};

pub(crate) struct Inner {
    pub(crate) client: Conn,
    /// The statements of `index_scan_ranges`, prepared once for this connection and kept, by their
    /// text. A statement with dozens of alternatives is slow to plan, so one that is sent as text
    /// each time is planned each time; a prepared one is planned for a few of its first runs and
    /// then not at all.
    ranges: std::collections::HashMap<String, postgres::Statement>,
    /// The other statements this connection runs often (the writes of a commit, a document read by
    /// id), prepared once and kept by their text. A statement sent as text is parsed and planned
    /// each time and costs a round trip more than a prepared one.
    statements: std::collections::HashMap<String, postgres::Statement>,
    /// The tenant this connection has told the database it serves (`refhir.tenant`), if any. A
    /// connection of a pool that several tenants share serves whichever tenant checked it out
    /// last, and says so again only when that changes.
    pub(crate) tenant: Option<i32>,
}

impl Inner {
    pub(crate) fn new(client: Conn) -> Self {
        Self {
            client,
            ranges: std::collections::HashMap::new(),
            statements: std::collections::HashMap::new(),
            tenant: None,
        }
    }

    /// `sql` prepared on this connection: the one prepared before, or a new one, kept. Tenants share
    /// the texts that bind the tenant. The others have a text for each, so the kept ones are bounded.
    pub(crate) fn prepared(&mut self, sql: &str) -> Result<postgres::Statement, PersistError> {
        if let Some(statement) = self.statements.get(sql) {
            return Ok(statement.clone());
        }
        let statement = self.client.prepare(sql).map_err(definite)?;
        if self.statements.len() >= MAX_PREPARED_STATEMENTS {
            self.statements.clear();
        }
        self.statements.insert(sql.to_string(), statement.clone());
        Ok(statement)
    }

    /// A connection that already serves `scope`.
    pub(crate) fn serving(client: Conn, scope: Scope) -> Self {
        let mut inner = Self::new(client);
        if let Scope::Tenant(id) = scope {
            inner.tenant = Some(id);
        }
        inner
    }
}

/// A connection that is closed on a thread of its own.
///
/// Dropping a `postgres::Client` blocks on the connection's runtime, which Tokio refuses on a
/// thread that belongs to another runtime. A pooled connection can be dropped from one (a
/// broken one on its way out, or the pool at shutdown), so the drop is handed to a plain
/// thread. It dereferences to `Client`, so callers use it as one.
pub(crate) struct Conn(Option<Client>);

impl Conn {
    pub(crate) fn new(client: Client) -> Self {
        Self(Some(client))
    }
}

impl std::ops::Deref for Conn {
    type Target = Client;
    fn deref(&self) -> &Client {
        self.0.as_ref().expect("connection")
    }
}

impl std::ops::DerefMut for Conn {
    fn deref_mut(&mut self) -> &mut Client {
        self.0.as_mut().expect("connection")
    }
}

impl Drop for Conn {
    fn drop(&mut self) {
        if let Some(client) = self.0.take() {
            // Not joined: closing waits on the network, and nothing depends on it finishing.
            let _ = std::thread::Builder::new()
                .name("refhir-pg-close".into())
                .spawn(move || drop(client));
        }
    }
}

/// How `connect_with` opens the database.
#[derive(Clone, Debug)]
pub struct ConnectOptions {
    /// Most connections the pool opens. One behaves like the old single connection.
    pub pool_size: usize,
    /// Apply pending schema migrations. A process that only reads sets this to false and waits
    /// for the writer to have migrated the database, so it never runs DDL.
    pub create_schema: bool,
    /// The tenant this process serves, in a database with the shared tenant layout. `None` is a
    /// database in the classic layout, where the process owns every row. The two do not mix: a
    /// tenant needs a database made by [`create_tenant`], and without one the database must not
    /// have been.
    pub tenant: Option<String>,
    /// The least time between two announcements that the writer published, to the replicas
    /// listening for them (see [`announce`]). `None` is the layout's own choice: a tenant
    /// announces at most every [`TENANT_ANNOUNCE_INTERVAL`], and a database in the classic layout
    /// announces every publish. `Some(Duration::ZERO)` announces every publish.
    pub announce_interval: Option<std::time::Duration>,
}

/// How often a tenant's primary announces a publish. Postgres makes every transaction that
/// announces queue on one lock for the whole cluster, so many busy tenants must not announce each
/// of their commits; this bounds a tenant to a few dozen announcements a second, and a replica
/// hears of a commit at most this much later than it would have (the first after a quiet spell is
/// not delayed at all).
pub const TENANT_ANNOUNCE_INTERVAL: std::time::Duration = std::time::Duration::from_millis(20);

impl Default for ConnectOptions {
    fn default() -> Self {
        Self {
            pool_size: 1,
            create_schema: true,
            tenant: None,
            announce_interval: None,
        }
    }
}

/// Run `f` where the synchronous `postgres` client can run.
///
/// That client drives its own tokio runtime and blocks on it for every call, which tokio refuses
/// from a thread that is already inside a runtime ("Cannot start a runtime from within a
/// runtime"). The server is async, and its handlers reach these tables directly. On a
/// multi-thread runtime `block_in_place` leaves the runtime for the call, with no new thread. On
/// a current-thread runtime the call is made on a short-lived thread of its own and the caller
/// waits for it, as it would wait for the database anyway. Anywhere else it is called in place.
pub(crate) fn off_runtime<T: Send>(f: impl FnOnce() -> T + Send) -> T {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return f();
    };
    if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread {
        return tokio::task::block_in_place(f);
    }
    std::thread::scope(|scope| match scope.spawn(f).join() {
        Ok(value) => value,
        Err(panic) => std::panic::resume_unwind(panic),
    })
}

#[derive(Clone)]
pub struct PostgresPersistence {
    inner: Arc<Connections>,
    /// How a reader hears the writer's "published" notice: on a connection of its own, so a
    /// reader waiting on it never holds one of the pool's connections, or through the one that
    /// listens for every tenant of the process.
    listener: Arc<Listener>,
    /// Held across the multi-statement conformance writes. A single connection used to make
    /// them run one at a time; with a pool they would interleave, and two installs could
    /// both pass a check before either inserts.
    gate: Arc<std::sync::Mutex<()>>,
    lease: Arc<lease::LeaseState>,
    url: Arc<str>,
    /// Which tenant's rows this reads and writes, or the whole database's (classic).
    scope: Scope,
    /// Decides which publishes are announced to listening replicas, and announces the rest.
    announcer: Arc<announce::Announcer>,
    /// Whether the database's row-level security binds this process's role, so that it cannot see
    /// another tenant's rows whatever it asks. False for the classic layout, and for a role that
    /// bypasses row-level security (a superuser, or one with BYPASSRLS).
    row_security: bool,
    /// For a reader of what every tenant shares: the expansions a catalog made for one tenant holds
    /// beyond the shared copy's, which the catalog reads from here. Empty for any other.
    overlay: Arc<std::collections::HashMap<(i64, String), String>>,
    /// The connection the storage measurements run on, outside the pool and the tenant's share.
    measurer: Measurer,
    /// The held index rows of a bulk load, while one runs.
    bulk: Arc<std::sync::Mutex<Option<bulk::Held>>>,
    /// A hot standby that serves the reader and the published watermark. Every write, and the
    /// LISTEN for publishes, stays on `url`.
    read: Option<Arc<PostgresPersistence>>,
}

/// See the `measurer` field of [`PostgresPersistence`]. Opened when first needed.
pub(crate) type Measurer = Arc<std::sync::Mutex<Option<Inner>>>;

impl PostgresPersistence {
    pub fn connect(url: &str) -> Result<Self, PersistError> {
        Self::connect_with(url, &ConnectOptions::default())
    }

    pub fn connect_with(url: &str, options: &ConnectOptions) -> Result<Self, PersistError> {
        off_runtime(|| {
            let mut client = Conn::new(connect_client(url)?);
            let scope = open_layout(&mut client, options)?;
            prepare_pooled(&mut client, scope)?;
            let row_security = check_row_security(&mut client, scope);
            let owned: Arc<str> = Arc::from(url);
            let factory_url = owned.clone();
            let interval = options.announce_interval.unwrap_or(match scope {
                Scope::Tenant(_) => TENANT_ANNOUNCE_INTERVAL,
                Scope::Classic => std::time::Duration::ZERO,
            });
            let announcer = announce::Announcer::new(interval, scope.channel(), owned.clone());
            let pool = Pool::new(
                options.pool_size,
                vec![Inner::serving(client, scope)],
                move || {
                    connect_pooled(&factory_url, scope)
                        .map(|client| Inner::serving(Conn::new(client), scope))
                },
                |inner: &Inner| !inner.client.is_closed(),
            );
            pool.set_timeout(refhir_persistence::checkout_timeout());
            Ok(Self {
                inner: Arc::new(Connections::own(pool, scope)),
                listener: Arc::new(Listener::Own(Box::new(std::sync::Mutex::new(None)))),
                gate: Arc::new(std::sync::Mutex::new(())),
                lease: Arc::new(lease::LeaseState::new(scope)),
                url: owned,
                scope,
                announcer,
                row_security,
                overlay: Arc::default(),
                measurer: Measurer::default(),
                bulk: Arc::default(),
                read: None,
            })
        })
    }

    /// Tenant `name` of a database that many tenants share, served through `shared`: up to
    /// `share` of its pool's connections at once, its lease on the shared session, and its
    /// announcements on the shared line. The tenant must exist and must not be deleted.
    pub fn open_tenant(
        shared: &Arc<SharedConnections>,
        name: &str,
        share: usize,
    ) -> Result<Self, PersistError> {
        // The warm-up tenant is opened as any is, and is the only one with a name that is reserved.
        tenant::validate_name_syntax(name)?;
        let id = shared.with_registry(|client| {
            tenant::tenant_id(client, name)?
                .ok_or_else(|| definite(format!("tenant `{name}` does not exist in this database")))
        })?;
        Ok(Self::open_scope(shared, Scope::Tenant(id), share))
    }

    fn open_scope(shared: &Arc<SharedConnections>, scope: Scope, share: usize) -> Self {
        let announcer = announce::Announcer::with_line(
            TENANT_ANNOUNCE_INTERVAL,
            scope.channel(),
            shared.url.clone(),
            Some(shared.announce.clone()),
        );
        Self {
            inner: Arc::new(Connections::shared(shared.pool.clone(), scope, share)),
            listener: Arc::new(Listener::Shared(shared.listen.subscribe(scope.channel()))),
            gate: Arc::new(std::sync::Mutex::new(())),
            lease: Arc::new(lease::LeaseState::on_hub(scope, shared.lease.clone())),
            url: shared.url.clone(),
            scope,
            announcer,
            row_security: shared.row_security,
            overlay: Arc::default(),
            measurer: shared.measurer.clone(),
            bulk: Arc::default(),
            read: None,
        }
    }

    /// Reads documents, indexes, and the published watermark from the hot standby at `url`.
    /// The standby replays the watermark after the rows it covers, so it never names rows that
    /// the standby does not have.
    pub fn with_read_url(
        mut self,
        url: &str,
        options: &ConnectOptions,
    ) -> Result<Self, PersistError> {
        let options = ConnectOptions {
            create_schema: false,
            ..options.clone()
        };
        let read = Self::connect_with(url, &options)?;
        if read.scope != self.scope {
            return Err(definite(
                "the read URL serves another database: its tenant has another id",
            ));
        }
        self.read = Some(Arc::new(read));
        Ok(self)
    }

    /// Changes the `share` a tenant was opened with ([`PostgresPersistence::open_tenant`]) while
    /// it is open. A higher one lets requests that wait for a connection go on at once; a lower one
    /// takes no connection away, and holds as those in use come back. Does nothing for a
    /// persistence with a pool of its own.
    pub fn set_connection_share(&self, share: usize) {
        self.inner.set_share(share);
    }
}

/// Rows up to which [`PostgresPersistence::storage_usage`] adds up every row's size.
pub const EXACT_SIZE_ROWS: u64 = 20_000;

/// Rows of `binary_objects` that one statement writes.
const OBJECTS_PER_WRITE: usize = 10_000;

/// What [`PostgresPersistence::storage_usage`] measured.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StorageUsage {
    /// Rows of the document log: every version of every resource.
    pub documents: u64,
    pub document_bytes: u64,
    /// Rows of the search index.
    pub index_rows: u64,
    pub index_bytes: u64,
    /// `Binary` content in the object store, each object once.
    pub objects: u64,
    pub object_bytes: u64,
}

impl StorageUsage {
    /// All of it: the rows, and the content in the object store.
    pub fn bytes(&self) -> u64 {
        self.document_bytes
            .saturating_add(self.index_bytes)
            .saturating_add(self.object_bytes)
    }
}

/// See the `listener` field of [`PostgresPersistence`].
enum Listener {
    Own(Box<std::sync::Mutex<Option<Conn>>>),
    Shared(listen::Subscription),
}

/// Checks that the database has the layout this process expects, brings it up to date, and says
/// which tenant (if any) this process is. A mismatch is refused before any row is read.
fn open_layout(client: &mut Conn, options: &ConnectOptions) -> Result<Scope, PersistError> {
    use tenant::Layout;
    let layout = tenant::detect_layout(&mut **client)?;
    let Some(name) = options.tenant.as_deref() else {
        if layout == Layout::Shared {
            return Err(definite(
                "this database holds tenants (it has the shared tenant layout), so a process must \
                 say which one it serves: pass --tenant NAME. `refhir tenant list` shows them",
            ));
        }
        if options.create_schema {
            migrate::run(client, migrate::MIGRATIONS)?;
        } else {
            migrate::wait_until_current(client, migrate::MIGRATIONS)?;
        }
        return Ok(Scope::Classic);
    };
    tenant::validate_tenant_name(name)?;
    match layout {
        Layout::Classic => {
            return Err(definite(format!(
                "--tenant {name} needs a database with the shared tenant layout, and this one was \
                 created without tenants (a database keeps its layout). Use an empty database and \
                 run `refhir tenant create {name}`"
            )))
        }
        Layout::Empty => {
            return Err(definite(format!(
                "this database is empty. Create the tenant first: `refhir tenant create {name}`"
            )))
        }
        Layout::Shared => {}
    }
    if options.create_schema {
        migrate::run(client, migrate::SHARED_MIGRATIONS)?;
    } else {
        migrate::wait_until_current(client, migrate::SHARED_MIGRATIONS)?;
    }
    let id = tenant::tenant_id(&mut **client, name)?.ok_or_else(|| {
        definite(format!(
            "tenant `{name}` does not exist in this database. Create it first: \
             `refhir tenant create {name}`"
        ))
    })?;
    Ok(Scope::Tenant(id))
}

impl PostgresPersistence {
    /// A reader of what every tenant shares (the catalog's instance), through the same pool as this
    /// tenant, for a catalog that tenants share to read its definitions through: it is nobody's
    /// tenant, so it goes on working when the tenant it was made from has gone. `None` unless this
    /// persistence is one of several tenants' of one pool.
    pub(crate) fn base_view(
        &self,
        overlay: std::collections::HashMap<(i64, String), String>,
    ) -> Option<Self> {
        let inner = self.inner.with_scope(Scope::CATALOG, 1)?;
        Some(Self {
            inner: Arc::new(inner),
            listener: Arc::new(Listener::Own(Box::new(std::sync::Mutex::new(None)))),
            gate: Arc::new(std::sync::Mutex::new(())),
            lease: Arc::new(lease::LeaseState::new(Scope::CATALOG)),
            url: self.url.clone(),
            scope: Scope::CATALOG,
            announcer: announce::Announcer::new(
                std::time::Duration::ZERO,
                Scope::CATALOG.channel(),
                self.url.clone(),
            ),
            row_security: self.row_security,
            overlay: Arc::new(overlay),
            measurer: Measurer::default(),
            bulk: Arc::default(),
            read: None,
        })
    }

    /// Whether the database itself keeps this process to its own tenant's rows (see the
    /// `row_security` field).
    pub fn row_security_applies(&self) -> bool {
        self.row_security
    }

    /// Gives up the writer lease: the dedicated connection is closed, which frees the advisory
    /// lock, and the lease thread stops without treating that as a loss. For an orderly shutdown,
    /// and for a test that is about to drop the database. Writes made after this are still fenced
    /// against the epoch this process held.
    pub fn release_writer_lease(&self) {
        self.lease.release();
    }

    /// For a tenant opened with [`PostgresPersistence::open_tenant`]: `hook` is called once if
    /// its writer lease is lost while the process goes on (another process took the tenant over).
    /// Its writes are refused from then on; the hook is for the process to stop serving it.
    pub fn on_writer_lease_lost(&self, hook: impl Fn(&str) + Send + Sync + 'static) {
        self.lease.set_on_lost(Box::new(hook));
    }

    /// Whether this tenant's writer lease was lost while the process went on.
    pub fn writer_lease_lost(&self) -> bool {
        self.lease.is_lost()
    }

    /// How much this database (or, for a tenant, this tenant) stores: the rows of its document log
    /// (every version of every resource) and of its search index, and their size in bytes as
    /// Postgres stores them, before indexes and free space. The rows are counted exactly (from the
    /// index that leads with the tenant, so without reading the table); the size is exact up to
    /// [`EXACT_SIZE_ROWS`] rows and otherwise the average of a 1% sample of the table's pages times
    /// the rows, so the cost does not grow with the tenant. The content in the object store is added up
    /// from `binary_objects`, which has a row for each object; the store is not asked. It gives up
    /// after 30 seconds.
    pub fn storage_usage(&self) -> Result<StorageUsage, PersistError> {
        self.measuring(|client| {
            let mut tx = client.transaction().map_err(definite)?;
            tx.batch_execute("SET LOCAL statement_timeout = '30s'")
                .map_err(definite)?;
            let mut measure = |table: &str, alias: &str| -> Result<(u64, u64), PersistError> {
                let and = self.scope.and();
                let rows: i64 = tx
                    .query_one(
                        &format!("SELECT count(*) FROM {table} WHERE {and}true"),
                        &[],
                    )
                    .map_err(definite)?
                    .get(0);
                let rows = rows.max(0) as u64;
                let bytes: i64 = if rows <= EXACT_SIZE_ROWS {
                    tx.query_one(
                        &format!(
                            "SELECT COALESCE(sum(pg_column_size({alias}.*)), 0)::bigint \
                             FROM {table} {alias} WHERE {and}true"
                        ),
                        &[],
                    )
                    .map_err(definite)?
                    .get(0)
                } else {
                    let average: f64 = tx
                        .query_one(
                            &format!(
                                "SELECT COALESCE(avg(pg_column_size({alias}.*)), 0)::float8 \
                                 FROM {table} {alias} TABLESAMPLE SYSTEM (1) WHERE {and}true"
                            ),
                            &[],
                        )
                        .map_err(definite)?
                        .get(0);
                    (average * rows as f64) as i64
                };
                Ok((rows, bytes.max(0) as u64))
            };
            let (documents, document_bytes) = measure("documents", "d")?;
            let (index_rows, index_bytes) = measure("indexes", "i")?;
            let row = tx
                .query_one(
                    &format!(
                        "SELECT count(*), COALESCE(sum(bytes), 0)::bigint FROM binary_objects{}",
                        self.scope.where_only()
                    ),
                    &[],
                )
                .map_err(definite)?;
            let (objects, object_bytes): (i64, i64) = (row.get(0), row.get(1));
            tx.rollback().map_err(definite)?;
            Ok(StorageUsage {
                documents,
                document_bytes,
                index_rows,
                index_bytes,
                objects: objects.max(0) as u64,
                object_bytes: object_bytes.max(0) as u64,
            })
        })
    }

    /// Runs `f` on the measuring connection, serving this persistence's tenant, or on a connection
    /// of its own while another measurement holds that one. Neither is the pool's.
    pub(crate) fn measuring<T: Send>(
        &self,
        f: impl FnOnce(&mut Client) -> Result<T, PersistError> + Send,
    ) -> Result<T, PersistError> {
        crate::off_runtime(|| {
            let mut slot = match self.measurer.try_lock() {
                Ok(slot) => slot,
                Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => {
                    let mut client = Conn::new(connect_client_for(&self.url, self.scope)?);
                    return f(&mut client);
                }
            };
            if slot.as_ref().is_some_and(|inner| inner.client.is_closed()) {
                *slot = None;
            }
            let inner = match slot.as_mut() {
                Some(inner) => inner,
                None => slot.insert(Inner::new(Conn::new(connect_client(&self.url)?))),
            };
            if let Scope::Tenant(id) = self.scope {
                if inner.tenant != Some(id) {
                    inner.tenant = None;
                    if let Err(err) = set_tenant(&mut inner.client, self.scope) {
                        *slot = None;
                        return Err(err);
                    }
                    inner.tenant = Some(id);
                }
            }
            let outcome = f(&mut inner.client);
            if outcome.is_err() {
                *slot = None;
            }
            outcome
        })
    }

    /// The tenant this persistence serves, by its registry id (`None` for a classic database).
    pub fn tenant_id(&self) -> Option<i32> {
        match self.scope {
            Scope::Classic => None,
            Scope::Tenant(id) => Some(id),
        }
    }

    /// See the `gate` field.
    pub(crate) fn gate(&self) -> std::sync::MutexGuard<'_, ()> {
        self.gate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl PersistenceReader for PostgresPersistence {
    fn load_documents(
        &self,
        range: TimestampRange,
        order: Order,
    ) -> Result<Vec<DocumentLogEntry>, PersistError> {
        crate::off_runtime(|| {
            let (start, end) = (i64_ts(range.start_inclusive)?, i64_ts(range.end_exclusive)?);
            let mut guard = self.inner.lock()?;
            let statement = guard.prepared(&sql_load_documents(self.scope, order))?;
            let rows = guard
                .client
                .query(&statement, &with_tenant(vec![&start, &end], &self.scope))
                .map_err(definite)?;
            rows.iter().map(entry_from_row).collect()
        })
    }

    fn latest_document(
        &self,
        id: &DocumentId,
        snapshot: Timestamp,
    ) -> Result<Option<DocumentLogEntry>, PersistError> {
        crate::off_runtime(|| {
            let mut guard = self.inner.lock()?;
            let statement = guard.prepared(&sql_latest_document(self.scope))?;
            let ts = i64_ts(snapshot)?;
            let table = id.tablet.as_bytes();
            let row = guard
                .client
                .query_opt(
                    &statement,
                    &with_tenant(vec![&table, &id.id, &ts], &self.scope),
                )
                .map_err(definite)?;
            row.as_ref().map(entry_from_row).transpose()
        })
    }

    /// One statement for every `IDS_PER_READ` ids: each id's newest revision at the snapshot,
    /// found by the same index a single read uses, and nothing for an id that has none.
    fn latest_documents(
        &self,
        ids: &[DocumentId],
        snapshot: Timestamp,
    ) -> Result<Vec<Option<DocumentLogEntry>>, PersistError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        crate::off_runtime(|| {
            let ts = i64_ts(snapshot)?;
            let mut found: std::collections::HashMap<(Vec<u8>, Vec<u8>), DocumentLogEntry> =
                std::collections::HashMap::with_capacity(ids.len());
            let mut guard = self.inner.lock()?;
            let statement = guard.prepared(&sql_latest_documents(self.scope))?;
            for chunk in ids.chunks(IDS_PER_READ) {
                let tables: Vec<&[u8]> = chunk.iter().map(|id| id.tablet.as_bytes()).collect();
                let keys: Vec<&[u8]> = chunk.iter().map(|id| id.id.as_slice()).collect();
                let rows = guard
                    .client
                    .query(
                        &statement,
                        &with_tenant(vec![&tables, &keys, &ts], &self.scope),
                    )
                    .map_err(definite)?;
                for row in &rows {
                    let entry = entry_from_row(row)?;
                    let key = (entry.id.tablet.as_bytes().to_vec(), entry.id.id.clone());
                    found.insert(key, entry);
                }
            }
            Ok(ids
                .iter()
                .map(|id| {
                    found
                        .get(&(id.tablet.as_bytes().to_vec(), id.id.clone()))
                        .cloned()
                })
                .collect())
        })
    }

    fn previous_revision(
        &self,
        id: &DocumentId,
        at: Timestamp,
    ) -> Result<Option<DocumentLogEntry>, PersistError> {
        crate::off_runtime(|| self.one(&sql_previous_revision(self.scope), id, at))
    }

    fn exact_revision(
        &self,
        id: &DocumentId,
        ts: Timestamp,
    ) -> Result<Option<DocumentLogEntry>, PersistError> {
        crate::off_runtime(|| self.one(&sql_exact_revision(self.scope), id, ts))
    }

    fn document_history(
        &self,
        id: &DocumentId,
        snapshot: Timestamp,
    ) -> Result<Vec<DocumentLogEntry>, PersistError> {
        crate::off_runtime(|| {
            let ts = i64_ts(snapshot)?;
            let table = id.tablet.as_bytes();
            let mut guard = self.inner.lock()?;
            let statement = guard.prepared(&sql_document_history(self.scope))?;
            let rows = guard
                .client
                .query(
                    &statement,
                    &with_tenant(vec![&table, &id.id, &ts], &self.scope),
                )
                .map_err(definite)?;
            rows.iter().map(entry_from_row).collect()
        })
    }

    fn document_history_page(
        &self,
        id: &DocumentId,
        snapshot: Timestamp,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<DocumentLogEntry>, PersistError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        crate::off_runtime(|| {
            let mut guard = self.inner.lock()?;
            let statement = guard.prepared(&sql_document_history_page(self.scope))?;
            let table = id.tablet.as_bytes();
            let ts = i64_ts(snapshot)?;
            let (limit, offset) = (clamp_i64(limit), clamp_i64(offset));
            let rows = guard
                .client
                .query(
                    &statement,
                    &with_tenant(vec![&table, &id.id, &ts, &limit, &offset], &self.scope),
                )
                .map_err(definite)?;
            rows.iter().map(entry_from_row).collect()
        })
    }

    fn load_documents_page(
        &self,
        range: TimestampRange,
        filter: LogFilter<'_>,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<DocumentLogEntry>, PersistError> {
        if limit == 0 || filter.only.is_some_and(|only| !filter.keeps(only)) {
            return Ok(Vec::new());
        }
        crate::off_runtime(|| {
            let table = filter.only.or(filter.except).map(|table| table.as_bytes());
            let sql = sql_load_documents_page(self.scope, filter);
            let mut guard = self.inner.lock()?;
            let statement = guard.prepared(&sql)?;
            let start = i64_ts(range.start_inclusive)?;
            let end = i64_ts(range.end_exclusive)?;
            let (limit, offset) = (clamp_i64(limit), clamp_i64(offset));
            let mut params: Vec<&(dyn ToSql + Sync)> = vec![&start, &end, &limit, &offset];
            if let Some(table) = &table {
                params.push(table);
            }
            let rows = guard
                .client
                .query(&statement, &with_tenant(params, &self.scope))
                .map_err(definite)?;
            rows.iter().map(entry_from_row).collect()
        })
    }

    fn index_scan(
        &self,
        index_id: &IndexId,
        read_timestamp: Timestamp,
        interval: &Interval,
        order: Order,
    ) -> Result<Vec<IndexScanRow>, PersistError> {
        crate::off_runtime(|| {
            let (upper, tenant) = match interval.end {
                Some(_) => (" AND key < $4", 5),
                None => ("", 4),
            };
            let sql = sql_index_scan(
                self.scope,
                &format!("key >= $3{upper}"),
                order_sql(order),
                tenant,
            );
            let ts = i64_ts(read_timestamp)?;
            let id = index_id.as_bytes();
            let mut params: Vec<&(dyn ToSql + Sync)> = vec![&id, &ts, &interval.start];
            if let Some(end) = &interval.end {
                params.push(end);
            }
            let mut guard = self.inner.lock()?;
            let statement = guard.prepared(&sql)?;
            let rows = guard
                .client
                .query(&statement, &with_tenant(params, &self.scope))
                .map_err(definite)?;
            rows.iter().map(|row| scan_row(index_id, row)).collect()
        })
    }

    fn index_scan_page(
        &self,
        index_id: &IndexId,
        read_timestamp: Timestamp,
        interval: &Interval,
        limit: usize,
    ) -> Result<Option<Vec<IndexScanRow>>, PersistError> {
        crate::off_runtime(|| {
            let sql = sql_index_scan_page(self.scope, interval.end.is_some());
            let ts = i64_ts(read_timestamp)?;
            let id = index_id.as_bytes();
            let limit = clamp_i64(limit);
            let mut params: Vec<&(dyn ToSql + Sync)> = vec![&id, &ts, &interval.start];
            if let Some(end) = &interval.end {
                params.push(end);
            }
            params.push(&limit);
            let mut guard = self.inner.lock()?;
            let statement = guard.prepared(&sql)?;
            let rows = guard
                .client
                .query(&statement, &with_tenant(params, &self.scope))
                .map_err(definite)?;
            drop(guard);
            rows.iter()
                .map(|row| scan_row(index_id, row))
                .collect::<Result<Vec<_>, _>>()
                .map(Some)
        })
    }

    fn ranges_per_statement(&self) -> usize {
        ARMS_PER_STATEMENT
    }

    /// One statement for each `ARMS_PER_STATEMENT` intervals: the rows whose key is in any of them,
    /// which an index range scan finds for each arm in turn, and then each row goes to the lists of
    /// the intervals that hold it. A search narrowed to dozens of ranges is one round trip, not
    /// dozens. The statement is as long as the next size up from the intervals there are, the rest
    /// being arms that hold nothing, so that searches that differ in how many places they ask
    /// about share one prepared statement (see `Inner::ranges`).
    fn index_scan_ranges(
        &self,
        index_id: &IndexId,
        read_timestamp: Timestamp,
        intervals: &[Interval],
    ) -> Result<Vec<Vec<IndexScanRow>>, PersistError> {
        if intervals.is_empty() {
            return Ok(Vec::new());
        }
        crate::off_runtime(|| {
            let ts = i64_ts(read_timestamp)?;
            let id = index_id.as_bytes();
            let mut lists: Vec<Vec<IndexScanRow>> = vec![Vec::new(); intervals.len()];
            // What an arm that holds nothing is made of: a key is never at least this and below it.
            let nothing: Vec<u8> = Vec::new();
            for (chunk_no, chunk) in intervals.chunks(ARMS_PER_STATEMENT).enumerate() {
                let size = STATEMENT_SIZES
                    .into_iter()
                    .find(|size| *size >= chunk.len())
                    .unwrap_or(chunk.len());
                let mut params: Vec<&(dyn ToSql + Sync)> = vec![&id, &ts];
                let mut arms = Vec::with_capacity(size);
                for at in 0..size {
                    let start = params.len() + 1;
                    let (from, to) = match chunk.get(at) {
                        Some(interval) => (&interval.start, interval.end.as_ref()),
                        None => (&nothing, Some(&nothing)),
                    };
                    params.push(from);
                    match to {
                        Some(end) => {
                            arms.push(format!("(key >= ${start} AND key < ${})", start + 1));
                            params.push(end);
                        }
                        None => arms.push(format!("key >= ${start}")),
                    }
                }
                let sql = sql_index_scan(
                    self.scope,
                    &format!("({})", arms.join(" OR ")),
                    "ASC",
                    params.len() + 1,
                );
                let params = with_tenant(params, &self.scope);
                let mut guard = self.inner.lock()?;
                let statement = match guard.ranges.get(&sql) {
                    Some(statement) => statement.clone(),
                    None => {
                        let statement = guard.client.prepare(&sql).map_err(definite)?;
                        // The texts that differ are the sizes, and which arms are open-ended.
                        if guard.ranges.len() >= MAX_PREPARED_RANGES {
                            guard.ranges.clear();
                        }
                        guard.ranges.insert(sql, statement.clone());
                        statement
                    }
                };
                let rows = guard.client.query(&statement, &params).map_err(definite)?;
                drop(guard);
                let scanned = rows
                    .iter()
                    .map(|row| scan_row(index_id, row))
                    .collect::<Result<Vec<_>, _>>()?;
                let first = chunk_no * ARMS_PER_STATEMENT;
                for (slot, found) in lists[first..first + chunk.len()]
                    .iter_mut()
                    .zip(spread_rows(chunk, scanned))
                {
                    *slot = found;
                }
            }
            Ok(lists)
        })
    }

    /// One statement, and one text, for any number of ranges, so it is one round trip and prepared
    /// once for each connection. Every version of a key counts.
    fn index_sizes(
        &self,
        read_timestamp: Timestamp,
        ranges: &[(IndexId, Interval)],
        limit: usize,
    ) -> Result<Vec<usize>, PersistError> {
        if ranges.is_empty() {
            return Ok(Vec::new());
        }
        crate::off_runtime(|| {
            let ts = i64_ts(read_timestamp)?;
            let limit = i64::try_from(limit).unwrap_or(i64::MAX);
            // Every bound is a value, not a condition that may be absent, so that the index is read
            // from one to the other. No key starts with this many of the highest byte.
            let past_all = [0xffu8; 16];
            let ids: Vec<&[u8]> = ranges.iter().map(|(index, _)| index.as_bytes()).collect();
            let starts: Vec<&[u8]> = ranges
                .iter()
                .map(|(_, interval)| interval.start.as_slice())
                .collect();
            let ends: Vec<&[u8]> = ranges
                .iter()
                .map(|(_, interval)| interval.end.as_deref().unwrap_or(&past_all))
                .collect();
            let mut guard = self.inner.lock()?;
            let statement = guard.prepared(&sql_index_sizes(self.scope))?;
            let rows = guard
                .client
                .query(
                    &statement,
                    &with_tenant(vec![&ids, &starts, &ends, &ts, &limit], &self.scope),
                )
                .map_err(definite)?;
            drop(guard);
            if rows.len() != ranges.len() {
                return Err(PersistError::Definite(format!(
                    "the sizes of {} index ranges came back as {} rows",
                    ranges.len(),
                    rows.len()
                )));
            }
            Ok(rows
                .iter()
                .map(|row| row.get::<_, i64>(0) as usize)
                .collect())
        })
    }

    fn index_scan_ids(
        &self,
        index_id: &IndexId,
        read_timestamp: Timestamp,
        interval: &Interval,
        order: Order,
        limit: Option<usize>,
    ) -> Result<Vec<IndexScanEntry>, PersistError> {
        self.scan_ids(index_id, read_timestamp, interval, order, limit, false)
            .map(|(rows, _)| rows)
    }

    fn index_scan_ids_counted(
        &self,
        index_id: &IndexId,
        read_timestamp: Timestamp,
        interval: &Interval,
        limit: usize,
    ) -> Result<Option<(Vec<IndexScanEntry>, usize)>, PersistError> {
        let (rows, total) = self.scan_ids(
            index_id,
            read_timestamp,
            interval,
            Order::Asc,
            Some(limit),
            true,
        )?;
        Ok(Some((rows, total.unwrap_or(0))))
    }

    fn get_persistence_global(
        &self,
        key: PersistenceGlobalKey,
    ) -> Result<Option<JsonValue>, PersistError> {
        if let (Some(read), PersistenceGlobalKey::PublishedTimestamp) = (&self.read, key) {
            return read.get_persistence_global(key);
        }
        crate::off_runtime(|| {
            let mut guard = self.inner.lock()?;
            read_global(&mut guard, self.scope, key)
        })
    }

    fn load_index_writes(
        &self,
        range: TimestampRange,
    ) -> Result<Vec<PersistenceIndexEntry>, PersistError> {
        crate::off_runtime(|| {
            let (start, end) = (i64_ts(range.start_inclusive)?, i64_ts(range.end_exclusive)?);
            let mut guard = self.inner.lock()?;
            let statement = guard.prepared(&sql_load_index_writes(self.scope))?;
            let rows = guard
                .client
                .query(&statement, &with_tenant(vec![&start, &end], &self.scope))
                .map_err(definite)?;
            rows.iter().map(index_entry_from_row).collect()
        })
    }

    fn max_ts(&self) -> Result<Option<Timestamp>, PersistError> {
        crate::off_runtime(|| {
            let mut guard = self.inner.lock()?;
            // One statement, so the document log and the global are read from the same state. The
            // global holds the newest index-only commit; a value that is not a number is ignored.
            // GREATEST skips NULLs, so either side may be absent.
            let statement = guard.prepared(&sql_max_ts(self.scope))?;
            let key = PersistenceGlobalKey::MaxRepeatableTimestamp.as_str();
            let newest: Option<i64> = guard
                .client
                .query_one(&statement, &with_tenant(vec![&key], &self.scope))
                .map_err(definite)?
                .get(0);
            newest
                .map(|value| {
                    Timestamp::from_i64(value)
                        .map_err(|_| PersistError::Definite(format!("bad max ts {value}")))
                })
                .transpose()
        })
    }
}

impl PostgresPersistence {
    /// `index_scan_ids`, and with `counted` how many documents have a live row in the whole range,
    /// returned with the first chunk: one request to storage, not two.
    #[allow(clippy::too_many_arguments)]
    fn scan_ids(
        &self,
        index_id: &IndexId,
        read_timestamp: Timestamp,
        interval: &Interval,
        order: Order,
        limit: Option<usize>,
        counted: bool,
    ) -> Result<(Vec<IndexScanEntry>, Option<usize>), PersistError> {
        crate::off_runtime(|| {
            if limit == Some(0) && !counted {
                return Ok((Vec::new(), None));
            }
            // The index table's primary key is (index_id, key, ts), so reading it ordered by key and
            // ts needs no sort, no join and no grouping. Tombstones are rows too: the latest version
            // of each key is picked in `LiveEntries`.
            //
            // With a limit on an ascending scan the rows are read in chunks of a few more than the
            // limit, so a search for a page of matches does not read the whole range. A chunk can end
            // in the middle of a key's versions, so the next one starts again from that key, and
            // grows if one key alone fills a chunk. A large limit is a page of a long read
            // (`backfill.rs`), where twice the limit would read every row two times.
            let ts = i64_ts(read_timestamp)?;
            let id = index_id.as_bytes();
            let ord = order_sql(order);
            let mut chunk = limit
                .filter(|_| order == Order::Asc)
                .map(|limit| limit.saturating_add(limit.min(1000)).saturating_add(16));
            let mut start = interval.start.clone();
            let mut live = LiveEntries::new(order, limit);
            // The count rides on the first chunk as a subquery Postgres runs once, so it costs no
            // round trip. An empty first chunk means an empty range.
            let mut total = counted.then_some(0);
            let mut first = counted;
            loop {
                // `LIMIT` is a bigint, and a client's `_count` can be any usize.
                let cap = chunk.map(clamp_i64);
                let sql = sql_index_scan_ids(
                    self.scope,
                    interval.end.is_some(),
                    ord,
                    cap.is_some(),
                    first,
                );
                let mut params: Vec<&(dyn ToSql + Sync)> = vec![&id, &ts, &start];
                if let Some(end) = &interval.end {
                    params.push(end);
                }
                if let Some(cap) = &cap {
                    params.push(cap);
                }
                let rows = {
                    let mut guard = self.inner.lock()?;
                    let statement = guard.prepared(&sql)?;
                    guard
                        .client
                        .query(&statement, &with_tenant(params, &self.scope))
                        .map_err(definite)?
                };
                let read = rows.len();
                if first {
                    if let Some(row) = rows.first() {
                        total = Some(row.get::<_, i64>(4) as usize);
                    }
                    first = false;
                }
                for row in rows {
                    let key: Vec<u8> = row.get(0);
                    let deleted: i32 = row.get(1);
                    let id = if deleted != 0 {
                        None
                    } else {
                        let table_id: Option<Vec<u8>> = row.get(2);
                        let document_id: Option<Vec<u8>> = row.get(3);
                        match (table_id, document_id) {
                            (Some(table_id), Some(document_id)) => {
                                Some(index_target(table_id, document_id)?)
                            }
                            _ => {
                                return Err(PersistError::Definite(format!(
                                    "index {} has a live row that points at no document",
                                    index_id.as_str()
                                )))
                            }
                        }
                    };
                    if live.push(key, id) {
                        return Ok((live.finish(), total));
                    }
                }
                let Some(rows_per_chunk) = chunk else {
                    return Ok((live.finish(), total));
                };
                if read < rows_per_chunk {
                    return Ok((live.finish(), total));
                }
                let Some(resume) = live.end_chunk() else {
                    return Ok((live.finish(), total));
                };
                if resume == start {
                    chunk = Some(rows_per_chunk.saturating_mul(2));
                }
                start = resume;
            }
        })
    }

    fn one(
        &self,
        sql: &str,
        id: &DocumentId,
        ts: Timestamp,
    ) -> Result<Option<DocumentLogEntry>, PersistError> {
        let ts = i64_ts(ts)?;
        let table = id.tablet.as_bytes();
        let mut guard = self.inner.lock()?;
        let statement = guard.prepared(sql)?;
        let row = guard
            .client
            .query_opt(
                &statement,
                &with_tenant(vec![&table, &id.id, &ts], &self.scope),
            )
            .map_err(definite)?;
        row.as_ref().map(entry_from_row).transpose()
    }
}

impl Persistence for PostgresPersistence {
    fn is_fresh(&self) -> bool {
        crate::off_runtime(|| {
            let Ok(mut guard) = self.inner.lock() else {
                return false;
            };
            // One statement, so both counts come from the same state.
            guard
                .client
                .query_one(
                    &format!(
                        "SELECT NOT EXISTS (SELECT 1 FROM documents{0}) \
                         AND NOT EXISTS (SELECT 1 FROM persistence_globals{0})",
                        self.scope.where_only()
                    ),
                    &[],
                )
                .map(|row| row.get(0))
                .unwrap_or(false)
        })
    }

    fn reader(&self) -> Arc<dyn PersistenceReader> {
        match &self.read {
            Some(read) => read.clone(),
            None => Arc::new(self.clone()),
        }
    }

    fn write(
        &self,
        documents: &[DocumentLogEntry],
        indexes: &[PersistenceIndexEntry],
        conflict_strategy: ConflictStrategy,
    ) -> Result<(), PersistError> {
        crate::off_runtime(|| {
            let mut guard = self.inner.lock_for_commit()?;
            let inner: &mut Inner = &mut guard;
            let statements = WriteStatements::prepare(inner, self.scope, conflict_strategy)?;
            // BEGIN and the epoch check, the rows, COMMIT: three round trips.
            let tx = Begun::new(&mut inner.client);
            let written = lease::begin_checked(tx.client, self.scope, self.lease.epoch())
                .and_then(|()| write_in_tx(tx.client, &statements, self.scope, documents, indexes));
            if let Err(err) = written {
                if tx.rollback().is_err() {
                    guard.discard();
                }
                return Err(err);
            }
            let committed = tx.commit().map_err(uncertain);
            if committed.is_err() {
                guard.discard();
            }
            committed
        })
    }

    fn try_acquire_writer_lease(&self) -> Result<Lease, PersistError> {
        crate::off_runtime(|| self.lease.acquire(&self.url))
    }

    fn has_documents(&self) -> Result<bool, PersistError> {
        crate::off_runtime(|| {
            let mut guard = self.inner.lock()?;
            guard
                .client
                .query_one(
                    &format!(
                        "SELECT EXISTS (SELECT 1 FROM documents{})",
                        self.scope.where_only()
                    ),
                    &[],
                )
                .map(|row| row.get(0))
                .map_err(definite)
        })
    }

    /// Holds the index rows of the load apart (see `bulk`). A role that row-level security binds
    /// writes with `write`, so it holds nothing, and so does a role that cannot create a table.
    fn begin_bulk_load(&self) -> Result<(), PersistError> {
        if self.row_security {
            return Ok(());
        }
        crate::off_runtime(|| {
            let mut guard = self.inner.lock()?;
            match bulk::Held::begin(&mut *guard.client, self.scope) {
                Ok(held) => *self.bulk.lock().expect("bulk") = Some(held),
                Err(err) => tracing::warn!(%err, "the import writes index rows in arrival order"),
            }
            Ok(())
        })
    }

    /// `COPY` in binary, not waiting for the log to reach the disk at each commit. Postgres
    /// refuses `COPY FROM` on a table whose row-level security binds the role, so such a role
    /// writes with `write`.
    fn write_bulk(
        &self,
        documents: &[DocumentLogEntry],
        indexes: &[PersistenceIndexEntry],
    ) -> Result<(), PersistError> {
        if self.row_security {
            return self.write(documents, indexes, ConflictStrategy::Error);
        }
        crate::off_runtime(|| {
            let bulk = self.bulk.lock().expect("bulk");
            let (direct, held, table) = match bulk.as_ref() {
                Some(state) => {
                    let (direct, held) = state.split(indexes);
                    (direct, held, Some(state.table()))
                }
                None => (indexes.iter().collect(), Vec::new(), None),
            };
            let mut guard = self.inner.lock()?;
            let inner: &mut Inner = &mut guard;
            let mut tx = inner.client.transaction().map_err(definite)?;
            let mut written = tx
                .batch_execute("SET LOCAL synchronous_commit = off")
                .map_err(definite);
            if let (Ok(()), Some(epoch)) = (&written, self.lease.epoch()) {
                written = lease::check_epoch(&mut tx, self.scope, epoch);
            }
            if written.is_ok() {
                written = copy_rows(&mut tx, self.scope, documents, direct, "indexes");
            }
            if let (Ok(()), Some(table)) = (&written, &table) {
                written = copy_rows(&mut tx, Scope::Classic, &[], held, table);
            }
            if let Err(err) = written {
                let _ = tx.rollback();
                return Err(err);
            }
            let committed = tx.commit().map_err(uncertain);
            if committed.is_err() {
                guard.discard();
            }
            committed
        })
    }

    fn reveal_bulk_rows(&self, index_ids: Option<&[IndexId]>) -> Result<(), PersistError> {
        crate::off_runtime(|| {
            let mut bulk = self.bulk.lock().expect("bulk");
            let Some(state) = bulk.as_mut() else {
                return Ok(());
            };
            let mut guard = self.inner.lock()?;
            let ids = index_ids.map(|ids| ids.iter().map(|id| id.as_bytes().to_vec()).collect());
            state.reveal(&mut guard.client, ids)
        })
    }

    /// Moves the held index rows into `indexes`, then takes fresh statistics, so the first queries
    /// after a load are planned for its size. The log of the move reaches the disk, and with it
    /// the log of every commit before it.
    fn end_bulk_load(&self) -> Result<(), PersistError> {
        crate::off_runtime(|| {
            let held = self.bulk.lock().expect("bulk").take();
            let mut guard = self.inner.lock()?;
            if let Some(held) = held {
                held.end(&mut guard.client)?;
            }
            guard
                .client
                .batch_execute("ANALYZE documents; ANALYZE indexes;")
                .map_err(definite)
        })
    }

    fn discard_after(&self, ts: Timestamp) -> Result<(), PersistError> {
        crate::off_runtime(|| {
            let mut guard = self.inner.lock()?;
            let inner: &mut Inner = &mut guard;
            let mut tx = inner.client.transaction().map_err(definite)?;
            if let Some(epoch) = self.lease.epoch() {
                lease::check_epoch(&mut tx, self.scope, epoch)?;
            }
            let after = i64_ts(ts)?;
            for table in ["documents", "indexes"] {
                tx.execute(
                    &format!("DELETE FROM {table} WHERE {}ts > $1", self.scope.and()),
                    &[&after],
                )
                .map_err(definite)?;
            }
            if !self.row_security {
                bulk::discard(&mut tx, self.scope)?;
            }
            tx.commit().map_err(uncertain)
        })
    }

    fn advance_published_ts(&self, ts: Timestamp) -> Result<(), PersistError> {
        crate::off_runtime(|| {
            let mut guard = self.inner.lock()?;
            // Whether this commit announces the publish, or leaves it to the announcer's thread
            // (see `announce`). Announcing is what makes a commit wait for the cluster's one
            // announcement lock, so it is rationed; recording the watermark is not.
            let announce = self.announcer.announce_with_commit();
            // Not durable on its own commit: the watermark is rebuilt from the log on a primary
            // restart, so a crash that loses the last few values only delays replicas. That keeps
            // it from costing a WAL flush per commit.
            let wrote = guard.client.batch_execute(&format!(
                "BEGIN; SET LOCAL synchronous_commit = off; \
                 INSERT INTO persistence_globals ({cols}key, json_value) \
                 VALUES ({vals}'{key}', '{ts}') \
                 ON CONFLICT {conflict} DO UPDATE SET json_value = GREATEST( \
                     persistence_globals.json_value::bigint, EXCLUDED.json_value::bigint)::text; \
                 {notify}\
                 COMMIT;",
                cols = self.scope.cols(),
                vals = self.scope.vals(),
                conflict = self.scope.conflict("key"),
                notify = if announce {
                    format!("NOTIFY {}; ", self.announcer.channel())
                } else {
                    String::new()
                },
                key = PersistenceGlobalKey::PublishedTimestamp.as_str(),
                ts = ts.as_u64(),
            ));
            if let Err(err) = wrote {
                // A failure inside the explicit transaction leaves the connection aborted.
                guard.discard();
                if announce {
                    // The announcement this commit was to make has not been made.
                    self.announcer.owe();
                }
                return Err(definite(err));
            }
            if !announce {
                self.announcer.owe();
            }
            Ok(())
        })
    }

    fn pool_stats(&self) -> Option<PoolStats> {
        Some(self.inner.stats())
    }

    /// Half the pool, so reads keep connections while groups of commits are written.
    fn max_concurrent_writes(&self) -> usize {
        (self.inner.stats().max as usize / 2).max(1)
    }

    fn publishes_notifications(&self) -> bool {
        true
    }

    fn set_announcing(&self, on: bool) {
        self.announcer.set_quiet(!on);
    }

    fn wait_for_publish(&self, timeout: std::time::Duration) -> bool {
        let own = match self.listener.as_ref() {
            Listener::Shared(subscription) => return subscription.wait(timeout),
            Listener::Own(own) => own,
        };
        crate::off_runtime(|| {
            let mut listener = own.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            if listener.is_none() {
                let connected = connect_client_for(&self.url, self.scope)
                    .map(Conn::new)
                    .and_then(|mut conn| {
                        conn.batch_execute(&format!("LISTEN {}", self.scope.channel()))
                            .map_err(definite)?;
                        Ok(conn)
                    });
                match connected {
                    Ok(conn) => *listener = Some(conn),
                    Err(err) => {
                        tracing::warn!(target: "refhir", "cannot listen for publishes: {err}");
                        std::thread::sleep(timeout);
                        return false;
                    }
                }
            }
            // Taken into an owned value first, so the connection is not borrowed through the match.
            let outcome = {
                let conn = listener.as_mut().expect("connected above");
                let first = conn.notifications().timeout_iter(timeout).next();
                if matches!(first, Ok(Some(_))) {
                    // Several publishes may have been announced; one refresh covers them all.
                    let mut pending = conn.notifications();
                    let mut drain = pending.iter();
                    while let Ok(Some(_)) = drain.next() {}
                }
                first
            };
            match outcome {
                Ok(Some(_)) => true,
                Ok(None) => false,
                Err(err) => {
                    tracing::warn!(target: "refhir", "publish listener failed, reconnecting: {err}");
                    *listener = None;
                    std::thread::sleep(timeout.min(std::time::Duration::from_secs(1)));
                    false
                }
            }
        })
    }

    fn write_persistence_global(
        &self,
        key: PersistenceGlobalKey,
        value: &JsonValue,
    ) -> Result<(), PersistError> {
        crate::off_runtime(|| {
            let mut guard = self.inner.lock()?;
            guard
                .client
                .execute(
                    &format!(
                        "INSERT INTO persistence_globals ({}key, json_value) VALUES ({}$1, $2)
                     ON CONFLICT {} DO UPDATE SET json_value = EXCLUDED.json_value",
                        self.scope.cols(),
                        self.scope.vals(),
                        self.scope.conflict("key")
                    ),
                    &[&key.as_str(), &value.to_string()],
                )
                .map_err(definite)?;
            Ok(())
        })
    }

    fn load_feed_checkpoints(
        &self,
        prefix: &str,
    ) -> Result<Vec<(String, Timestamp)>, PersistError> {
        crate::off_runtime(|| {
            let mut guard = self.inner.lock()?;
            let rows = guard
                .client
                .query(
                    &format!(
                        "SELECT sink, ts FROM feed_checkpoints WHERE {}left(sink, $2) = $1 \
                         ORDER BY sink",
                        self.scope.and()
                    ),
                    &[&prefix, &(prefix.chars().count() as i32)],
                )
                .map_err(definite)?;
            rows.iter()
                .map(|row| {
                    let ts: i64 = row.get(1);
                    let ts = u64::try_from(ts)
                        .ok()
                        .and_then(|ts| Timestamp::from_u64(ts).ok())
                        .ok_or_else(|| {
                            PersistError::Definite(format!("bad feed checkpoint {ts}"))
                        })?;
                    Ok((row.get(0), ts))
                })
                .collect()
        })
    }

    fn write_feed_checkpoints(
        &self,
        set: &[(String, Timestamp)],
        remove: &[String],
    ) -> Result<(), PersistError> {
        if set.is_empty() && remove.is_empty() {
            return Ok(());
        }
        // One statement may not change a row twice: the last value of a sink stands, as it did
        // when each was a statement of its own.
        let set = last_of_each(set, |(sink, _)| sink);
        let sinks: Vec<&str> = set.iter().map(|(sink, _)| sink.as_str()).collect();
        let timestamps: Vec<i64> = set.iter().map(|(_, ts)| ts.as_u64() as i64).collect();
        crate::off_runtime(|| {
            let mut guard = self.inner.lock()?;
            let upsert = guard.prepared(&format!(
                "INSERT INTO feed_checkpoints ({}sink, ts) \
                 SELECT {}r.* FROM UNNEST($1::text[], $2::int8[]) AS r \
                 ON CONFLICT {} DO UPDATE SET ts = EXCLUDED.ts",
                self.scope.cols(),
                self.scope.vals_at(3),
                self.scope.conflict("sink")
            ))?;
            let delete = guard.prepared(&format!(
                "DELETE FROM feed_checkpoints WHERE {}sink = ANY($1)",
                self.scope.and_at(2)
            ))?;
            let inner: &mut Inner = &mut guard;
            let tx = Begun::new(&mut inner.client);
            let written =
                lease::begin_checked(tx.client, self.scope, self.lease.epoch()).and_then(|()| {
                    if !sinks.is_empty() {
                        tx.client
                            .execute(
                                &upsert,
                                &with_tenant(vec![&sinks, &timestamps], &self.scope),
                            )
                            .map_err(definite)?;
                    }
                    if !remove.is_empty() {
                        tx.client
                            .execute(&delete, &with_tenant(vec![&remove], &self.scope))
                            .map_err(definite)?;
                    }
                    Ok(())
                });
            if let Err(err) = written {
                if tx.rollback().is_err() {
                    guard.discard();
                }
                return Err(err);
            }
            tx.commit().map_err(definite)
        })
    }

    fn load_binary_objects(&self) -> Result<Vec<(String, u64)>, PersistError> {
        crate::off_runtime(|| {
            let mut guard = self.inner.lock()?;
            let rows = guard
                .client
                .query(
                    &format!(
                        "SELECT sha256, bytes FROM binary_objects{}",
                        self.scope.where_only()
                    ),
                    &[],
                )
                .map_err(definite)?;
            Ok(rows
                .iter()
                .map(|row| (row.get(0), row.get::<_, i64>(1).max(0) as u64))
                .collect())
        })
    }

    fn write_binary_objects(
        &self,
        set: &[(String, u64)],
        remove: &[String],
    ) -> Result<(), PersistError> {
        if set.is_empty() && remove.is_empty() {
            return Ok(());
        }
        crate::off_runtime(|| {
            let mut guard = self.inner.lock()?;
            let mut tx = guard.client.transaction().map_err(definite)?;
            if let Some(epoch) = self.lease.epoch() {
                lease::check_epoch(&mut tx, self.scope, epoch)?;
            }
            // Content that is stored again has its row already, which is then left alone.
            let upsert = format!(
                "INSERT INTO binary_objects ({}sha256, bytes) \
                 SELECT {}sha256, bytes FROM unnest($1::text[], $2::bigint[]) AS o (sha256, bytes) \
                 ON CONFLICT {} DO UPDATE SET bytes = EXCLUDED.bytes \
                 WHERE binary_objects.bytes <> EXCLUDED.bytes",
                self.scope.cols(),
                self.scope.vals(),
                self.scope.conflict("sha256")
            );
            for chunk in set.chunks(OBJECTS_PER_WRITE) {
                let hashes: Vec<&str> = chunk.iter().map(|(sha256, _)| sha256.as_str()).collect();
                let sizes: Vec<i64> = chunk.iter().map(|(_, bytes)| *bytes as i64).collect();
                tx.execute(&upsert, &[&hashes, &sizes]).map_err(definite)?;
            }
            if !remove.is_empty() {
                let delete = format!(
                    "DELETE FROM binary_objects WHERE {}sha256 = ANY($1)",
                    self.scope.and()
                );
                tx.execute(&delete, &[&remove]).map_err(definite)?;
            }
            tx.commit().map_err(definite)
        })
    }
}

/// The rows of one bulk commit, sent with `COPY` in binary, each table in primary-key order so
/// that each row lands next to the one before it. The index rows go to `index_table`, with the
/// tenant column of `scope`.
fn copy_rows(
    tx: &mut Transaction<'_>,
    scope: Scope,
    documents: &[DocumentLogEntry],
    mut indexes: Vec<&PersistenceIndexEntry>,
    index_table: &str,
) -> Result<(), PersistError> {
    use postgres::binary_copy::BinaryCopyInWriter;
    use postgres::types::Type;

    let tenant = match scope {
        Scope::Tenant(id) => Some(id),
        Scope::Classic => None,
    };
    let types = |columns: &[Type]| {
        let mut all = Vec::with_capacity(columns.len() + 1);
        if tenant.is_some() {
            all.push(Type::INT4);
        }
        all.extend_from_slice(columns);
        all
    };

    if !documents.is_empty() {
        let mut documents: Vec<&DocumentLogEntry> = documents.iter().collect();
        documents.sort_by(|left, right| {
            (left.ts, &left.id.tablet, &left.id.id).cmp(&(right.ts, &right.id.tablet, &right.id.id))
        });
        let sink = tx
            .copy_in(&format!(
                "COPY documents ({}id, ts, table_id, json_value, deleted, prev_ts) \
                 FROM STDIN (FORMAT binary)",
                scope.cols()
            ))
            .map_err(definite)?;
        let column_types = types(&[
            Type::BYTEA,
            Type::INT8,
            Type::BYTEA,
            Type::TEXT,
            Type::INT4,
            Type::INT8,
        ]);
        let mut writer = BinaryCopyInWriter::new(sink, &column_types);
        for document in documents {
            let ts = i64_ts(document.ts)?;
            let table = document.id.tablet.as_bytes();
            let deleted = i32::from(document.value.is_none());
            let prev_ts = document.prev_ts.and_then(|ts| ts.to_i64().ok());
            let mut row: Vec<&(dyn ToSql + Sync)> = Vec::with_capacity(7);
            if let Some(tenant) = &tenant {
                row.push(tenant);
            }
            row.extend([
                &document.id.id as &(dyn ToSql + Sync),
                &ts,
                &table,
                &document.value,
                &deleted,
                &prev_ts,
            ]);
            writer.write(&row).map_err(definite)?;
        }
        writer.finish().map_err(definite)?;
    }

    if indexes.is_empty() {
        return Ok(());
    }
    indexes.sort_by(|left, right| {
        (&left.index_id, &left.key, left.ts).cmp(&(&right.index_id, &right.key, right.ts))
    });
    let sink = tx
        .copy_in(&format!(
            "COPY {index_table} ({}index_id, ts, key, deleted, table_id, document_id) \
             FROM STDIN (FORMAT binary)",
            scope.cols()
        ))
        .map_err(definite)?;
    let column_types = types(&[
        Type::BYTEA,
        Type::INT8,
        Type::BYTEA,
        Type::INT4,
        Type::BYTEA,
        Type::BYTEA,
    ]);
    let mut writer = BinaryCopyInWriter::new(sink, &column_types);
    for index in indexes {
        let index_id = index.index_id.as_bytes();
        let ts = i64_ts(index.ts)?;
        let deleted = i32::from(index.value.is_none());
        let table = index.value.as_ref().map(|id| id.tablet.as_bytes());
        let document = index.value.as_ref().map(|id| id.id.as_slice());
        let mut row: Vec<&(dyn ToSql + Sync)> = Vec::with_capacity(7);
        if let Some(tenant) = &tenant {
            row.push(tenant);
        }
        row.extend([
            &index_id as &(dyn ToSql + Sync),
            &ts,
            &index.key,
            &deleted,
            &table,
            &document,
        ]);
        writer.write(&row).map_err(definite)?;
    }
    writer.finish().map_err(definite)?;
    Ok(())
}

/// A transaction begun by hand (see `lease::begin_checked`). Dropped unfinished, it rolls back.
struct Begun<'a> {
    client: &'a mut Client,
    done: bool,
}

impl<'a> Begun<'a> {
    fn new(client: &'a mut Client) -> Self {
        Self {
            client,
            done: false,
        }
    }

    fn commit(mut self) -> Result<(), postgres::Error> {
        self.done = true;
        self.client.batch_execute("COMMIT")
    }

    fn rollback(mut self) -> Result<(), postgres::Error> {
        self.done = true;
        self.client.batch_execute("ROLLBACK")
    }
}

impl Drop for Begun<'_> {
    fn drop(&mut self) {
        if !self.done {
            let _ = self.client.batch_execute("ROLLBACK");
        }
    }
}

/// The statements a commit writes its rows with, prepared on the connection that writes them.
struct WriteStatements {
    documents: postgres::Statement,
    indexes: postgres::Statement,
    /// Both tables at once, for a commit whose rows fit one statement of each.
    both: postgres::Statement,
    /// Whether a row may replace one with the same key. Rows that share a key are then sent in
    /// separate statements, since one statement may not change a row twice.
    overwrite: bool,
}

impl WriteStatements {
    fn prepare(
        inner: &mut Inner,
        scope: Scope,
        conflict_strategy: ConflictStrategy,
    ) -> Result<Self, PersistError> {
        let overwrite = conflict_strategy == ConflictStrategy::Overwrite;
        Ok(Self {
            documents: inner.prepared(&sql_insert_documents(scope, overwrite))?,
            indexes: inner.prepared(&sql_insert_indexes(scope, overwrite))?,
            both: inner.prepared(&sql_insert_both(scope, overwrite))?,
            overwrite,
        })
    }
}

/// Writes the rows of one commit, a statement for each chunk of rows of a table (see
/// `ROWS_PER_INSERT`), or one for both tables when each is one chunk, and returns how many
/// statements it sent. A commit of a thousand documents and their index rows is a few statements,
/// not one per row; what a statement does to each row is what one statement per row did, and a
/// duplicate key still fails the whole transaction.
fn write_in_tx(
    tx: &mut impl postgres::GenericClient,
    statements: &WriteStatements,
    scope: Scope,
    documents: &[DocumentLogEntry],
    indexes: &[PersistenceIndexEntry],
) -> Result<usize, PersistError> {
    let mut sent = 0;
    let documents: Vec<&DocumentLogEntry> = if statements.overwrite {
        last_of_each(documents, |document| (document.ts, &document.id))
    } else {
        documents.iter().collect()
    };
    let document_size = |document: &&DocumentLogEntry| {
        document.id.id.len() + document.value.as_ref().map_or(0, String::len) + ROW_OVERHEAD
    };
    let indexes: Vec<&PersistenceIndexEntry> = if statements.overwrite {
        last_of_each(indexes, |index| (&index.index_id, &index.key, index.ts))
    } else {
        indexes.iter().collect()
    };
    let index_size = |index: &&PersistenceIndexEntry| {
        index.index_id.as_bytes().len()
            + index.key.len()
            + index.value.as_ref().map_or(0, |id| id.id.len())
            + ROW_OVERHEAD
    };
    let document_chunks = size_chunks(&documents, document_size);
    let index_chunks = size_chunks(&indexes, index_size);
    let bytes = documents.iter().map(document_size).sum::<usize>()
        + indexes.iter().map(index_size).sum::<usize>();
    if let ([document_rows], [index_rows], true) = (
        &document_chunks[..],
        &index_chunks[..],
        bytes <= BYTES_PER_INSERT,
    ) {
        let (document_columns, index_columns) = (
            DocumentColumns::new(document_rows)?,
            IndexColumns::new(index_rows)?,
        );
        let mut params = document_columns.params();
        params.extend(index_columns.params());
        tx.execute(&statements.both, &with_tenant(params, &scope))
            .map_err(definite)?;
        return Ok(1);
    }
    for chunk in document_chunks {
        let columns = DocumentColumns::new(chunk)?;
        tx.execute(
            &statements.documents,
            &with_tenant(columns.params(), &scope),
        )
        .map_err(definite)?;
        sent += 1;
    }
    for chunk in index_chunks {
        let columns = IndexColumns::new(chunk)?;
        tx.execute(&statements.indexes, &with_tenant(columns.params(), &scope))
            .map_err(definite)?;
        sent += 1;
    }
    // A commit with documents is found by `MAX(documents.ts)`. Only an index-only commit (a
    // backfill) needs the global, and the upsert keeps the larger value in one statement so
    // two concurrent persists cannot lower it. Commits with documents never touch this row,
    // so concurrent persists do not queue on it.
    if documents.is_empty() {
        if let Some(ts) = commit_timestamp(&[], &indexes) {
            tx.execute(
                &format!(
                    "INSERT INTO persistence_globals ({}key, json_value) VALUES ({}$1, $2)
                     ON CONFLICT {} DO UPDATE SET json_value = GREATEST(
                         persistence_globals.json_value::bigint, EXCLUDED.json_value::bigint)::text",
                    scope.cols(),
                    scope.vals(),
                    scope.conflict("key")
                ),
                &[
                    &PersistenceGlobalKey::MaxRepeatableTimestamp.as_str() as &(dyn ToSql + Sync),
                    &ts.as_u64().to_string(),
                ],
            )
            .map_err(definite)?;
            sent += 1;
        }
    }
    Ok(sent)
}

/// The columns of a chunk of document rows, as the arrays an insert binds.
struct DocumentColumns<'a> {
    ids: Vec<&'a [u8]>,
    timestamps: Vec<i64>,
    tables: Vec<&'a [u8]>,
    values: Vec<Option<&'a str>>,
    deleted: Vec<i32>,
    previous: Vec<Option<i64>>,
}

impl<'a> DocumentColumns<'a> {
    fn new(chunk: &[&'a DocumentLogEntry]) -> Result<Self, PersistError> {
        let mut columns = Self {
            ids: Vec::with_capacity(chunk.len()),
            timestamps: Vec::with_capacity(chunk.len()),
            tables: Vec::with_capacity(chunk.len()),
            values: Vec::with_capacity(chunk.len()),
            deleted: Vec::with_capacity(chunk.len()),
            previous: Vec::with_capacity(chunk.len()),
        };
        for document in chunk {
            columns.ids.push(&document.id.id);
            columns.timestamps.push(i64_ts(document.ts)?);
            columns.tables.push(document.id.tablet.as_bytes());
            columns.values.push(document.value.as_deref());
            columns.deleted.push(i32::from(document.value.is_none()));
            columns
                .previous
                .push(document.prev_ts.and_then(|ts| ts.to_i64().ok()));
        }
        Ok(columns)
    }

    fn params(&self) -> Vec<&(dyn ToSql + Sync)> {
        vec![
            &self.ids,
            &self.timestamps,
            &self.tables,
            &self.values,
            &self.deleted,
            &self.previous,
        ]
    }
}

/// The columns of a chunk of index rows, as the arrays an insert binds.
struct IndexColumns<'a> {
    index_ids: Vec<&'a [u8]>,
    timestamps: Vec<i64>,
    keys: Vec<&'a [u8]>,
    deleted: Vec<i32>,
    tables: Vec<Option<&'a [u8]>>,
    document_ids: Vec<Option<&'a [u8]>>,
}

impl<'a> IndexColumns<'a> {
    fn new(chunk: &[&'a PersistenceIndexEntry]) -> Result<Self, PersistError> {
        let mut columns = Self {
            index_ids: Vec::with_capacity(chunk.len()),
            timestamps: Vec::with_capacity(chunk.len()),
            keys: Vec::with_capacity(chunk.len()),
            deleted: Vec::with_capacity(chunk.len()),
            tables: Vec::with_capacity(chunk.len()),
            document_ids: Vec::with_capacity(chunk.len()),
        };
        for index in chunk {
            columns.index_ids.push(index.index_id.as_bytes());
            columns.timestamps.push(i64_ts(index.ts)?);
            columns.keys.push(&index.key);
            columns.deleted.push(i32::from(index.value.is_none()));
            columns
                .tables
                .push(index.value.as_ref().map(|id| id.tablet.as_bytes()));
            columns
                .document_ids
                .push(index.value.as_ref().map(|id| id.id.as_slice()));
        }
        Ok(columns)
    }

    fn params(&self) -> Vec<&(dyn ToSql + Sync)> {
        vec![
            &self.index_ids,
            &self.timestamps,
            &self.keys,
            &self.deleted,
            &self.tables,
            &self.document_ids,
        ]
    }
}

/// Most rows one INSERT of a commit sends. An array parameter has no limit of its own, so this and
/// `BYTES_PER_INSERT` only bound what one statement holds.
const ROWS_PER_INSERT: usize = 5_000;

/// About the most bytes one INSERT of a commit sends. A connection keeps a buffer as large as the
/// largest statement it ever sent (see `retire_if_swollen`), so a commit of many large documents is
/// several statements of this size, not one the size of the commit.
const BYTES_PER_INSERT: usize = 256 * 1024;

/// What a row costs in a statement beyond its variable-length values: its fixed columns and the
/// array element headers.
const ROW_OVERHEAD: usize = 48;

/// `rows` in runs of consecutive rows, each of at most `ROWS_PER_INSERT` rows and, unless one row is
/// larger on its own, at most `BYTES_PER_INSERT` bytes by `size`.
fn size_chunks<T>(rows: &[T], size: impl Fn(&T) -> usize) -> Vec<&[T]> {
    let mut chunks = Vec::new();
    let (mut start, mut bytes) = (0, 0);
    for (at, row) in rows.iter().enumerate() {
        let row_bytes = size(row);
        if at > start && (at - start >= ROWS_PER_INSERT || bytes + row_bytes > BYTES_PER_INSERT) {
            chunks.push(&rows[start..at]);
            start = at;
            bytes = 0;
        }
        bytes += row_bytes;
    }
    if start < rows.len() {
        chunks.push(&rows[start..]);
    }
    chunks
}

/// The last of the rows that share each key, in their order. Writing them one statement per row,
/// a later row replaced an earlier one; one statement cannot change a row twice, so the earlier
/// ones are not sent.
fn last_of_each<'a, T, K: std::hash::Hash + Eq>(
    rows: &'a [T],
    key: impl Fn(&'a T) -> K,
) -> Vec<&'a T> {
    let mut last = std::collections::HashMap::with_capacity(rows.len());
    for (at, row) in rows.iter().enumerate() {
        last.insert(key(row), at);
    }
    rows.iter()
        .enumerate()
        .filter(|(at, row)| last.get(&key(row)) == Some(at))
        .map(|(_, row)| row)
        .collect()
}

fn commit_timestamp(
    documents: &[&DocumentLogEntry],
    indexes: &[&PersistenceIndexEntry],
) -> Option<Timestamp> {
    documents
        .iter()
        .map(|document| document.ts)
        .chain(indexes.iter().map(|index| index.ts))
        .max()
}

fn read_global(
    inner: &mut Inner,
    scope: Scope,
    key: PersistenceGlobalKey,
) -> Result<Option<JsonValue>, PersistError> {
    let statement = inner.prepared(&format!(
        "SELECT json_value FROM persistence_globals WHERE {}key = $1",
        scope.and_at(2)
    ))?;
    let key = key.as_str();
    let row = inner
        .client
        .query_opt(&statement, &with_tenant(vec![&key], &scope))
        .map_err(definite)?;
    parse_global(row)
}

/// `params` and, for a tenant, its id after them (see [`Scope::param`]).
fn with_tenant<'a>(
    mut params: Vec<&'a (dyn ToSql + Sync)>,
    scope: &'a Scope,
) -> Vec<&'a (dyn ToSql + Sync)> {
    if let Some(id) = scope.param() {
        params.push(id);
    }
    params
}

fn parse_global(row: Option<Row>) -> Result<Option<JsonValue>, PersistError> {
    let Some(row) = row else {
        return Ok(None);
    };
    let text: String = row.get(0);
    serde_json::from_str(&text)
        .map(Some)
        .map_err(|err| PersistError::Definite(format!("bad global json: {err}")))
}

fn index_entry_from_row(row: &Row) -> Result<PersistenceIndexEntry, PersistError> {
    let index_id: Vec<u8> = row.get(0);
    let ts: i64 = row.get(1);
    let key: Vec<u8> = row.get(2);
    let deleted: i32 = row.get(3);
    let table_id: Option<Vec<u8>> = row.get(4);
    let document_id: Option<Vec<u8>> = row.get(5);
    let value = match (deleted != 0, table_id, document_id) {
        (false, Some(table_id), Some(document_id)) => Some(DocumentId::new(
            TabletId::from_bytes(&table_id)
                .map_err(|_| PersistError::Definite("table_id is not utf-8".into()))?,
            document_id,
        )),
        (false, _, _) => {
            return Err(PersistError::Definite(format!(
                "live index row at ts {ts} has no document"
            )))
        }
        (true, _, _) => None,
    };
    Ok(PersistenceIndexEntry {
        ts: Timestamp::from_i64(ts)
            .map_err(|_| PersistError::Definite(format!("bad index ts {ts}")))?,
        index_id: IndexId::from_bytes(&index_id)
            .map_err(|_| PersistError::Definite("index_id is not utf-8".into()))?,
        key,
        value,
    })
}

fn entry_from_row(row: &Row) -> Result<DocumentLogEntry, PersistError> {
    let id: Vec<u8> = row.get(0);
    let ts: i64 = row.get(1);
    let table_id: Vec<u8> = row.get(2);
    let json_value: Option<String> = row.get(3);
    let deleted: i32 = row.get(4);
    let prev_ts: Option<i64> = row.get(5);
    document_from_parts(id, ts, table_id, json_value, deleted != 0, prev_ts)
}

// The statements below are the ones a read runs most, kept as functions so that a test can ask
// Postgres how it plans exactly these (and not a copy of them) with many tenants in the tables.

/// Documents written in a timestamp range, `$1` up to but not including `$2`.
fn sql_load_documents(scope: Scope, order: Order) -> String {
    let ord = order_sql(order);
    let scoped = scope.and_at(3);
    format!(
        "SELECT id, ts, table_id, json_value, deleted, prev_ts FROM documents \
         WHERE {scoped}ts >= $1 AND ts < $2 ORDER BY ts {ord}, table_id {ord}, id {ord}"
    )
}

/// The revisions of document `$2` of table `$1` at or before `$3`, newest first: `$4` of them
/// after the first `$5`.
fn sql_document_history_page(scope: Scope) -> String {
    format!(
        "SELECT id, ts, table_id, json_value, deleted, prev_ts FROM documents \
         WHERE {}table_id = $1 AND id = $2 AND ts <= $3 ORDER BY ts DESC LIMIT $4 OFFSET $5",
        scope.and_at(6)
    )
}

/// Every revision of document `$2` of table `$1` at or before `$3`, newest first.
fn sql_document_history(scope: Scope) -> String {
    format!(
        "SELECT id, ts, table_id, json_value, deleted, prev_ts FROM documents \
         WHERE {}table_id = $1 AND id = $2 AND ts <= $3 ORDER BY ts DESC",
        scope.and_at(4)
    )
}

/// The newest revision of document `$2` of table `$1` before `$3`.
fn sql_previous_revision(scope: Scope) -> String {
    format!(
        "SELECT id, ts, table_id, json_value, deleted, prev_ts FROM documents \
         WHERE {}table_id = $1 AND id = $2 AND ts < $3 ORDER BY ts DESC LIMIT 1",
        scope.and_at(4)
    )
}

/// The revision of document `$2` of table `$1` at `$3`.
fn sql_exact_revision(scope: Scope) -> String {
    format!(
        "SELECT id, ts, table_id, json_value, deleted, prev_ts FROM documents \
         WHERE {}table_id = $1 AND id = $2 AND ts = $3",
        scope.and_at(4)
    )
}

/// A page of the documents written from `$1` up to but not including `$2`, newest first: `$3` of
/// them after the first `$4`. `$5` is the one table the page holds, or the one it leaves out.
/// One table is read along `documents_by_table_and_ts`.
fn sql_load_documents_page(scope: Scope, filter: LogFilter<'_>) -> String {
    let (table, order, tenant) = match (filter.only, filter.except) {
        (Some(_), _) => ("table_id = $5 AND ", "ts DESC, id DESC", 6),
        (None, Some(_)) => ("table_id <> $5 AND ", "ts DESC, table_id DESC, id DESC", 6),
        (None, None) => ("", "ts DESC, table_id DESC, id DESC", 5),
    };
    let scoped = scope.and_at(tenant);
    format!(
        "SELECT id, ts, table_id, json_value, deleted, prev_ts FROM documents \
         WHERE {scoped}{table}ts >= $1 AND ts < $2 ORDER BY {order} LIMIT $3 OFFSET $4"
    )
}

fn clamp_i64(value: usize) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

/// The newest revision of document `$2` of table `$1` at or before `$3`.
fn sql_latest_document(scope: Scope) -> String {
    format!(
        "SELECT id, ts, table_id, json_value, deleted, prev_ts FROM documents \
         WHERE {}table_id = $1 AND id = $2 AND ts <= $3 ORDER BY ts DESC LIMIT 1",
        scope.and_at(4)
    )
}

/// Each document of table `$1[i]` and id `$2[i]` at its newest revision at or before `$3`, for the
/// ids that have one. Each id is found as `sql_latest_document` finds it, by the index on
/// (table_id, id, ts).
fn sql_latest_documents(scope: Scope) -> String {
    format!(
        "SELECT d.id, d.ts, d.table_id, d.json_value, d.deleted, d.prev_ts \
         FROM UNNEST($1::bytea[], $2::bytea[]) AS k(table_id, id) \
         CROSS JOIN LATERAL ( \
             SELECT id, ts, table_id, json_value, deleted, prev_ts FROM documents \
             WHERE {}table_id = k.table_id AND id = k.id AND ts <= $3 \
             ORDER BY ts DESC LIMIT 1 \
         ) d",
        scope.and_at(4)
    )
}

/// Document rows from six arrays, one element per row: id, ts, table_id, json_value, deleted,
/// prev_ts. With `overwrite`, a row replaces the one with its key.
fn sql_insert_documents(scope: Scope, overwrite: bool) -> String {
    insert_documents(scope, overwrite, 1, 7)
}

/// Index rows from six arrays, one element per row: index_id, ts, key, deleted, table_id,
/// document_id. With `overwrite`, a row replaces the one with its key.
fn sql_insert_indexes(scope: Scope, overwrite: bool) -> String {
    insert_indexes(scope, overwrite, 1, 7)
}

/// `sql_insert_documents` (`$1` to `$6`) and `sql_insert_indexes` (`$7` to `$12`) in one
/// statement.
fn sql_insert_both(scope: Scope, overwrite: bool) -> String {
    format!(
        "WITH written AS ({}) {}",
        insert_documents(scope, overwrite, 1, 13),
        insert_indexes(scope, overwrite, 7, 13)
    )
}

/// The arrays are `$first` to `$first + 5`, and the tenant is `$tenant`.
fn insert_documents(scope: Scope, overwrite: bool, first: usize, tenant: usize) -> String {
    let [a, b, c, d, e, f] = std::array::from_fn(|at| first + at);
    let mut sql = format!(
        "INSERT INTO documents ({}id, ts, table_id, json_value, deleted, prev_ts) \
         SELECT {}r.* FROM UNNEST(${a}::bytea[], ${b}::int8[], ${c}::bytea[], ${d}::text[], \
         ${e}::int4[], ${f}::int8[]) AS r",
        scope.cols(),
        scope.vals_at(tenant)
    );
    if overwrite {
        sql.push_str(&format!(
            " ON CONFLICT {} DO UPDATE SET json_value = EXCLUDED.json_value, \
             deleted = EXCLUDED.deleted, prev_ts = EXCLUDED.prev_ts",
            scope.conflict("ts, table_id, id")
        ));
    }
    sql
}

/// The arrays are `$first` to `$first + 5`, and the tenant is `$tenant`.
fn insert_indexes(scope: Scope, overwrite: bool, first: usize, tenant: usize) -> String {
    let [a, b, c, d, e, f] = std::array::from_fn(|at| first + at);
    let mut sql = format!(
        "INSERT INTO indexes ({}index_id, ts, key, deleted, table_id, document_id) \
         SELECT {}r.* FROM UNNEST(${a}::bytea[], ${b}::int8[], ${c}::bytea[], ${d}::int4[], \
         ${e}::bytea[], ${f}::bytea[]) AS r",
        scope.cols(),
        scope.vals_at(tenant)
    );
    if overwrite {
        sql.push_str(&format!(
            " ON CONFLICT {} DO UPDATE SET deleted = EXCLUDED.deleted, \
             table_id = EXCLUDED.table_id, document_id = EXCLUDED.document_id",
            scope.conflict("index_id, key, ts")
        ));
    }
    sql
}

/// The statement behind `index_scan` and `index_scan_ranges`: the live document of each key of an
/// index at a read timestamp, the keys picked by `key_filter` (`$1` is the index, `$2` the read
/// timestamp, and the filter's own parameters follow, then the tenant as `$tenant`), in key order.
///
/// It takes the latest row of each key in one read in key order, and looks up the latest revision
/// of each document by its id. Nothing is joined on a timestamp, so no size that Postgres guesses
/// wrong makes it read all that the tenant has for every key.
fn sql_index_scan(scope: Scope, key_filter: &str, ord: &str, tenant: usize) -> String {
    // Both tables carry the tenant, so a lookup cannot pick up a row of another tenant that
    // happens to share an index id, key, table id or document id.
    let (on_index, on_document) = (scope.and_at(tenant), scope.and_in_at("D", tenant));
    format!(
        r#"
SELECT B.key, C.ts, B.document_id, C.table_id, C.json_value, C.prev_ts
FROM (
    SELECT DISTINCT ON (key) key, deleted, table_id, document_id
    FROM indexes
    WHERE {on_index}index_id = $1 AND ts <= $2 AND {key_filter}
    ORDER BY key {ord}, ts DESC
) B
CROSS JOIN LATERAL (
    SELECT D.ts, D.table_id, D.json_value, D.prev_ts, D.deleted
    FROM documents D
    WHERE {on_document}D.table_id = B.table_id AND D.id = B.document_id AND D.ts <= $2
    ORDER BY D.ts DESC
    LIMIT 1
) C
WHERE B.deleted = 0 AND C.deleted = 0
ORDER BY B.key {ord}
"#
    )
}

/// The first rows of `sql_index_scan`, ascending, for keys from `$3` (to `$4` when `bounded`), no
/// more than the next parameter. The tenant is the last.
///
/// It reads the primary key in its own order, and keeps the last row of each key, which is its
/// latest. `lead` finds the last row in the same pass, so nothing is sorted and the read stops at
/// the limit. The `DISTINCT ON` of `sql_index_scan` sorts by `ts DESC` within each key, and a
/// subquery for the latest row of each key probes the index again for every row.
fn sql_index_scan_page(scope: Scope, bounded: bool) -> String {
    let (upper, limit) = if bounded {
        (" AND I.key < $4", 5)
    } else {
        ("", 4)
    };
    let tenant = limit + 1;
    let (on_index, on_document) = (scope.and_in_at("I", tenant), scope.and_in_at("D", tenant));
    format!(
        r#"
SELECT B.key, C.ts, B.document_id, C.table_id, C.json_value, C.prev_ts
FROM (
    SELECT I.key, I.deleted, I.table_id, I.document_id,
           lead(I.key) OVER (ORDER BY I.key, I.ts) AS next_key
    FROM indexes I
    WHERE {on_index}I.index_id = $1 AND I.ts <= $2 AND I.key >= $3{upper}
) B
CROSS JOIN LATERAL (
    SELECT D.ts, D.table_id, D.json_value, D.prev_ts, D.deleted
    FROM documents D
    WHERE {on_document}D.table_id = B.table_id AND D.id = B.document_id AND D.ts <= $2
    ORDER BY D.ts DESC
    LIMIT 1
) C
WHERE (B.next_key IS NULL OR B.next_key <> B.key) AND B.deleted = 0 AND C.deleted = 0
ORDER BY B.key ASC
LIMIT ${limit}
"#
    )
}

/// The rows of index `$1` from key `$3` (to `$4` when `bounded`) at or before timestamp `$2`, in
/// key order, and with `capped` no more than the next parameter. The tenant is the last.
fn sql_index_scan_ids(
    scope: Scope,
    bounded: bool,
    ord: &str,
    capped: bool,
    counted: bool,
) -> String {
    let (upper, mut next) = if bounded {
        (" AND key < $4", 5)
    } else {
        ("", 4)
    };
    let cap = if capped {
        next += 1;
        format!(" LIMIT ${}", next - 1)
    } else {
        String::new()
    };
    let scoped = scope.and_at(next);
    let total = if counted {
        format!(", ({})", sql_index_count(scope, upper, next))
    } else {
        String::new()
    };
    format!(
        "SELECT key, deleted, table_id, document_id{total} FROM indexes \
         WHERE {scoped}index_id = $1 AND ts <= $2 AND key >= $3{upper} \
         ORDER BY key {ord}, ts {ord}{cap}"
    )
}

/// How many documents have a live row in index `$1` from key `$3` (up to `$4` when `upper` names
/// it) at timestamp `$2`: the latest row of each key, read backward along the primary key, unless
/// it is a tombstone.
fn sql_index_count(scope: Scope, upper: &str, tenant: usize) -> String {
    let scoped = scope.and_at(tenant);
    format!(
        "SELECT count(DISTINCT document_id) FROM (SELECT DISTINCT ON (key) deleted, document_id \
         FROM indexes WHERE {scoped}index_id = $1 AND ts <= $2 AND key >= $3{upper} \
         ORDER BY key DESC, ts DESC) AS live WHERE deleted = 0"
    )
}

/// For each index `$1[i]`, how many of its rows from key `$2[i]` up to but not including `$3[i]` are at
/// or before timestamp `$4`, counting no further than `$5`, in the order of the arrays.
fn sql_index_sizes(scope: Scope) -> String {
    let scoped = scope.and_at(6);
    format!(
        "SELECT (SELECT count(*) FROM (SELECT 1 FROM indexes \
             WHERE {scoped}index_id = r.index_id AND ts <= $4 \
             AND key >= r.first AND key < r.past LIMIT $5) AS held) \
         FROM UNNEST($1::bytea[], $2::bytea[], $3::bytea[]) \
             WITH ORDINALITY AS r(index_id, first, past, place) \
         ORDER BY r.place"
    )
}

/// What the commits from timestamp `$1` up to but not including `$2` wrote to the indexes: what
/// a reader in another process turns into write-log entries.
fn sql_load_index_writes(scope: Scope) -> String {
    format!(
        "SELECT index_id, ts, key, deleted, table_id, document_id FROM indexes \
         WHERE {}ts >= $1 AND ts < $2 ORDER BY ts, index_id, key",
        scope.and_at(3)
    )
}

/// The newest timestamp written: the newest document, or the global an index-only commit keeps
/// (key `$1`).
fn sql_max_ts(scope: Scope) -> String {
    format!(
        "SELECT GREATEST(
         (SELECT MAX(ts) FROM documents{}),
         (SELECT json_value::bigint FROM persistence_globals
          WHERE {}key = $1 AND json_value ~ '^[0-9]+$')
     )",
        scope.where_at(2),
        scope.and_at(2)
    )
}

/// The most intervals one statement of `index_scan_ranges` holds. The planner works on every
/// alternative of an `OR` and the time it takes grows faster than their number, so a longer list is
/// several statements: past about fifty a range costs more than it saves in round trips. (Its own
/// name, not `refhir_persistence::RANGES_PER_STATEMENT`, which is what a backend that does not say
/// otherwise holds: `ranges_per_statement` says this one.)
const ARMS_PER_STATEMENT: usize = 50;

/// How many arms a statement of `index_scan_ranges` has: the least of these that fits the
/// intervals asked for, so that a few dozen different counts make a few different statements.
const STATEMENT_SIZES: [usize; 7] = [1, 2, 4, 8, 16, 32, ARMS_PER_STATEMENT];

/// Most statements of `index_scan_ranges` a connection keeps prepared.
const MAX_PREPARED_RANGES: usize = 64;

/// Most other statements a connection keeps prepared (see `Inner::prepared`): a few for each tenant
/// it has served lately.
const MAX_PREPARED_STATEMENTS: usize = 64;

/// Most ids one statement of `latest_documents` asks for.
const IDS_PER_READ: usize = 5_000;

/// A row of the statement `scan_sql` makes, as the row `index_scan` returns.
fn scan_row(index_id: &IndexId, row: &Row) -> Result<IndexScanRow, PersistError> {
    let key: Vec<u8> = row.get(0);
    let row_ts: i64 = row.get(1);
    let document_id: Vec<u8> = row.get(2);
    let table_id: Vec<u8> = row.get(3);
    let json_value: Option<String> = row.get(4);
    let prev_ts: Option<i64> = row.get(5);
    let json_value = json_value.ok_or_else(|| {
        PersistError::Definite(format!(
            "index {} points at a document with no json at ts {row_ts}",
            index_id.as_str()
        ))
    })?;
    let entry = document_from_parts(
        document_id,
        row_ts,
        table_id,
        Some(json_value),
        false,
        prev_ts,
    )?;
    let value = entry.value.expect("live document");
    Ok(IndexScanRow {
        key,
        document: LatestDocument {
            ts: entry.ts,
            id: entry.id,
            value,
            prev_ts: entry.prev_ts,
        },
    })
}

fn order_sql(order: Order) -> &'static str {
    match order {
        Order::Asc => "ASC",
        Order::Desc => "DESC",
    }
}

fn i64_ts(ts: Timestamp) -> Result<i64, PersistError> {
    ts.to_i64()
        .map_err(|_| PersistError::Definite(format!("timestamp {ts} does not fit in i64")))
}

/// Opens a connection on a thread of its own.
///
/// The synchronous `postgres` client starts a runtime to connect, and Tokio refuses that on a
/// thread that is part of another runtime. The server connects from startup code that runs on
/// one, and the pool opens connections on demand from request threads, so every connection is
/// made here, on a plain thread, and then handed back. Once connected the client can be used
/// from any thread.
///
/// TLS comes from the `ssl*` parameters of `url` (see [`tls`]); without `sslmode` the
/// connection is not encrypted.
pub(crate) fn connect_client(url: &str) -> Result<Client, PersistError> {
    connect_client_tuned(url, |_| {})
}

/// [`connect_client`] with `tune` applied to the connection's settings first (keepalives, say).
pub(crate) fn connect_client_tuned(
    url: &str,
    tune: impl FnOnce(&mut postgres::Config),
) -> Result<Client, PersistError> {
    let (rest, settings, mode_given) = tls::split_noting_mode(url).map_err(definite)?;
    let mut config: postgres::Config = rest.parse().map_err(definite)?;
    tune(&mut config);
    if tls::plaintext_over_network(&config, mode_given) {
        static WARNED: std::sync::Once = std::sync::Once::new();
        WARNED.call_once(|| {
            tracing::warn!(
                target: "refhir",
                "the Postgres connection string names a host that is not on this machine and \
                 has no sslmode, so passwords and data cross the network unencrypted. Set \
                 sslmode=verify-full (or sslmode=disable to keep plain text and stop this warning)"
            );
        });
    }
    // Like libpq, never use TLS over a Unix socket: it is a local, access-controlled channel.
    let local = tls::all_unix_sockets(&config);
    config.ssl_mode(if local {
        postgres::config::SslMode::Disable
    } else {
        settings.mode.driver_mode()
    });
    let connector = if local {
        None
    } else {
        settings.connector().map_err(definite)?
    };
    std::thread::Builder::new()
        .name("refhir-pg-connect".into())
        .spawn(move || match connector {
            Some(connector) => config.connect(connector),
            None => config.connect(NoTls),
        })
        .map_err(|err| definite(format!("connection thread: {err}")))?
        .join()
        .map_err(|_| definite("the connection thread panicked"))?
        .map_err(definite)
}

/// Tells the database which tenant a connection serves, which the row-level security policies
/// read (migration 0003 of the shared layout). A connection that has not said sees no tenant's
/// rows. Nothing to say for the classic layout.
pub(crate) fn set_tenant(client: &mut Client, scope: Scope) -> Result<(), PersistError> {
    if let Scope::Tenant(id) = scope {
        client
            .batch_execute(&format!(
                "SELECT set_config('refhir.tenant', '{id}', false)"
            ))
            .map_err(definite)?;
    }
    Ok(())
}

/// A connection for a pool: it serves `scope`, and no statement on it runs longer than
/// `refhir_persistence::statement_timeout`.
pub(crate) fn connect_pooled(url: &str, scope: Scope) -> Result<Client, PersistError> {
    let mut client = connect_client(url)?;
    prepare_pooled(&mut client, scope)?;
    Ok(client)
}

/// Makes `client`, already connected, one that [`connect_pooled`] would have made. One round trip.
pub(crate) fn prepare_pooled(client: &mut Client, scope: Scope) -> Result<(), PersistError> {
    let mut sql = match refhir_persistence::statement_timeout() {
        Some(limit) => format!("SET statement_timeout = {}; ", limit.as_millis()),
        None => String::new(),
    };
    if let Scope::Tenant(id) = scope {
        sql.push_str(&format!(
            "SELECT set_config('refhir.tenant', '{id}', false)"
        ));
    }
    if sql.is_empty() {
        return Ok(());
    }
    client.batch_execute(&sql).map_err(definite)
}

/// [`connect_client`], for a connection that reads or writes the rows of `scope`.
pub(crate) fn connect_client_for(url: &str, scope: Scope) -> Result<Client, PersistError> {
    let mut client = connect_client(url)?;
    set_tenant(&mut client, scope)?;
    Ok(client)
}

/// Whether row-level security binds the role this connection is, and a warning when it does not,
/// since then another tenant's rows are kept out of reach by the process's own statements alone.
pub(crate) fn check_row_security(client: &mut Client, scope: Scope) -> bool {
    if scope == Scope::Classic {
        return false;
    }
    let bypass = client.query_one(
        "SELECT rolsuper OR rolbypassrls, current_user::text FROM pg_roles WHERE rolname = current_user",
        &[],
    );
    match bypass {
        Ok(row) if row.get::<_, bool>(0) => {
            tracing::warn!(
                target: "refhir",
                "the database role `{}` is a superuser or bypasses row-level security, so the \
                 database does not keep this tenant away from other tenants' rows: only this \
                 process's own statements do. Connect as a role that is neither (see \
                 docs/clustering.md)",
                row.get::<_, String>(1)
            );
            false
        }
        Ok(_) => true,
        Err(err) => {
            tracing::warn!(target: "refhir", "cannot tell whether row-level security applies: {err}");
            false
        }
    }
}

/// What to say about a failure. `postgres::Error` prints only "db error", which hides the
/// reason; this adds the server's message, code and detail.
pub(crate) trait ErrorText {
    fn error_text(&self) -> String;
}

impl ErrorText for postgres::Error {
    fn error_text(&self) -> String {
        if let Some(db) = self.as_db_error() {
            let mut text = format!(
                "{}: {} (SQLSTATE {})",
                db.severity(),
                db.message(),
                db.code().code()
            );
            if let Some(detail) = db.detail() {
                text.push_str(&format!(". {detail}"));
            }
            if let Some(hint) = db.hint() {
                text.push_str(&format!(". Hint: {hint}"));
            }
            return text;
        }
        let mut text = self.to_string();
        let mut source = std::error::Error::source(self);
        while let Some(cause) = source {
            text.push_str(&format!(": {cause}"));
            source = cause.source();
        }
        text
    }
}

impl ErrorText for String {
    fn error_text(&self) -> String {
        self.clone()
    }
}

impl ErrorText for &str {
    fn error_text(&self) -> String {
        (*self).to_string()
    }
}

impl ErrorText for std::io::Error {
    fn error_text(&self) -> String {
        self.to_string()
    }
}

pub(crate) fn definite(err: impl ErrorText) -> PersistError {
    PersistError::Definite(err.error_text())
}

fn uncertain(err: impl ErrorText) -> PersistError {
    PersistError::Uncertain(err.error_text())
}

mod auth_store;
mod conformance_store;
mod governance_store;
mod job_store;

#[cfg(test)]
mod tenancy_tests;

#[cfg(test)]
mod tenancy_store_tests;

#[cfg(test)]
mod announce_tests;

#[cfg(test)]
mod tenancy_catalog_tests;

#[cfg(test)]
mod tenancy_rls_tests;

#[cfg(test)]
mod tenancy_foreign_tests;

#[cfg(test)]
mod tenancy_shared_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use refhir_persistence::conformance;
    use refhir_persistence::ConformanceStore as _;

    /// The Postgres URL for tests. CI sets `REFHIR_REQUIRE_POSTGRES` so a missing database
    /// fails the test instead of letting it pass without running anything.
    pub(crate) fn test_url(what: &str) -> Option<String> {
        match std::env::var("REFHIR_TEST_POSTGRES_URL") {
            Ok(url) => Some(url),
            Err(_) if std::env::var("REFHIR_REQUIRE_POSTGRES").is_ok() => {
                panic!(
                    "REFHIR_REQUIRE_POSTGRES is set but REFHIR_TEST_POSTGRES_URL is not ({what})"
                )
            }
            Err(_) => {
                eprintln!("REFHIR_TEST_POSTGRES_URL unset, skipping {what}");
                None
            }
        }
    }

    #[test]
    fn postgres_log_roundtrip_when_configured() {
        let Some(url) = test_url("postgres conformance") else {
            return;
        };
        let persistence = PostgresPersistence::connect(&url).expect("connect");
        {
            let mut guard = persistence.inner.lock().expect("postgres");
            guard
                .client
                .batch_execute(
                    "DELETE FROM indexes; DELETE FROM documents; DELETE FROM persistence_globals; \
                     DELETE FROM binary_objects;",
                )
                .expect("clean");
        }
        conformance::exercise(&persistence);
        conformance::exercise_index_scan_ids(&persistence);
        conformance::exercise_index_sizes(&persistence);
        conformance::exercise_index_scan_ranges(&persistence);
        conformance::exercise_index_scan_page(&persistence);
        conformance::exercise_older_snapshots(&persistence);
        conformance::exercise_index_scan_ids_counted(&persistence);
        conformance::exercise_log_pages(&persistence);
    }

    /// A point read from async code and from a blocking task: `cargo test -p refhir-postgres
    /// --release -- --ignored --nocapture point_read_from_a_runtime`.
    #[test]
    #[ignore]
    fn point_read_from_a_runtime() {
        let Some(url) = test_url("postgres point read cost") else {
            return;
        };
        let persistence = Arc::new(PostgresPersistence::connect(&url).expect("connect"));
        let id = DocumentId::new(TabletId::new("bench"), b"one");
        let ts = persistence
            .max_ts()
            .unwrap()
            .map_or(1, |ts| ts.as_u64() + 1);
        let ts = Timestamp::from_u64(ts).unwrap();
        persistence
            .write(
                &[DocumentLogEntry {
                    ts,
                    id: id.clone(),
                    value: Some("{}".into()),
                    prev_ts: None,
                }],
                &[],
                ConflictStrategy::Error,
            )
            .unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let reads = 5_000u32;
        let (p, i) = (persistence.clone(), id.clone());
        let blocking = runtime.block_on(async move {
            tokio::task::spawn_blocking(move || {
                let started = std::time::Instant::now();
                for _ in 0..reads {
                    p.latest_document(&i, ts).unwrap();
                }
                started.elapsed() / reads
            })
            .await
            .unwrap()
        });
        let (p, i) = (persistence.clone(), id.clone());
        let in_task = runtime.block_on(async move {
            tokio::spawn(async move {
                let started = std::time::Instant::now();
                for _ in 0..reads {
                    p.latest_document(&i, ts).unwrap();
                }
                started.elapsed() / reads
            })
            .await
            .unwrap()
        });
        let started = std::time::Instant::now();
        for _ in 0..reads {
            persistence.latest_document(&id, ts).unwrap();
        }
        let plain = started.elapsed() / reads;
        eprintln!("latest_document: {blocking:?} in a blocking task, {in_task:?} in a task, {plain:?} off any runtime");
    }

    /// A pool connection stops a statement that runs too long; a package install does not.
    #[test]
    fn pool_connections_limit_how_long_a_statement_runs_when_configured() {
        let Some(url) = test_url("postgres statement timeout") else {
            return;
        };
        let persistence = PostgresPersistence::connect(&url).expect("connect");
        let mut guard = persistence.inner.lock().expect("postgres");
        let limit: String = guard
            .client
            .query_one("SHOW statement_timeout", &[])
            .unwrap()
            .get(0);
        assert_eq!(limit, "5min");
        let mut tx = guard.client.transaction().unwrap();
        crate::conformance_store::unlimited_for_test(&mut tx);
        let inside: String = tx.query_one("SHOW statement_timeout", &[]).unwrap().get(0);
        assert_eq!(inside, "0");
        tx.rollback().unwrap();
    }

    #[test]
    fn postgres_auth_store_when_configured() {
        let Some(url) = test_url("postgres auth store") else {
            return;
        };
        let persistence = PostgresPersistence::connect(&url).expect("connect");
        {
            let mut guard = persistence.inner.lock().expect("postgres");
            guard
                .client
                .batch_execute("DELETE FROM smart_oauth;")
                .expect("clean");
        }
        refhir_persistence::auth::exercise(&persistence);
    }

    /// A database of its own. The writer lease is an advisory lock, which is per database, and
    /// the other tests here wipe the shared one while these run.
    pub(crate) fn fresh_database(admin_url: &str, tag: &str) -> String {
        use std::sync::atomic::{AtomicU32, Ordering};
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let name = format!(
            "refhir_t_{tag}_{}_{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        );
        let mut admin = Client::connect(admin_url, NoTls).expect("admin connection");
        admin
            .batch_execute(&format!("CREATE DATABASE {name}"))
            .expect("create database");
        crate::test_support::with_database(admin_url, &name)
    }

    /// The documents and index rows of a commit of `n` small documents at `ts`, ids `{prefix}-i`.
    fn commit_rows(
        n: usize,
        ts: u64,
        prefix: &str,
    ) -> (Vec<DocumentLogEntry>, Vec<PersistenceIndexEntry>) {
        let ts = Timestamp::from_u64(ts).unwrap();
        let tablet = TabletId::new("Slot");
        let mut documents = Vec::new();
        let mut indexes = Vec::new();
        for at in 0..n {
            let name = format!("{prefix}-{at}");
            let id = DocumentId::new(tablet.clone(), name.as_bytes());
            documents.push(DocumentLogEntry {
                ts,
                id: id.clone(),
                value: Some(format!("{{\"id\":\"{name}\"}}")),
                prev_ts: None,
            });
            for index in ["Slot/by_id", "Slot/status", "Slot/start"] {
                indexes.push(PersistenceIndexEntry {
                    ts,
                    index_id: IndexId::new(index),
                    key: format!("{name}/{index}").into_bytes(),
                    value: Some(id.clone()),
                });
            }
        }
        (documents, indexes)
    }

    #[test]
    fn postgres_bulk_load_holds_index_rows_until_read_or_end_when_configured() {
        let Some(admin) = test_url("postgres bulk load held rows") else {
            return;
        };
        let url = fresh_database(&admin, "pgheld");
        let p = PostgresPersistence::connect(&url).expect("connect");
        let count = |index: &str| -> i64 {
            let mut guard = p.inner.lock().unwrap();
            guard
                .client
                .query_one(
                    "SELECT count(*) FROM indexes WHERE index_id = $1",
                    &[&index.as_bytes()],
                )
                .unwrap()
                .get(0)
        };
        let held_table = |p: &PostgresPersistence| -> bool {
            let mut guard = p.inner.lock().unwrap();
            guard
                .client
                .query_one("SELECT to_regclass('indexes_held') IS NOT NULL", &[])
                .unwrap()
                .get(0)
        };

        p.begin_bulk_load().unwrap();
        let (documents, indexes) = commit_rows(4, 2, "a");
        p.write_bulk(&documents, &indexes).unwrap();
        assert_eq!((count("Slot/status"), count("Slot/start")), (0, 0));

        p.reveal_bulk_rows(Some(&[IndexId::new("Slot/status")]))
            .unwrap();
        assert_eq!((count("Slot/status"), count("Slot/start")), (4, 0));
        let (documents, indexes) = commit_rows(3, 3, "b");
        p.write_bulk(&documents, &indexes).unwrap();
        assert_eq!((count("Slot/status"), count("Slot/start")), (7, 0));

        p.end_bulk_load().unwrap();
        assert_eq!(
            (
                count("Slot/status"),
                count("Slot/start"),
                count("Slot/by_id")
            ),
            (7, 7, 7)
        );
        assert!(!held_table(&p));

        // A stopped load leaves its table: the next run's clean-up removes it.
        p.begin_bulk_load().unwrap();
        let (documents, indexes) = commit_rows(2, 4, "c");
        p.write_bulk(&documents, &indexes).unwrap();
        let again = PostgresPersistence::connect(&url).expect("connect");
        again
            .discard_after(Timestamp::from_u64(3).unwrap())
            .unwrap();
        assert!(!held_table(&again));
        assert_eq!(count("Slot/start"), 7);
    }

    /// Writes rows in one transaction as `write` does, and says how many statements that took.
    fn statements_for(
        p: &PostgresPersistence,
        documents: &[DocumentLogEntry],
        indexes: &[PersistenceIndexEntry],
        strategy: ConflictStrategy,
    ) -> Result<usize, PersistError> {
        let mut guard = p.inner.lock()?;
        let inner: &mut Inner = &mut guard;
        let statements = WriteStatements::prepare(inner, p.scope, strategy)?;
        let mut tx = inner.client.transaction().map_err(definite)?;
        let sent = write_in_tx(&mut tx, &statements, p.scope, documents, indexes)?;
        tx.commit().map_err(definite)?;
        Ok(sent)
    }

    /// A commit is one statement for both tables, however many rows it has, until a statement
    /// would grow past its bound; what it wrote reads back as written, all ids at once; and a key that is
    /// already there fails the whole commit, as a statement per row did.
    #[test]
    fn a_commit_of_many_rows_is_a_few_statements() {
        let Some(admin) = test_url("postgres batched writes") else {
            return;
        };
        let p = PostgresPersistence::connect(&fresh_database(&admin, "batched")).unwrap();
        for (n, ts) in [(1, 1), (10, 2), (1_000, 3)] {
            let (documents, indexes) = commit_rows(n, ts, &format!("c{ts}"));
            let sent = statements_for(&p, &documents, &indexes, ConflictStrategy::Error).unwrap();
            // Past `BYTES_PER_INSERT` together, each table has a statement of its own.
            let expected = if n < 1_000 { 1 } else { 2 };
            assert_eq!(sent, expected, "a commit of {n} documents");
        }

        // Large documents are split into statements of a bounded size, not one per row.
        let (mut documents, indexes) = commit_rows(1_000, 4, "big");
        for document in &mut documents {
            document.value = Some(format!("{{\"text\":\"{}\"}}", "x".repeat(2_000)));
        }
        let sent = statements_for(&p, &documents, &indexes, ConflictStrategy::Error).unwrap();
        let bytes = 1_000 * 2_000;
        assert!(
            (bytes / BYTES_PER_INSERT..=bytes / BYTES_PER_INSERT + 3).contains(&sent),
            "{sent} statements for {bytes} bytes"
        );

        let ts3 = Timestamp::from_u64(3).unwrap();
        let ids: Vec<DocumentId> = commit_rows(1_000, 3, "c3")
            .0
            .into_iter()
            .map(|document| document.id)
            .collect();
        let found = p.latest_documents(&ids, ts3).unwrap();
        assert_eq!(found.len(), ids.len());
        for (id, entry) in ids.iter().zip(&found) {
            let entry = entry.as_ref().expect("written");
            assert_eq!(&entry.id, id);
            assert_eq!(entry.ts, ts3);
            let name = id.id_str().unwrap();
            assert_eq!(
                entry.value.as_deref(),
                Some(&*format!("{{\"id\":\"{name}\"}}"))
            );
        }
        let index = p
            .index_scan(
                &IndexId::new("Slot/status"),
                ts3,
                &Interval::all(),
                Order::Asc,
            )
            .unwrap();
        assert_eq!(index.len(), 1_011);

        // A commit with one document whose key is taken fails whole: none of its rows are there.
        let (mut documents, mut indexes) = commit_rows(5, 3, "late");
        let (taken, taken_index) = commit_rows(1, 3, "c3");
        documents.extend(taken);
        indexes.extend(taken_index);
        let failed = p.write(&documents, &indexes, ConflictStrategy::Error);
        assert!(
            matches!(failed, Err(PersistError::Definite(_))),
            "{failed:?}"
        );
        let late: Vec<DocumentId> = documents
            .iter()
            .map(|document| document.id.clone())
            .collect();
        let after = p.latest_documents(&late, ts3).unwrap();
        assert!(after[..5].iter().all(Option::is_none), "{after:?}");
        assert!(after[5].is_some());

        // With `Overwrite` a later row of the same key replaces an earlier one, in one call too.
        let (mut documents, indexes) = commit_rows(2, 3, "c3");
        documents[1] = DocumentLogEntry {
            value: Some("{\"replaced\":2}".into()),
            ..documents[0].clone()
        };
        documents[0].value = Some("{\"replaced\":1}".into());
        p.write(&documents, &indexes, ConflictStrategy::Overwrite)
            .unwrap();
        let replaced = p.latest_document(&documents[0].id, ts3).unwrap().unwrap();
        assert_eq!(replaced.value.as_deref(), Some("{\"replaced\":2}"));
    }

    #[test]
    fn rows_are_chunked_by_count_and_size() {
        let rows = vec![10usize; 12_000];
        let chunks = size_chunks(&rows, |row| *row);
        assert_eq!(
            chunks.iter().map(|chunk| chunk.len()).collect::<Vec<_>>(),
            [ROWS_PER_INSERT, ROWS_PER_INSERT, 2_000]
        );
        let big = vec![BYTES_PER_INSERT / 2 + 1; 3];
        assert_eq!(size_chunks(&big, |row| *row).len(), 3);
        let huge = vec![BYTES_PER_INSERT * 3];
        assert_eq!(size_chunks(&huge, |row| *row).len(), 1);
        assert!(size_chunks(&Vec::<usize>::new(), |row| *row).is_empty());
    }

    fn write_doc(p: &PostgresPersistence, ts: u64, name: &str) -> Result<(), PersistError> {
        let id = DocumentId::new(TabletId::new("lease"), name.as_bytes());
        let ts = Timestamp::from_u64(ts).unwrap();
        p.write(
            &[DocumentLogEntry {
                ts,
                id: id.clone(),
                value: Some("{}".into()),
                prev_ts: None,
            }],
            &[PersistenceIndexEntry {
                ts,
                index_id: IndexId::new("lease/by_id"),
                key: name.as_bytes().to_vec(),
                value: Some(id),
            }],
            ConflictStrategy::Error,
        )
    }

    fn acquire_within(p: &PostgresPersistence, seconds: u64) -> Lease {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(seconds);
        loop {
            match p.try_acquire_writer_lease().expect("lease attempt") {
                Lease::Busy if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                other => return other,
            }
        }
    }

    #[test]
    fn only_one_process_holds_the_writer_lease() {
        let Some(admin) = test_url("postgres writer lease") else {
            return;
        };
        let url = fresh_database(&admin, "lease");
        let first = PostgresPersistence::connect(&url).unwrap();
        let second = PostgresPersistence::connect(&url).unwrap();

        assert_eq!(
            first.try_acquire_writer_lease().unwrap(),
            Lease::Held { epoch: 1 }
        );
        // Asking again is the same lease, not a new epoch.
        assert_eq!(
            first.try_acquire_writer_lease().unwrap(),
            Lease::Held { epoch: 1 }
        );
        assert_eq!(second.try_acquire_writer_lease().unwrap(), Lease::Busy);

        // When the holder's session ends, the next process takes over at a higher epoch.
        first.lease.release();
        assert_eq!(acquire_within(&second, 10), Lease::Held { epoch: 2 });
    }

    #[test]
    fn a_writer_that_lost_the_lease_is_fenced() {
        let Some(admin) = test_url("postgres fencing") else {
            return;
        };
        let url = fresh_database(&admin, "fence");
        let old = PostgresPersistence::connect(&url).unwrap();
        let new = PostgresPersistence::connect(&url).unwrap();
        old.try_acquire_writer_lease().unwrap();
        write_doc(&old, 1, "before").expect("the holder writes");

        // The old primary is paused: its session goes away, a successor takes over, and then
        // it wakes up still believing it is the writer.
        old.lease.release();
        assert_eq!(acquire_within(&new, 10), Lease::Held { epoch: 2 });
        let stale = write_doc(&old, 2, "stale").unwrap_err();
        assert!(matches!(stale, PersistError::Fenced(_)), "{stale}");
        write_doc(&new, 2, "after").expect("the new holder writes");

        // The tables the committer does not write are fenced too: a replaced primary cannot move
        // a backfill's cursor, mark it complete, or announce a catalog change.
        let fenced = |result: Result<(), PersistError>| {
            assert!(matches!(result, Err(PersistError::Fenced(_))), "{result:?}");
        };
        fenced(old.update_backfill(1, Some("p"), false));
        fenced(old.complete_backfill(1, 1, "Patient"));
        fenced(old.mark_base_ready(1, "Patient"));
        fenced(old.insert_backfill(1, 1, "Patient", &[]).map(drop));
        fenced(old.bump_catalog_version().map(drop));
        fenced(old.bump_terminology_version().map(drop));
        let version = new
            .bump_catalog_version()
            .expect("the new holder announces changes");
        assert_eq!(new.catalog_version().unwrap(), version);

        // The stale write left nothing behind.
        let rows = new
            .load_documents(
                TimestampRange {
                    start_inclusive: Timestamp::from_u64(1).unwrap(),
                    end_exclusive: Timestamp::from_u64(10).unwrap(),
                },
                Order::Asc,
            )
            .unwrap();
        let names: Vec<_> = rows.iter().map(|row| row.id.id.clone()).collect();
        assert_eq!(names, vec![b"before".to_vec(), b"after".to_vec()]);
    }

    /// Measured, not asserted: the plan's epoch check reads the row `FOR UPDATE`, which makes every
    /// concurrent persist wait for the one before it to commit. The check uses `FOR SHARE`
    /// instead. Run with `cargo test -p refhir-postgres epoch_lock_modes -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn epoch_lock_modes_compared() {
        use std::sync::atomic::Ordering;
        let Some(admin) = test_url("epoch lock benchmark") else {
            return;
        };
        let threads = 8u64;
        let per_thread = 150u64;
        let mut results: Vec<(&str, Vec<f64>)> =
            vec![("FOR SHARE", vec![]), ("FOR UPDATE", vec![])];
        for round in 0..3 {
            for (mode, samples) in results.iter_mut() {
                lease::EXCLUSIVE_EPOCH_CHECK.store(*mode == "FOR UPDATE", Ordering::SeqCst);
                let url = fresh_database(&admin, "epochbench");
                let options = ConnectOptions {
                    pool_size: 8,
                    create_schema: true,
                    ..ConnectOptions::default()
                };
                let p = Arc::new(PostgresPersistence::connect_with(&url, &options).unwrap());
                p.try_acquire_writer_lease().unwrap();
                let started = std::time::Instant::now();
                let workers: Vec<_> = (0..threads)
                    .map(|worker| {
                        let p = p.clone();
                        std::thread::spawn(move || {
                            for n in 0..per_thread {
                                write_doc(&p, worker * 1000 + n + 1, &format!("w{worker}-{n}"))
                                    .unwrap();
                            }
                        })
                    })
                    .collect();
                for worker in workers {
                    worker.join().unwrap();
                }
                let secs = started.elapsed().as_secs_f64();
                samples.push((threads * per_thread) as f64 / secs);
                println!(
                    "round {round} {mode:<10} {:>8.0} persists/s",
                    samples.last().unwrap()
                );
            }
        }
        lease::EXCLUSIVE_EPOCH_CHECK.store(false, Ordering::SeqCst);
        let median = |samples: &Vec<f64>| {
            let mut sorted = samples.clone();
            sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
            sorted[sorted.len() / 2]
        };
        let (share, update) = (median(&results[0].1), median(&results[1].1));
        println!(
            "epoch check, {threads} concurrent writers, median of 3: FOR SHARE {share:.0}/s, \
             FOR UPDATE {update:.0}/s ({:.2}x)",
            share / update
        );
    }

    #[test]
    fn concurrent_persists_do_not_queue_on_the_lease() {
        let Some(admin) = test_url("postgres concurrent writes") else {
            return;
        };
        let url = fresh_database(&admin, "concurrent");
        let options = ConnectOptions {
            pool_size: 8,
            create_schema: true,
            ..ConnectOptions::default()
        };
        let p = Arc::new(PostgresPersistence::connect_with(&url, &options).unwrap());
        p.try_acquire_writer_lease().unwrap();
        let handles: Vec<_> = (0..8u64)
            .map(|worker| {
                let p = p.clone();
                std::thread::spawn(move || {
                    for n in 0..20u64 {
                        write_doc(&p, worker * 100 + n + 1, &format!("w{worker}-{n}")).unwrap();
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
        assert_eq!(p.max_ts().unwrap(), Some(Timestamp::from_u64(720).unwrap()));
        let stats = p.pool_stats().unwrap();
        assert!(stats.peak_in_use > 1, "writes never overlapped: {stats:?}");
        assert!(stats.open <= 8);
    }

    #[test]
    fn a_reader_connection_never_runs_ddl_and_waits_for_the_schema() {
        let Some(admin) = test_url("postgres reader connect") else {
            return;
        };
        let url = fresh_database(&admin, "reader");
        let reader_url = url.clone();
        let reader = std::thread::spawn(move || {
            let options = ConnectOptions {
                pool_size: 2,
                create_schema: false,
                ..ConnectOptions::default()
            };
            PostgresPersistence::connect_with(&reader_url, &options).map(|_| ())
        });
        // The reader starts first and finds nothing. It keeps waiting until a writer's connect
        // creates the tables.
        std::thread::sleep(std::time::Duration::from_millis(1200));
        assert!(!reader.is_finished(), "a reader must wait for the schema");
        PostgresPersistence::connect(&url).unwrap();
        reader
            .join()
            .unwrap()
            .expect("reader connects once the schema exists");
    }

    #[test]
    fn processes_starting_together_on_an_empty_database_all_create_the_schema() {
        let Some(admin) = test_url("postgres concurrent start") else {
            return;
        };
        // A primary, a standby and replicas brought up at once all find an empty database and
        // all try to create the tables and the timestamp index.
        let url = fresh_database(&admin, "together");
        let handles: Vec<_> = (0..6)
            .map(|_| {
                let url = url.clone();
                std::thread::spawn(move || PostgresPersistence::connect(&url).map(|_| ()))
            })
            .collect();
        for handle in handles {
            handle
                .join()
                .unwrap()
                .expect("every process gets past schema setup");
        }
        // And the index is there, valid, exactly once.
        let mut client = Client::connect(&url, NoTls).unwrap();
        let valid: i64 = client
            .query_one(
                "SELECT COUNT(*) FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid \
                 WHERE c.relname = 'indexes_by_ts' AND i.indisvalid",
                &[],
            )
            .unwrap()
            .get(0);
        assert_eq!(valid, 1);
    }

    #[test]
    fn connecting_to_a_complete_schema_takes_no_table_locks() {
        let Some(admin) = test_url("postgres schema locks") else {
            return;
        };
        let url = fresh_database(&admin, "locks");
        let writer = PostgresPersistence::connect(&url).unwrap();
        // Hold a write open on `documents`, as a primary mid-commit would.
        let mut busy = Client::connect(&url, NoTls).unwrap();
        busy.batch_execute(
            "BEGIN; INSERT INTO documents (id, ts, table_id, json_value, deleted) \
             VALUES ('x', 1, 'x', '{}', 0)",
        )
        .unwrap();
        // A second process starting up must not wait for it: CREATE INDEX would.
        let (done, finished) = std::sync::mpsc::channel();
        let other_url = url.clone();
        std::thread::spawn(move || {
            let _ = done.send(PostgresPersistence::connect(&other_url).map(|_| ()));
        });
        finished
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("connect blocked behind an open write")
            .unwrap();
        busy.batch_execute("ROLLBACK").unwrap();
        drop(writer);
    }

    #[test]
    fn a_backfill_is_claimed_by_the_epoch_that_runs_it() {
        let Some(admin) = test_url("postgres backfill claims") else {
            return;
        };
        let url = fresh_database(&admin, "claims");
        let first = PostgresPersistence::connect(&url).unwrap();
        assert_eq!(
            first.try_acquire_writer_lease().unwrap(),
            Lease::Held { epoch: 1 }
        );
        let job = first.insert_backfill(1, 5, "Patient", &[]).unwrap();
        let claim = |p: &PostgresPersistence| {
            p.load_backfills()
                .unwrap()
                .into_iter()
                .find(|row| row.id == job)
                .map(|row| row.claimed_epoch)
        };
        assert_eq!(claim(&first), Some(None), "a new job is unclaimed");
        assert!(first.claim_backfill(job).unwrap());
        assert_eq!(claim(&first), Some(Some(1)));
        assert!(
            first.claim_backfill(job).unwrap(),
            "claiming again is the same claim"
        );

        // The first writer dies. The next one takes the job over: the claim moves.
        first.lease.release();
        let second = PostgresPersistence::connect(&url).unwrap();
        assert_eq!(acquire_within(&second, 10), Lease::Held { epoch: 2 });
        assert!(second.claim_backfill(job).unwrap());
        assert_eq!(claim(&second), Some(Some(2)));

        // A process with an older (or no) epoch is refused a job a newer one holds.
        let stale = PostgresPersistence::connect(&url).unwrap();
        let refused = stale.claim_backfill(job).unwrap_err();
        assert!(matches!(refused, PersistError::Fenced(_)), "{refused}");
        assert_eq!(claim(&second), Some(Some(2)), "and the claim is unchanged");

        // A finished job, and one that does not exist, have nothing to claim.
        second.update_backfill(job, Some("p9"), true).unwrap();
        assert!(!second.claim_backfill(job).unwrap());
        assert!(!second.claim_backfill(job + 100).unwrap());
    }

    #[test]
    fn a_database_from_before_claims_gets_the_column() {
        let Some(admin) = test_url("postgres claim column migration") else {
            return;
        };
        let url = fresh_database(&admin, "migrate");
        // The table as an earlier version made it, with a job already in it.
        {
            let mut client = Client::connect(&url, NoTls).unwrap();
            client
                .batch_execute(
                    "CREATE TABLE index_backfills (
                        id BIGSERIAL PRIMARY KEY,
                        package_id BIGINT NOT NULL,
                        watermark_ts BIGINT NOT NULL,
                        tablet TEXT NOT NULL,
                        cursor_id TEXT,
                        done INTEGER NOT NULL
                    );
                    INSERT INTO index_backfills (package_id, watermark_ts, tablet, cursor_id, done)
                    VALUES (1, 7, 'Patient', 'p3', 0);",
                )
                .unwrap();
        }
        // A reader that starts first must not run DDL, and waits until the column is there.
        let reader_url = url.clone();
        let reader = std::thread::spawn(move || {
            let options = ConnectOptions {
                pool_size: 1,
                create_schema: false,
                ..ConnectOptions::default()
            };
            PostgresPersistence::connect_with(&reader_url, &options).map(|_| ())
        });
        std::thread::sleep(std::time::Duration::from_millis(1200));
        assert!(
            !reader.is_finished(),
            "the table exists but the column does not"
        );
        let p = PostgresPersistence::connect(&url).unwrap();
        reader
            .join()
            .unwrap()
            .expect("the reader connects once the column exists");
        let jobs = p.load_backfills().unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].cursor_id.as_deref(), Some("p3"));
        assert_eq!(jobs[0].claimed_epoch, None);
        assert!(p.claim_backfill(jobs[0].id).unwrap());
        // Connecting again finds the schema complete and does nothing.
        PostgresPersistence::connect(&url).unwrap();
    }

    #[test]
    fn the_catalog_counters_count_separately() {
        let Some(admin) = test_url("postgres catalog counters") else {
            return;
        };
        let url = fresh_database(&admin, "counters");
        let p = PostgresPersistence::connect(&url).unwrap();
        let counters = || {
            (
                p.catalog_version().unwrap(),
                p.catalog_revision().unwrap(),
                p.terminology_version().unwrap(),
            )
        };
        assert_eq!(counters(), (0, 0, 0));
        assert_eq!(p.bump_catalog_revision().unwrap(), 1);
        assert_eq!(p.bump_catalog_revision().unwrap(), 2);
        assert_eq!(p.bump_catalog_version().unwrap(), 1);
        assert_eq!(counters(), (1, 2, 0));
        assert_eq!(p.bump_terminology_version().unwrap(), 1);
        assert_eq!(counters(), (1, 2, 1));
    }

    // The audit trail is one table, and the tests below empty it and then verify what they put in
    // it, so each runs on a database of its own.
    #[test]
    fn postgres_governance_store_when_configured() {
        let Some(admin) = test_url("postgres governance store") else {
            return;
        };
        let url = fresh_database(&admin, "governance");
        let persistence = PostgresPersistence::connect(&url).expect("connect");
        // A tag of its own keeps this run's rows apart from earlier ones on the same database.
        refhir_persistence::governance_checks::exercise(
            &persistence,
            &format!("postgres{}", unique()),
        );
        refhir_persistence::governance_checks::exercise_members(
            &persistence,
            &format!("postgres{}", unique()),
        );
    }

    #[test]
    fn postgres_audit_chain_when_configured() {
        let Some(admin) = test_url("postgres audit chain") else {
            return;
        };
        let url = fresh_database(&admin, "chain");
        let persistence = PostgresPersistence::connect(&url).expect("connect");
        refhir_persistence::governance_checks::exercise_chain(&persistence, "postgres");
        // Several servers appending at once, each with a connection of its own.
        let open = {
            let url = url.clone();
            move || -> Arc<dyn refhir_persistence::GovernanceStore> {
                Arc::new(PostgresPersistence::connect(&url).expect("connect"))
            }
        };
        refhir_persistence::governance_checks::exercise_concurrent_chain(&open, "postgres");
    }

    #[test]
    fn postgres_audit_tampering_is_found_when_configured() {
        use refhir_persistence::{
            verify_audit_chain, AuditRow, ChainKey, ChainProblem, GovernanceStore,
        };
        let Some(admin) = test_url("postgres audit tampering") else {
            return;
        };
        let url = fresh_database(&admin, "tamper");
        let persistence = PostgresPersistence::connect(&url).expect("connect");
        let key = ChainKey::new(b"a key for the postgres tests".to_vec());
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let clear = || persistence.prune(None, Some(now + 86_400_000)).unwrap();
        let fresh = || {
            clear();
            let rows: Vec<AuditRow> = (0..6)
                .map(|n| AuditRow {
                    ts_ms: now,
                    request_id: format!("r{n}"),
                    source: "http".into(),
                    action: "R".into(),
                    subtype: "read".into(),
                    principal: "client:a".into(),
                    ..Default::default()
                })
                .collect();
            persistence.audit_append(&rows, Some(&key)).unwrap();
            persistence.audit_scan(0, 100).unwrap()
        };
        let sql = |statement: String| {
            let mut guard = persistence.inner.lock().unwrap();
            guard.client.batch_execute(&statement).unwrap();
        };
        let found = || {
            verify_audit_chain(&persistence, Some(&key), None)
                .unwrap()
                .breaks
                .iter()
                .map(|found| (found.id, found.problem))
                .collect::<Vec<_>>()
        };
        let ids = fresh()
            .iter()
            .map(|stored| stored.row.id)
            .collect::<Vec<_>>();
        assert!(found().is_empty());
        // A plain UPDATE is refused; whoever owns the table can still drop the trigger first,
        // and the chain shows that.
        sql("ALTER TABLE audit_log DISABLE TRIGGER audit_log_append_only".to_string());
        sql(format!(
            "UPDATE audit_log SET principal = 'client:nobody' WHERE id = {}",
            ids[2]
        ));
        sql("ALTER TABLE audit_log ENABLE TRIGGER audit_log_append_only".to_string());
        assert_eq!(found(), vec![(ids[2], ChainProblem::Edited)]);
        let ids = fresh()
            .iter()
            .map(|stored| stored.row.id)
            .collect::<Vec<_>>();
        sql(format!("DELETE FROM audit_log WHERE id = {}", ids[2]));
        assert_eq!(found(), vec![(ids[3], ChainProblem::Detached)]);
        let ids = fresh()
            .iter()
            .map(|stored| stored.row.id)
            .collect::<Vec<_>>();
        sql("INSERT INTO audit_log (ts, request_id, source, action, subtype, outcome, status, principal) \
             VALUES (9, 'made-up', 'http', 'R', 'read', 0, 200, 'client:a')".to_string());
        let report = verify_audit_chain(&persistence, Some(&key), None).unwrap();
        assert_eq!(report.breaks.len(), 1);
        assert_eq!(report.breaks[0].problem, ChainProblem::Unhashed);
        assert!(report.breaks[0].id > ids[5]);
        // Retention from the start leaves no alarm.
        fresh();
        persistence.prune(None, Some(now + 1)).unwrap();
        assert!(found().is_empty());
        clear();
    }

    /// Run as a role that does not own the tables, ReFHIR adds and reads audit rows but cannot
    /// change, delete or unprotect them, even when it was granted every table in the schema before
    /// the schema was made; its retention prunes the request log and keeps the audit rows.
    #[test]
    fn postgres_audit_trail_is_out_of_an_ordinary_roles_reach_when_configured() {
        use crate::test_support::{as_ordinary_role, ensure_ordinary_role, ORDINARY_ROLE};
        use refhir_persistence::{AuditRow, ChainKey, GovernanceStore};
        let Some(admin) = test_url("postgres audit out of reach") else {
            return;
        };
        ensure_ordinary_role(&admin);
        let url = fresh_database(&admin, "auditreach");
        // The owner grants the application role every table it will make, then migrates.
        Client::connect(&url, NoTls)
            .unwrap()
            .batch_execute(&format!(
                "ALTER DEFAULT PRIVILEGES IN SCHEMA public \
                   GRANT SELECT, INSERT, UPDATE, DELETE, TRUNCATE ON TABLES TO {ORDINARY_ROLE}; \
                 ALTER DEFAULT PRIVILEGES IN SCHEMA public \
                   GRANT USAGE, SELECT ON SEQUENCES TO {ORDINARY_ROLE}"
            ))
            .unwrap();
        drop(PostgresPersistence::connect(&url).expect("migrate as the owner"));

        let app_url = as_ordinary_role(&url);
        let app = PostgresPersistence::connect(&app_url).expect("connect as the application role");
        let key = ChainKey::new(b"a key for the postgres tests".to_vec());
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let rows: Vec<AuditRow> = (0..3)
            .map(|n| AuditRow {
                ts_ms: now,
                request_id: format!("r{n}"),
                source: "http".into(),
                action: "R".into(),
                subtype: "read".into(),
                principal: "client:a".into(),
                ..Default::default()
            })
            .collect();
        app.audit_append(&rows, Some(&key)).unwrap();
        assert_eq!(app.audit_scan(0, 100).unwrap().len(), 3);
        // Retention runs, and keeps what this role may not delete.
        let pruned = app
            .prune(Some(now + 86_400_000), Some(now + 86_400_000))
            .unwrap();
        assert_eq!(pruned.audit, 0);
        assert_eq!(app.audit_scan(0, 100).unwrap().len(), 3);

        let mut raw = Client::connect(&app_url, NoTls).unwrap();
        for statement in [
            "UPDATE audit_log SET principal = 'client:nobody'",
            "DELETE FROM audit_log",
            "TRUNCATE audit_log",
            "ALTER TABLE audit_log DISABLE TRIGGER audit_log_append_only",
            "DROP TRIGGER audit_log_append_only ON audit_log",
        ] {
            let err = raw.batch_execute(statement).expect_err(statement);
            assert_eq!(
                err.code(),
                Some(&postgres::error::SqlState::INSUFFICIENT_PRIVILEGE),
                "{statement}: {err}"
            );
        }
        // The rest of the schema is the role's to change.
        raw.batch_execute("DELETE FROM request_log").unwrap();
        // The owner still prunes by retention.
        let owner = PostgresPersistence::connect(&url).unwrap();
        assert_eq!(owner.prune(None, Some(now + 1)).unwrap().audit, 3);
    }

    fn unique() -> u128 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    }

    /// The server is async and its handlers reach these tables directly. The synchronous client
    /// cannot run on a thread that is inside a tokio runtime, so every call has to get off it.
    #[test]
    fn postgres_works_from_inside_a_tokio_runtime_when_configured() {
        use refhir_persistence::{AuthStore, ConformanceStore, JobStore, PersistenceReader};
        let Some(url) = test_url("postgres inside a runtime") else {
            return;
        };
        for multi_thread in [true, false] {
            let mut builder = if multi_thread {
                tokio::runtime::Builder::new_multi_thread()
            } else {
                tokio::runtime::Builder::new_current_thread()
            };
            let runtime = builder.enable_all().build().unwrap();
            let url = url.clone();
            runtime.block_on(async move {
                // Connecting, and then every kind of table, straight from async code.
                let persistence = PostgresPersistence::connect(&url).expect("connect in a runtime");
                persistence.load_packages().expect("conformance store");
                persistence
                    .load_documents(
                        refhir_persistence::TimestampRange {
                            start_inclusive: refhir_types::Timestamp::ZERO,
                            end_exclusive: refhir_types::Timestamp::ZERO,
                        },
                        refhir_types::Order::Asc,
                    )
                    .expect("document log");
                let id = format!("rt-{}-{}-{}", multi_thread, std::process::id(), unique());
                persistence
                    .job_create(&id, "export", &serde_json::json!({}), 1, None)
                    .expect("job store");
                assert!(persistence.job_get(&id).unwrap().is_some());
                assert_eq!(
                    persistence.auth_get("token", "not-a-token", 1).unwrap(),
                    None
                );
                // From a blocking-pool thread and from a spawned task, as the handlers do.
                let clone = persistence.clone();
                tokio::task::spawn_blocking(move || clone.load_packages().unwrap())
                    .await
                    .unwrap();
                let clone = persistence.clone();
                tokio::spawn(async move { clone.job_get("nothing").unwrap() })
                    .await
                    .unwrap();
                // Dropping the connection in the runtime must not panic either.
                drop(persistence);
            });
        }
    }

    #[test]
    fn postgres_job_store_when_configured() {
        let Some(url) = test_url("postgres job store") else {
            return;
        };
        let persistence = PostgresPersistence::connect(&url).expect("connect");
        // Ids are unique per run, so a shared database that holds earlier runs is fine.
        let tag = format!("pg{}-{}", std::process::id(), unique());
        refhir_persistence::jobs::exercise(&persistence, &tag);
    }

    /// Leases are judged on the database's clock, which is not the caller's.
    #[test]
    fn postgres_has_a_clock_for_leases_when_configured() {
        use refhir_persistence::JobStore;
        let Some(url) = test_url("postgres clock") else {
            return;
        };
        let persistence = PostgresPersistence::connect(&url).expect("connect");
        let database = persistence.clock_ms().unwrap().expect("a database clock");
        let local = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        assert!(database.abs_diff(local) < 60_000, "{database} vs {local}");
    }

    /// Separate connections are separate servers. Each claims in its own transaction, so this is
    /// the `FOR UPDATE SKIP LOCKED` path under real concurrency.
    #[test]
    fn postgres_job_claims_do_not_overlap_when_configured() {
        let Some(url) = test_url("postgres competing job claimers") else {
            return;
        };
        let tag = format!("pgrace{}-{}", std::process::id(), unique());
        let open = move || -> std::sync::Arc<dyn refhir_persistence::JobStore> {
            std::sync::Arc::new(PostgresPersistence::connect(&url).expect("connect"))
        };
        refhir_persistence::jobs::exercise_competing_claimers(&open, &tag);
    }

    #[test]
    fn postgres_jobs_survive_a_new_connection_when_configured() {
        use refhir_persistence::{JobStatus, JobStore};
        let Some(url) = test_url("postgres job durability") else {
            return;
        };
        let tag = format!("pg-reopen-{}-{}", std::process::id(), unique());
        let kind = format!("{tag}-kind");
        let request = serde_json::json!({"type": "Patient"});
        {
            let first = PostgresPersistence::connect(&url).expect("connect");
            first.job_create(&tag, &kind, &request, 10, None).unwrap();
            let got = first
                .job_claim("first", &[kind.as_str()], 20, 50, 1)
                .unwrap();
            assert_eq!(got.len(), 1);
        }
        // A second connection, as after a restart, sees the job still running, held by a process
        // that is gone: it cannot be taken until that lease has run out, and then it can.
        let second = PostgresPersistence::connect(&url).expect("reconnect");
        let job = second.job_get(&tag).unwrap().expect("job survives");
        assert_eq!(
            (
                job.status,
                job.attempts,
                job.request,
                job.lease_owner.as_deref()
            ),
            (JobStatus::Running, 1, request, Some("first"))
        );
        assert!(second
            .job_claim("second", &[kind.as_str()], 69, 50, 1)
            .unwrap()
            .is_empty());
        let taken = second
            .job_claim("second", &[kind.as_str()], 70, 50, 1)
            .unwrap();
        assert_eq!((taken.len(), taken[0].attempts), (1, 2));
        assert!(!second
            .job_finish(&tag, "first", JobStatus::Completed, None, None, 80)
            .unwrap());
        assert!(second
            .job_finish(
                &tag,
                "second",
                JobStatus::Completed,
                Some(&serde_json::json!({})),
                None,
                90
            )
            .unwrap());
    }

    #[test]
    fn postgres_conformance_rows_are_read_a_page_at_a_time_when_configured() {
        let Some(url) = test_url("postgres paged conformance reads") else {
            return;
        };
        let persistence = PostgresPersistence::connect(&url).expect("connect");
        let tag = format!("pgpaged{}", std::process::id());
        refhir_persistence::conformance::exercise_paged_reads(&persistence, &tag);
    }

    #[test]
    fn postgres_installs_a_package_in_pieces_when_configured() {
        let Some(url) = test_url("postgres install in pieces") else {
            return;
        };
        let persistence = PostgresPersistence::connect(&url).expect("connect");
        let tag = format!("pgpieces{}", std::process::id());
        refhir_persistence::conformance::exercise_install_in_pieces(&persistence, &tag);
    }

    #[test]
    fn postgres_package_install_and_backfill_batches_when_configured() {
        let Some(url) = test_url("postgres package install and backfill batches") else {
            return;
        };
        let persistence = PostgresPersistence::connect(&url).expect("connect");
        let tag = format!("pgbulk{}", std::process::id());
        refhir_persistence::conformance::exercise_package_install(&persistence, &tag);
        refhir_persistence::conformance::exercise_backfill_batches(&persistence, &tag);
    }

    #[test]
    fn postgres_parameter_clashes_when_configured() {
        let Some(url) = test_url("postgres parameter clashes") else {
            return;
        };
        let persistence = PostgresPersistence::connect(&url).expect("connect");
        let tag = format!("pg{}", std::process::id());
        refhir_persistence::conformance::exercise_parameter_clashes(&persistence, &tag);
        refhir_persistence::conformance::exercise_terminology_changes(&persistence, &tag);
    }

    #[test]
    fn postgres_package_versions_when_configured() {
        let Some(admin) = test_url("postgres package versions") else {
            return;
        };
        // Collecting the replaced packages removes every one of the database, so it has a database
        // of its own: the other tests here replace packages in the shared one and read them after.
        let url = fresh_database(&admin, "pgver");
        let persistence = PostgresPersistence::connect(&url).expect("connect");
        let tag = format!("pgver{}", std::process::id());
        refhir_persistence::conformance::exercise_package_versions(&persistence, &tag, false);
    }
}
