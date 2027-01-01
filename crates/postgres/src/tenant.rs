//! The shared tenant layout: how a database is recognised as one, and the registry of its tenants.
//!
//! A database has exactly one of two layouts, decided when its first table is made and never
//! changed after. The classic layout (what ReFHIR has always made) has no tenant column and belongs
//! to one ReFHIR. The shared layout has `instance_id` on every table and a `refhir_tenants`
//! registry; each process serves one tenant of it. A process must say which it expects, and a
//! mismatch is refused before anything is read or written, so a process never reads another
//! layout's rows as its own.

use postgres::GenericClient;
use refhir_persistence::PersistError;
use serde_json::Value as JsonValue;

use crate::migrate;
use crate::{connect_client, definite, off_runtime, SharedConnections};

/// The registry table. Its presence is what makes a database shared.
pub(crate) const REGISTRY: &str = "refhir_tenants";

/// The channel every change to the registry is announced on, so that the processes that serve
/// many tenants pick a new one up, or stop serving a deleted one, at once.
pub(crate) const REGISTRY_CHANNEL: &str = "refhir_tenants";

/// Longest tenant name. Matches the check on `refhir_tenants.name`.
const MAX_NAME: usize = 63;

/// Every table that holds a tenant's rows, in the shared layout. Each has `instance_id`. The
/// registry itself does not, and neither does `schema_migrations`.
pub(crate) const TENANT_TABLES: &[&str] = &[
    "documents",
    "indexes",
    "persistence_globals",
    "tenant_packages",
    "packages",
    "structure_definitions",
    "search_parameters",
    "index_backfills",
    "terminology",
    "value_set_expansion",
    "backfill_parameter",
    "smart_oauth",
    "jobs",
    "usage_daily",
    "request_log",
    "governance_members",
    "audit_log",
    "feed_checkpoints",
    "binary_objects",
];

/// What a database holds, judged by its tables.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Layout {
    /// No ReFHIR tables at all.
    Empty,
    /// Tables without a tenant column.
    Classic,
    /// Tables with `instance_id`, and the registry.
    Shared,
}

pub(crate) fn detect_layout(client: &mut impl GenericClient) -> Result<Layout, PersistError> {
    let row = client
        .query_one(
            &format!(
                "SELECT to_regclass('{REGISTRY}') IS NOT NULL, \
                        to_regclass('documents') IS NOT NULL \
                        OR to_regclass('schema_migrations') IS NOT NULL"
            ),
            &[],
        )
        .map_err(definite)?;
    let shared: bool = row.get(0);
    let classic: bool = row.get(1);
    Ok(if shared {
        Layout::Shared
    } else if classic {
        Layout::Classic
    } else {
        Layout::Empty
    })
}

/// Whether the database at `url` has the shared tenant layout.
pub fn holds_tenants(url: &str) -> Result<bool, PersistError> {
    off_runtime(|| {
        let mut client = connect_client(url)?;
        Ok(detect_layout(&mut client)? == Layout::Shared)
    })
}

/// The name of the tenant a process that serves every tenant makes at its start, to have what a
/// new tenant needs ready before the first one is asked for, and removes again. It is a tenant like
/// any other while it lasts, so that making it is exactly what making a tenant is, and nobody can
/// make, read, change or delete one of this name: it is not listed, and not served.
pub const WARM_TENANT: &str = "refhir-warm";

/// A tenant name is lowercase letters, digits and `-`, starting with a letter or digit, at most
/// 63 characters. It becomes part of URLs, directory names and log lines, so it stays boring.
/// [`WARM_TENANT`] is a name no one may have.
pub fn validate_tenant_name(name: &str) -> Result<(), PersistError> {
    if name == WARM_TENANT {
        return Err(definite(format!(
            "`{name}` is reserved: use another tenant name"
        )));
    }
    validate_name_syntax(name)
}

/// What a name must look like, whoever owns it.
pub(crate) fn validate_name_syntax(name: &str) -> Result<(), PersistError> {
    let ok = !name.is_empty()
        && name.len() <= MAX_NAME
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !name.starts_with('-');
    if ok {
        Ok(())
    } else {
        Err(definite(format!(
            "`{name}` is not a tenant name: use lowercase letters, digits and `-`, starting with a \
             letter or digit, at most {MAX_NAME} characters"
        )))
    }
}

/// The id of tenant `name`, or `None` when the database has no such tenant or it is deleted (a
/// deleted tenant is not served while it waits to be removed). The reserved id 0 is never a tenant
/// a process can serve.
pub(crate) fn tenant_id(
    client: &mut impl GenericClient,
    name: &str,
) -> Result<Option<i32>, PersistError> {
    let row = client
        .query_opt(
            &format!("SELECT id FROM {REGISTRY} WHERE name = $1 AND id > 0 AND deleted_at IS NULL"),
            &[&name],
        )
        .map_err(definite)?;
    Ok(row.map(|row| row.get(0)))
}

/// The id of tenant `name`, deleted or not.
fn any_tenant_id(client: &mut impl GenericClient, name: &str) -> Result<Option<i32>, PersistError> {
    let row = client
        .query_opt(
            &format!("SELECT id FROM {REGISTRY} WHERE name = $1 AND id > 0"),
            &[&name],
        )
        .map_err(definite)?;
    Ok(row.map(|row| row.get(0)))
}

/// What is being done to a tenant that is not served yet, or no longer (`refhir_tenants.phase`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// Its rows are being written from an archive. It is also marked deleted and due, so that
    /// whoever looks for tenants to remove takes what a loader that stopped half way left. Once it
    /// is whole it is not, and any process may open it; the one that does ends the phase.
    Loading,
    /// Its rows are being removed, and some may be gone: it is not brought back.
    Removing,
}

/// How long the rows of a closed (deleted) tenant are kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Keep {
    /// This many seconds from now.
    Seconds(u64),
    /// Until someone says otherwise.
    UntilTold,
}

impl Keep {
    /// The seconds to bind, `NULL` for no end.
    fn seconds(self) -> Option<i64> {
        match self {
            Keep::Seconds(secs) => Some(i64::try_from(secs).unwrap_or(i64::MAX / 1_000_000)),
            Keep::UntilTold => None,
        }
    }
}

/// `purge_after` for a [`Keep`] bound as `$2`: `NULL` for no end.
const KEPT_UNTIL: &str = "now() + make_interval(secs => $2::bigint::double precision)";

/// The phase of a registry row, in a database whose registry has the column or in one that an older
/// release made and nobody has migrated yet.
const PHASE: &str = "to_jsonb(refhir_tenants) ->> 'phase'";

/// First half of the key of the lock that an archive being read holds, shared, and that whoever
/// removes the tenant takes for itself: a tenant is not removed under an archive. Its second half is
/// the tenant's id, as for the writer lease.
pub(crate) const ARCHIVE_NAMESPACE: i32 = 0x7265_6669;

/// One tenant of a shared database.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tenant {
    pub id: i32,
    pub name: String,
    /// ISO 8601, UTC.
    pub created_at: String,
    /// Whether some process holds this tenant's writer lease right now.
    pub primary_running: bool,
    /// What the tenant was created with, as the server understands it. `{}` for a tenant made
    /// before the registry kept settings, or made with none.
    pub settings: JsonValue,
    /// When the tenant was deleted (ISO 8601, UTC). A deleted tenant is not served.
    pub deleted_at: Option<String>,
    /// When a deleted tenant's rows are removed, and until when it can be restored. `None` for one
    /// whose rows are kept until told otherwise.
    pub purge_after: Option<String>,
    /// What is being done to a tenant that is not served yet, or no longer.
    pub phase: Option<Phase>,
    /// When the registry last changed this tenant (created, settings changed, deleted, restored,
    /// or [touched](SharedConnections::touch_tenant)), as the database writes it. A process that
    /// serves the tenant compares it with the one it last acted on.
    pub updated_at: String,
}

impl Tenant {
    /// Whether no process may serve it: it was deleted, or is being loaded or removed.
    pub fn is_deleted(&self) -> bool {
        self.deleted_at.is_some()
    }

    /// One word for where the tenant stands: `active`, `deleted`, `loading` or `removing`.
    pub fn status(&self) -> &'static str {
        match self.phase {
            Some(Phase::Loading) => "loading",
            Some(Phase::Removing) => "removing",
            None if self.is_deleted() => "deleted",
            None => "active",
        }
    }
}

/// The start of every refusal to change a tenant because of what is being done to it now: asked
/// again later, the same request may go through. See [`is_busy`].
const BUSY: &str = "not now: ";

pub(crate) fn busy(why: impl std::fmt::Display) -> PersistError {
    definite(format!("{BUSY}{why}"))
}

/// Whether `err` is a refusal because of what is being done to the tenant at the moment (it is being
/// archived, loaded or removed), and not a failure.
pub fn is_busy(err: &PersistError) -> bool {
    err.to_string().contains(BUSY)
}

/// What [`SharedConnections::create_tenant`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Created {
    /// The tenant is new.
    New(Tenant),
    /// A tenant of that name was already there, with the settings it has.
    Existing(Tenant),
}

const CREATED_AT: &str = r#"to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS"Z"')"#;

/// The columns [`tenant_from_row`] reads, in order.
fn tenant_columns() -> String {
    let at = |column: &str| {
        format!(r#"to_char({column} AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS"Z"')"#)
    };
    format!(
        "id, name, {CREATED_AT}, settings::text, {}, {}, updated_at::text, {PHASE}",
        at("deleted_at"),
        at("purge_after")
    )
}

fn tenant_from_row(row: &postgres::Row, primary_running: bool) -> Tenant {
    let settings: String = row.get(3);
    Tenant {
        id: row.get(0),
        name: row.get(1),
        created_at: row.get(2),
        primary_running,
        settings: serde_json::from_str(&settings).unwrap_or(JsonValue::Null),
        deleted_at: row.get(4),
        purge_after: row.get(5),
        updated_at: row.get(6),
        phase: match row.get::<_, Option<&str>>(7) {
            Some("loading") => Some(Phase::Loading),
            Some("removing") => Some(Phase::Removing),
            _ => None,
        },
    }
}

/// Inserts tenant `name`, or finds the one already there. The registry is announced as changed
/// when a tenant is added.
fn insert_tenant(
    client: &mut impl GenericClient,
    name: &str,
    settings: &JsonValue,
) -> Result<Created, PersistError> {
    insert_tenant_as(client, name, settings, false)
}

/// How long a tenant that was registered as being loaded is left alone before its loader has its
/// writer lease, which says from then on that it is at work.
const LOAD_STARTS_WITHIN: &str = "1 minute";

/// [`insert_tenant`], or with `loading`, one that is being loaded ([`Phase::Loading`]).
pub(crate) fn insert_tenant_as(
    client: &mut impl GenericClient,
    name: &str,
    settings: &JsonValue,
    loading: bool,
) -> Result<Created, PersistError> {
    validate_name_syntax(name)?;
    let columns = tenant_columns();
    // A registry that nobody has migrated yet has no `phase`.
    let (also, values) = if loading {
        (
            ", phase, deleted_at, purge_after",
            format!(", 'loading', now(), now() + interval '{LOAD_STARTS_WITHIN}'"),
        )
    } else {
        ("", String::new())
    };
    let inserted = client
        .query_opt(
            &format!(
                "INSERT INTO {REGISTRY} (name, settings{also}) \
                 VALUES ($1, $2::text::jsonb{values}) \
                 ON CONFLICT (name) DO NOTHING RETURNING {columns}"
            ),
            &[&name, &settings.to_string()],
        )
        .map_err(definite)?;
    if let Some(row) = inserted {
        client
            .batch_execute(&format!("NOTIFY {REGISTRY_CHANNEL}"))
            .map_err(definite)?;
        return Ok(Created::New(tenant_from_row(&row, false)));
    }
    let row = client
        .query_one(
            &format!("SELECT {columns} FROM {REGISTRY} WHERE name = $1"),
            &[&name],
        )
        .map_err(definite)?;
    let id: i32 = row.get(0);
    let running = crate::lease::is_held(client, id)?;
    Ok(Created::Existing(tenant_from_row(&row, running)))
}

/// Every tenant of the registry, oldest first, deleted ones included.
fn read_tenants(client: &mut impl GenericClient) -> Result<Vec<Tenant>, PersistError> {
    let rows = client
        .query(
            &format!(
                "SELECT {} FROM {REGISTRY} WHERE id > 0 AND name <> '{WARM_TENANT}' ORDER BY id",
                tenant_columns()
            ),
            &[],
        )
        .map_err(definite)?;
    let mut tenants = Vec::with_capacity(rows.len());
    for row in rows {
        let id: i32 = row.get(0);
        let running = crate::lease::is_held(client, id)?;
        tenants.push(tenant_from_row(&row, running));
    }
    Ok(tenants)
}

pub(crate) fn read_tenant(
    client: &mut impl GenericClient,
    name: &str,
) -> Result<Option<Tenant>, PersistError> {
    let row = client
        .query_opt(
            &format!(
                "SELECT {} FROM {REGISTRY} WHERE name = $1 AND id > 0 AND name <> '{WARM_TENANT}'",
                tenant_columns()
            ),
            &[&name],
        )
        .map_err(definite)?;
    match row {
        Some(row) => {
            let id: i32 = row.get(0);
            let running = crate::lease::is_held(client, id)?;
            Ok(Some(tenant_from_row(&row, running)))
        }
        None => Ok(None),
    }
}

/// Marks tenant `name` deleted, its rows to be removed once `keep` is over. A tenant that is already
/// deleted keeps the time it was given (see [`mark_kept`]). `None` when there is no such tenant.
fn mark_deleted(
    client: &mut impl GenericClient,
    name: &str,
    keep: Keep,
) -> Result<Option<Tenant>, PersistError> {
    // One that was loaded and never opened is closed like any other.
    let phase = if knows_phases(client)? {
        ", phase = NULL"
    } else {
        ""
    };
    let changed = client
        .execute(
            &format!(
                "UPDATE {REGISTRY} SET deleted_at = now(), purge_after = {KEPT_UNTIL}, \
                 updated_at = now(){phase} \
                 WHERE name = $1 AND id > 0 AND name <> '{WARM_TENANT}' AND deleted_at IS NULL"
            ),
            &[&name, &keep.seconds()],
        )
        .map_err(definite)?;
    if changed > 0 {
        announce_registry(client)?;
    }
    read_tenant(client, name)
}

/// The condition on a closed tenant that may still be changed: nothing is being done to it, and if
/// its day has come, nobody holds its lease (bound as `$n`), which whoever removes it would.
fn changeable(n: usize) -> String {
    format!(
        "deleted_at IS NOT NULL AND {PHASE} IS NULL \
         AND CASE WHEN purge_after IS NULL OR purge_after > now() THEN true \
             ELSE pg_try_advisory_xact_lock(${n}, id) END"
    )
}

/// Changes how long the rows of closed tenant `name` are kept, from now. `None` when there is no
/// such tenant. One that is being loaded or removed is refused, and so is one that is not closed.
fn mark_kept(
    client: &mut impl GenericClient,
    name: &str,
    keep: Keep,
) -> Result<Option<Tenant>, PersistError> {
    let changed = client
        .execute(
            &format!(
                "UPDATE {REGISTRY} SET purge_after = {KEPT_UNTIL}, updated_at = now() \
                 WHERE name = $1 AND id > 0 AND name <> '{WARM_TENANT}' AND {}",
                changeable(3)
            ),
            &[&name, &keep.seconds(), &crate::lease::LEASE_NAMESPACE],
        )
        .map_err(definite)?;
    if changed > 0 {
        announce_registry(client)?;
    }
    let tenant = read_tenant(client, name)?;
    match &tenant {
        Some(tenant) if changed == 0 && tenant.is_deleted() => Err(unchangeable(tenant)),
        Some(_) if changed == 0 => Err(busy(format!(
            "tenant `{name}` was restored meanwhile, so it is not closed"
        ))),
        _ => Ok(tenant),
    }
}

/// Why closed tenant `tenant` could not be changed.
fn unchangeable(tenant: &Tenant) -> PersistError {
    let name = &tenant.name;
    match tenant.phase {
        Some(Phase::Loading) => busy(format!("tenant `{name}` is being loaded from an archive")),
        Some(Phase::Removing) => busy(format!(
            "tenant `{name}` is being removed, and part of what it had may be gone"
        )),
        None => busy(format!(
            "tenant `{name}` is past its grace period, and is being removed or still has a \
             primary running"
        )),
    }
}

/// Undoes [`mark_deleted`] while the tenant's rows are still there. `None` when there is no such
/// tenant (it may have been removed already). One whose grace period is over is refused while its
/// lease is held: whoever removes it holds that, and part of what it had may be gone. So is one
/// whose removal began, whether or not it is still going on, and one that is being loaded. One that
/// is open stays as it is.
fn mark_restored(
    client: &mut impl GenericClient,
    name: &str,
) -> Result<Option<Tenant>, PersistError> {
    let changed = client
        .execute(
            &format!(
                "UPDATE {REGISTRY} SET deleted_at = NULL, purge_after = NULL, updated_at = now() \
                 WHERE name = $1 AND id > 0 AND name <> '{WARM_TENANT}' AND {}",
                changeable(2)
            ),
            &[&name, &crate::lease::LEASE_NAMESPACE],
        )
        .map_err(definite)?;
    if changed > 0 {
        announce_registry(client)?;
    }
    let tenant = read_tenant(client, name)?;
    match &tenant {
        Some(tenant) if tenant.is_deleted() || tenant.phase.is_some() => Err(unchangeable(tenant)),
        _ => Ok(tenant),
    }
}

/// Marks tenant `name` changed, and announces the registry as changed so that every process that
/// serves the tenant looks again. A deleted tenant is not changed. `None` when there is no such
/// tenant.
fn mark_changed(
    client: &mut impl GenericClient,
    name: &str,
) -> Result<Option<Tenant>, PersistError> {
    let changed = client
        .execute(
            &format!(
                "UPDATE {REGISTRY} SET updated_at = now() \
                 WHERE name = $1 AND id > 0 AND name <> '{WARM_TENANT}' AND deleted_at IS NULL"
            ),
            &[&name],
        )
        .map_err(definite)?;
    if changed > 0 {
        announce_registry(client)?;
    }
    read_tenant(client, name)
}

/// Replaces the settings of `tenant` if it is still as it was read. Two of these at once are told
/// apart by the row itself: the second waits for the first, and then no longer finds the row it
/// read.
fn replace_settings(
    client: &mut impl GenericClient,
    tenant: &Tenant,
    settings: &JsonValue,
) -> Result<Option<Tenant>, PersistError> {
    let changed = client
        .execute(
            &format!(
                "UPDATE {REGISTRY} SET settings = $2::text::jsonb, updated_at = now() \
                 WHERE name = $1 AND id > 0 AND name <> '{WARM_TENANT}' AND deleted_at IS NULL \
                 AND updated_at::text = $3"
            ),
            &[&tenant.name, &settings.to_string(), &tenant.updated_at],
        )
        .map_err(definite)?;
    if changed == 0 {
        return Ok(None);
    }
    announce_registry(client)?;
    read_tenant(client, &tenant.name)
}

pub(crate) fn announce_registry(client: &mut impl GenericClient) -> Result<(), PersistError> {
    client
        .batch_execute(&format!("NOTIFY {REGISTRY_CHANNEL}"))
        .map_err(definite)
}

/// The deleted tenants whose grace period is over, and the ones that a loader which is gone left half
/// loaded. One that is being loaded now is somebody's: its lease is held.
fn due(client: &mut impl GenericClient) -> Result<Vec<String>, PersistError> {
    let rows = client
        .query(
            &format!(
                "SELECT name, id, {PHASE} FROM {REGISTRY} WHERE id > 0 \
                 AND deleted_at IS NOT NULL AND purge_after <= now() ORDER BY id"
            ),
            &[],
        )
        .map_err(definite)?;
    let mut names = Vec::with_capacity(rows.len());
    for row in rows {
        let phase: Option<&str> = row.get(2);
        if phase == Some("loading") && crate::lease::is_held(client, row.get(1))? {
            continue;
        }
        names.push(row.get(0));
    }
    Ok(names)
}

/// Something that moves with every change to the registry: the number of tenants and the newest
/// change. Equal values mean nothing was added, deleted, restored or removed in between.
fn signature(client: &mut impl GenericClient) -> Result<String, PersistError> {
    let row = client
        .query_one(
            &format!(
                "SELECT count(*)::text || '/' || COALESCE(max(updated_at)::text, '') \
                 FROM {REGISTRY} WHERE name <> '{WARM_TENANT}'"
            ),
            &[],
        )
        .map_err(definite)?;
    Ok(row.get(0))
}

impl SharedConnections {
    /// Registers tenant `name` with `settings`, or finds the tenant of that name that is there:
    /// asking twice is safe. A deleted tenant that is still waiting to be removed is found, not
    /// replaced; the caller decides what to make of a tenant that differs from what it asked for.
    pub fn create_tenant(&self, name: &str, settings: &JsonValue) -> Result<Created, PersistError> {
        validate_tenant_name(name)?;
        self.with_registry(|client| insert_tenant(client, name, settings))
    }

    /// Every tenant of the database, oldest first, deleted ones included.
    pub fn list_tenants(&self) -> Result<Vec<Tenant>, PersistError> {
        self.with_registry(read_tenants)
    }

    /// Tenant `name`, deleted or not.
    pub fn get_tenant(&self, name: &str) -> Result<Option<Tenant>, PersistError> {
        self.with_registry(|client| read_tenant(client, name))
    }

    /// Deletes tenant `name`: no process serves it from now on, and its rows are removed once
    /// `keep` is over (see [`SharedConnections::tenants_due_for_purge`]).
    pub fn delete_tenant(&self, name: &str, keep: Keep) -> Result<Option<Tenant>, PersistError> {
        self.with_registry(|client| mark_deleted(client, name, keep))
    }

    /// Changes how long the rows of a tenant that is deleted already are kept, from now.
    pub fn keep_deleted_tenant(
        &self,
        name: &str,
        keep: Keep,
    ) -> Result<Option<Tenant>, PersistError> {
        self.with_registry(|client| mark_kept(client, name, keep))
    }

    /// Brings back a deleted tenant whose rows have not been removed yet.
    pub fn restore_tenant(&self, name: &str) -> Result<Option<Tenant>, PersistError> {
        self.with_registry(|client| mark_restored(client, name))
    }

    /// Replaces the settings of `tenant`, as it was read, and announces the change, so every
    /// process that serves it applies them. The tenant as it is now; `None`, with nothing written,
    /// when it is no longer as it was read (changed, deleted or removed meanwhile): read it again,
    /// and make the change to what it is then.
    pub fn update_tenant_settings(
        &self,
        tenant: &Tenant,
        settings: &JsonValue,
    ) -> Result<Option<Tenant>, PersistError> {
        self.with_registry(|client| replace_settings(client, tenant, settings))
    }

    /// Marks tenant `name` changed without changing its settings, and announces it: what a tenant
    /// keeps in its own rows (a key rotated, say) reaches every process that serves it.
    pub fn touch_tenant(&self, name: &str) -> Result<Option<Tenant>, PersistError> {
        self.with_registry(|client| mark_changed(client, name))
    }

    /// The deleted tenants whose grace period is over.
    pub fn tenants_due_for_purge(&self) -> Result<Vec<String>, PersistError> {
        self.with_registry(due)
    }

    /// Removes the rows of tenant `name`, which must be deleted and past its grace period, and
    /// whose lease no process holds, after `files` removed what it keeps outside the database.
    /// Returns how many rows went.
    pub fn purge_tenant(&self, name: &str, files: RemoveFiles<'_>) -> Result<u64, PersistError> {
        purge(&self.url, name, Removes::Due, files)
    }

    /// [`SharedConnections::purge_tenant`] for a deleted tenant whose grace period need not be
    /// over: someone said to remove it now.
    pub fn remove_deleted_tenant(
        &self,
        name: &str,
        files: RemoveFiles<'_>,
    ) -> Result<u64, PersistError> {
        purge(&self.url, name, Removes::Deleted, files)
    }

    /// Makes the [`WARM_TENANT`], with the default settings, after removing one that an earlier
    /// process left behind. Whoever makes it opens it as any tenant is opened and then removes it
    /// with [`SharedConnections::remove_warm_tenant`]. Fails if a process still holds the one that
    /// is there.
    pub fn make_warm_tenant(&self) -> Result<(), PersistError> {
        self.remove_warm_tenant()?;
        self.with_registry(|client| {
            insert_tenant(client, WARM_TENANT, &JsonValue::Object(Default::default()))
        })
        .map(|_| ())
    }

    /// Removes the [`WARM_TENANT`] and every row it holds, if there is one. Returns how many rows
    /// went.
    pub fn remove_warm_tenant(&self) -> Result<u64, PersistError> {
        let there = self.with_registry(|client| any_tenant_id(client, WARM_TENANT))?;
        match there {
            // What it was given stays for the tenants made after it.
            Some(_) => purge_rows(&self.url, WARM_TENANT, Removes::Any, false, &no_files),
            None => Ok(0),
        }
    }

    /// See [`signature`].
    pub fn registry_signature(&self) -> Result<String, PersistError> {
        self.with_registry(signature)
    }
}

/// Registers tenant `name` with `settings` in the database at `url`, or finds the tenant of that
/// name that is there. In an empty database this first creates the shared layout, so it is how a
/// shared database comes to exist. It refuses a database made without tenants.
pub fn create_tenant_with(
    url: &str,
    name: &str,
    settings: &JsonValue,
) -> Result<Created, PersistError> {
    validate_tenant_name(name)?;
    off_runtime(|| {
        let mut client = connect_client(url)?;
        if detect_layout(&mut client)? == Layout::Classic {
            return Err(definite(
                "this database was created without tenants, and a database keeps its layout: \
                 create tenants in an empty database",
            ));
        }
        // Applies the shared migrations: all of them on an empty database, any that a newer
        // release added on one that exists.
        migrate::run(&mut client, migrate::SHARED_MIGRATIONS)?;
        insert_tenant(&mut client, name, settings)
    })
}

/// [`create_tenant_with`] with no settings, refusing a name that is taken.
pub fn create_tenant(url: &str, name: &str) -> Result<Tenant, PersistError> {
    match create_tenant_with(url, name, &JsonValue::Object(Default::default()))? {
        Created::New(tenant) => Ok(tenant),
        Created::Existing(_) => Err(definite(format!("tenant `{name}` already exists"))),
    }
}

/// Tenant `name` of the database at `url`, deleted or not.
pub fn get_tenant(url: &str, name: &str) -> Result<Option<Tenant>, PersistError> {
    off_runtime(|| {
        let mut client = connect_client(url)?;
        match detect_layout(&mut client)? {
            Layout::Shared => read_tenant(&mut client, name),
            _ => Ok(None),
        }
    })
}

/// See [`SharedConnections::delete_tenant`]. `None` when there is no such tenant.
pub fn soft_delete_tenant(
    url: &str,
    name: &str,
    keep: Keep,
) -> Result<Option<Tenant>, PersistError> {
    validate_tenant_name(name)?;
    off_runtime(|| {
        let mut client = shared_client(url)?;
        mark_deleted(&mut client, name, keep)
    })
}

/// See [`SharedConnections::keep_deleted_tenant`]. `None` when there is no such tenant.
pub fn keep_deleted_tenant(
    url: &str,
    name: &str,
    keep: Keep,
) -> Result<Option<Tenant>, PersistError> {
    validate_tenant_name(name)?;
    off_runtime(|| {
        let mut client = shared_client(url)?;
        mark_kept(&mut client, name, keep)
    })
}

/// See [`SharedConnections::restore_tenant`]. `None` when there is no such tenant.
pub fn restore_tenant(url: &str, name: &str) -> Result<Option<Tenant>, PersistError> {
    validate_tenant_name(name)?;
    off_runtime(|| {
        let mut client = shared_client(url)?;
        mark_restored(&mut client, name)
    })
}

/// Removes what a tenant that is being removed keeps outside the database. It is given the
/// tenant's name and how many files the database has recorded in the object store. If it fails,
/// the tenant's rows stay, so that removing the tenant again finds the files too.
pub type RemoveFiles<'a> = &'a (dyn Fn(&str, u64) -> Result<(), PersistError> + Sync);

/// The [`RemoveFiles`] of a tenant that keeps everything in the database.
fn no_files(_name: &str, _recorded: u64) -> Result<(), PersistError> {
    Ok(())
}

/// Removes every deleted tenant whose grace period is over and that no process serves, each after
/// `files` removed what it keeps outside the database. Returns each one with how many rows went,
/// or why it is left for the next time.
#[allow(clippy::type_complexity)]
pub fn purge_due_tenants(
    url: &str,
    files: RemoveFiles<'_>,
) -> Result<Vec<(String, Result<u64, PersistError>)>, PersistError> {
    let names = off_runtime(|| {
        let mut client = shared_client(url)?;
        due(&mut client)
    })?;
    Ok(names
        .into_iter()
        .map(|name| {
            let removed = purge(url, &name, Removes::Due, files);
            (name, removed)
        })
        .collect())
}

/// A connection to a database that must have the shared layout.
fn shared_client(url: &str) -> Result<postgres::Client, PersistError> {
    let mut client = connect_client(url)?;
    match detect_layout(&mut client)? {
        Layout::Shared => Ok(client),
        Layout::Classic => Err(definite(
            "this database was created without tenants, so it has none",
        )),
        Layout::Empty => Err(definite("the database is empty: it has no tenants")),
    }
}

/// The tenants of the database at `url`, oldest first, each with whether a primary holds its
/// lease. Reads only; it takes a tenant's lease for an instant to ask and gives it back.
pub fn list_tenants(url: &str) -> Result<Vec<Tenant>, PersistError> {
    off_runtime(|| {
        let mut client = connect_client(url)?;
        match detect_layout(&mut client)? {
            Layout::Shared => {}
            Layout::Classic => {
                return Err(definite(
                    "this database was created without tenants, so it has none to list",
                ))
            }
            Layout::Empty => return Ok(Vec::new()),
        }
        read_tenants(&mut client)
    })
}

/// Most rows one statement of `delete_tenant` removes. The log tables of a busy tenant are large,
/// so they go in pieces: no one statement holds locks, or writes WAL, for long.
const DELETE_BATCH: i64 = 10_000;

/// Removes tenant `name` and every row it holds, and returns how many rows that was.
///
/// It takes the tenant's writer lease first and keeps it until it is done, so it refuses while a
/// primary of the tenant runs (stop the tenant's processes first: a standby or replica left running
/// would serve what it already has until it noticed), and no primary can start halfway through. The
/// rows go in batches, one statement each, so a tenant with a great deal of history does not hold
/// the tables for the length of its deletion. Rows other tenants hold, and the shared catalog,
/// are not touched. There is no undo: take a backup first.
pub fn delete_tenant(url: &str, name: &str) -> Result<u64, PersistError> {
    delete_tenant_with(url, name, &no_files)
}

/// [`delete_tenant`], after `files` removed what the tenant keeps outside the database.
pub fn delete_tenant_with(
    url: &str,
    name: &str,
    files: RemoveFiles<'_>,
) -> Result<u64, PersistError> {
    purge(url, name, Removes::Any, files)
}

/// Which tenants a removal may take.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Removes {
    /// Any, deleted or not.
    Any,
    /// Only one that is deleted.
    Deleted,
    /// Only one that is deleted and past its grace period.
    Due,
    /// Only the one with this id, while it is being loaded.
    Load(i32),
}

/// The rows of tenant `name` and its registry row, removed, if `which` allows it.
fn purge(
    url: &str,
    name: &str,
    which: Removes,
    files: RemoveFiles<'_>,
) -> Result<u64, PersistError> {
    validate_tenant_name(name)?;
    purge_rows(url, name, which, true, files)
}

/// What a loader left of `tenant`, removed. Nothing is done when the tenant is gone, or its name is
/// another's by now.
pub(crate) fn purge_loading(
    url: &str,
    tenant: &Tenant,
    files: RemoveFiles<'_>,
) -> Result<u64, PersistError> {
    purge_rows(url, &tenant.name, Removes::Load(tenant.id), true, files)
}

/// [`purge`] for a name that has been checked, or is not one a person chose. With `drop_shared`,
/// a shared package that no other tenant has is removed too.
fn purge_rows(
    url: &str,
    name: &str,
    which: Removes,
    drop_shared: bool,
    files: RemoveFiles<'_>,
) -> Result<u64, PersistError> {
    off_runtime(|| {
        let mut client = connect_client(url)?;
        match detect_layout(&mut client)? {
            Layout::Shared => {}
            Layout::Classic => {
                return Err(definite(
                    "this database was created without tenants, so it has none to delete",
                ))
            }
            Layout::Empty => {
                return Err(definite(format!(
                    "no tenant `{name}`: the database is empty"
                )))
            }
        }
        let id = match (any_tenant_id(&mut client, name)?, which) {
            (found, Removes::Load(id)) if found != Some(id) => return Ok(0),
            (Some(id), _) => id,
            (None, _) => return Err(definite(format!("no tenant `{name}` in this database"))),
        };
        // Row-level security shows a connection only the rows of the tenant it serves, and these
        // are the rows to remove.
        crate::set_tenant(&mut client, crate::Scope::Tenant(id))?;
        let got: bool = client
            .query_one(
                "SELECT pg_try_advisory_lock($1, $2)",
                &[&crate::lease::LEASE_NAMESPACE, &id],
            )
            .map_err(definite)?
            .get(0);
        if !got {
            if read_tenant(&mut client, name)?
                .is_some_and(|tenant| tenant.phase == Some(Phase::Loading))
            {
                return Err(busy(format!(
                    "tenant `{name}` is being loaded from an archive"
                )));
            }
            return Err(busy(format!(
                "tenant `{name}` has a primary running. Stop the tenant's processes first"
            )));
        }
        // An archive being read holds this lock with the others that read one. Taken for this
        // session alone, and kept with the lease until the tenant is gone.
        let unread: bool = client
            .query_one(
                "SELECT pg_try_advisory_lock($1, $2)",
                &[&ARCHIVE_NAMESPACE, &id],
            )
            .map_err(definite)?
            .get(0);
        if !unread {
            return Err(busy(format!(
                "tenant `{name}` is being archived: it can be removed once the archive is written"
            )));
        }
        // Every table is checked before anything is removed, so that a role that may not delete
        // from one of them leaves the tenant whole instead of half removed.
        let keep_audit = audit_rows_stay(&mut client, name)?;
        // From here on it is not brought back, nor archived, even if this stops half way: whoever
        // looks for tenants to remove next goes on with it. Under the lease, which a restore of a
        // tenant that is due takes too. One that was removed meanwhile has no row, and its name, by
        // which its files are found, may be another tenant's by now.
        let allowed = match which {
            Removes::Any => "true",
            Removes::Deleted => "deleted_at IS NOT NULL",
            Removes::Due => "deleted_at IS NOT NULL AND COALESCE(purge_after <= now(), false)",
            Removes::Load(_) => "phase IS NOT NULL",
        };
        let Some(before) = mark_removing(&mut client, id, allowed)? else {
            return Err(definite(format!(
                "tenant `{name}` is not deleted, or its grace period is not over"
            )));
        };
        // Before the rows: the files are found by the tenant's name, which is gone with them.
        let recorded: i64 = client
            .query_one(
                "SELECT count(*) FROM binary_objects WHERE instance_id = $1",
                &[&id],
            )
            .map_err(definite)?
            .get(0);
        if let Err(err) = files(name, recorded.unsigned_abs()) {
            // Every row is still there, so the tenant is what it was before this.
            before.put_back(&mut client, id)?;
            return Err(err);
        }
        let shared: Vec<i64> = client
            .query(
                "SELECT package_id FROM tenant_packages WHERE instance_id = $1 AND owner = 0",
                &[&id],
            )
            .map_err(definite)?
            .iter()
            .map(|row| row.get(0))
            .collect();
        let mut removed: u64 = 0;
        for table in TENANT_TABLES {
            if keep_audit && *table == "audit_log" {
                continue;
            }
            let batch = format!(
                "DELETE FROM {table} WHERE ctid IN \
                 (SELECT ctid FROM {table} WHERE instance_id = $1 LIMIT {DELETE_BATCH})"
            );
            loop {
                let rows = client.execute(&batch, &[&id]).map_err(definite)?;
                removed += rows;
                if rows == 0 {
                    break;
                }
            }
        }
        if drop_shared {
            let mut tx = client.transaction().map_err(definite)?;
            crate::conformance_store::drop_unlinked_shared(&mut tx, &shared)?;
            tx.commit().map_err(definite)?;
        }
        client
            .execute(&format!("DELETE FROM {REGISTRY} WHERE id = $1"), &[&id])
            .map_err(definite)?;
        client
            .batch_execute(&format!("NOTIFY {REGISTRY_CHANNEL}"))
            .map_err(definite)?;
        // The lease is the session's, and goes with it.
        Ok(removed)
    })
}

/// What the registry said of a tenant before [`mark_removing`].
struct Before {
    deleted_at: Option<String>,
    purge_after: Option<String>,
    phase: Option<String>,
    knows_phases: bool,
}

/// Marks tenant `id` as being removed, if `allowed` (a condition on its row) holds: what the
/// registry said before, or `None` when it does not hold, or there is no such tenant.
fn mark_removing(
    client: &mut postgres::Client,
    id: i32,
    allowed: &str,
) -> Result<Option<Before>, PersistError> {
    let knows_phases = knows_phases(client)?;
    let mut tx = client.transaction().map_err(definite)?;
    let row = tx
        .query_opt(
            &format!(
                "SELECT deleted_at::text, purge_after::text, {PHASE} FROM {REGISTRY} \
                 WHERE id = $1 AND {allowed} FOR UPDATE"
            ),
            &[&id],
        )
        .map_err(definite)?;
    let Some(row) = row else {
        return Ok(None);
    };
    let phase = if knows_phases {
        ", phase = 'removing'"
    } else {
        ""
    };
    tx.execute(
        &format!(
            "UPDATE {REGISTRY} SET deleted_at = COALESCE(deleted_at, now()), \
             purge_after = LEAST(COALESCE(purge_after, now()), now()), \
             updated_at = now(){phase} WHERE id = $1"
        ),
        &[&id],
    )
    .map_err(definite)?;
    announce_registry(&mut tx)?;
    tx.commit().map_err(definite)?;
    Ok(Some(Before {
        deleted_at: row.get(0),
        purge_after: row.get(1),
        phase: row.get(2),
        knows_phases,
    }))
}

impl Before {
    fn put_back(&self, client: &mut postgres::Client, id: i32) -> Result<(), PersistError> {
        client
            .execute(
                &format!(
                    "UPDATE {REGISTRY} SET deleted_at = $2::text::timestamptz, \
                     purge_after = $3::text::timestamptz, updated_at = now() WHERE id = $1"
                ),
                &[&id, &self.deleted_at, &self.purge_after],
            )
            .map_err(definite)?;
        if self.knows_phases {
            client
                .execute(
                    &format!("UPDATE {REGISTRY} SET phase = $2 WHERE id = $1"),
                    &[&id, &self.phase],
                )
                .map_err(definite)?;
        }
        announce_registry(client)
    }
}

/// Whether the registry has the `phase` column (a command of this release can meet a database that
/// an older one made and still serves).
fn knows_phases(client: &mut impl GenericClient) -> Result<bool, PersistError> {
    client
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM pg_attribute \
             WHERE attrelid = 'refhir_tenants'::regclass AND attname = 'phase' AND NOT attisdropped)",
            &[],
        )
        .map(|row| row.get(0))
        .map_err(definite)
}

/// Whether the tenant's audit rows stay when it is removed: they do when this role may not delete
/// them, as in a deployment where only the table's owner may (docs/governance.md). The owner then
/// deletes them as it deletes rows past their retention. Fails, before anything is removed, when
/// the role may not delete from another table.
fn audit_rows_stay(client: &mut postgres::Client, name: &str) -> Result<bool, PersistError> {
    let mut tables: Vec<&str> = TENANT_TABLES.to_vec();
    tables.push(REGISTRY);
    let refused: Vec<String> = client
        .query(
            "SELECT t FROM unnest($1::text[]) AS t WHERE NOT has_table_privilege(t, 'DELETE')",
            &[&tables],
        )
        .map_err(definite)?
        .iter()
        .map(|row| row.get(0))
        .collect();
    let keep_audit = refused.iter().any(|table| table == "audit_log");
    let others: Vec<&str> = refused
        .iter()
        .map(String::as_str)
        .filter(|table| *table != "audit_log")
        .collect();
    if !others.is_empty() {
        return Err(definite(format!(
            "tenant `{name}` was not removed: this database role may not delete from {}. \
             Nothing was removed. Remove it as a role that may, such as the database's owner",
            others.join(", ")
        )));
    }
    if keep_audit {
        tracing::warn!(
            target: "refhir",
            tenant = name,
            "the tenant's audit rows stay: this database role may not delete them. Delete them as \
             the table's owner"
        );
    }
    Ok(keep_audit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_lowercase_words() {
        for good in ["acme", "a", "st-marys", "clinic-42", "0abc"] {
            assert!(validate_tenant_name(good).is_ok(), "{good}");
        }
        let long = "a".repeat(64);
        for bad in [
            "",
            "-x",
            "Acme",
            "has space",
            "under_score",
            "dot.ted",
            "ünï",
            long.as_str(),
        ] {
            assert!(validate_tenant_name(bad).is_err(), "{bad:?}");
        }
        assert!(validate_tenant_name(&"a".repeat(63)).is_ok());
    }

    #[test]
    fn the_reserved_base_name_is_not_a_tenant_name() {
        // `_base` is how the registry names id 0, and the leading underscore is not allowed.
        assert!(validate_tenant_name("_base").is_err());
        // The name the warm-up tenant has is not one a person can give.
        let err = validate_tenant_name(WARM_TENANT).unwrap_err().to_string();
        assert!(err.contains("reserved"), "{err}");
        assert!(validate_name_syntax(WARM_TENANT).is_ok());
    }
}
