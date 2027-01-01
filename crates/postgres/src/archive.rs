//! Everything a tenant holds, read as one snapshot, and written again into a tenant that is being
//! loaded: what an archive of a tenant is made from and becomes.
//!
//! A [`TenantSnapshot`] reads on a connection of its own, in one transaction, so it sees the tenant
//! at one moment however long it takes, and holds the lock that keeps the tenant from being removed
//! meanwhile. Rows come one at a time: a tenant is never held in memory.
//!
//! A tenant is loaded in three steps. [`SharedConnections::begin_load`] registers it as loading, so
//! no process serves it; whoever loads it holds its writer lease, and what a loader that stopped
//! left is removed like a deleted tenant whose day has come. [`SharedConnections::finish_load`]
//! lets any process open it, in one statement, and [`SharedConnections::load_opened`] says that one
//! has.

use std::sync::Arc;

use postgres::fallible_iterator::FallibleIterator;
use postgres::types::ToSql;
use postgres::Client;
use refhir_persistence::{sql_int, sql_uint, AuditRow, ChainedRow, PersistError};
use serde_json::Value as JsonValue;

use crate::tenant::{
    self, announce_registry, busy, insert_tenant_as, purge_loading, read_tenant, Phase,
    ARCHIVE_NAMESPACE, REGISTRY,
};
use crate::{
    definite, off_runtime, ErrorText, PostgresPersistence, Scope, SharedConnections, Tenant,
};

/// Rows a cursor is asked for at a time. They still arrive one by one.
const ROWS_PER_FETCH: usize = 500;

/// One version of a resource.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArchivedDocument {
    pub resource_type: String,
    pub id: String,
    pub version: u64,
    /// The version this one replaced. `None` for the first.
    pub previous: Option<u64>,
    /// The resource as it is stored. `None` for a deletion.
    pub json: Option<String>,
}

/// What a tenant holds, as it was at one moment.
pub struct TenantSnapshot {
    client: Client,
    id: i32,
    tenant: Tenant,
    /// The newest commit it shows.
    last_version: u64,
}

/// What stops a read half way: the database, or whoever is given the rows.
pub enum ReadError<E> {
    Database(PersistError),
    Taker(E),
}

impl<E> ReadError<E> {
    fn database(err: impl ErrorText) -> Self {
        Self::Database(definite(err))
    }
}

impl SharedConnections {
    /// Tenant `name` as it is now, closed or not. `None` when there is no such tenant. One that is
    /// being loaded, or whose removal has begun, is refused (see [`crate::is_busy`]).
    pub fn tenant_snapshot(&self, name: &str) -> Result<Option<TenantSnapshot>, PersistError> {
        off_runtime(|| TenantSnapshot::open(&self.url, name))
    }

    /// Registers tenant `name`, with `settings`, as being loaded: no process serves it until
    /// [`SharedConnections::finish_load`]. What an earlier load of that name left half done is
    /// removed first, with `files`. A name that a tenant has, or that is being loaded, is refused
    /// with the tenant that has it.
    pub fn begin_load(
        &self,
        name: &str,
        settings: &JsonValue,
        files: tenant::RemoveFiles<'_>,
    ) -> Result<Result<Tenant, Tenant>, PersistError> {
        tenant::validate_tenant_name(name)?;
        for _ in 0..2 {
            let found = match self
                .with_registry(|client| insert_tenant_as(client, name, settings, true))?
            {
                crate::Created::New(tenant) => return Ok(Ok(tenant)),
                crate::Created::Existing(tenant) => tenant,
            };
            // Left by a loader that is gone, if its lease is free; one that is at work holds it.
            let waiting = self.with_registry(|client| {
                client
                    .query_one(
                        &format!(
                            "SELECT EXISTS (SELECT 1 FROM {REGISTRY} WHERE id = $1 \
                             AND phase = 'loading' AND purge_after <= now())"
                        ),
                        &[&found.id],
                    )
                    .map_err(definite)
                    .map(|row| row.get::<_, bool>(0))
            })?;
            if !waiting || found.primary_running {
                return Ok(Err(found));
            }
            match purge_loading(&self.url, &found, files) {
                Ok(_) => {}
                Err(err) if crate::is_busy(&err) => return Ok(Err(found)),
                Err(err) => return Err(err),
            }
        }
        Err(busy(format!("tenant `{name}` is being changed")))
    }

    /// Says that `tenant`, whose writer lease the caller holds by now, is removed as soon as that
    /// lease is free: from here on what a loader that stops leaves does not stay.
    pub fn loading_held(&self, tenant: &Tenant) -> Result<(), PersistError> {
        let changed = self.with_registry(|client| {
            client
                .execute(
                    &format!(
                        "UPDATE {REGISTRY} SET purge_after = now() \
                         WHERE id = $1 AND phase = 'loading'"
                    ),
                    &[&tenant.id],
                )
                .map_err(definite)
        })?;
        loaded_row(changed, tenant)
    }

    /// Makes `tenant`, which is loaded, one that any process may open, with `settings`. It still
    /// says that it is loading, until [`SharedConnections::load_opened`]. The caller holds its
    /// writer lease.
    pub fn finish_load(
        &self,
        tenant: &Tenant,
        settings: &JsonValue,
    ) -> Result<Tenant, PersistError> {
        self.with_registry(|client| {
            let changed = client
                .execute(
                    &format!(
                        "UPDATE {REGISTRY} SET deleted_at = NULL, purge_after = NULL, \
                         updated_at = now(), settings = $2::text::jsonb \
                         WHERE id = $1 AND phase = 'loading'"
                    ),
                    &[&tenant.id, &settings.to_string()],
                )
                .map_err(definite)?;
            loaded_row(changed, tenant)?;
            announce_registry(client)?;
            read_tenant(client, &tenant.name)?
                .ok_or_else(|| definite(format!("tenant `{}` is gone", tenant.name)))
        })
    }

    /// Says that `tenant`, whose load is finished, is open: from here on it is a tenant like any
    /// other. Nothing its processes act on changes, so nothing is announced.
    pub fn load_opened(&self, tenant: &Tenant) -> Result<(), PersistError> {
        self.with_registry(|client| {
            client
                .execute(
                    &format!(
                        "UPDATE {REGISTRY} SET phase = NULL \
                         WHERE id = $1 AND phase = 'loading' AND deleted_at IS NULL"
                    ),
                    &[&tenant.id],
                )
                .map(|_| ())
                .map_err(definite)
        })
    }

    /// Removes what was loaded of `tenant`, with `files`. The caller has let its lease go. Does
    /// nothing when somebody removed it first.
    pub fn abandon_load(
        &self,
        tenant: &Tenant,
        files: tenant::RemoveFiles<'_>,
    ) -> Result<(), PersistError> {
        purge_loading(&self.url, tenant, files).map(|_| ())
    }

    /// Writes the audit trail of `tenant`, which is being loaded.
    pub fn load_audit(&self, tenant: &Tenant) -> Result<AuditLoad, PersistError> {
        off_runtime(|| {
            let mut client = crate::connect_client(&self.url)?;
            crate::set_tenant(&mut client, Scope::Tenant(tenant.id))?;
            client
                .batch_execute(&format!("{NO_LIMITS}; BEGIN"))
                .map_err(definite)?;
            Ok(AuditLoad {
                client,
                id: tenant.id,
            })
        })
    }
}

/// For a session that reads or writes a whole tenant: nothing it does is cut short, and it may wait
/// inside its transaction for whoever it reads for.
const NO_LIMITS: &str = "SET statement_timeout = 0; SET idle_in_transaction_session_timeout = 0";

fn loaded_row(changed: u64, tenant: &Tenant) -> Result<(), PersistError> {
    if changed == 1 {
        return Ok(());
    }
    Err(definite(format!(
        "tenant `{}` is no longer being loaded here: its lease was lost",
        tenant.name
    )))
}

impl PostgresPersistence {
    /// [`PostgresPersistence::open_tenant`] for `tenant` while it is being loaded, which no process
    /// but the one that loads it opens.
    pub fn open_loading(shared: &Arc<SharedConnections>, tenant: &Tenant, share: usize) -> Self {
        Self::open_scope(shared, Scope::Tenant(tenant.id), share)
    }
}

impl TenantSnapshot {
    fn open(url: &str, name: &str) -> Result<Option<Self>, PersistError> {
        let mut client = crate::connect_client(url)?;
        client.batch_execute(NO_LIMITS).map_err(definite)?;
        let Some(found) = read_tenant(&mut client, name)? else {
            return Ok(None);
        };
        refuse_unreadable(&found)?;
        let id = found.id;
        // Held until this connection closes. Whoever removes the tenant takes it for itself first,
        // and marks the tenant as being removed before it gives anything up, so once this is held
        // the row says whether there is anything to read.
        let got: bool = client
            .query_one(
                "SELECT pg_try_advisory_lock_shared($1, $2)",
                &[&ARCHIVE_NAMESPACE, &id],
            )
            .map_err(definite)?
            .get(0);
        if !got {
            return Err(busy(format!("tenant `{name}` is being removed")));
        }
        match read_tenant(&mut client, name)? {
            Some(now) if now.id == id => refuse_unreadable(&now)?,
            _ => return Ok(None),
        }
        crate::set_tenant(&mut client, Scope::Tenant(id))?;
        // A commit that is under way has rows in the database that no reader is shown yet. What the
        // writer published is whole. With no writer, all that is there was committed.
        let served = crate::lease::is_held(&mut client, id)?;
        // The rows are read in the order of an index. Sorted instead, they could go through a
        // temporary file of the database server's.
        client
            .batch_execute(
                "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY; SET LOCAL enable_sort = off",
            )
            .map_err(definite)?;
        let row = client
            .query_one(
                "SELECT (SELECT max(ts) FROM documents WHERE instance_id = $1), \
                 (SELECT json_value FROM persistence_globals \
                  WHERE instance_id = $1 AND key = $2)",
                &[
                    &id,
                    &refhir_persistence::PersistenceGlobalKey::MaxRepeatableTimestamp.as_str(),
                ],
            )
            .map_err(definite)?;
        let served = served || crate::lease::is_held(&mut client, id)?;
        let newest = row.get::<_, Option<i64>>(0).map_or(0, sql_uint);
        let published = row
            .get::<_, Option<&str>>(1)
            .and_then(|text| serde_json::from_str::<JsonValue>(text).ok())
            .and_then(|value| value.as_u64());
        let last_version = match published {
            Some(published) if served => published,
            published => newest.max(published.unwrap_or(0)),
        };
        // As it is in the snapshot: its settings may have changed since.
        let Some(tenant) = read_tenant(&mut client, name)? else {
            return Ok(None);
        };
        Ok(Some(Self {
            client,
            id,
            tenant,
            last_version,
        }))
    }

    pub fn tenant(&self) -> &Tenant {
        &self.tenant
    }

    /// The newest version the tenant had given out: of a resource, or of its indexes alone.
    pub fn last_version(&self) -> u64 {
        self.last_version
    }

    /// The packages the tenant has in force, `(name, version, fhir version)`, in the order they
    /// were installed. What the tenant's own resources define is not a package.
    pub fn packages(&mut self) -> Result<Vec<(String, String, String)>, PersistError> {
        off_runtime(|| {
            let rows = self
                .client
                .query(
                    "SELECT p.name, p.version, p.fhir_version FROM tenant_packages t \
                     JOIN packages p ON p.id = t.package_id \
                     WHERE t.instance_id = $1 AND p.name <> 'refhir.local' ORDER BY t.seq",
                    &[&self.id],
                )
                .map_err(definite)?;
            Ok(rows
                .iter()
                .map(|row| (row.get(0), row.get(1), row.get(2)))
                .collect())
        })
    }

    /// Every version of every resource, ordered by type, id and version.
    pub fn documents<E: Send>(
        &mut self,
        mut each: impl FnMut(ArchivedDocument) -> Result<(), E> + Send,
    ) -> Result<(), ReadError<E>> {
        let sql = format!(
            "SELECT table_id, id, ts, prev_ts, deleted, json_value FROM documents \
             WHERE instance_id = {} AND ts <= {} ORDER BY table_id, id, ts",
            self.id,
            sql_int(self.last_version)
        );
        self.each_row(&sql, |row| {
            let deleted = row.get::<_, i32>(4) != 0;
            let document = ArchivedDocument {
                resource_type: text(row.get(0)).map_err(ReadError::Database)?,
                id: text(row.get(1)).map_err(ReadError::Database)?,
                version: sql_uint(row.get(2)),
                previous: row.get::<_, Option<i64>>(3).map(sql_uint),
                json: row.get::<_, Option<String>>(5).filter(|_| !deleted),
            };
            each(document).map_err(ReadError::Taker)
        })
    }

    /// The audit trail, in its own order.
    pub fn audit<E: Send>(
        &mut self,
        mut each: impl FnMut(ChainedRow) -> Result<(), E> + Send,
    ) -> Result<(), ReadError<E>> {
        let sql = format!(
            "SELECT ts, request_id, source, action, subtype, outcome, status, principal, \
             client_id, user_id, fhir_user, remote_ip, resource_type, resource_id, patient, \
             query, detail, prev_hash, hash FROM audit_log WHERE instance_id = {} ORDER BY id",
            self.id
        );
        self.each_row(&sql, |row| {
            let number = |at: usize| sql_uint(row.get(at));
            let row = ChainedRow {
                row: AuditRow {
                    id: 0,
                    ts_ms: number(0),
                    request_id: row.get(1),
                    source: row.get(2),
                    action: row.get(3),
                    subtype: row.get(4),
                    outcome: u8::try_from(number(5)).unwrap_or(0),
                    status: u16::try_from(number(6)).unwrap_or(0),
                    principal: row.get(7),
                    client_id: row.get(8),
                    user: row.get(9),
                    fhir_user: row.get(10),
                    remote_ip: row.get(11),
                    resource_type: row.get(12),
                    resource_id: row.get(13),
                    patient: row.get(14),
                    query: row.get(15),
                    detail: row.get(16),
                },
                prev_hash: row.get(17),
                hash: row.get(18),
            };
            each(row).map_err(ReadError::Taker)
        })
    }

    /// Gives `each` the rows of `sql` through a cursor, one at a time.
    fn each_row<E: Send>(
        &mut self,
        sql: &str,
        mut each: impl FnMut(&postgres::Row) -> Result<(), ReadError<E>> + Send,
    ) -> Result<(), ReadError<E>> {
        off_runtime(|| {
            self.client
                .batch_execute(&format!("DECLARE archived NO SCROLL CURSOR FOR {sql}"))
                .map_err(ReadError::database)?;
            let fetch = self
                .client
                .prepare(&format!("FETCH {ROWS_PER_FETCH} FROM archived"))
                .map_err(ReadError::database)?;
            loop {
                let mut rows = self
                    .client
                    .query_raw(&fetch, std::iter::empty::<&(dyn ToSql + Sync)>())
                    .map_err(ReadError::database)?;
                let mut got = 0;
                while let Some(row) = rows.next().map_err(ReadError::database)? {
                    got += 1;
                    each(&row)?;
                }
                if got < ROWS_PER_FETCH {
                    break;
                }
            }
            self.client
                .batch_execute("CLOSE archived")
                .map_err(ReadError::database)
        })
    }
}

/// A tenant that is being loaded is not whole yet, and one that is being removed no longer.
fn refuse_unreadable(tenant: &Tenant) -> Result<(), PersistError> {
    let name = &tenant.name;
    match tenant.phase {
        Some(Phase::Loading) => Err(busy(format!(
            "tenant `{name}` is being loaded from an archive"
        ))),
        Some(Phase::Removing) => Err(busy(format!("tenant `{name}` is being removed"))),
        None => Ok(()),
    }
}

fn text(bytes: &[u8]) -> Result<String, PersistError> {
    String::from_utf8(bytes.to_vec()).map_err(|err| definite(err.to_string()))
}

/// The audit trail of a tenant that is being loaded, written in one transaction: nothing of it is
/// there unless [`AuditLoad::commit`] is called, as a role may be allowed to add to the trail and
/// not to take anything from it.
pub struct AuditLoad {
    client: Client,
    id: i32,
}

impl AuditLoad {
    /// Adds `rows` after those that are there, with the hashes they have.
    pub fn append(&mut self, rows: &[ChainedRow]) -> Result<(), PersistError> {
        if rows.is_empty() {
            return Ok(());
        }
        let text = |field: fn(&AuditRow) -> &str| -> Vec<&str> {
            rows.iter().map(|archived| field(&archived.row)).collect()
        };
        let optional = |field: fn(&AuditRow) -> Option<&str>| -> Vec<Option<&str>> {
            rows.iter().map(|archived| field(&archived.row)).collect()
        };
        let number = |field: fn(&AuditRow) -> u64| -> Vec<i64> {
            rows.iter()
                .map(|archived| sql_int(field(&archived.row)))
                .collect()
        };
        let numbers = [
            number(|row| row.ts_ms),
            number(|row| row.outcome.into()),
            number(|row| row.status.into()),
        ];
        let texts = [
            text(|row| &row.request_id),
            text(|row| &row.source),
            text(|row| &row.action),
            text(|row| &row.subtype),
            text(|row| &row.principal),
        ];
        let optionals = [
            optional(|row| row.client_id.as_deref()),
            optional(|row| row.user.as_deref()),
            optional(|row| row.fhir_user.as_deref()),
            optional(|row| row.remote_ip.as_deref()),
            optional(|row| row.resource_type.as_deref()),
            optional(|row| row.resource_id.as_deref()),
            optional(|row| row.patient.as_deref()),
            optional(|row| row.query.as_deref()),
            optional(|row| row.detail.as_deref()),
        ];
        let hashes: [Vec<Option<&[u8]>>; 2] = [
            rows.iter().map(|row| row.prev_hash.as_deref()).collect(),
            rows.iter().map(|row| row.hash.as_deref()).collect(),
        ];
        let mut params: Vec<&(dyn ToSql + Sync)> = vec![&self.id];
        params.extend(numbers.iter().map(|column| column as &(dyn ToSql + Sync)));
        params.extend(texts.iter().map(|column| column as &(dyn ToSql + Sync)));
        params.extend(optionals.iter().map(|column| column as &(dyn ToSql + Sync)));
        params.extend(hashes.iter().map(|column| column as &(dyn ToSql + Sync)));
        off_runtime(|| {
            self.client
                .execute(
                    "INSERT INTO audit_log (instance_id, ts, outcome, status, request_id, source, \
                     action, subtype, principal, client_id, user_id, fhir_user, remote_ip, \
                     resource_type, resource_id, patient, query, detail, prev_hash, hash) \
                     SELECT $1, r.ts, r.outcome, r.status, r.request_id, r.source, r.action, \
                     r.subtype, r.principal, r.client_id, r.user_id, r.fhir_user, r.remote_ip, \
                     r.resource_type, r.resource_id, r.patient, r.query, r.detail, r.prev_hash, \
                     r.hash \
                     FROM UNNEST($2::int8[], $3::int8[], $4::int8[], $5::text[], $6::text[], \
                     $7::text[], $8::text[], $9::text[], $10::text[], $11::text[], $12::text[], \
                     $13::text[], $14::text[], $15::text[], $16::text[], $17::text[], \
                     $18::text[], $19::bytea[], $20::bytea[]) \
                     WITH ORDINALITY AS r(ts, outcome, status, request_id, source, action, \
                     subtype, principal, client_id, user_id, fhir_user, remote_ip, \
                     resource_type, resource_id, patient, query, detail, prev_hash, hash, place) \
                     ORDER BY r.place",
                    &params,
                )
                .map(|_| ())
                .map_err(definite)
        })
    }

    pub fn commit(mut self) -> Result<(), PersistError> {
        off_runtime(|| self.client.batch_execute("COMMIT").map_err(definite))
    }
}
