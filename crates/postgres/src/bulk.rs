//! The held index rows of a bulk load (`refhir import`). The server never holds rows.
//!
//! `indexes` is a B-tree in key order, so rows for random keys land on random pages. When the
//! tree no longer fits in memory, each commit reads and writes pages all over it. A bulk load
//! copies the index rows to an unlogged table with no index, in the order they arrive. The first
//! read of an index moves its rows into `indexes` in key order, and later rows of that index go
//! to `indexes` directly. The end of the load moves the rest in one sorted pass and drops the
//! table. Each tenant has its own table, so the loads of two tenants do not meet.

use std::collections::HashSet;

use postgres::GenericClient;
use refhir_persistence::{PersistError, PersistenceIndexEntry};

use crate::definite;
use crate::scope::Scope;

const COLUMNS: &str = "index_id, ts, key, deleted, table_id, document_id";

/// The table that holds the index rows of a load into `scope`.
pub(crate) fn table(scope: Scope) -> String {
    match scope {
        Scope::Classic => "indexes_held".to_string(),
        Scope::Tenant(id) => format!("indexes_held_{id}"),
    }
}

/// Removes the held rows of a load that did not finish.
pub(crate) fn discard(client: &mut impl GenericClient, scope: Scope) -> Result<(), PersistError> {
    client
        .batch_execute(&format!("DROP TABLE IF EXISTS {}", table(scope)))
        .map_err(definite)
}

pub(crate) struct Held {
    scope: Scope,
    /// The indexes whose rows are in `indexes`.
    revealed: HashSet<Vec<u8>>,
}

impl Held {
    /// Unlogged: a crash loses the table, and the import then starts again on a clean database.
    pub(crate) fn begin(
        client: &mut impl GenericClient,
        scope: Scope,
    ) -> Result<Self, PersistError> {
        let table = table(scope);
        client
            .batch_execute(&format!(
                "DROP TABLE IF EXISTS {table}; \
                 CREATE UNLOGGED TABLE {table} (index_id BYTEA NOT NULL, ts BIGINT NOT NULL, \
                 key BYTEA NOT NULL, deleted INTEGER NOT NULL, table_id BYTEA NULL, \
                 document_id BYTEA NULL) WITH (autovacuum_enabled = false)"
            ))
            .map_err(definite)?;
        Ok(Self {
            scope,
            revealed: HashSet::new(),
        })
    }

    pub(crate) fn table(&self) -> String {
        table(self.scope)
    }

    /// The rows of revealed indexes, and the rows to hold.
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

    /// Moves the held rows of `index_ids` into `indexes`, or of every index with `None`.
    pub(crate) fn reveal(
        &mut self,
        client: &mut postgres::Client,
        index_ids: Option<Vec<Vec<u8>>>,
    ) -> Result<(), PersistError> {
        let table = self.table();
        let ids = match index_ids {
            Some(ids) => ids,
            None => client
                .query(&format!("SELECT DISTINCT index_id FROM {table}"), &[])
                .map_err(definite)?
                .into_iter()
                .map(|row| row.get(0))
                .collect(),
        };
        let mut ids: Vec<Vec<u8>> = ids
            .into_iter()
            .filter(|id| !self.revealed.contains(id))
            .collect();
        ids.sort();
        ids.dedup();
        if ids.is_empty() {
            return Ok(());
        }
        let mut tx = client.transaction().map_err(definite)?;
        tx.batch_execute("SET LOCAL statement_timeout = 0")
            .map_err(definite)?;
        tx.execute(
            &format!(
                "INSERT INTO indexes ({cols}{COLUMNS}) SELECT {vals}{COLUMNS} FROM {table} \
                 WHERE index_id = ANY($1) ORDER BY index_id, key, ts",
                cols = self.scope.cols(),
                vals = self.scope.vals(),
            ),
            &[&ids],
        )
        .map_err(definite)?;
        tx.execute(
            &format!("DELETE FROM {table} WHERE index_id = ANY($1)"),
            &[&ids],
        )
        .map_err(definite)?;
        tx.commit().map_err(definite)?;
        tracing::debug!(
            indexes = ids.len(),
            "moved the held rows of indexes a read needs"
        );
        self.revealed.extend(ids);
        Ok(())
    }

    /// Moves every held row into `indexes` in key order, and drops the table.
    pub(crate) fn end(self, client: &mut postgres::Client) -> Result<(), PersistError> {
        let table = self.table();
        let mut tx = client.transaction().map_err(definite)?;
        tx.batch_execute(&format!(
            "SET LOCAL statement_timeout = 0; SET LOCAL work_mem = '256MB'; \
             INSERT INTO indexes ({cols}{COLUMNS}) SELECT {vals}{COLUMNS} FROM {table} \
             ORDER BY index_id, key, ts; \
             DROP TABLE {table};",
            cols = self.scope.cols(),
            vals = self.scope.vals(),
        ))
        .map_err(definite)?;
        tx.commit().map_err(definite)
    }
}
