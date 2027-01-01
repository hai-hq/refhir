//! SQLite document log, index log, and persistence globals.
//!
//! The schema is the versioned migrations in `migrations/` (see `docs/migrations.md`).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use refhir_persistence::{
    document_from_parts, index_target, spread_rows, work, ConflictStrategy, DocumentLogEntry,
    IndexScanEntry, IndexScanRow, LatestDocument, Lease, LiveEntries, LogFilter, PersistError,
    Persistence, PersistenceGlobalKey, PersistenceIndexEntry, PersistenceReader, Pool, PoolGuard,
    PoolStats, TimestampRange, RANGES_PER_STATEMENT,
};
use refhir_types::{DocumentId, IndexId, Interval, Order, TabletId, Timestamp};
use rusqlite::{
    params, Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior,
};
use serde_json::Value as JsonValue;

mod bulk;
mod lease;
mod migrate;

pub use migrate::migration_report;

const INSERT_DOCUMENT: &str = "INSERT INTO documents (id, ts, table_id, json_value, deleted, \
     prev_ts) VALUES (?1, ?2, ?3, ?4, ?5, ?6)";
const INSERT_OVERWRITE_DOCUMENT: &str =
    "INSERT OR REPLACE INTO documents (id, ts, table_id, json_value, deleted, \
     prev_ts) VALUES (?1, ?2, ?3, ?4, ?5, ?6)";
const INSERT_INDEX: &str = "INSERT INTO indexes \
     (index_id, ts, key, deleted, table_id, document_id) VALUES (?1, ?2, ?3, ?4, ?5, ?6)";
const INSERT_OVERWRITE_INDEX: &str = "INSERT OR REPLACE INTO indexes \
     (index_id, ts, key, deleted, table_id, document_id) VALUES (?1, ?2, ?3, ?4, ?5, ?6)";

pub(crate) struct Inner {
    pub(crate) connection: Connection,
}

/// How a file database is opened.
#[derive(Clone, Debug)]
pub struct SqliteOptions {
    /// Read-only connections next to the single writer. A file database in WAL mode lets them
    /// read while the writer commits. An in-memory database has one connection only.
    pub read_connections: usize,
}

impl Default for SqliteOptions {
    fn default() -> Self {
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
        Self {
            read_connections: cores.clamp(4, 16),
        }
    }
}

#[derive(Clone)]
pub struct SqlitePersistence {
    /// The one connection that writes, and runs the conformance and auth statements.
    inner: Arc<Pool<Inner>>,
    /// Read-only connections. `None` for an in-memory database, where reads use `inner`.
    readers: Option<Arc<Pool<Inner>>>,
    lease: Arc<lease::LeaseState>,
    path: Option<Arc<PathBuf>>,
    /// The state of a bulk load, while one runs.
    bulk: Arc<std::sync::Mutex<Option<bulk::State>>>,
}

impl SqlitePersistence {
    pub fn open(path: &Path) -> Result<Self, PersistError> {
        Self::open_with(path, &SqliteOptions::default())
    }

    pub fn open_with(path: &Path, options: &SqliteOptions) -> Result<Self, PersistError> {
        create_private(path)?;
        let connection = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE | OPEN_FLAGS,
        )
        .map_err(definite)?;
        let mut this = Self::from_connection(connection)?;
        this.path = Some(Arc::new(path.to_path_buf()));
        if options.read_connections > 0 {
            let reader_path = path.to_path_buf();
            let make = move || open_reader(&reader_path);
            let first = make()?;
            let readers = Pool::new(options.read_connections, vec![first], make, |_| true);
            readers.set_timeout(refhir_persistence::checkout_timeout());
            this.readers = Some(Arc::new(readers));
        }
        Ok(this)
    }

    pub fn open_in_memory() -> Result<Self, PersistError> {
        let connection = Connection::open_in_memory().map_err(definite)?;
        Self::from_connection(connection)
    }

    fn from_connection(mut connection: Connection) -> Result<Self, PersistError> {
        connection
            .execute_batch("PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000;")
            .or_else(|_| connection.execute_batch("PRAGMA busy_timeout=5000;"))
            .map_err(definite)?;
        migrate::run(&mut connection, migrate::MIGRATIONS)?;
        Ok(Self {
            inner: Arc::new(Pool::new(
                1,
                vec![Inner { connection }],
                || {
                    Err(PersistError::Definite(
                        "the writer connection is gone".into(),
                    ))
                },
                |_| true,
            )),
            readers: None,
            lease: Arc::new(lease::LeaseState::default()),
            path: None,
            bulk: Arc::new(std::sync::Mutex::new(None)),
        })
    }

    /// How long a read waits for a free read connection before it fails as unavailable. `None`
    /// waits for as long as it takes. The writer always waits.
    pub fn set_checkout_timeout(&self, timeout: Option<std::time::Duration>) {
        if let Some(readers) = &self.readers {
            readers.set_timeout(timeout);
        }
    }

    /// Gives up the writer lease (the lock file is closed). For an orderly shutdown, and for a
    /// test that is about to remove the database.
    pub fn release_writer_lease(&self) {
        self.lease.release();
    }

    /// A connection for a read. Reads use a reader when the database has them, so they do not
    /// queue behind a commit; otherwise they share the writer.
    fn read(&self) -> Result<Counted<'_>, PersistError> {
        let guard = match &self.readers {
            Some(readers) => readers.get(),
            None => self.inner.get(),
        }?;
        Ok(Counted::new(guard))
    }
}

/// A connection that adds the pages it read and wrote, while it was held, to the work counters.
struct Counted<'a> {
    guard: PoolGuard<'a, Inner>,
    start: (i32, i32),
}

impl<'a> Counted<'a> {
    fn new(guard: PoolGuard<'a, Inner>) -> Self {
        let start = page_counts(&guard.connection);
        Self { guard, start }
    }
}

impl std::ops::Deref for Counted<'_> {
    type Target = Inner;
    fn deref(&self) -> &Inner {
        &self.guard
    }
}

impl std::ops::DerefMut for Counted<'_> {
    fn deref_mut(&mut self) -> &mut Inner {
        &mut self.guard
    }
}

impl Drop for Counted<'_> {
    fn drop(&mut self) {
        let (read, written) = page_counts(&self.guard.connection);
        let read = read.wrapping_sub(self.start.0) as u32 as u64;
        let written = written.wrapping_sub(self.start.1) as u32 as u64;
        work::add(|work| {
            work.pages_read += read;
            work.pages_written += written;
        });
    }
}

/// The pages `connection` has read from outside its cache, and written, since it opened.
fn page_counts(connection: &Connection) -> (i32, i32) {
    let (mut read, mut written, mut high) = (0, 0, 0);
    // SAFETY: the handle is open for as long as `connection` is borrowed, and
    // `sqlite3_db_status` only reads its counters.
    unsafe {
        let handle = connection.handle();
        rusqlite::ffi::sqlite3_db_status(
            handle,
            rusqlite::ffi::SQLITE_DBSTATUS_CACHE_MISS,
            &mut read,
            &mut high,
            0,
        );
        rusqlite::ffi::sqlite3_db_status(
            handle,
            rusqlite::ffi::SQLITE_DBSTATUS_CACHE_WRITE,
            &mut written,
            &mut high,
            0,
        );
    }
    (read, written)
}

/// How the writer and the readers open the file, the same for both, so that a path names one file
/// for all of them. The bundled SQLite reads a `file:` path as a URI whatever the flags say.
const OPEN_FLAGS: OpenFlags = OpenFlags::SQLITE_OPEN_URI.union(OpenFlags::SQLITE_OPEN_NO_MUTEX);

/// Creates the database file, if it is not there, readable and writable by its owner alone: it
/// holds every resource and the server's signing key. SQLite gives the `-wal` and `-shm` files it
/// makes the database file's mode. A file that is there already keeps its mode, and a `file:` URI
/// is left to SQLite.
#[cfg(unix)]
pub(crate) fn create_private(path: &Path) -> Result<(), PersistError> {
    use std::os::unix::fs::OpenOptionsExt;
    let text = path.to_string_lossy();
    if text.is_empty() || text == ":memory:" || text.starts_with("file:") {
        return Ok(());
    }
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
    {
        Ok(_) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(err) => Err(definite(format!("create {}: {err}", path.display()))),
    }
}

#[cfg(not(unix))]
pub(crate) fn create_private(_path: &Path) -> Result<(), PersistError> {
    Ok(())
}

fn open_reader(path: &Path) -> Result<Inner, PersistError> {
    let connection =
        Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE | OPEN_FLAGS)
            .map_err(definite)?;
    // `query_only` makes a stray write on a reader an error instead of a second writer.
    connection
        .execute_batch("PRAGMA busy_timeout=5000; PRAGMA query_only=ON;")
        .map_err(definite)?;
    Ok(Inner { connection })
}

impl PersistenceReader for SqlitePersistence {
    fn load_documents(
        &self,
        range: TimestampRange,
        order: Order,
    ) -> Result<Vec<DocumentLogEntry>, PersistError> {
        let order_sql = match order {
            Order::Asc => "ASC",
            Order::Desc => "DESC",
        };
        let sql = format!(
            "SELECT id, ts, table_id, json_value, deleted, prev_ts FROM documents \
             WHERE ts >= ?1 AND ts < ?2 ORDER BY ts {order_sql}, table_id {order_sql}, id {order_sql}"
        );
        let guard = self.read()?;
        let mut stmt = guard.connection.prepare(&sql).map_err(definite)?;
        let rows = stmt
            .query_map(
                params![i64_ts(range.start_inclusive)?, i64_ts(range.end_exclusive)?],
                read_document_row,
            )
            .map_err(definite)?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(definite)?
            .into_iter()
            .collect()
    }

    fn latest_document(
        &self,
        id: &DocumentId,
        snapshot: Timestamp,
    ) -> Result<Option<DocumentLogEntry>, PersistError> {
        self.one_document(
            "SELECT id, ts, table_id, json_value, deleted, prev_ts FROM documents \
             WHERE table_id = ?1 AND id = ?2 AND ts <= ?3 ORDER BY ts DESC LIMIT 1",
            id,
            snapshot,
        )
    }

    /// One connection and one statement for all of `ids`.
    fn latest_documents(
        &self,
        ids: &[DocumentId],
        snapshot: Timestamp,
    ) -> Result<Vec<Option<DocumentLogEntry>>, PersistError> {
        let snapshot = i64_ts(snapshot)?;
        let guard = self.read()?;
        let mut stmt = guard
            .connection
            .prepare_cached(
                "SELECT id, ts, table_id, json_value, deleted, prev_ts FROM documents \
                 WHERE table_id = ?1 AND id = ?2 AND ts <= ?3 ORDER BY ts DESC LIMIT 1",
            )
            .map_err(definite)?;
        ids.iter()
            .map(|id| {
                stmt.query_row(
                    params![id.tablet.as_bytes(), id.id, snapshot],
                    read_document_row,
                )
                .optional()
                .map_err(definite)?
                .transpose()
            })
            .collect()
    }

    fn previous_revision(
        &self,
        id: &DocumentId,
        at: Timestamp,
    ) -> Result<Option<DocumentLogEntry>, PersistError> {
        self.one_document(
            "SELECT id, ts, table_id, json_value, deleted, prev_ts FROM documents \
             WHERE table_id = ?1 AND id = ?2 AND ts < ?3 ORDER BY ts DESC LIMIT 1",
            id,
            at,
        )
    }

    fn exact_revision(
        &self,
        id: &DocumentId,
        ts: Timestamp,
    ) -> Result<Option<DocumentLogEntry>, PersistError> {
        self.one_document(
            "SELECT id, ts, table_id, json_value, deleted, prev_ts FROM documents \
             WHERE table_id = ?1 AND id = ?2 AND ts = ?3",
            id,
            ts,
        )
    }

    fn document_history(
        &self,
        id: &DocumentId,
        snapshot: Timestamp,
    ) -> Result<Vec<DocumentLogEntry>, PersistError> {
        let guard = self.read()?;
        let mut stmt = guard
            .connection
            .prepare(
                "SELECT id, ts, table_id, json_value, deleted, prev_ts FROM documents \
                 WHERE table_id = ?1 AND id = ?2 AND ts <= ?3 ORDER BY ts DESC",
            )
            .map_err(definite)?;
        let rows = stmt
            .query_map(
                params![id.tablet.as_bytes(), id.id, i64_ts(snapshot)?],
                read_document_row,
            )
            .map_err(definite)?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(definite)?
            .into_iter()
            .collect()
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
        let guard = self.read()?;
        let mut stmt = guard
            .connection
            .prepare_cached(
                "SELECT id, ts, table_id, json_value, deleted, prev_ts FROM documents \
                 WHERE table_id = ?1 AND id = ?2 AND ts <= ?3 ORDER BY ts DESC LIMIT ?4 OFFSET ?5",
            )
            .map_err(definite)?;
        let rows = stmt
            .query_map(
                params![
                    id.tablet.as_bytes(),
                    id.id,
                    i64_ts(snapshot)?,
                    clamp_i64(limit),
                    clamp_i64(offset)
                ],
                read_document_row,
            )
            .map_err(definite)?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(definite)?
            .into_iter()
            .collect()
    }

    /// One table is read along `documents_by_table_and_ts`; the whole log along the primary key.
    fn load_documents_page(
        &self,
        range: TimestampRange,
        filter: LogFilter<'_>,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<DocumentLogEntry>, PersistError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let (sql, table) = match (filter.only, filter.except) {
            (Some(only), _) if filter.keeps(only) => (
                "SELECT id, ts, table_id, json_value, deleted, prev_ts FROM documents \
                 WHERE table_id = ?5 AND ts >= ?1 AND ts < ?2 \
                 ORDER BY ts DESC, id DESC LIMIT ?3 OFFSET ?4",
                Some(only),
            ),
            (Some(_), _) => return Ok(Vec::new()),
            (None, Some(except)) => (
                "SELECT id, ts, table_id, json_value, deleted, prev_ts FROM documents \
                 WHERE ts >= ?1 AND ts < ?2 AND table_id <> ?5 \
                 ORDER BY ts DESC, table_id DESC, id DESC LIMIT ?3 OFFSET ?4",
                Some(except),
            ),
            (None, None) => (
                "SELECT id, ts, table_id, json_value, deleted, prev_ts FROM documents \
                 WHERE ts >= ?1 AND ts < ?2 \
                 ORDER BY ts DESC, table_id DESC, id DESC LIMIT ?3 OFFSET ?4",
                None,
            ),
        };
        let guard = self.read()?;
        let mut stmt = guard.connection.prepare_cached(sql).map_err(definite)?;
        let start = i64_ts(range.start_inclusive)?;
        let end = i64_ts(range.end_exclusive)?;
        let (limit, offset) = (clamp_i64(limit), clamp_i64(offset));
        let table = table.map(|table| table.as_bytes());
        let mut args: Vec<&dyn rusqlite::ToSql> = vec![&start, &end, &limit, &offset];
        if let Some(table) = &table {
            args.push(table);
        }
        let rows = stmt
            .query_map(args.as_slice(), read_document_row)
            .map_err(definite)?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(definite)?
            .into_iter()
            .collect()
    }

    fn index_scan(
        &self,
        index_id: &IndexId,
        read_timestamp: Timestamp,
        interval: &Interval,
        order: Order,
    ) -> Result<Vec<IndexScanRow>, PersistError> {
        let upper = if interval.end.is_some() {
            " AND key < ?4"
        } else {
            ""
        };
        let ord = match order {
            Order::Asc => "ASC",
            Order::Desc => "DESC",
        };
        let sql = scan_sql(&format!("key >= ?3{upper}"), ord);
        let guard = self.read()?;
        let mut stmt = guard.connection.prepare(&sql).map_err(definite)?;
        let ts = i64_ts(read_timestamp)?;
        let raw = if let Some(end) = &interval.end {
            stmt.query_map(
                params![index_id.as_bytes(), ts, interval.start, end],
                scan_columns,
            )
            .map_err(definite)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(definite)?
        } else {
            stmt.query_map(
                params![index_id.as_bytes(), ts, interval.start],
                scan_columns,
            )
            .map_err(definite)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(definite)?
        };
        raw.into_iter()
            .map(|columns| scan_row(index_id, columns))
            .collect()
    }

    fn index_scan_page(
        &self,
        index_id: &IndexId,
        read_timestamp: Timestamp,
        interval: &Interval,
        limit: usize,
    ) -> Result<Option<Vec<IndexScanRow>>, PersistError> {
        let ts = i64_ts(read_timestamp)?;
        let limit = clamp_i64(limit);
        let index_bytes = index_id.as_bytes();
        let mut args: Vec<&dyn rusqlite::ToSql> = vec![&index_bytes, &ts, &limit, &interval.start];
        if let Some(end) = &interval.end {
            args.push(end);
        }
        let guard = self.read()?;
        let mut stmt = guard
            .connection
            .prepare_cached(&page_sql(interval.end.is_some()))
            .map_err(definite)?;
        let raw = stmt
            .query_map(args.as_slice(), scan_columns)
            .map_err(definite)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(definite)?;
        raw.into_iter()
            .map(|columns| scan_row(index_id, columns))
            .collect::<Result<Vec<_>, _>>()
            .map(Some)
    }

    /// One statement for each `RANGES_PER_STATEMENT` intervals: the rows whose key is in any of them,
    /// each then given to the list of every interval that holds it. SQLite prepares a statement
    /// for every scan, so a search over hundreds of ranges (the references to each of a few hundred
    /// places) would spend its time preparing statements.
    fn index_scan_ranges(
        &self,
        index_id: &IndexId,
        read_timestamp: Timestamp,
        intervals: &[Interval],
    ) -> Result<Vec<Vec<IndexScanRow>>, PersistError> {
        let mut lists: Vec<Vec<IndexScanRow>> = vec![Vec::new(); intervals.len()];
        if intervals.is_empty() {
            return Ok(lists);
        }
        let guard = self.read()?;
        let ts = i64_ts(read_timestamp)?;
        let id = index_id.as_bytes();
        // What an interval that holds nothing is made of: a key is never at least this and below it.
        let nothing: Vec<u8> = Vec::new();
        for (chunk_no, chunk) in intervals.chunks(RANGES_PER_STATEMENT).enumerate() {
            // The statement is as long as the next size up from the intervals there are, the rest
            // being intervals that hold nothing, so that searches that differ in how many places
            // they ask about share a statement and SQLite compiles it once (`prepare_cached`).
            let size = STATEMENT_SIZES
                .into_iter()
                .find(|size| *size >= chunk.len())
                .unwrap_or(chunk.len());
            let mut params: Vec<&dyn rusqlite::ToSql> = vec![&id, &ts];
            let mut arms = Vec::with_capacity(size);
            for at in 0..size {
                let start = params.len() + 1;
                let (from, to) = match chunk.get(at) {
                    Some(interval) => (&interval.start, interval.end.as_ref()),
                    None => (&nothing, Some(&nothing)),
                };
                params.push(from);
                let upper = match to {
                    Some(end) => {
                        params.push(end);
                        format!(" AND key < ?{}", start + 1)
                    }
                    None => String::new(),
                };
                arms.push(format!(
                    "SELECT index_id, key, ts FROM indexes \
                     WHERE index_id = ?1 AND ts <= ?2 AND key >= ?{start}{upper}"
                ));
            }
            // One range search of the index for each interval, joined with `UNION ALL`: an `OR` of
            // ranges is planned as a scan of everything the index holds for `index_id`, which is
            // all the places there are. A key in two intervals comes twice and is grouped to one.
            let sql = scan_sql_over(&format!("({})", arms.join(" UNION ALL ")), "ASC");
            let mut stmt = guard.connection.prepare_cached(&sql).map_err(definite)?;
            let raw = stmt
                .query_map(rusqlite::params_from_iter(params), scan_columns)
                .map_err(definite)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(definite)?;
            let rows = raw
                .into_iter()
                .map(|columns| scan_row(index_id, columns))
                .collect::<Result<Vec<_>, _>>()?;
            let first = chunk_no * RANGES_PER_STATEMENT;
            for (slot, found) in lists[first..first + chunk.len()]
                .iter_mut()
                .zip(spread_rows(chunk, rows))
            {
                *slot = found;
            }
        }
        Ok(lists)
    }

    /// A count over the primary key (index_id, key, ts), which holds every column it asks about, so
    /// no table row is read and it stops at `limit`. Every version of a key counts.
    fn index_sizes(
        &self,
        read_timestamp: Timestamp,
        ranges: &[(IndexId, Interval)],
        limit: usize,
    ) -> Result<Vec<usize>, PersistError> {
        if ranges.is_empty() {
            return Ok(Vec::new());
        }
        let guard = self.read()?;
        let ts = i64_ts(read_timestamp)?;
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        ranges
            .iter()
            .map(|(index_id, interval)| {
                let index_bytes = index_id.as_bytes();
                let mut args: Vec<&dyn rusqlite::ToSql> =
                    vec![&index_bytes, &ts, &limit, &interval.start];
                let upper = match &interval.end {
                    Some(end) => {
                        args.push(end);
                        " AND key < ?5"
                    }
                    None => "",
                };
                let mut stmt = guard
                    .connection
                    .prepare_cached(&format!(
                        "SELECT count(*) FROM (SELECT 1 FROM indexes \
                         WHERE index_id = ?1 AND ts <= ?2 AND key >= ?4{upper} LIMIT ?3)"
                    ))
                    .map_err(definite)?;
                let count: i64 = stmt
                    .query_row(args.as_slice(), |row| row.get(0))
                    .map_err(definite)?;
                Ok(count as usize)
            })
            .collect()
    }

    fn index_scan_ids(
        &self,
        index_id: &IndexId,
        read_timestamp: Timestamp,
        interval: &Interval,
        order: Order,
        limit: Option<usize>,
    ) -> Result<Vec<IndexScanEntry>, PersistError> {
        if limit == Some(0) {
            return Ok(Vec::new());
        }
        // The index table's primary key is (index_id, key, ts), so reading it ordered by key and
        // ts needs no sort, no join and no grouping, and the rows can be taken as they come and
        // the rest left unread once `limit` entries are settled. Tombstones are rows too: the
        // latest version of each key is picked in `LiveEntries`.
        let upper = if interval.end.is_some() {
            " AND key < ?4"
        } else {
            ""
        };
        let ord = match order {
            Order::Asc => "ASC",
            Order::Desc => "DESC",
        };
        let sql = format!(
            "SELECT key, deleted, table_id, document_id FROM indexes \
             WHERE index_id = ?1 AND ts <= ?2 AND key >= ?3{upper} \
             ORDER BY key {ord}, ts {ord}"
        );
        let guard = self.read()?;
        let mut stmt = guard.connection.prepare(&sql).map_err(definite)?;
        let ts = i64_ts(read_timestamp)?;
        let index_bytes = index_id.as_bytes();
        let mut args: Vec<&dyn rusqlite::ToSql> = vec![&index_bytes, &ts, &interval.start];
        if let Some(end) = &interval.end {
            args.push(end);
        }
        let mut rows = stmt.query(args.as_slice()).map_err(definite)?;
        let mut live = LiveEntries::new(order, limit);
        while let Some(row) = rows.next().map_err(definite)? {
            let key: Vec<u8> = row.get(0).map_err(definite)?;
            let deleted: i64 = row.get(1).map_err(definite)?;
            let id = if deleted == 0 {
                let table_id: Option<Vec<u8>> = row.get(2).map_err(definite)?;
                let document_id: Option<Vec<u8>> = row.get(3).map_err(definite)?;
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
            } else {
                None
            };
            if live.push(key, id) {
                break;
            }
        }
        Ok(live.finish())
    }

    /// SQLite runs in this process, so the rows and the count are two statements.
    fn index_scan_ids_counted(
        &self,
        index_id: &IndexId,
        read_timestamp: Timestamp,
        interval: &Interval,
        limit: usize,
    ) -> Result<Option<(Vec<IndexScanEntry>, usize)>, PersistError> {
        let rows =
            self.index_scan_ids(index_id, read_timestamp, interval, Order::Asc, Some(limit))?;
        let total = self.index_count(index_id, read_timestamp, interval)?;
        Ok(Some((rows, total)))
    }

    fn get_persistence_global(
        &self,
        key: PersistenceGlobalKey,
    ) -> Result<Option<JsonValue>, PersistError> {
        let guard = self.read()?;
        read_global(&guard.connection, key)
    }

    fn load_index_writes(
        &self,
        range: TimestampRange,
    ) -> Result<Vec<PersistenceIndexEntry>, PersistError> {
        let guard = self.read()?;
        let mut stmt = guard
            .connection
            .prepare(
                "SELECT index_id, ts, key, deleted, table_id, document_id FROM indexes \
                 WHERE ts >= ?1 AND ts < ?2 ORDER BY ts, index_id, key",
            )
            .map_err(definite)?;
        let rows = stmt
            .query_map(
                params![i64_ts(range.start_inclusive)?, i64_ts(range.end_exclusive)?],
                |row| {
                    let index_id: Vec<u8> = row.get(0)?;
                    let ts: i64 = row.get(1)?;
                    let key: Vec<u8> = row.get(2)?;
                    let deleted: i64 = row.get(3)?;
                    let table_id: Option<Vec<u8>> = row.get(4)?;
                    let document_id: Option<Vec<u8>> = row.get(5)?;
                    Ok((index_id, ts, key, deleted, table_id, document_id))
                },
            )
            .map_err(definite)?;
        let mut out = Vec::new();
        for row in rows {
            let (index_id, ts, key, deleted, table_id, document_id) = row.map_err(definite)?;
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
            out.push(PersistenceIndexEntry {
                ts: Timestamp::from_i64(ts)
                    .map_err(|_| PersistError::Definite(format!("bad index ts {ts}")))?,
                index_id: IndexId::from_bytes(&index_id)
                    .map_err(|_| PersistError::Definite("index_id is not utf-8".into()))?,
                key,
                value,
            });
        }
        Ok(out)
    }

    fn max_ts(&self) -> Result<Option<Timestamp>, PersistError> {
        let guard = self.read()?;
        // One statement, so the document log and the global are read from the same state. The
        // global holds the newest index-only commit; a value that is not a number is ignored.
        // SQLite's two-argument MAX is NULL if either side is, so absent values become -1.
        let newest: i64 = guard
            .connection
            .query_row(
                "SELECT MAX(
                     COALESCE((SELECT MAX(ts) FROM documents), -1),
                     COALESCE((SELECT CAST(json_value AS INTEGER) FROM persistence_globals
                               WHERE key = ?1 AND json_value GLOB '[0-9]*'), -1)
                 )",
                params![PersistenceGlobalKey::MaxRepeatableTimestamp.as_str()],
                |row| row.get(0),
            )
            .map_err(definite)?;
        if newest < 0 {
            return Ok(None);
        }
        Timestamp::from_i64(newest)
            .map(Some)
            .map_err(|_| PersistError::Definite(format!("bad max ts {newest}")))
    }
}

impl SqlitePersistence {
    /// For each key the row with the latest `ts` (SQLite takes the bare columns from the row of
    /// `max(ts)`), then the documents of the keys whose latest row is not a tombstone.
    fn index_count(
        &self,
        index_id: &IndexId,
        read_timestamp: Timestamp,
        interval: &Interval,
    ) -> Result<usize, PersistError> {
        let upper = if interval.end.is_some() {
            " AND key < ?4"
        } else {
            ""
        };
        let sql = format!(
            "SELECT count(DISTINCT document_id) FROM (SELECT document_id, deleted, max(ts) \
             FROM indexes WHERE index_id = ?1 AND ts <= ?2 AND key >= ?3{upper} GROUP BY key) \
             WHERE deleted = 0"
        );
        let guard = self.read()?;
        let mut stmt = guard.connection.prepare_cached(&sql).map_err(definite)?;
        let ts = i64_ts(read_timestamp)?;
        let index_bytes = index_id.as_bytes();
        let mut args: Vec<&dyn rusqlite::ToSql> = vec![&index_bytes, &ts, &interval.start];
        if let Some(end) = &interval.end {
            args.push(end);
        }
        let count: i64 = stmt
            .query_row(args.as_slice(), |row| row.get(0))
            .map_err(definite)?;
        Ok(count as usize)
    }

    fn one_document(
        &self,
        sql: &str,
        id: &DocumentId,
        ts: Timestamp,
    ) -> Result<Option<DocumentLogEntry>, PersistError> {
        let guard = self.read()?;
        let mut stmt = guard.connection.prepare_cached(sql).map_err(definite)?;
        let row = stmt
            .query_row(
                params![id.tablet.as_bytes(), id.id, i64_ts(ts)?],
                read_document_row,
            )
            .optional()
            .map_err(definite)?;
        row.transpose()
    }
}

impl Persistence for SqlitePersistence {
    fn is_fresh(&self) -> bool {
        let Ok(guard) = self.read() else {
            return false;
        };
        // One statement, so both counts come from the same state.
        guard
            .connection
            .query_row(
                "SELECT (SELECT COUNT(*) FROM documents) = 0 \
                 AND (SELECT COUNT(*) FROM persistence_globals) = 0",
                [],
                |row| row.get(0),
            )
            .unwrap_or(false)
    }

    fn reader(&self) -> Arc<dyn PersistenceReader> {
        Arc::new(self.clone())
    }

    fn write(
        &self,
        documents: &[DocumentLogEntry],
        indexes: &[PersistenceIndexEntry],
        conflict_strategy: ConflictStrategy,
    ) -> Result<(), PersistError> {
        let mut guard = Counted::new(self.inner.lock()?);
        let epoch = self.lease.epoch();
        // With a lease, take the write lock first so the epoch check and the writes see one
        // state; without one the transaction stays deferred as before.
        let behavior = if epoch.is_some() {
            TransactionBehavior::Immediate
        } else {
            TransactionBehavior::Deferred
        };
        let tx = guard
            .connection
            .transaction_with_behavior(behavior)
            .map_err(definite)?;
        if let Some(epoch) = epoch {
            if let Err(err) = lease::check_epoch(&tx, epoch) {
                let _ = tx.rollback();
                return Err(err);
            }
        }
        let written = write_in_tx(&tx, documents, indexes, conflict_strategy);
        if let Err(err) = written {
            let _ = tx.rollback();
            return Err(err);
        }
        tx.commit().map_err(uncertain)
    }

    fn has_documents(&self) -> Result<bool, PersistError> {
        let guard = self.read()?;
        guard
            .connection
            .query_row("SELECT EXISTS (SELECT 1 FROM documents)", [], |row| {
                row.get(0)
            })
            .map_err(definite)
    }

    fn begin_bulk_load(&self) -> Result<(), PersistError> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let guard = self.inner.lock()?;
        let state = bulk::begin(&guard.connection, path)?;
        *self.bulk.lock().expect("bulk") = Some(state);
        Ok(())
    }

    fn write_bulk(
        &self,
        documents: &[DocumentLogEntry],
        indexes: &[PersistenceIndexEntry],
    ) -> Result<(), PersistError> {
        let mut bulk = self.bulk.lock().expect("bulk");
        let Some(state) = bulk.as_mut() else {
            return self.write(documents, indexes, ConflictStrategy::Error);
        };
        // In primary-key order, so each insert lands next to the one before it.
        let mut documents = documents.to_vec();
        documents.sort_by(|left, right| {
            (left.ts, &left.id.tablet, &left.id.id).cmp(&(right.ts, &right.id.tablet, &right.id.id))
        });
        let (mut direct, held) = state.split(indexes);
        direct.sort_by(|left, right| {
            (&left.index_id, &left.key, left.ts).cmp(&(&right.index_id, &right.key, right.ts))
        });
        let direct: Vec<PersistenceIndexEntry> = direct.into_iter().cloned().collect();
        let mut guard = Counted::new(self.inner.lock()?);
        let tx = guard
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(definite)?;
        let mut written = match self.lease.epoch() {
            Some(epoch) => lease::check_epoch(&tx, epoch),
            None => Ok(()),
        };
        if written.is_ok() {
            written = write_in_tx(&tx, &documents, &direct, ConflictStrategy::Error);
        }
        if written.is_ok() && documents.is_empty() && direct.is_empty() && !held.is_empty() {
            written = write_max_repeatable(&tx, indexes);
        }
        if written.is_ok() {
            written = state.hold(&tx, &held);
        }
        if let Err(err) = written {
            let _ = tx.rollback();
            return Err(err);
        }
        tx.commit().map_err(uncertain)
    }

    fn reveal_bulk_rows(&self, index_ids: Option<&[IndexId]>) -> Result<(), PersistError> {
        let mut bulk = self.bulk.lock().expect("bulk");
        let Some(state) = bulk.as_mut() else {
            return Ok(());
        };
        let mut guard = self.inner.lock()?;
        let all: Vec<Vec<u8>>;
        let ids: Vec<&[u8]> = match index_ids {
            Some(ids) => ids.iter().map(|id| id.as_bytes()).collect(),
            None => {
                all = guard
                    .connection
                    .prepare("SELECT DISTINCT index_id FROM bulk.held")
                    .and_then(|mut stmt| {
                        stmt.query_map([], |row| row.get(0))?
                            .collect::<Result<_, _>>()
                    })
                    .map_err(definite)?;
                all.iter().map(Vec::as_slice).collect()
            }
        };
        state.reveal(&mut guard.connection, &ids)
    }

    fn end_bulk_load(&self) -> Result<(), PersistError> {
        let Some(state) = self.bulk.lock().expect("bulk").take() else {
            return Ok(());
        };
        let mut guard = self.inner.lock()?;
        state.end(&mut guard.connection)
    }

    fn discard_after(&self, ts: Timestamp) -> Result<(), PersistError> {
        let mut guard = self.inner.lock()?;
        let tx = guard.connection.transaction().map_err(definite)?;
        let after = i64_ts(ts)?;
        tx.execute("DELETE FROM documents WHERE ts > ?1", params![after])
            .map_err(definite)?;
        if let Some(path) = &self.path {
            bulk::discard(path)?;
        }
        tx.execute("DELETE FROM indexes WHERE ts > ?1", params![after])
            .map_err(definite)?;
        tx.commit().map_err(uncertain)
    }

    fn try_acquire_writer_lease(&self) -> Result<Lease, PersistError> {
        let lock_path = self.path.as_ref().map(|path| {
            let mut name = path.as_os_str().to_owned();
            name.push(".lock");
            PathBuf::from(name)
        });
        self.lease.acquire(lock_path.as_deref(), &self.inner)
    }

    fn advance_published_ts(&self, ts: Timestamp) -> Result<(), PersistError> {
        let guard = self.inner.lock()?;
        let connection = &guard.connection;
        // Not synced, as on Postgres: the next commit's sync covers it in the WAL, and a crash
        // that loses it loses nothing, since opening the database publishes `max_ts` again.
        let synchronous: i64 = connection
            .query_row("PRAGMA synchronous", [], |row| row.get(0))
            .map_err(definite)?;
        let relaxed = synchronous > 1;
        if relaxed {
            connection
                .execute_batch("PRAGMA synchronous = NORMAL")
                .map_err(definite)?;
        }
        let written = connection
            .prepare_cached(
                "INSERT INTO persistence_globals (key, json_value) VALUES (?1, ?2)
                 ON CONFLICT (key) DO UPDATE SET json_value = MAX(
                     CAST(json_value AS INTEGER), CAST(excluded.json_value AS INTEGER))",
            )
            .and_then(|mut stmt| {
                stmt.execute(params![
                    PersistenceGlobalKey::PublishedTimestamp.as_str(),
                    ts.as_u64().to_string()
                ])
            });
        if relaxed {
            connection
                .execute_batch(&format!("PRAGMA synchronous = {synchronous}"))
                .map_err(definite)?;
        }
        written.map_err(definite)?;
        Ok(())
    }

    fn pool_stats(&self) -> Option<PoolStats> {
        let writer = self.inner.stats();
        let Some(readers) = &self.readers else {
            return Some(writer);
        };
        let read = readers.stats();
        Some(PoolStats {
            max: writer.max + read.max,
            open: writer.open + read.open,
            in_use: writer.in_use + read.in_use,
            peak_in_use: writer.peak_in_use.max(read.peak_in_use),
            acquires: writer.acquires + read.acquires,
            waits: writer.waits + read.waits,
            wait_ns: writer.wait_ns + read.wait_ns,
        })
    }

    fn write_persistence_global(
        &self,
        key: PersistenceGlobalKey,
        value: &JsonValue,
    ) -> Result<(), PersistError> {
        let guard = self.inner.lock()?;
        guard
            .connection
            .execute(
                "INSERT OR REPLACE INTO persistence_globals (key, json_value) VALUES (?1, ?2)",
                params![key.as_str(), value.to_string()],
            )
            .map_err(definite)?;
        Ok(())
    }

    fn load_feed_checkpoints(
        &self,
        prefix: &str,
    ) -> Result<Vec<(String, Timestamp)>, PersistError> {
        let guard = self.inner.lock()?;
        let mut stmt = guard
            .connection
            .prepare_cached(
                "SELECT sink, ts FROM feed_checkpoints WHERE substr(sink, 1, ?2) = ?1 ORDER BY sink",
            )
            .map_err(definite)?;
        let rows = stmt
            .query_map(params![prefix, prefix.chars().count() as i64], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })
            .map_err(definite)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(definite)?;
        rows.into_iter()
            .map(|(sink, ts)| Ok((sink, ts_from_i64(ts)?)))
            .collect()
    }

    fn write_feed_checkpoints(
        &self,
        set: &[(String, Timestamp)],
        remove: &[String],
    ) -> Result<(), PersistError> {
        if set.is_empty() && remove.is_empty() {
            return Ok(());
        }
        let mut guard = self.inner.lock()?;
        let epoch = self.lease.epoch();
        let behavior = if epoch.is_some() {
            TransactionBehavior::Immediate
        } else {
            TransactionBehavior::Deferred
        };
        let tx = guard
            .connection
            .transaction_with_behavior(behavior)
            .map_err(definite)?;
        if let Some(epoch) = epoch {
            lease::check_epoch(&tx, epoch)?;
        }
        {
            let mut upsert = tx
                .prepare_cached(
                    "INSERT OR REPLACE INTO feed_checkpoints (sink, ts) VALUES (?1, ?2)",
                )
                .map_err(definite)?;
            for (sink, ts) in set {
                upsert
                    .execute(params![sink, ts.as_u64() as i64])
                    .map_err(definite)?;
            }
            let mut delete = tx
                .prepare_cached("DELETE FROM feed_checkpoints WHERE sink = ?1")
                .map_err(definite)?;
            for sink in remove {
                delete.execute(params![sink]).map_err(definite)?;
            }
        }
        tx.commit().map_err(definite)
    }

    fn load_binary_objects(&self) -> Result<Vec<(String, u64)>, PersistError> {
        let guard = self.inner.lock()?;
        let mut stmt = guard
            .connection
            .prepare_cached("SELECT sha256, bytes FROM binary_objects")
            .map_err(definite)?;
        let rows = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get::<_, i64>(1)?)))
            .map_err(definite)?;
        rows.map(|row| {
            row.map(|(sha256, bytes)| (sha256, bytes.max(0) as u64))
                .map_err(definite)
        })
        .collect()
    }

    fn write_binary_objects(
        &self,
        set: &[(String, u64)],
        remove: &[String],
    ) -> Result<(), PersistError> {
        if set.is_empty() && remove.is_empty() {
            return Ok(());
        }
        let mut guard = self.inner.lock()?;
        let epoch = self.lease.epoch();
        let behavior = if epoch.is_some() {
            TransactionBehavior::Immediate
        } else {
            TransactionBehavior::Deferred
        };
        let tx = guard
            .connection
            .transaction_with_behavior(behavior)
            .map_err(definite)?;
        if let Some(epoch) = epoch {
            lease::check_epoch(&tx, epoch)?;
        }
        {
            let mut upsert = tx
                .prepare_cached(
                    "INSERT OR REPLACE INTO binary_objects (sha256, bytes) VALUES (?1, ?2)",
                )
                .map_err(definite)?;
            for (sha256, bytes) in set {
                upsert
                    .execute(params![sha256, *bytes as i64])
                    .map_err(definite)?;
            }
            let mut delete = tx
                .prepare_cached("DELETE FROM binary_objects WHERE sha256 = ?1")
                .map_err(definite)?;
            for sha256 in remove {
                delete.execute(params![sha256]).map_err(definite)?;
            }
        }
        tx.commit().map_err(definite)
    }
}

fn ts_from_i64(ts: i64) -> Result<Timestamp, PersistError> {
    u64::try_from(ts)
        .ok()
        .and_then(|ts| Timestamp::from_u64(ts).ok())
        .ok_or_else(|| PersistError::Definite(format!("bad feed checkpoint {ts}")))
}

/// How many intervals a statement of `index_scan_ranges` holds: the least of these that fits the
/// intervals asked for, so that a few dozen different counts make a few different statements.
const STATEMENT_SIZES: [usize; 9] = [1, 2, 4, 8, 16, 32, 64, 128, RANGES_PER_STATEMENT];

/// The statement behind `index_scan`: the live document of each key of an index at a read
/// timestamp, the keys picked by `key_filter` (`?1` is the index and `?2` the read timestamp), in
/// key order. Index-only backfill rows use a later commit than the document, so the document join
/// is the latest live revision at the read timestamp.
fn scan_sql(key_filter: &str, ord: &str) -> String {
    scan_sql_over(
        &format!("indexes WHERE index_id = ?1 AND ts <= ?2 AND {key_filter}"),
        ord,
    )
}

/// `scan_sql` for the index rows that `source` (what follows a `FROM`) supplies as `index_id`, `key`
/// and `ts`: the latest of each key, and the live document it leads to.
fn scan_sql_over(source: &str, ord: &str) -> String {
    format!(
        r#"
SELECT B.key, C.ts, B.document_id, C.table_id, C.json_value, C.prev_ts
FROM (
    SELECT index_id, key, MAX(ts) as max_ts
    FROM {source}
    GROUP BY index_id, key
) A
JOIN indexes B
  ON B.deleted = 0
 AND A.index_id = B.index_id
 AND A.key = B.key
 AND A.max_ts = B.ts
JOIN documents C
  ON C.table_id = B.table_id
 AND C.id = B.document_id
 AND C.deleted = 0
 AND C.ts = (
    SELECT MAX(D.ts) FROM documents D
    WHERE D.table_id = B.table_id AND D.id = B.document_id AND D.ts <= ?2
 )
ORDER BY B.key {ord}
"#
    )
}

/// The first rows of `scan_sql`, ascending, for keys from `?4` (to `?5` when `bounded`), no more
/// than `?3`. It reads the primary key in its own order and keeps a row when it is the latest of
/// its key, so the read stops at the limit. The `GROUP BY` of `scan_sql` is planned with a sort of
/// the whole range before the limit.
fn page_sql(bounded: bool) -> String {
    let upper = if bounded { " AND B.key < ?5" } else { "" };
    format!(
        r#"
SELECT B.key, C.ts, B.document_id, C.table_id, C.json_value, C.prev_ts
FROM indexes B
JOIN documents C
  ON C.table_id = B.table_id
 AND C.id = B.document_id
 AND C.deleted = 0
 AND C.ts = (
    SELECT MAX(D.ts) FROM documents D
    WHERE D.table_id = B.table_id AND D.id = B.document_id AND D.ts <= ?2
 )
WHERE B.index_id = ?1 AND B.ts <= ?2 AND B.key >= ?4{upper}
  AND B.deleted = 0
  AND B.ts = (
    SELECT MAX(E.ts) FROM indexes E
    WHERE E.index_id = B.index_id AND E.key = B.key AND E.ts <= ?2
  )
ORDER BY B.key ASC
LIMIT ?3
"#
    )
}

/// The columns of a row of the statement `scan_sql` makes.
type ScanColumns = (Vec<u8>, i64, Vec<u8>, Vec<u8>, Option<String>, Option<i64>);

fn scan_columns(row: &rusqlite::Row<'_>) -> rusqlite::Result<ScanColumns> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
    ))
}

fn scan_row(index_id: &IndexId, columns: ScanColumns) -> Result<IndexScanRow, PersistError> {
    let (key, row_ts, document_id, table_id, json_value, prev_ts) = columns;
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

fn write_in_tx(
    tx: &Transaction<'_>,
    documents: &[DocumentLogEntry],
    indexes: &[PersistenceIndexEntry],
    conflict_strategy: ConflictStrategy,
) -> Result<(), PersistError> {
    let document_sql = match conflict_strategy {
        ConflictStrategy::Error => INSERT_DOCUMENT,
        ConflictStrategy::Overwrite => INSERT_OVERWRITE_DOCUMENT,
    };
    let index_sql = match conflict_strategy {
        ConflictStrategy::Error => INSERT_INDEX,
        ConflictStrategy::Overwrite => INSERT_OVERWRITE_INDEX,
    };
    {
        let mut stmt = tx.prepare_cached(document_sql).map_err(definite)?;
        for document in documents {
            let deleted: i64 = if document.value.is_none() { 1 } else { 0 };
            stmt.execute(params![
                document.id.id,
                i64_ts(document.ts)?,
                document.id.tablet.as_bytes(),
                document.value,
                deleted,
                document.prev_ts.and_then(|ts| ts.to_i64().ok()),
            ])
            .map_err(definite)?;
        }
    }
    {
        let mut stmt = tx.prepare_cached(index_sql).map_err(definite)?;
        for index in indexes {
            let (deleted, table_id, document_id): (i64, Option<&[u8]>, Option<&[u8]>) =
                match &index.value {
                    Some(id) => (0, Some(id.tablet.as_bytes()), Some(id.id.as_slice())),
                    None => (1, None, None),
                };
            stmt.execute(params![
                index.index_id.as_bytes(),
                i64_ts(index.ts)?,
                index.key,
                deleted,
                table_id,
                document_id,
            ])
            .map_err(definite)?;
        }
    }
    // As on Postgres: `max_ts` finds a commit with documents by `MAX(documents.ts)`, so only an
    // index-only commit needs the global, and one statement keeps the larger value.
    if documents.is_empty() {
        write_max_repeatable(tx, indexes)?;
    }
    Ok(())
}

/// The newest index-only commit, for `max_ts`.
fn write_max_repeatable(
    tx: &Transaction<'_>,
    indexes: &[PersistenceIndexEntry],
) -> Result<(), PersistError> {
    if let Some(ts) = commit_timestamp(&[], indexes) {
        tx.prepare_cached(
            "INSERT INTO persistence_globals (key, json_value) VALUES (?1, ?2)
             ON CONFLICT (key) DO UPDATE SET json_value = CASE
                 WHEN json_value GLOB '[0-9]*'
                      AND CAST(json_value AS INTEGER) > CAST(excluded.json_value AS INTEGER)
                 THEN json_value ELSE excluded.json_value END",
        )
        .and_then(|mut stmt| {
            stmt.execute(params![
                PersistenceGlobalKey::MaxRepeatableTimestamp.as_str(),
                ts.as_u64().to_string()
            ])
        })
        .map_err(definite)?;
    }
    Ok(())
}

fn commit_timestamp(
    documents: &[DocumentLogEntry],
    indexes: &[PersistenceIndexEntry],
) -> Option<Timestamp> {
    documents
        .iter()
        .map(|document| document.ts)
        .chain(indexes.iter().map(|index| index.ts))
        .max()
}

fn read_global(
    conn: &Connection,
    key: PersistenceGlobalKey,
) -> Result<Option<JsonValue>, PersistError> {
    let text: Option<String> = conn
        .query_row(
            "SELECT json_value FROM persistence_globals WHERE key = ?1",
            params![key.as_str()],
            |row| row.get(0),
        )
        .optional()
        .map_err(definite)?;
    match text {
        Some(text) => serde_json::from_str(&text)
            .map(Some)
            .map_err(|err| PersistError::Definite(format!("bad global json: {err}"))),
        None => Ok(None),
    }
}

fn read_document_row(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<Result<DocumentLogEntry, PersistError>> {
    let id: Vec<u8> = row.get(0)?;
    let ts: i64 = row.get(1)?;
    let table_id: Vec<u8> = row.get(2)?;
    let json_value: Option<String> = row.get(3)?;
    let deleted: i64 = row.get(4)?;
    let prev_ts: Option<i64> = row.get(5)?;
    Ok(document_from_parts(
        id,
        ts,
        table_id,
        json_value,
        deleted != 0,
        prev_ts,
    ))
}

fn clamp_i64(value: usize) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

pub(crate) fn i64_ts(ts: Timestamp) -> Result<i64, PersistError> {
    ts.to_i64()
        .map_err(|_| PersistError::Definite(format!("timestamp {ts} does not fit in i64")))
}

pub(crate) fn definite(err: impl ToString) -> PersistError {
    PersistError::Definite(err.to_string())
}

fn uncertain(err: impl ToString) -> PersistError {
    PersistError::Uncertain(err.to_string())
}

mod auth_store;
mod conformance_store;
mod governance_store;
mod job_store;

#[cfg(test)]
mod tests {
    use super::*;
    use refhir_persistence::conformance;
    use refhir_persistence::ConformanceStore as _;

    #[test]
    fn memory_log_roundtrip() {
        let persistence = SqlitePersistence::open_in_memory().unwrap();
        conformance::exercise(&persistence);
        conformance::exercise_index_scan_ids(&persistence);
        conformance::exercise_index_sizes(&persistence);
        conformance::exercise_index_scan_ranges(&persistence);
        conformance::exercise_index_scan_page(&persistence);
        conformance::exercise_older_snapshots(&persistence);
        conformance::exercise_index_scan_ids_counted(&persistence);
        conformance::exercise_log_pages(&persistence);
    }

    fn temp_db(tag: &str) -> PathBuf {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        std::env::temp_dir().join(format!(
            "refhir-sqlite-{tag}-{}-{}.sqlite",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ))
    }

    fn remove_db(path: &Path) {
        for suffix in ["", "-wal", "-shm", ".lock"] {
            let mut name = path.as_os_str().to_owned();
            name.push(suffix);
            let _ = std::fs::remove_file(name);
        }
    }

    fn write_doc(p: &SqlitePersistence, ts: u64, name: &str) -> Result<(), PersistError> {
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

    /// Commit cost: `cargo test -p refhir-sqlite --release -- --ignored --nocapture commit_cost`.
    #[test]
    #[ignore]
    fn commit_cost() {
        let commits = 20_000u64;
        let run = |p: &SqlitePersistence, label: &str| {
            let started = std::time::Instant::now();
            for n in 1..=commits {
                let ts = Timestamp::from_u64(n).unwrap();
                let id = DocumentId::new(TabletId::new("bench"), n.to_be_bytes());
                let indexes: Vec<_> = (0..5u8)
                    .map(|i| PersistenceIndexEntry {
                        ts,
                        index_id: IndexId::new(format!("bench/{i}")),
                        key: [&[i][..], &n.to_be_bytes()].concat(),
                        value: Some(id.clone()),
                    })
                    .collect();
                p.write(
                    &[DocumentLogEntry {
                        ts,
                        id,
                        value: Some(r#"{"resourceType":"Patient"}"#.into()),
                        prev_ts: None,
                    }],
                    &indexes,
                    ConflictStrategy::Error,
                )
                .unwrap();
            }
            let per = started.elapsed() / commits as u32;
            eprintln!("{label}: {per:?} per commit of 1 document and 5 index entries");
        };
        run(&SqlitePersistence::open_in_memory().unwrap(), "memory");
        let path = temp_db("bench");
        run(&SqlitePersistence::open(&path).unwrap(), "file");
        remove_db(&path);
    }

    /// Point reads: `cargo test -p refhir-sqlite --release -- --ignored --nocapture
    /// point_read_cost`.
    #[test]
    #[ignore]
    fn point_read_cost() {
        let path = temp_db("reads");
        let p = SqlitePersistence::open(&path).unwrap();
        let docs = 10_000u64;
        let id = |n: u64| DocumentId::new(TabletId::new("bench"), n.to_be_bytes());
        let entries: Vec<_> = (1..=docs)
            .map(|n| DocumentLogEntry {
                ts: Timestamp::from_u64(n).unwrap(),
                id: id(n),
                value: Some(r#"{"resourceType":"Patient"}"#.into()),
                prev_ts: None,
            })
            .collect();
        p.write(&entries, &[], ConflictStrategy::Error).unwrap();
        let snapshot = Timestamp::from_u64(docs).unwrap();
        let reads = 100_000u64;
        let started = std::time::Instant::now();
        for n in 0..reads {
            std::hint::black_box(p.latest_document(&id(1 + n % docs), snapshot).unwrap());
        }
        eprintln!(
            "latest_document: {:?} each",
            started.elapsed() / reads as u32
        );
        let batches = 2_000u64;
        let started = std::time::Instant::now();
        for b in 0..batches {
            let ids: Vec<_> = (0..50).map(|i| id(1 + (b * 50 + i) % docs)).collect();
            std::hint::black_box(p.latest_documents(&ids, snapshot).unwrap());
        }
        eprintln!(
            "latest_documents of 50: {:?} each",
            started.elapsed() / batches as u32
        );
        drop(p);
        remove_db(&path);
    }

    #[test]
    fn only_one_process_holds_the_writer_lease_on_a_file() {
        let path = temp_db("lease");
        let first = SqlitePersistence::open(&path).unwrap();
        let second = SqlitePersistence::open(&path).unwrap();
        assert_eq!(
            first.try_acquire_writer_lease().unwrap(),
            Lease::Held { epoch: 1 }
        );
        assert_eq!(second.try_acquire_writer_lease().unwrap(), Lease::Busy);
        write_doc(&first, 1, "before").unwrap();

        // The holder lets go (as it does when its process dies); the next one takes over at a
        // higher epoch, and the first can no longer write.
        first.lease.release();
        assert_eq!(
            second.try_acquire_writer_lease().unwrap(),
            Lease::Held { epoch: 2 }
        );
        let stale = write_doc(&first, 2, "stale").unwrap_err();
        assert!(matches!(stale, PersistError::Fenced(_)), "{stale}");
        write_doc(&second, 2, "after").unwrap();

        // The tables the committer does not write are fenced too: a replaced primary cannot move
        // a backfill's cursor, mark it complete, or announce a catalog change.
        let fenced = |result: Result<(), PersistError>| {
            assert!(matches!(result, Err(PersistError::Fenced(_))), "{result:?}");
        };
        fenced(first.update_backfill(1, Some("p"), false));
        fenced(first.complete_backfill(1, 1, "Patient"));
        fenced(first.mark_base_ready(1, "Patient"));
        fenced(first.insert_backfill(1, 1, "Patient", &[]).map(drop));
        fenced(first.bump_catalog_version().map(drop));
        fenced(first.bump_terminology_version().map(drop));
        let version = second
            .bump_catalog_version()
            .expect("the new holder announces changes");
        assert_eq!(second.catalog_version().unwrap(), version);
        assert_eq!(second.max_ts().unwrap().map(|ts| ts.as_u64()), Some(2));
        remove_db(&path);
    }

    #[cfg(unix)]
    #[test]
    fn the_database_and_its_files_are_for_the_owner_alone() {
        use std::os::unix::fs::PermissionsExt;
        let path = temp_db("private");
        let p = SqlitePersistence::open(&path).unwrap();
        p.try_acquire_writer_lease().unwrap();
        write_doc(&p, 1, "a").unwrap();
        for suffix in ["", "-wal", "-shm", ".lock"] {
            let mut name = path.as_os_str().to_owned();
            name.push(suffix);
            let mode = std::fs::metadata(&name).unwrap().permissions().mode();
            assert_eq!(mode & 0o077, 0, "{suffix:?} has mode {mode:o}");
        }
        drop(p);
        remove_db(&path);
    }

    /// A path that starts with `file:` is one file for the writer and for the readers.
    #[cfg(unix)]
    #[test]
    fn a_path_that_looks_like_a_uri_is_one_file_for_the_writer_and_the_readers() {
        let name = format!("file:refhir-uri-{}.sqlite", std::process::id());
        let path = PathBuf::from(&name);
        let p = SqlitePersistence::open(&path).unwrap();
        write_doc(&p, 1, "a").unwrap();
        let file_of = |connection: &Connection| -> String {
            connection
                .query_row(
                    "SELECT file FROM pragma_database_list WHERE name = 'main'",
                    [],
                    |row| row.get(0),
                )
                .unwrap()
        };
        let writer = file_of(&p.inner.get().unwrap().connection);
        let reader = file_of(&p.readers.as_ref().unwrap().get().unwrap().connection);
        assert_eq!(writer, reader);
        assert!(
            writer.ends_with(name.trim_start_matches("file:")),
            "{writer}"
        );
        drop(p);
        remove_db(&path);
        remove_db(Path::new(name.trim_start_matches("file:")));
    }

    #[test]
    fn an_in_memory_database_has_nothing_to_lease() {
        let memory = SqlitePersistence::open_in_memory().unwrap();
        assert_eq!(
            memory.try_acquire_writer_lease().unwrap(),
            Lease::Held { epoch: 0 }
        );
        write_doc(&memory, 1, "unfenced").unwrap();
    }

    #[test]
    fn readers_see_committed_writes_on_their_own_connections() {
        let path = temp_db("readers");
        let p = SqlitePersistence::open_with(
            &path,
            &SqliteOptions {
                read_connections: 3,
            },
        )
        .unwrap();
        write_doc(&p, 1, "a").unwrap();
        write_doc(&p, 2, "b").unwrap();
        let range = TimestampRange {
            start_inclusive: Timestamp::from_u64(1).unwrap(),
            end_exclusive: Timestamp::from_u64(3).unwrap(),
        };
        // Reads go to reader connections, so the writer connection is untouched by them.
        let before = p.inner.stats().acquires;
        assert_eq!(p.load_documents(range, Order::Asc).unwrap().len(), 2);
        assert_eq!(p.inner.stats().acquires, before);
        assert!(p.pool_stats().unwrap().acquires > before);
        // A reader connection cannot write.
        let readers = p.readers.as_ref().expect("file databases have readers");
        let reader = readers.get().unwrap();
        assert!(reader
            .connection
            .execute("DELETE FROM documents", [])
            .is_err());
        drop(reader);
        remove_db(&path);
    }

    /// Reads of the catalog, jobs, and governance rows leave the writer free, so a package install
    /// that holds it for minutes does not hold them up.
    #[test]
    fn catalog_job_and_governance_reads_leave_the_writer_alone() {
        use refhir_persistence::{
            AuditFilter, GovernanceStore as _, JobStore as _, RequestLogFilter, UsageFilter,
        };
        let path = temp_db("reads-off-writer");
        let p = SqlitePersistence::open_with(
            &path,
            &SqliteOptions {
                read_connections: 2,
            },
        )
        .unwrap();
        let before = p.inner.stats().acquires;
        p.load_packages().unwrap();
        p.load_structure_definitions().unwrap();
        p.load_search_parameters().unwrap();
        p.load_terminology().unwrap();
        p.load_terminology_for(&["http://example.org".to_string()])
            .unwrap();
        p.load_terminology_of(1).unwrap();
        p.load_search_parameters_of(1).unwrap();
        p.load_expansions().unwrap();
        p.retired_parameters().unwrap();
        p.load_backfills().unwrap();
        p.visit_terminology(&mut |_| Ok(())).unwrap();
        p.job_get("none").unwrap();
        p.usage_query(&UsageFilter::default()).unwrap();
        p.request_log_query(&RequestLogFilter::default()).unwrap();
        p.audit_query(&AuditFilter::default()).unwrap();
        p.audit_scan(0, 10).unwrap();
        p.audit_head().unwrap();
        assert_eq!(p.inner.stats().acquires, before);
        remove_db(&path);
    }

    #[test]
    fn a_backfill_is_claimed_by_the_epoch_that_runs_it() {
        let path = temp_db("claims");
        let first = SqlitePersistence::open(&path).unwrap();
        assert_eq!(
            first.try_acquire_writer_lease().unwrap(),
            Lease::Held { epoch: 1 }
        );
        let job = first.insert_backfill(1, 5, "Patient", &[]).unwrap();
        let claim = |p: &SqlitePersistence| {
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
        let second = SqlitePersistence::open(&path).unwrap();
        assert_eq!(
            second.try_acquire_writer_lease().unwrap(),
            Lease::Held { epoch: 2 }
        );
        assert!(second.claim_backfill(job).unwrap());
        assert_eq!(claim(&second), Some(Some(2)));

        // A process with an older (or no) epoch is refused a job a newer one holds.
        let stale = SqlitePersistence::open(&path).unwrap();
        let refused = stale.claim_backfill(job).unwrap_err();
        assert!(matches!(refused, PersistError::Fenced(_)), "{refused}");
        assert_eq!(claim(&second), Some(Some(2)), "and the claim is unchanged");

        // A finished job, and one that does not exist, have nothing to claim.
        second.update_backfill(job, Some("p9"), true).unwrap();
        assert!(!second.claim_backfill(job).unwrap());
        assert!(!second.claim_backfill(job + 100).unwrap());
        remove_db(&path);
    }

    #[test]
    fn a_database_from_before_claims_gets_the_column() {
        let path = temp_db("migrate");
        {
            // The table as an earlier version made it.
            let connection = Connection::open(&path).unwrap();
            connection
                .execute_batch(
                    "CREATE TABLE index_backfills (
                        id INTEGER PRIMARY KEY AUTOINCREMENT,
                        package_id INTEGER NOT NULL,
                        watermark_ts INTEGER NOT NULL,
                        tablet TEXT NOT NULL,
                        cursor_id TEXT,
                        done INTEGER NOT NULL
                    );
                    INSERT INTO index_backfills (package_id, watermark_ts, tablet, cursor_id, done)
                    VALUES (1, 7, 'Patient', 'p3', 0);",
                )
                .unwrap();
        }
        let p = SqlitePersistence::open(&path).unwrap();
        let jobs = p.load_backfills().unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].cursor_id.as_deref(), Some("p3"));
        assert_eq!(jobs[0].claimed_epoch, None);
        assert!(p.claim_backfill(jobs[0].id).unwrap());
        // Opening it again does not try to add the column twice.
        drop(p);
        SqlitePersistence::open(&path).unwrap();
        remove_db(&path);
    }

    #[test]
    fn the_catalog_counters_count_separately() {
        let p = SqlitePersistence::open_in_memory().unwrap();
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

    #[test]
    fn file_reopen_keeps_the_log() {
        let path = std::env::temp_dir().join(format!(
            "refhir-sqlite-{}-{}.sqlite",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_file(&path);
        {
            let persistence = SqlitePersistence::open(&path).unwrap();
            conformance::exercise(&persistence);
        }
        let reopened = SqlitePersistence::open(&path).unwrap();
        assert!(!reopened.is_fresh());
        assert_eq!(reopened.max_ts().unwrap().map(|ts| ts.as_u64()), Some(2));
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("sqlite-wal"));
        let _ = std::fs::remove_file(path.with_extension("sqlite-shm"));
    }
}
