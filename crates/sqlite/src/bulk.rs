//! The connection settings of a bulk load (`refhir import`). Only the import changes them, and
//! it restores them before it releases the writer lease. The server never sets them.

use refhir_persistence::PersistError;
use rusqlite::Connection;

use crate::definite;

/// `synchronous` and `cache_size` before the load.
pub(crate) type Saved = (i64, i64);

/// A crash during the load may lose its last commits, or on a power loss damage the file:
/// the import is started again on a new file in that case.
pub(crate) fn begin(connection: &Connection) -> Result<Saved, PersistError> {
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
    Ok(saved)
}

pub(crate) fn end(
    connection: &Connection,
    (synchronous, cache_size): Saved,
) -> Result<(), PersistError> {
    // `FULL` syncs the log on this checkpoint, and with it every commit of the load.
    connection
        .execute_batch(&format!(
            "PRAGMA synchronous = FULL; PRAGMA wal_checkpoint(TRUNCATE); \
             PRAGMA synchronous = {synchronous}; PRAGMA cache_size = {cache_size}; \
             PRAGMA temp_store = DEFAULT;"
        ))
        .map_err(definite)
}
