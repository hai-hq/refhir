//! The connection settings and the held index rows of a bulk load (`refhir import`). Only the
//! import changes them, and it restores them before it releases the writer lease. The server
//! never sets them.
//!
//! The `indexes` table is stored in key order, so rows for random keys land on random pages.
//! When the table no longer fits in memory, every commit rewrites pages all over the file. A bulk
//! load holds the index rows in a file of their own, `<database>-bulk`, in the order they arrive.
//! The first read of an index moves its rows into `indexes` in key order, and later rows of that
//! index go to `indexes` directly. The end of the load sorts the rest in one pass, moves them, and
//! removes the file.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use refhir_persistence::{PersistError, PersistenceIndexEntry};
use rusqlite::{params, params_from_iter, Connection, Transaction};

use crate::{definite, i64_ts};

/// `synchronous` and `cache_size` before the load.
pub(crate) type Saved = (i64, i64);

pub(crate) struct State {
    saved: Saved,
    file: PathBuf,
    /// The indexes whose rows are in `indexes`.
    revealed: HashSet<Vec<u8>>,
}

/// The file that holds the index rows of a load into `database`.
pub(crate) fn file(database: &Path) -> PathBuf {
    let mut name = database.as_os_str().to_owned();
    name.push("-bulk");
    PathBuf::from(name)
}

fn remove(file: &Path) -> Result<(), PersistError> {
    match std::fs::remove_file(file) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
            Err(definite(format!("remove {}: {err}", file.display())))
        }
        _ => Ok(()),
    }
}

/// A crash during the load may lose its last commits, or on a power loss damage the file:
/// the import is started again on a new file in that case.
pub(crate) fn begin(connection: &Connection, database: &Path) -> Result<State, PersistError> {
    let pragma = |name: &str| -> Result<i64, PersistError> {
        connection
            .query_row(&format!("PRAGMA {name}"), [], |row| row.get(0))
            .map_err(definite)
    };
    let saved = (pragma("synchronous")?, pragma("cache_size")?);
    connection
        .execute_batch(
            "PRAGMA synchronous = OFF; PRAGMA cache_size = -262144; PRAGMA temp_store = MEMORY;",
        )
        .map_err(definite)?;
    let file = file(database);
    remove(&file)?;
    crate::create_private(&file)?;
    connection
        .execute(
            "ATTACH DATABASE ?1 AS bulk",
            params![file.to_string_lossy()],
        )
        .map_err(definite)?;
    connection
        .execute_batch(
            "PRAGMA bulk.journal_mode = OFF; PRAGMA bulk.synchronous = OFF; \
             CREATE TABLE bulk.held (index_id BLOB NOT NULL, ts INTEGER NOT NULL, \
             key BLOB NOT NULL, deleted INTEGER NOT NULL, table_id BLOB NULL, \
             document_id BLOB NULL); \
             CREATE TABLE bulk.revealed (index_id BLOB PRIMARY KEY);",
        )
        .map_err(definite)?;
    Ok(State {
        saved,
        file,
        revealed: HashSet::new(),
    })
}

/// Removes the held rows of a load that did not finish.
pub(crate) fn discard(database: &Path) -> Result<(), PersistError> {
    remove(&file(database))
}

impl State {
    /// The rows of revealed indexes, and the rows that `hold` writes.
    pub(crate) fn split<'a>(
        &self,
        indexes: &'a [PersistenceIndexEntry],
    ) -> (
        Vec<&'a PersistenceIndexEntry>,
        Vec<&'a PersistenceIndexEntry>,
    ) {
        indexes
            .iter()
            .partition(|index| self.revealed.contains(index.index_id.as_bytes()))
    }

    pub(crate) fn hold(
        &self,
        tx: &Transaction<'_>,
        rows: &[&PersistenceIndexEntry],
    ) -> Result<(), PersistError> {
        let mut stmt = tx
            .prepare_cached(
                "INSERT INTO bulk.held (index_id, ts, key, deleted, table_id, document_id) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )
            .map_err(definite)?;
        for index in rows {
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
        Ok(())
    }

    /// Moves the held rows of `index_ids` into `indexes`, with one read of the held rows.
    pub(crate) fn reveal(
        &mut self,
        connection: &mut Connection,
        index_ids: &[&[u8]],
    ) -> Result<(), PersistError> {
        let mut ids: Vec<&[u8]> = index_ids
            .iter()
            .copied()
            .filter(|id| !self.revealed.contains(*id))
            .collect();
        ids.sort();
        ids.dedup();
        if ids.is_empty() {
            return Ok(());
        }
        let marks = vec!["?"; ids.len()].join(", ");
        let tx = connection.transaction().map_err(definite)?;
        tx.execute(
            &format!(
                "INSERT INTO main.indexes (index_id, ts, key, deleted, table_id, document_id) \
                 SELECT index_id, ts, key, deleted, table_id, document_id FROM bulk.held \
                 WHERE index_id IN ({marks}) ORDER BY index_id, key, ts"
            ),
            params_from_iter(ids.iter()),
        )
        .map_err(definite)?;
        {
            let mut stmt = tx
                .prepare_cached("INSERT INTO bulk.revealed (index_id) VALUES (?1)")
                .map_err(definite)?;
            for id in &ids {
                stmt.execute(params![id]).map_err(definite)?;
            }
        }
        tx.commit().map_err(definite)?;
        tracing::debug!(
            indexes = ids.len(),
            "moved the held rows of indexes a read needs"
        );
        self.revealed.extend(ids.into_iter().map(<[u8]>::to_vec));
        Ok(())
    }

    pub(crate) fn end(self, connection: &mut Connection) -> Result<(), PersistError> {
        // The sort spills to temporary files, not to memory.
        connection
            .execute_batch(
                "PRAGMA temp_store = DEFAULT; \
                 INSERT INTO main.indexes (index_id, ts, key, deleted, table_id, document_id) \
                 SELECT index_id, ts, key, deleted, table_id, document_id FROM bulk.held \
                 WHERE index_id NOT IN (SELECT index_id FROM bulk.revealed) \
                 ORDER BY index_id, key, ts; \
                 DETACH DATABASE bulk;",
            )
            .map_err(definite)?;
        remove(&self.file)?;
        let (synchronous, cache_size) = self.saved;
        // `FULL` syncs the log on this checkpoint, and with it every commit of the load.
        connection
            .execute_batch(&format!(
                "PRAGMA synchronous = FULL; PRAGMA wal_checkpoint(TRUNCATE); \
                 PRAGMA synchronous = {synchronous}; PRAGMA cache_size = {cache_size}; \
                 PRAGMA temp_store = DEFAULT;"
            ))
            .map_err(definite)
    }
}
