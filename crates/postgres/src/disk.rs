//! What a tenant's records take on disk, worked out from the tenant's own rows.
//!
//! Tenants share tables, and Postgres says how large a table and each of its indexes are, not how
//! much of them is one tenant's. A share of the size would put the space that another tenant's
//! deleted rows left on whoever remains, so this goes the other way: it adds up what the tenant's
//! rows need, as Postgres lays them out in the table, in TOAST and in each index (`Shape`), and
//! then allows for how full the pages of that table or index are ([`Fill`]), within what is
//! normal for one. Space beyond that is nobody's.
//!
//! Row-level security shows a tenant's connection only its own rows, and hides the column
//! statistics of these tables, so nothing here reads another tenant's rows: the only figures about
//! the whole table are the pages and rows in `pg_class`.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use postgres::types::ToSql;
use postgres::{Row, Transaction};
use refhir_persistence::PersistError;

use crate::scope::Scope;
use crate::{definite, PostgresPersistence};

/// What [`PostgresPersistence::disk_usage`] measured, in bytes. Estimates, all of them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DiskUsage {
    /// The document log (every version of every resource, attachments included) and its indexes.
    pub documents: u64,
    /// The search rows and the indexes on them.
    pub search: u64,
    /// The audit trail and its indexes. No part of [`DiskUsage::records`].
    pub audit: u64,
}

impl DiskUsage {
    /// The tenant's records: everything but the audit trail.
    pub fn records(&self) -> u64 {
        self.documents.saturating_add(self.search)
    }
}

/// How long one measurement may take in all.
const TIME_LIMIT: Duration = Duration::from_secs(30);

/// Rows of one resource type that are read to learn their size: all of them up to twice this many,
/// and otherwise at least about this many, picked evenly. Each type is sampled on its own, so a few
/// large `Binary` versions are not lost among (or multiplied by) a million small Observations.
///
/// A type whose sizes differ so much that this many leave the total uncertain (a few versions with
/// a file in them, among many without) is read again with the larger sample.
const TYPE_SAMPLES: [i64; 2] = [4_000, 40_000];
/// The most that the standard error of a type's sampled total may be of it, before the larger
/// sample is read.
const TYPE_ERROR: f64 = 0.02;
/// Search rows that are read to learn their size, as whole commits.
const SEARCH_SAMPLE: i64 = 20_000;
/// At least about this many commits, however large they are...
const SEARCH_COMMITS: i64 = 20;
/// ...and at most this many rows of them.
const SEARCH_ROWS_MAX: i64 = 100_000;
/// Audit rows that are read to learn their size: runs of consecutive rows, spread over the trail.
const AUDIT_RUNS: i64 = 40;
const AUDIT_RUN: i64 = 100;

/// A Postgres page, and what of it is left for rows (24 bytes of header) and for index entries
/// (16 more).
const PAGE: f64 = 8192.0;
const HEAP_PAGE: f64 = PAGE - 24.0;
const INDEX_PAGE: f64 = PAGE - 40.0;

/// How full the pages of a table or an index are.
struct Fill {
    /// Bytes for rows in a page.
    usable: f64,
    /// What to assume before Postgres has counted the rows (no `ANALYZE` or `VACUUM` yet).
    usual: f64,
    /// Emptier than this, the pages hold space that deleted rows left, which is not put on the
    /// rows that remain.
    least: f64,
    most: f64,
}

/// Rows are only ever appended to these tables, so pages are full but for the end of each.
const HEAP: Fill = Fill {
    usable: HEAP_PAGE,
    usual: 0.97,
    least: 0.9,
    most: 1.0,
};
/// A B-tree page splits in two when it is full, so pages written in no order are about two thirds
/// full, and ones written in order (or by a `REINDEX`) nine tenths.
const BTREE: Fill = Fill {
    usable: INDEX_PAGE,
    usual: 0.67,
    least: 0.6,
    most: 0.95,
};

impl Fill {
    /// The disk that `rows` rows of `width` bytes take, in a relation that `pg_class` says has
    /// `stats` (pages, rows).
    fn disk(&self, rows: f64, width: f64, stats: Option<&(f64, f64)>) -> f64 {
        let seen = stats
            .filter(|(pages, tuples)| *pages > 0.0 && *tuples > 0.0)
            .map(|(pages, tuples)| tuples * width / (pages * self.usable));
        let fill = seen.map_or(self.usual, |seen| seen.clamp(self.least, self.most));
        rows * width / fill * PAGE / self.usable
    }
}

/// The bytes a table row of these columns takes in a page: the row as Postgres builds it, rounded
/// up to 8, and the 4 bytes that point to it.
fn heap_row(columns: &str) -> String {
    format!("((pg_column_size(ROW({columns})) + 7) / 8 * 8 + 4)")
}

/// The same for an index entry: its header is 8 bytes where a row's is 24.
fn index_entry(columns: &str) -> String {
    format!("((pg_column_size(ROW({columns})) - 16 + 7) / 8 * 8 + 4)")
}

/// What an index entry of `width` bytes comes to when `rows` rows have `keys` different keys
/// between them: Postgres keeps an equal key once, with 6 bytes for each row that has it.
fn deduplicated(width: f64, rows: f64, keys: f64) -> f64 {
    (width * keys / rows + 6.0).min(width)
}

/// The statements of one measurement, which share one time limit.
struct Measure<'a, 'b> {
    tx: &'a mut Transaction<'b>,
    until: Instant,
    scope: Scope,
    /// Pages and rows of every table and index measured here, by name.
    stats: HashMap<String, (f64, f64)>,
}

impl Measure<'_, '_> {
    fn query(
        &mut self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Vec<Row>, PersistError> {
        let left = self.until.saturating_duration_since(Instant::now());
        // 0 would mean no limit.
        let left = left.as_millis().max(1);
        self.tx
            .batch_execute(&format!("SET LOCAL statement_timeout = {left}"))
            .map_err(definite)?;
        self.tx.query(sql, params).map_err(definite)
    }

    fn disk(&self, relation: &str, fill: &Fill, rows: f64, width: f64) -> f64 {
        fill.disk(rows, width, self.stats.get(relation))
    }

    fn documents(&mut self) -> Result<f64, PersistError> {
        let and = self.scope.and();
        let cols = self.scope.cols();
        let types: Vec<(Vec<u8>, i64)> = self
            .query(
                &format!(
                    "SELECT table_id, count(*) FROM documents{} GROUP BY table_id",
                    self.scope.where_only()
                ),
                &[],
            )?
            .iter()
            .map(|row| (row.get(0), row.get(1)))
            .collect();
        // `pg_column_size` of the value alone is its size as stored (compressed, and without
        // reading it when it is out of line). One that does not fit in the row is moved to TOAST,
        // which leaves an 18 byte pointer: it is cut into pieces of 1996 bytes, each a row with 52
        // bytes around it and an entry of about 23 in TOAST's index.
        let out_of_line =
            "(CASE WHEN stored > 1900 THEN stored + (stored + 1995) / 1996 * 75 ELSE 0 END)";
        let sizes = format!(
            "count(*), \
             COALESCE(sum({}), 0)::float8, \
             COALESCE(sum({}), 0)::float8, \
             COALESCE(sum({}), 0)::float8, \
             COALESCE(sum({out_of_line}), 0)::float8, \
             COALESCE(stddev_samp(COALESCE(stored, 0)), 0)::float8",
            heap_row(&format!(
                "{cols}id, ts, table_id, CASE WHEN stored > 1900 THEN 'an 18 byte pointer'::text \
                 ELSE json_value END, deleted, prev_ts"
            )),
            index_entry(&format!("{cols}ts, table_id, id")),
            index_entry(&format!("{cols}table_id, id, ts")),
        );
        let few: Vec<&[u8]> = types
            .iter()
            .filter(|(_, rows)| *rows < 2 * TYPE_SAMPLES[0])
            .map(|(name, _)| name.as_slice())
            .collect();
        let mut measured: Vec<(f64, Row)> = Vec::new();
        if !few.is_empty() {
            let rows = self.query(
                &format!(
                    "SELECT {sizes} FROM (SELECT *, pg_column_size(json_value)::bigint AS stored \
                     FROM documents WHERE {and}table_id = ANY($1)) d"
                ),
                &[&few],
            )?;
            measured.extend(rows.into_iter().map(|row| (1.0, row)));
        }
        for (name, rows) in types
            .iter()
            .filter(|(_, rows)| *rows >= 2 * TYPE_SAMPLES[0])
        {
            for sample in TYPE_SAMPLES {
                // Picked by a hash in the index, so that an unchanged tenant measures the same
                // each time, and then read one by one (`LIMIT` keeps the planner from reading the
                // table).
                let step = (rows / sample).max(1);
                let row = self
                    .query(
                        &format!(
                            "SELECT {sizes} FROM (\
                               SELECT id AS picked, ts AS at FROM documents \
                               WHERE {and}table_id = $1 AND \
                               (hashtextextended(encode(id, 'hex'), ts) & 2147483647) % $2 = 0 \
                               OFFSET 0) p \
                             CROSS JOIN LATERAL (\
                               SELECT *, pg_column_size(json_value)::bigint AS stored \
                               FROM documents WHERE {and}ts = p.at AND table_id = $1 \
                               AND id = p.picked LIMIT 1) d"
                        ),
                        &[name, &step],
                    )?
                    .remove(0);
                let read = row.get::<_, i64>(0).max(1) as f64;
                let bytes: f64 = row.get::<_, f64>(1) + row.get::<_, f64>(4);
                let error = row.get::<_, f64>(5) * read.sqrt() / bytes.max(1.0);
                if step == 1 || error <= TYPE_ERROR || sample == TYPE_SAMPLES[1] {
                    measured.push((*rows as f64 / read, row));
                    break;
                }
            }
        }
        let rows: f64 = types.iter().map(|(_, rows)| *rows as f64).sum();
        if rows == 0.0 {
            return Ok(0.0);
        }
        let total = |column: usize| -> f64 {
            measured
                .iter()
                .map(|(weight, row)| weight * row.get::<_, f64>(column))
                .sum()
        };
        let by_id = "documents_by_table_and_id";
        // The same columns as `by_id` in another order, so entries of the same size.
        let by_ts = "documents_by_table_and_ts";
        Ok(self.disk("documents", &HEAP, rows, total(1) / rows)
            + self.disk("documents_pkey", &BTREE, rows, total(2) / rows)
            + self.disk(by_id, &BTREE, rows, total(3) / rows)
            + self.disk(by_ts, &BTREE, rows, total(3) / rows)
            + total(4))
    }

    fn search(&mut self) -> Result<f64, PersistError> {
        let and = self.scope.and();
        let cols = self.scope.cols();
        let row = self
            .query(
                &format!(
                    "SELECT COALESCE(sum(n), 0)::bigint, count(*) FROM (\
                       SELECT count(*) AS n FROM indexes{} GROUP BY ts) c",
                    self.scope.where_only()
                ),
                &[],
            )?
            .remove(0);
        let (rows, commits): (i64, i64) = (row.get(0), row.get(1));
        if rows == 0 {
            return Ok(0.0);
        }
        let step = (rows / SEARCH_SAMPLE).min(commits / SEARCH_COMMITS).max(1);
        let row = self
            .query(
                &format!(
                    "SELECT COALESCE(avg({}), 0)::float8, COALESCE(avg({}), 0)::float8, \
                       COALESCE(avg({}), 0)::float8 \
                     FROM (SELECT i.* FROM (\
                         SELECT ts AS at FROM indexes WHERE {and}\
                         (hashint8extended(ts, 0) & 2147483647) % $1 = 0 \
                         GROUP BY ts ORDER BY ts OFFSET 0) p \
                       CROSS JOIN LATERAL (\
                         SELECT * FROM indexes WHERE {and}ts = p.at LIMIT {SEARCH_ROWS_MAX}) i \
                       LIMIT {SEARCH_ROWS_MAX}) i",
                    heap_row(&format!(
                        "{cols}index_id, ts, key, deleted, table_id, document_id"
                    )),
                    index_entry(&format!("{cols}index_id, key, ts")),
                    index_entry(&format!("{cols}ts")),
                ),
                &[&step],
            )?
            .remove(0);
        let (rows, commits) = (rows as f64, commits as f64);
        let by_ts = deduplicated(row.get(2), rows, commits);
        Ok(self.disk("indexes", &HEAP, rows, row.get(0))
            + self.disk("indexes_pkey", &BTREE, rows, row.get(1))
            + self.disk("indexes_by_ts", &BTREE, rows, by_ts))
    }

    fn audit(&mut self) -> Result<f64, PersistError> {
        let and = self.scope.and();
        let cols = self.scope.cols();
        let row = self
            .query(
                &format!(
                    "SELECT count(*), COALESCE(min(id), 0), COALESCE(max(id), 0) FROM audit_log{}",
                    self.scope.where_only()
                ),
                &[],
            )?
            .remove(0);
        let (rows, first, last): (i64, i64, i64) = (row.get(0), row.get(1), row.get(2));
        if rows == 0 {
            return Ok(0.0);
        }
        // Consecutive rows, so that the rows of one request are seen together.
        let (runs, run) = if rows <= AUDIT_RUNS * AUDIT_RUN {
            (1, rows)
        } else {
            (AUDIT_RUNS, AUDIT_RUN)
        };
        let row = self
            .query(
                &format!(
                    "SELECT sum(n)::float8, sum(row)::float8, sum(pkey)::float8, \
                       sum(by_ts)::float8, sum(times)::float8, sum(by_resource)::float8, \
                       sum(by_patient)::float8, sum(by_principal)::float8, \
                       sum(by_request)::float8, sum(requests)::float8, sum(by_instance)::float8 \
                     FROM generate_series(0, $1::bigint - 1) run \
                     CROSS JOIN LATERAL (\
                       SELECT count(*) AS n, \
                         sum((pg_column_size(a.*) + 7) / 8 * 8 + 4) AS row, \
                         sum({}) AS pkey, sum({}) AS by_ts, count(DISTINCT ts) AS times, \
                         sum({} + CASE WHEN resource_type IS NULL OR resource_id IS NULL \
                           THEN 8 ELSE 0 END) AS by_resource, \
                         sum({} + CASE WHEN patient IS NULL THEN 8 ELSE 0 END) AS by_patient, \
                         sum({}) AS by_principal, \
                         sum({}) AS by_request, count(DISTINCT request_id) AS requests, \
                         sum({}) AS by_instance \
                       FROM (SELECT * FROM audit_log \
                         WHERE {and}id >= $2::bigint + ($3::bigint - $2::bigint) / $1 * run \
                         ORDER BY id LIMIT $4) a) s",
                    index_entry("id"),
                    index_entry(&format!("{cols}ts")),
                    index_entry(&format!("{cols}resource_type, resource_id, id")),
                    index_entry(&format!("{cols}patient, id")),
                    index_entry(&format!("{cols}principal, id")),
                    index_entry(&format!("{cols}request_id")),
                    index_entry(&format!("{cols}id")),
                ),
                &[&runs, &first, &last, &run],
            )?
            .remove(0);
        let read: f64 = row.get(0);
        let each = |column: usize| row.get::<_, f64>(column) / read;
        let rows = rows as f64;
        let index = |name: &str, width: f64| self.disk(name, &BTREE, rows, width);
        Ok(self.disk("audit_log", &HEAP, rows, each(1))
            + index("audit_log_pkey", each(2))
            + index("audit_log_by_ts", deduplicated(each(3), 1.0, each(4)))
            + index("audit_log_by_resource", each(5))
            + index("audit_log_by_patient", each(6))
            + index("audit_log_by_principal", each(7))
            + index("audit_log_by_request", deduplicated(each(8), 1.0, each(9)))
            + index("audit_log_by_instance", each(10)))
    }
}

impl PostgresPersistence {
    /// The disk this tenant's records take (the document log, its attachments, the search rows and
    /// the indexes of both), and apart from it what its audit trail takes. An estimate, since
    /// tenants share the tables: see the [module](self). It counts the tenant's rows in the indexes
    /// that lead with the tenant and reads a bounded number of them for their size, so it reads no
    /// other tenant's rows and no table from end to end. It gives up after 30 seconds. For a
    /// database with no tenants it is the size Postgres gives.
    pub fn disk_usage(&self) -> Result<DiskUsage, PersistError> {
        crate::off_runtime(|| {
            let mut guard = self.inner.lock()?;
            let mut tx = guard.client.transaction().map_err(definite)?;
            let usage = measure(&mut tx, self.scope)?;
            tx.rollback().map_err(definite)?;
            Ok(usage)
        })
    }
}

fn measure(tx: &mut Transaction<'_>, scope: Scope) -> Result<DiskUsage, PersistError> {
    if scope == Scope::Classic {
        let row = tx
            .query_one(
                "SELECT pg_total_relation_size('documents'), pg_total_relation_size('indexes'), \
                 pg_total_relation_size('audit_log')",
                &[],
            )
            .map_err(definite)?;
        let size = |column: usize| row.get::<_, i64>(column).max(0) as u64;
        return Ok(DiskUsage {
            documents: size(0),
            search: size(1),
            audit: size(2),
        });
    }
    // Compiling these statements would cost more than running them. And every one of them has an
    // index that leads with the tenant: without this, the planner would now and then read the whole
    // table, every other tenant's pages with it, to find the few rows of a sample.
    tx.batch_execute("SET LOCAL jit = off; SET LOCAL enable_seqscan = off")
        .map_err(definite)?;
    let mut measure = Measure {
        tx,
        until: Instant::now() + TIME_LIMIT,
        scope,
        stats: HashMap::new(),
    };
    measure.stats = measure
        .query(
            "SELECT c.relname::text, c.relpages::float8, c.reltuples::float8 FROM pg_class c \
             WHERE c.oid = ANY($1::text[]::regclass[]) OR c.oid IN (\
               SELECT indexrelid FROM pg_index WHERE indrelid = ANY($1::text[]::regclass[]))",
            &[&vec!["documents", "indexes", "audit_log"]],
        )?
        .iter()
        .map(|row| (row.get(0), (row.get(1), row.get(2))))
        .collect();
    Ok(DiskUsage {
        documents: measure.documents()? as u64,
        search: measure.search()? as u64,
        audit: measure.audit()? as u64,
    })
}
