use postgres::Transaction;
use refhir_persistence::{
    compare_versions, not_in_packages, plan_package_parameters, superseded_package_ids,
    ConformanceStore, ExpansionChange, InstallError, InstallOutcome, InstalledParam, NewExpansion,
    NewPackage, NewSearchParameter, NewStructureDefinition, NewTerminology, PackageParameterPlan,
    PackageRows, ParamStatus, PendingParam, PersistError, PersistenceGlobalKey, PoolGuard,
    RetiredParam, SharedCatalog, StoredBackfill, StoredExpansion, StoredPackage,
    StoredParameterRow, StoredSearchParameter, StoredStructureDefinition, StoredTerminology,
    CONFORMANCE_PAGE_ROWS,
};

use std::sync::Arc;

use crate::overlay;
use crate::scope::Scope;
use crate::{definite, PostgresPersistence};

/// The first half of the two-part advisory lock that serializes building one shared package. A
/// different space from the writer lease's, the audit chain's and the migrations'.
const SHARED_PACKAGE_LOCK: i32 = 0x7265_6663;

/// What asking for the shared copy of a package came to.
enum Shared {
    /// The tenant had the package already.
    Own,
    /// There is no shared copy of it made from the content asked for.
    Missing,
    /// The tenant has it now.
    Activated(InstallOutcome),
}

/// A shared package being built inside a transaction. Definitions and terminology are rows under the
/// shared catalog's instance; search parameters and expansions go to tables of their own, which a
/// tenant reads together with what it holds in their place (see [`crate::overlay`]).
struct SharedRows<'a, 'c> {
    tx: &'a mut Transaction<'c>,
    package_id: i64,
    /// How many search parameters came before: the next one's place in the package's order.
    next_ord: i64,
    heaviest: usize,
}

impl SharedRows<'_, '_> {
    fn note(&mut self, bytes: usize) {
        self.heaviest = self.heaviest.max(bytes);
    }
}

impl PackageRows for SharedRows<'_, '_> {
    fn structure_definitions(
        &mut self,
        rows: &[NewStructureDefinition],
    ) -> Result<(), InstallError> {
        self.note(rows.iter().map(|row| row.json.len()).sum());
        insert_structure_definitions(self.tx, Scope::CATALOG, self.package_id, rows)
    }

    fn search_parameters(&mut self, rows: &[NewSearchParameter]) -> Result<(), InstallError> {
        self.note(rows.iter().map(|row| row.json.len()).sum());
        for run in runs(rows, |row| row.json.len() + row.url.len()) {
            let stored: Vec<(&NewSearchParameter, ParamStatus)> =
                run.iter().map(|row| (row, row.status)).collect();
            insert_parameters(
                self.tx,
                ParameterTable::Catalog {
                    first_ord: self.next_ord,
                },
                self.package_id,
                &stored,
            )?;
            self.next_ord += run.len() as i64;
        }
        Ok(())
    }

    fn terminology(&mut self, rows: &[NewTerminology]) -> Result<(), InstallError> {
        self.note(rows.iter().map(|row| row.json.len()).sum());
        insert_terminology(self.tx, Scope::CATALOG, self.package_id, rows)
    }

    fn expansions(&mut self, rows: &[NewExpansion]) -> Result<(), InstallError> {
        self.note(rows.iter().map(|row| row.json.len()).sum());
        // The catalog's copy has no tenant column: nothing leads its columns or values.
        insert_expansions(self.tx, "base_expansions", "", "", self.package_id, rows)
    }
}

/// Where a tenant's rows of a package are read.
#[derive(Clone, Copy)]
enum TenantRows {
    /// A table that holds the rows of a package under the instance that owns it: the tenant, or the
    /// catalog's for a package that tenants share.
    ByOwner(&'static str),
    /// The expansions, the shared ones and the tenant's own in their place.
    Expansions,
}

/// How many definitions, terminology resources, search parameters and expansions the shared copy of
/// a package holds, as `d,t,p,e`: what is recorded when it is built and checked when a tenant is
/// given it.
fn shared_row_counts(tx: &mut Transaction<'_>, package_id: i64) -> Result<String, PersistError> {
    let row = tx
        .query_one(
            "SELECT (SELECT count(*) FROM structure_definitions \
                     WHERE instance_id = 0 AND package_id = $1)::text || ',' || \
                    (SELECT count(*) FROM terminology \
                     WHERE instance_id = 0 AND package_id = $1)::text || ',' || \
                    (SELECT count(*) FROM base_search_parameters WHERE package_id = $1)::text \
                    || ',' || (SELECT count(*) FROM base_expansions WHERE package_id = $1)::text",
            &[&package_id],
        )
        .map_err(definite)?;
    Ok(row.get(0))
}

/// Gives a tenant a package: it is the tenant's, in the order it got it. `owner` is whose rows hold
/// the package's definitions and terminology.
fn link_package(
    tx: &mut Transaction<'_>,
    tenant: i32,
    package_id: i64,
    owner: i32,
) -> Result<(), PersistError> {
    try_link_package(tx, tenant, package_id, owner).map_err(definite)
}

/// [`link_package`], with the error as the database gave it, for a caller that has to tell a package
/// that is no longer there (a foreign key violation) from any other failure.
fn try_link_package(
    tx: &mut Transaction<'_>,
    tenant: i32,
    package_id: i64,
    owner: i32,
) -> Result<(), postgres::Error> {
    tx.execute(
        "INSERT INTO tenant_packages (instance_id, package_id, owner) VALUES ($1, $2, $3)",
        &[&tenant, &package_id, &owner],
    )?;
    Ok(())
}

// What a tenant reads differs from what a classic database does: its packages are the ones in its
// own list, in the order it got them, and the rows of a package that every tenant shares are held
// under the shared catalog. The statements are functions so a test can ask Postgres about them.

fn sql_load_packages(scope: Scope) -> String {
    match scope {
        Scope::Classic => "SELECT id, name, version, fhir_version FROM packages ORDER BY id".into(),
        Scope::Tenant(id) => format!(
            "SELECT p.id, p.name, p.version, p.fhir_version FROM tenant_packages t \
             JOIN packages p ON p.id = t.package_id WHERE t.instance_id = {id} ORDER BY t.seq"
        ),
    }
}

/// The release the first of the tenant's packages is for, which every other must match.
fn sql_first_fhir_version(scope: Scope) -> String {
    match scope {
        Scope::Classic => "SELECT fhir_version FROM packages LIMIT 1".into(),
        Scope::Tenant(id) => format!(
            "SELECT p.fhir_version FROM tenant_packages t JOIN packages p ON p.id = t.package_id \
             WHERE t.instance_id = {id} ORDER BY t.seq LIMIT 1"
        ),
    }
}

/// The package `$1` of version `$2` that the tenant has: its id.
fn sql_find_package(scope: Scope) -> String {
    match scope {
        Scope::Classic => "SELECT id FROM packages WHERE name = $1 AND version = $2".into(),
        Scope::Tenant(id) => format!(
            "SELECT p.id, t.owner FROM tenant_packages t JOIN packages p ON p.id = t.package_id \
             WHERE t.instance_id = {id} AND p.name = $1 AND p.version = $2"
        ),
    }
}

/// The condition for the end of a `WHERE` that already has one, leaving out the rows of the
/// `replaced` packages.
fn and_not_in(column: &str, replaced: &[i64]) -> String {
    not_in_packages(column, replaced)
        .map_or_else(String::new, |condition| format!(" AND {condition}"))
}

/// The `WHERE` of a statement that has none, leaving out the rows of the `replaced` packages.
fn where_not_in(column: &str, replaced: &[i64]) -> String {
    not_in_packages(column, replaced)
        .map_or_else(String::new, |condition| format!(" WHERE {condition}"))
}

fn sql_load_structure_definitions(scope: Scope, replaced: &[i64]) -> String {
    match scope {
        Scope::Classic => format!(
            "SELECT package_id, url, type_name, kind, is_abstract, json \
             FROM structure_definitions{} ORDER BY package_id, url",
            where_not_in("package_id", replaced)
        ),
        Scope::Tenant(id) => format!(
            "SELECT d.package_id, d.url, d.type_name, d.kind, d.is_abstract, d.json \
             FROM tenant_packages t JOIN structure_definitions d \
               ON d.instance_id = t.owner AND d.package_id = t.package_id \
             WHERE t.instance_id = {id}{} ORDER BY t.seq, d.url",
            and_not_in("t.package_id", replaced)
        ),
    }
}

fn sql_load_search_parameters(scope: Scope, replaced: &[i64]) -> String {
    match scope {
        Scope::Classic => format!(
            "SELECT package_id, url, base, code, param_type, expression, status, json \
             FROM search_parameters{} ORDER BY package_id, base, code",
            where_not_in("package_id", replaced)
        ),
        Scope::Tenant(_) => format!(
            "SELECT package_id, url, base, code, param_type, expression, status, json \
             FROM {} WHERE p.seq IS NOT NULL{} ORDER BY p.seq, p.base, p.code",
            overlay::parameters(scope, "p"),
            and_not_in("p.package_id", replaced)
        ),
    }
}

fn sql_load_terminology(scope: Scope, replaced: &[i64]) -> String {
    match scope {
        Scope::Classic => format!(
            "SELECT package_id, resource_type, url, json FROM terminology{} \
             ORDER BY package_id, url",
            where_not_in("package_id", replaced)
        ),
        Scope::Tenant(id) => format!(
            "SELECT m.package_id, m.resource_type, m.url, m.json \
             FROM tenant_packages t JOIN terminology m \
               ON m.instance_id = t.owner AND m.package_id = t.package_id \
             WHERE t.instance_id = {id}{} ORDER BY t.seq, m.url",
            and_not_in("t.package_id", replaced)
        ),
    }
}

/// The terminology rows with the urls in `$1`, a bare url also matching its versions.
fn sql_load_terminology_for(scope: Scope, replaced: &[i64]) -> String {
    match scope {
        Scope::Classic => format!(
            "SELECT package_id, resource_type, url, json FROM terminology \
             WHERE (url = ANY($1) OR split_part(url, '|', 1) = ANY($1)){} \
             ORDER BY package_id, url",
            and_not_in("package_id", replaced)
        ),
        Scope::Tenant(id) => format!(
            "SELECT m.package_id, m.resource_type, m.url, m.json \
             FROM tenant_packages t JOIN terminology m \
               ON m.instance_id = t.owner AND m.package_id = t.package_id \
             WHERE t.instance_id = {id}{} \
               AND (m.url = ANY($1) OR split_part(m.url, '|', 1) = ANY($1)) \
             ORDER BY t.seq, m.url",
            and_not_in("t.package_id", replaced)
        ),
    }
}

fn sql_load_expansions(scope: Scope, replaced: &[i64]) -> String {
    match scope {
        Scope::Classic => format!(
            "SELECT package_id, url, json FROM value_set_expansion{} \
             ORDER BY package_id, url",
            where_not_in("package_id", replaced)
        ),
        Scope::Tenant(_) => format!(
            "SELECT package_id, url, json FROM {} WHERE e.seq IS NOT NULL{} ORDER BY e.seq, e.url",
            overlay::expansions(scope, "e"),
            and_not_in("e.package_id", replaced)
        ),
    }
}

/// The most expansions, and the most bytes of them, a catalog that tenants share carries beyond
/// the shared copy's.
const MAX_OVERLAY_ROWS: i64 = 256;
const MAX_OVERLAY_BYTES: i64 = 8 << 20;

/// The expansions of tenant `tenant`, of the shared packages it has, that the shared copy does not
/// hold or holds otherwise: (package id, url, json).
fn sql_shared_catalog_extras(tenant: i32) -> String {
    format!(
        "SELECT e.package_id, e.url, e.json FROM value_set_expansion e \
         JOIN tenant_packages t ON t.instance_id = {tenant} AND t.package_id = e.package_id \
              AND t.owner = 0 \
         WHERE e.instance_id = {tenant} AND NOT e.removed AND NOT EXISTS ( \
             SELECT 1 FROM base_expansions b \
             WHERE b.package_id = e.package_id AND b.url = e.url AND b.json = e.json)"
    )
}

/// What [`ConformanceStore::shared_catalog`] asks of the database for tenant `tenant`: the ids of
/// the shared packages it has, in its order; how many of its own packages are not `refhir.local`
/// or hold structure definitions; the id of `refhir.local` if that holds anything; a hash of what
/// it holds in place of the search parameters of the shared packages, and of the types it has yet
/// to index them for; how many expansions the shared copy holds that it does not; and how many it
/// holds that the shared copy does not (or holds otherwise), how big they are, a hash of them, and
/// the rows themselves as a JSON array of (package id, url, json) if there are few enough to carry;
/// and which database this is, since the packages' ids are the database's own.
fn sql_shared_catalog(tenant: i32) -> String {
    format!(
        "WITH links AS ( \
             SELECT t.package_id, t.owner, t.seq, p.name \
             FROM tenant_packages t JOIN packages p ON p.id = t.package_id \
             WHERE t.instance_id = {tenant} \
         ), shared AS (SELECT package_id FROM links WHERE owner = 0), \
            own AS (SELECT package_id, name FROM links WHERE owner <> 0), \
            extras AS ({extras}) \
         SELECT \
           (SELECT COALESCE(string_agg(package_id::text, ',' ORDER BY seq), '') \
              FROM links WHERE owner = 0), \
           (SELECT count(*) FROM own WHERE name <> 'refhir.local' OR EXISTS ( \
              SELECT 1 FROM structure_definitions d \
              WHERE d.instance_id = {tenant} AND d.package_id = own.package_id)), \
           (SELECT min(package_id) FROM own WHERE \
              EXISTS (SELECT 1 FROM terminology r \
                      WHERE r.instance_id = {tenant} AND r.package_id = own.package_id) \
              OR EXISTS (SELECT 1 FROM search_parameters r \
                      WHERE r.instance_id = {tenant} AND r.package_id = own.package_id) \
              OR EXISTS (SELECT 1 FROM value_set_expansion r \
                      WHERE r.instance_id = {tenant} AND r.package_id = own.package_id)), \
           (SELECT COALESCE(md5(string_agg(concat_ws('|', package_id, url, base, code, param_type, \
                        COALESCE(expression, ''), status, removed, md5(json)), ',' \
                        ORDER BY package_id, url, base)), '') \
              FROM search_parameters \
              WHERE instance_id = {tenant} AND package_id IN (SELECT package_id FROM shared)) \
             || (SELECT COALESCE(md5(string_agg(package_id || '|' || waiting::text, ',' \
                        ORDER BY package_id)), '') \
              FROM tenant_packages \
              WHERE instance_id = {tenant} AND owner = 0 AND waiting <> '{{}}'), \
           (SELECT count(*) FROM value_set_expansion e \
              WHERE e.instance_id = {tenant} AND e.removed \
                AND e.package_id IN (SELECT package_id FROM shared)), \
           (SELECT count(*) FROM extras), \
           (SELECT COALESCE(sum(length(json)), 0)::bigint FROM extras), \
           (SELECT COALESCE(md5(string_agg(package_id || '|' || url || '|' || md5(json), ',' \
                        ORDER BY package_id, url)), '') FROM extras), \
           (SELECT COALESCE(json_agg(json_build_array(package_id, url, json) \
                        ORDER BY package_id, url), '[]'::json)::text FROM extras \
              WHERE (SELECT count(*) FROM extras) <= {rows} \
                AND (SELECT COALESCE(sum(length(json)), 0) FROM extras) <= {bytes}), \
           current_database() || ':' || (SELECT system_identifier FROM pg_control_system())::text",
        extras = sql_shared_catalog_extras(tenant),
        rows = MAX_OVERLAY_ROWS,
        bytes = MAX_OVERLAY_BYTES,
    )
}

fn structure_definition_from(row: &postgres::Row) -> StoredStructureDefinition {
    let abstract_flag: i32 = row.get(4);
    StoredStructureDefinition {
        package_id: row.get(0),
        url: row.get(1),
        type_name: row.get(2),
        kind: row.get(3),
        is_abstract: abstract_flag != 0,
        json: row.get(5),
    }
}

fn terminology_from(row: &postgres::Row) -> StoredTerminology {
    StoredTerminology {
        package_id: row.get(0),
        resource_type: row.get(1),
        url: row.get(2),
        json: row.get(3),
    }
}

fn expansion_from(row: &postgres::Row) -> StoredExpansion {
    StoredExpansion {
        package_id: row.get(0),
        url: row.get(1),
        json: row.get(2),
    }
}

impl PostgresPersistence {
    /// Every package the tenant has, or the database has, the ones a newer version of the same
    /// name has replaced included.
    fn all_packages(&self) -> Result<Vec<StoredPackage>, PersistError> {
        crate::off_runtime(|| {
            let mut guard = self.inner.lock()?;
            let rows = guard
                .client
                .query(&sql_load_packages(self.scope), &[])
                .map_err(definite)?;
            Ok(rows
                .iter()
                .map(|row| StoredPackage {
                    id: row.get(0),
                    name: row.get(1),
                    version: row.get(2),
                    fhir_version: row.get(3),
                })
                .collect())
        })
    }

    /// The ids of the packages a newer version has replaced. Their rows stay stored until
    /// [`ConformanceStore::collect_superseded`] removes them, so a process that still serves from
    /// the catalog it loaded before can read them by key, and every list leaves them out.
    fn superseded_ids(&self) -> Result<Vec<i64>, PersistError> {
        Ok(superseded_package_ids(&self.all_packages()?))
    }

    /// Read `select` (a `SELECT` of a table keyed by `(package_id, url)`) a page at a time, in key
    /// order, and hand each page to `visit`. A connection is taken for the query of each page
    /// only, so none is held while `visit` works on the rows, which for a catalog load is seconds
    /// of work, and the client never holds more than a page of the wire data at once.
    ///
    /// For the classic layout, where every row of the table is the database's own. A tenant pages
    /// through its packages with [`PostgresPersistence::visit_tenant_pages`].
    fn visit_pages<T: Send>(
        &self,
        select: &str,
        read: impl Fn(&postgres::Row) -> T + Sync,
        key: impl Fn(&T) -> (i64, String),
        visit: &mut dyn FnMut(Vec<T>) -> Result<(), PersistError>,
    ) -> Result<(), PersistError> {
        debug_assert!(matches!(self.scope, Scope::Classic));
        let replaced = self.superseded_ids()?;
        let (wher, and) = (
            where_not_in("package_id", &replaced),
            and_not_in("package_id", &replaced),
        );
        let first =
            format!("{select}{wher} ORDER BY package_id, url LIMIT {CONFORMANCE_PAGE_ROWS}");
        let next = format!(
            "{select} WHERE (package_id, url) > ($1, $2){and} \
             ORDER BY package_id, url LIMIT {CONFORMANCE_PAGE_ROWS}"
        );
        let mut after: Option<(i64, String)> = None;
        loop {
            let page: Vec<T> = crate::off_runtime(|| {
                let mut guard = self.inner.lock()?;
                let rows = match &after {
                    None => guard.client.query(first.as_str(), &[]),
                    Some((package_id, url)) => {
                        guard.client.query(next.as_str(), &[package_id, url])
                    }
                }
                .map_err(definite)?;
                Ok::<_, PersistError>(rows.iter().map(&read).collect())
            })?;
            let Some(last) = page.last() else {
                return Ok(());
            };
            after = Some(key(last));
            let done = page.len() < CONFORMANCE_PAGE_ROWS;
            visit(page)?;
            if done {
                return Ok(());
            }
        }
    }

    fn install_shared(
        &self,
        tenant: i32,
        name: &str,
        version: &str,
        fhir_version: &str,
        content: &str,
        feed: &mut (dyn FnMut(&mut dyn PackageRows) -> Result<(), InstallError> + Send),
    ) -> Result<InstallOutcome, InstallError> {
        // Whether `feed` has been called: after that the package cannot be read again, so what
        // follows must be the shared copy that was just built.
        let mut fed = false;
        for _ in 0..3 {
            match self.activate_shared(tenant, name, version, Some(fhir_version), content)? {
                Shared::Activated(outcome) => return Ok(outcome),
                Shared::Missing if !fed => {
                    fed = self.build_shared(name, version, fhir_version, content, feed)?;
                }
                // The tenant has the package: it is stored as any package is.
                Shared::Own if !fed => {
                    return self.install_package_in_pieces(name, version, fhir_version, feed);
                }
                Shared::Own | Shared::Missing => {
                    return Err(InstallError::Persist(PersistError::Definite(format!(
                        "the shared copy of {name}@{version} was not as expected right after it \
                         was built"
                    ))));
                }
            }
        }
        Err(InstallError::Persist(PersistError::Definite(format!(
            "the shared copy of {name}@{version} did not settle"
        ))))
    }

    /// Gives the tenant the shared copy of a package, if there is one made from `content`. A caller
    /// that has not read the package does not know its FHIR version: the copy's is the one checked.
    fn activate_shared(
        &self,
        tenant: i32,
        name: &str,
        version: &str,
        fhir_version: Option<&str>,
        content: &str,
    ) -> Result<Shared, InstallError> {
        let scope = self.scope;
        let _gate = self.gate();
        let mut guard = self.inner.lock()?;
        let mut tx = guard.client.transaction().map_err(definite)?;
        self.fence(&mut tx)?;
        unlimited(&mut tx)?;
        if tx
            .query_opt(&sql_find_package(scope), &[&name, &version])
            .map_err(definite)?
            .is_some()
        {
            return Ok(Shared::Own);
        }
        let Some(shared) = tx
            .query_opt(
                "SELECT id, digest, row_counts, fhir_version FROM packages \
                 WHERE instance_id = 0 AND name = $1 AND version = $2 AND digest = $3",
                &[&name, &version, &content],
            )
            .map_err(definite)?
        else {
            return Ok(Shared::Missing);
        };
        let package_id: i64 = shared.get(0);
        let copy_version: String = shared.get(3);
        let fhir_version = fhir_version.unwrap_or(&copy_version);
        if let Some(row) = tx
            .query_opt(&sql_first_fhir_version(scope), &[])
            .map_err(definite)?
        {
            let existing: String = row.get(0);
            if existing != fhir_version {
                return Err(InstallError::FhirVersion {
                    existing,
                    incoming: fhir_version.to_string(),
                });
            }
        }
        // Read before the package is linked, so that the package is not among them.
        let (superseded, predecessors) = replaced_by(&mut tx, scope, name, version)?;
        // The link comes before anything else of the package's rows is read: the foreign key to the
        // package locks its row, so a tenant that gives the package up cannot remove it from under
        // this, and one that already did makes the link fail, which is a package that is not there.
        match try_link_package(&mut tx, tenant, package_id, 0) {
            Ok(()) => {}
            Err(err) if err.code() == Some(&postgres::error::SqlState::FOREIGN_KEY_VIOLATION) => {
                return Ok(Shared::Missing);
            }
            Err(err) => return Err(definite(err).into()),
        }
        // The copy is whole: it holds what it was built with. A tenant is not given a package that
        // is damaged, since every tenant added later would be given it too.
        let recorded: Option<String> = shared.get(2);
        let found = shared_row_counts(&mut tx, package_id)?;
        if recorded.as_deref() != Some(found.as_str()) {
            return Err(InstallError::Persist(PersistError::Definite(format!(
                "the shared copy of {name}@{version} is damaged: it was built with {} (definitions, \
                 terminology, search parameters, expansions) and holds {found}",
                recorded.as_deref().unwrap_or("no count")
            ))));
        }
        // The search parameters, planned against what the tenant has as an install would. The
        // package is linked, so its own are left out of what the tenant has.
        let rows = tx
            .query(
                "SELECT url, base, code, param_type, expression, status, json \
                 FROM base_search_parameters WHERE package_id = $1 ORDER BY ord",
                &[&package_id],
            )
            .map_err(definite)?;
        let mut parameters = Vec::with_capacity(rows.len());
        for row in &rows {
            parameters.push(NewSearchParameter {
                url: row.get(0),
                base: row.get(1),
                code: row.get(2),
                param_type: row.get(3),
                expression: row.get(4),
                status: ParamStatus::parse(&row.get::<_, String>(5))?,
                json: row.get(6),
            });
        }
        let mut left_out = superseded;
        left_out.push(package_id);
        let plan = plan_search_parameters(
            &mut tx,
            scope,
            package_id,
            &parameters,
            (&predecessors, &left_out),
        )?;
        let own = overlay::give_parameters(&mut tx, tenant, package_id, &parameters, &plan)?;
        store_search_parameters(&mut tx, scope, package_id, &parameters, &own)?;
        let newly_pending = plan.newly_pending;
        tx.commit().map_err(definite)?;
        Ok(Shared::Activated(InstallOutcome {
            package_id,
            inserted: true,
            newly_pending,
            shared: true,
        }))
    }

    /// Builds the shared copy of a package, unless another process built it while this waited for
    /// the lock. Returns whether `feed` was called, and so whether the package was read.
    fn build_shared(
        &self,
        name: &str,
        version: &str,
        fhir_version: &str,
        content: &str,
        feed: &mut (dyn FnMut(&mut dyn PackageRows) -> Result<(), InstallError> + Send),
    ) -> Result<bool, InstallError> {
        let _gate = self.gate();
        let mut guard = self.inner.lock()?;
        let mut tx = guard.client.transaction().map_err(definite)?;
        self.fence(&mut tx)?;
        unlimited(&mut tx)?;
        // Waits for as long as another process builds the same package, however long that takes
        // (a very large one over a slow link may take minutes): the lock is tried, not waited
        // for, so no lock timeout can end the wait with an error, and it is said now and then.
        let spec = format!("{name}@{version}");
        let lock = format!("{spec} {content}");
        let waiting = std::time::Instant::now();
        let mut said = std::time::Duration::ZERO;
        loop {
            let got: bool = tx
                .query_one(
                    "SELECT pg_try_advisory_xact_lock($1, hashtext($2))",
                    &[&SHARED_PACKAGE_LOCK, &lock],
                )
                .map_err(definite)?
                .get(0);
            if got {
                break;
            }
            if waiting.elapsed() >= said + std::time::Duration::from_secs(30) {
                said = waiting.elapsed();
                tracing::info!(
                    target: "refhir",
                    "waiting for another process to build {spec} for the tenants to share ({}s so far)",
                    said.as_secs()
                );
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        // Decided again under the lock: another process may have just built it.
        let built = tx
            .query_opt(
                "SELECT 1 FROM packages \
                 WHERE instance_id = 0 AND name = $1 AND version = $2 AND digest = $3",
                &[&name, &version, &content],
            )
            .map_err(definite)?;
        if built.is_some() {
            return Ok(false);
        }
        // Only this transaction may write the shared catalog, and only here.
        tx.batch_execute("SET LOCAL refhir.shared_writer = 'on'")
            .map_err(definite)?;
        let inserted = tx
            .query_one(
                "INSERT INTO packages (instance_id, name, version, fhir_version, digest) \
                 VALUES (0, $1, $2, $3, $4) RETURNING id",
                &[&name, &version, &fhir_version, &content],
            )
            .map_err(definite)?;
        let package_id: i64 = inserted.get(0);
        let mut rows = SharedRows {
            tx: &mut tx,
            package_id,
            next_ord: 0,
            heaviest: 0,
        };
        feed(&mut rows)?;
        let heaviest = rows.heaviest;
        // What the copy holds, so that activation can tell it is still whole.
        let counts = shared_row_counts(&mut tx, package_id)?;
        tx.execute(
            "UPDATE packages SET row_counts = $2 WHERE id = $1",
            &[&package_id, &counts],
        )
        .map_err(definite)?;
        tx.commit().map_err(definite)?;
        retire_if_swollen(&mut guard, heaviest);
        Ok(true)
    }

    /// The packages a tenant has, as (package id, owner), in the order it got them. Only a tenant has
    /// them: a classic database has packages and no such list.
    fn tenant_packages(&self, tenant: i32) -> Result<Vec<(i64, i32)>, PersistError> {
        crate::off_runtime(|| {
            let mut guard = self.inner.lock()?;
            let rows = guard
                .client
                .query(
                    &format!(
                        "SELECT package_id, owner FROM tenant_packages \
                         WHERE instance_id = {tenant} ORDER BY seq"
                    ),
                    &[],
                )
                .map_err(definite)?;
            Ok(rows.iter().map(|row| (row.get(0), row.get(1))).collect())
        })
    }

    /// [`PostgresPersistence::visit_pages`] for a tenant: the rows of each of its packages, in the
    /// order it got them and by url within one, a page at a time. `columns` are what to read, the
    /// first two being `package_id` and `url`.
    fn visit_tenant_pages<T: Send>(
        &self,
        tenant: i32,
        table: TenantRows,
        columns: &str,
        read: impl Fn(&postgres::Row) -> T + Sync,
        url_of: impl Fn(&T) -> String,
        visit: &mut dyn FnMut(Vec<T>) -> Result<(), PersistError>,
    ) -> Result<(), PersistError> {
        let replaced = self.superseded_ids()?;
        for (package_id, owner) in self.tenant_packages(tenant)? {
            if replaced.contains(&package_id) {
                continue;
            }
            let held = match table {
                TenantRows::ByOwner(table) => {
                    format!("{table} WHERE instance_id = {owner} AND package_id = {package_id}")
                }
                TenantRows::Expansions => format!(
                    "{} WHERE package_id = {package_id}",
                    overlay::expansions(self.scope, "e")
                ),
            };
            let first = format!(
                "SELECT {columns} FROM {held} \
                 ORDER BY url LIMIT {CONFORMANCE_PAGE_ROWS}"
            );
            let next = format!(
                "SELECT {columns} FROM {held} AND url > $1 \
                 ORDER BY url LIMIT {CONFORMANCE_PAGE_ROWS}"
            );
            let mut after: Option<String> = None;
            loop {
                let page: Vec<T> = crate::off_runtime(|| {
                    let mut guard = self.inner.lock()?;
                    let rows = match &after {
                        None => guard.client.query(first.as_str(), &[]),
                        Some(url) => guard.client.query(next.as_str(), &[url]),
                    }
                    .map_err(definite)?;
                    Ok::<_, PersistError>(rows.iter().map(&read).collect())
                })?;
                let Some(last) = page.last() else {
                    break;
                };
                after = Some(url_of(last));
                let done = page.len() < CONFORMANCE_PAGE_ROWS;
                visit(page)?;
                if done {
                    break;
                }
            }
        }
        Ok(())
    }

    fn row_json(
        &self,
        table: &str,
        held: &str,
        package_id: i64,
        url: &str,
    ) -> Result<Option<String>, PersistError> {
        crate::off_runtime(|| {
            let mut guard = self.inner.lock()?;
            let row = guard
                .client
                .query_opt(
                    format!("SELECT json FROM {table} WHERE {held}package_id = $1 AND url = $2")
                        .as_str(),
                    &[&package_id, &url],
                )
                .map_err(definite)?;
            Ok(row.map(|row| row.get(0)))
        })
    }

    fn read_counter(&self, key: PersistenceGlobalKey) -> Result<u64, PersistError> {
        let mut guard = self.inner.lock()?;
        let row = guard
            .client
            .query_opt(
                &format!(
                    "SELECT json_value FROM persistence_globals WHERE {}key = $1",
                    self.scope.and()
                ),
                &[&key.as_str()],
            )
            .map_err(definite)?;
        Ok(row
            .and_then(|row| row.get::<_, String>(0).trim().parse().ok())
            .unwrap_or(0))
    }

    /// Adds one, fenced like every other conformance write.
    fn bump_counter(&self, key: PersistenceGlobalKey) -> Result<u64, PersistError> {
        let mut guard = self.inner.lock()?;
        let mut tx = guard.client.transaction().map_err(definite)?;
        self.fence(&mut tx)?;
        let text: String = tx
            .query_one(
                &format!(
                    "INSERT INTO persistence_globals ({}key, json_value) VALUES ({}$1, '1')
                     ON CONFLICT {} DO UPDATE
                     SET json_value = (persistence_globals.json_value::bigint + 1)::text
                     RETURNING json_value",
                    self.scope.cols(),
                    self.scope.vals(),
                    self.scope.conflict("key")
                ),
                &[&key.as_str()],
            )
            .map_err(definite)?
            .get(0);
        tx.commit().map_err(definite)?;
        text.trim()
            .parse()
            .map_err(|_| PersistError::Definite(format!("bad {} {text:?}", key.as_str())))
    }

    /// The writer epoch check, inside the transaction of a conformance write. Document commits
    /// are fenced in `write`; these tables are written outside it, so without this a primary
    /// that was paused and replaced could wake up and mark a backfill done or a parameter ready
    /// behind its successor's back, in the moments before its lease keepalive stops it.
    fn fence(&self, tx: &mut Transaction<'_>) -> Result<(), PersistError> {
        match self.lease.epoch() {
            Some(epoch) => crate::lease::check_epoch(tx, self.scope, epoch),
            None => Ok(()),
        }
    }
}

/// Lifts the pool's `statement_timeout` for the rest of `tx`: a package install may run long.
fn unlimited(tx: &mut Transaction<'_>) -> Result<(), PersistError> {
    tx.batch_execute("SET LOCAL statement_timeout = 0")
        .map_err(definite)
}

#[cfg(test)]
pub(crate) fn unlimited_for_test(tx: &mut Transaction<'_>) {
    unlimited(tx).unwrap();
}

impl ConformanceStore for PostgresPersistence {
    fn catalog_version(&self) -> Result<u64, PersistError> {
        crate::off_runtime(|| self.read_counter(PersistenceGlobalKey::CatalogVersion))
    }

    fn bump_catalog_version(&self) -> Result<u64, PersistError> {
        crate::off_runtime(|| self.bump_counter(PersistenceGlobalKey::CatalogVersion))
    }

    fn catalog_revision(&self) -> Result<u64, PersistError> {
        crate::off_runtime(|| self.read_counter(PersistenceGlobalKey::CatalogRevision))
    }

    fn bump_catalog_revision(&self) -> Result<u64, PersistError> {
        crate::off_runtime(|| self.bump_counter(PersistenceGlobalKey::CatalogRevision))
    }

    fn terminology_version(&self) -> Result<u64, PersistError> {
        crate::off_runtime(|| self.read_counter(PersistenceGlobalKey::TerminologyVersion))
    }

    fn bump_terminology_version(&self) -> Result<u64, PersistError> {
        crate::off_runtime(|| self.bump_counter(PersistenceGlobalKey::TerminologyVersion))
    }

    fn load_packages(&self) -> Result<Vec<StoredPackage>, PersistError> {
        let all = self.all_packages()?;
        let replaced = superseded_package_ids(&all);
        Ok(all
            .into_iter()
            .filter(|package| !replaced.contains(&package.id))
            .collect())
    }

    fn load_structure_definition_json(
        &self,
        package_id: i64,
        url: &str,
    ) -> Result<Option<String>, PersistError> {
        // A package every tenant shares has its rows under the catalog's instance, so a tenant reads
        // its own and the catalog's.
        self.row_json(
            "structure_definitions",
            &self.scope.and_shared(),
            package_id,
            url,
        )
    }

    fn load_terminology_json(
        &self,
        package_id: i64,
        url: &str,
    ) -> Result<Option<String>, PersistError> {
        self.row_json("terminology", &self.scope.and_shared(), package_id, url)
    }

    fn load_expansion_json(
        &self,
        package_id: i64,
        url: &str,
    ) -> Result<Option<String>, PersistError> {
        if self.scope == Scope::CATALOG {
            // What every tenant shares: the expansions of the shared packages, and the few that the
            // catalog this reader was made for holds beyond them.
            if let Some(json) = self.overlay.get(&(package_id, url.to_string())) {
                return Ok(Some(json.clone()));
            }
            return crate::off_runtime(|| {
                let mut guard = self.inner.lock()?;
                let row = guard
                    .client
                    .query_opt(
                        "SELECT json FROM base_expansions WHERE package_id = $1 AND url = $2",
                        &[&package_id, &url],
                    )
                    .map_err(definite)?;
                Ok(row.map(|row| row.get(0)))
            });
        }
        self.row_json(&overlay::expansions(self.scope, "e"), "", package_id, url)
    }

    fn shared(&self) -> Option<Arc<dyn ConformanceStore>> {
        Some(Arc::new(self.clone()))
    }

    fn shared_catalog(&self) -> Result<Option<SharedCatalog>, PersistError> {
        let Scope::Tenant(tenant) = self.scope else {
            return Ok(None);
        };
        if tenant == 0 || !self.inner.is_shared() {
            return Ok(None);
        }
        let row = crate::off_runtime(|| {
            let mut guard = self.inner.lock()?;
            guard
                .client
                .query_one(&sql_shared_catalog(tenant), &[])
                .map_err(definite)
        })?;
        let ids: String = row.get(0);
        let own_other: i64 = row.get(1);
        let own: Option<i64> = row.get(2);
        let params: String = row.get(3);
        let missing: i64 = row.get(4);
        let (extra_count, extra_bytes): (i64, i64) = (row.get(5), row.get(6));
        let extras_hash: String = row.get(7);
        let extras_json: String = row.get(8);
        let database: String = row.get(9);
        // Only a tenant whose definitions are those of shared packages can share a catalog: of its
        // own it may have what was written through the API, in the package a primary makes at its
        // first start (`refhir.local`), which is added to a copy. It must hold every expansion the
        // shared copy does, and what it holds beyond them (the value sets that a package it has
        // brought something to expand, which it expanded itself) must be few, since the catalog
        // carries them.
        let shareable = !ids.is_empty()
            && own_other == 0
            && missing == 0
            && extra_count <= MAX_OVERLAY_ROWS
            && extra_bytes <= MAX_OVERLAY_BYTES;
        if !shareable {
            return Ok(None);
        }
        let mut overlay = std::collections::HashMap::new();
        let extras: Vec<(i64, String, String)> = serde_json::from_str(&extras_json)
            .map_err(|err: serde_json::Error| definite(err.to_string()))?;
        for (package_id, url, json) in extras {
            overlay.insert((package_id, url), json);
        }
        let Some(base) = self.base_view(overlay) else {
            return Ok(None);
        };
        Ok(Some(SharedCatalog {
            key: format!("postgres:{database}:{ids}:{params}:{extras_hash}"),
            own,
            source: Arc::new(base),
        }))
    }

    fn load_structure_definitions(&self) -> Result<Vec<StoredStructureDefinition>, PersistError> {
        crate::off_runtime(|| {
            let replaced = self.superseded_ids()?;
            let mut guard = self.inner.lock()?;
            let rows = guard
                .client
                .query(&sql_load_structure_definitions(self.scope, &replaced), &[])
                .map_err(definite)?;
            Ok(rows.iter().map(structure_definition_from).collect())
        })
    }

    fn visit_structure_definitions(
        &self,
        visit: &mut dyn FnMut(Vec<StoredStructureDefinition>) -> Result<(), PersistError>,
    ) -> Result<(), PersistError> {
        const COLUMNS: &str = "package_id, url, type_name, kind, is_abstract, json";
        match self.scope {
            Scope::Classic => self.visit_pages(
                "SELECT package_id, url, type_name, kind, is_abstract, json FROM structure_definitions",
                structure_definition_from,
                |row| (row.package_id, row.url.clone()),
                visit,
            ),
            Scope::Tenant(tenant) => self.visit_tenant_pages(
                tenant,
                TenantRows::ByOwner("structure_definitions"),
                COLUMNS,
                structure_definition_from,
                |row| row.url.clone(),
                visit,
            ),
        }
    }

    fn load_search_parameters(&self) -> Result<Vec<StoredSearchParameter>, PersistError> {
        crate::off_runtime(|| {
            let replaced = self.superseded_ids()?;
            let mut guard = self.inner.lock()?;
            let rows = guard
                .client
                .query(&sql_load_search_parameters(self.scope, &replaced), &[])
                .map_err(definite)?;
            rows.iter()
                .map(|row| {
                    let status: String = row.get(6);
                    Ok(StoredSearchParameter {
                        package_id: row.get(0),
                        url: row.get(1),
                        base: row.get(2),
                        code: row.get(3),
                        param_type: row.get(4),
                        expression: row.get(5),
                        status: ParamStatus::parse(&status)?,
                        json: row.get(7),
                    })
                })
                .collect()
        })
    }

    fn load_terminology(&self) -> Result<Vec<StoredTerminology>, PersistError> {
        crate::off_runtime(|| {
            let replaced = self.superseded_ids()?;
            let mut guard = self.inner.lock()?;
            let rows = guard
                .client
                .query(&sql_load_terminology(self.scope, &replaced), &[])
                .map_err(definite)?;
            Ok(rows.iter().map(terminology_from).collect())
        })
    }

    fn visit_terminology(
        &self,
        visit: &mut dyn FnMut(Vec<StoredTerminology>) -> Result<(), PersistError>,
    ) -> Result<(), PersistError> {
        match self.scope {
            Scope::Classic => self.visit_pages(
                "SELECT package_id, resource_type, url, json FROM terminology",
                terminology_from,
                |row| (row.package_id, row.url.clone()),
                visit,
            ),
            Scope::Tenant(tenant) => self.visit_tenant_pages(
                tenant,
                TenantRows::ByOwner("terminology"),
                "package_id, resource_type, url, json",
                terminology_from,
                |row| row.url.clone(),
                visit,
            ),
        }
    }

    fn load_terminology_for(
        &self,
        urls: &[String],
    ) -> Result<Vec<StoredTerminology>, PersistError> {
        crate::off_runtime(|| {
            if urls.is_empty() {
                return Ok(Vec::new());
            }
            let replaced = self.superseded_ids()?;
            let mut guard = self.inner.lock()?;
            let rows = guard
                .client
                .query(&sql_load_terminology_for(self.scope, &replaced), &[&urls])
                .map_err(definite)?;
            Ok(rows.iter().map(terminology_from).collect())
        })
    }

    fn apply_expansions(&self, changes: &[ExpansionChange]) -> Result<(), PersistError> {
        crate::off_runtime(|| {
            if changes.is_empty() {
                return Ok(());
            }
            let _gate = self.gate();
            let mut guard = self.inner.lock()?;
            let mut tx = guard.client.transaction().map_err(definite)?;
            self.fence(&mut tx)?;
            if let Scope::Tenant(tenant) = self.scope {
                for change in changes {
                    let json = change.json.as_deref();
                    overlay::change_expansion(
                        &mut tx,
                        tenant,
                        change.package_id,
                        &change.url,
                        json,
                    )?;
                }
                let packages: std::collections::BTreeSet<i64> =
                    changes.iter().map(|change| change.package_id).collect();
                let packages: Vec<i64> = packages.into_iter().collect();
                overlay::drop_same_expansions(&mut tx, tenant, &packages)?;
                return tx.commit().map_err(definite);
            }
            for change in changes {
                match &change.json {
                    Some(json) => tx.execute(
                        "INSERT INTO value_set_expansion (package_id, url, json) \
                         VALUES ($1, $2, $3) \
                         ON CONFLICT (package_id, url) DO UPDATE SET json = excluded.json",
                        &[&change.package_id, &change.url, json],
                    ),
                    None => tx.execute(
                        "DELETE FROM value_set_expansion WHERE package_id = $1 AND url = $2",
                        &[&change.package_id, &change.url],
                    ),
                }
                .map_err(definite)?;
            }
            tx.commit().map_err(definite)?;
            Ok(())
        })
    }

    fn load_terminology_of(&self, package_id: i64) -> Result<Vec<StoredTerminology>, PersistError> {
        crate::off_runtime(|| {
            let mut guard = self.inner.lock()?;
            let rows = guard
                .client
                .query(
                    &format!(
                        "SELECT package_id, resource_type, url, json FROM terminology \
                         WHERE {}package_id = $1 ORDER BY url",
                        self.scope.and_shared()
                    ),
                    &[&package_id],
                )
                .map_err(definite)?;
            Ok(rows.iter().map(terminology_from).collect())
        })
    }

    fn load_expansions_of(&self, package_id: i64) -> Result<Vec<StoredExpansion>, PersistError> {
        crate::off_runtime(|| {
            let mut guard = self.inner.lock()?;
            let rows = guard
                .client
                .query(
                    &format!(
                        "SELECT package_id, url, json FROM {} WHERE package_id = $1 ORDER BY url",
                        overlay::expansions(self.scope, "e")
                    ),
                    &[&package_id],
                )
                .map_err(definite)?;
            Ok(rows.iter().map(expansion_from).collect())
        })
    }

    fn load_search_parameters_of(
        &self,
        package_id: i64,
    ) -> Result<Vec<StoredSearchParameter>, PersistError> {
        crate::off_runtime(|| {
            let mut guard = self.inner.lock()?;
            let rows = guard
                .client
                .query(
                    &format!(
                        "SELECT package_id, url, base, code, param_type, expression, status, json \
                         FROM {} WHERE package_id = $1 ORDER BY base, code",
                        overlay::parameters(self.scope, "p")
                    ),
                    &[&package_id],
                )
                .map_err(definite)?;
            rows.iter()
                .map(|row| {
                    let status: String = row.get(6);
                    Ok(StoredSearchParameter {
                        package_id: row.get(0),
                        url: row.get(1),
                        base: row.get(2),
                        code: row.get(3),
                        param_type: row.get(4),
                        expression: row.get(5),
                        status: ParamStatus::parse(&status)?,
                        json: row.get(7),
                    })
                })
                .collect()
        })
    }

    fn load_expansions(&self) -> Result<Vec<StoredExpansion>, PersistError> {
        crate::off_runtime(|| {
            let replaced = self.superseded_ids()?;
            let mut guard = self.inner.lock()?;
            let rows = guard
                .client
                .query(&sql_load_expansions(self.scope, &replaced), &[])
                .map_err(definite)?;
            Ok(rows.iter().map(expansion_from).collect())
        })
    }

    fn visit_expansions(
        &self,
        visit: &mut dyn FnMut(Vec<StoredExpansion>) -> Result<(), PersistError>,
    ) -> Result<(), PersistError> {
        match self.scope {
            Scope::Classic => self.visit_pages(
                "SELECT package_id, url, json FROM value_set_expansion",
                expansion_from,
                |row| (row.package_id, row.url.clone()),
                visit,
            ),
            Scope::Tenant(tenant) => self.visit_tenant_pages(
                tenant,
                TenantRows::Expansions,
                "package_id, url, json",
                expansion_from,
                |row| row.url.clone(),
                visit,
            ),
        }
    }

    fn retired_parameters(&self) -> Result<Vec<RetiredParam>, PersistError> {
        let replaced = self.superseded_ids()?;
        if replaced.is_empty() {
            return Ok(Vec::new());
        }
        crate::off_runtime(|| {
            let held = overlay::parameters(self.scope, "s");
            let in_force = overlay::parameters(self.scope, "t");
            let mut guard = self.inner.lock()?;
            let rows = guard
                .client
                .query(
                    &format!(
                        "SELECT DISTINCT s.base, s.code FROM {held} \
                         WHERE s.package_id = ANY($1) AND NOT EXISTS ( \
                               SELECT 1 FROM {in_force} \
                               WHERE t.base = s.base AND t.code = s.code \
                                 AND NOT (t.package_id = ANY($1))) \
                         ORDER BY s.base, s.code"
                    ),
                    &[&replaced],
                )
                .map_err(definite)?;
            Ok(rows
                .iter()
                .map(|row| RetiredParam {
                    base: row.get(0),
                    code: row.get(1),
                })
                .collect())
        })
    }

    fn collect_superseded(&self) -> Result<(), PersistError> {
        let superseded = self.superseded_ids()?;
        if superseded.is_empty() {
            return Ok(());
        }
        // The packages the tenant shares with the others, which it gives up here and which may then
        // be nobody's.
        let shared: Vec<i64> = match self.scope {
            Scope::Classic => Vec::new(),
            Scope::Tenant(tenant) => self
                .tenant_packages(tenant)?
                .into_iter()
                .filter(|(package_id, owner)| *owner == 0 && superseded.contains(package_id))
                .map(|(package_id, _)| package_id)
                .collect(),
        };
        crate::off_runtime(|| {
            let _gate = self.gate();
            let mut guard = self.inner.lock()?;
            let mut tx = guard.client.transaction().map_err(definite)?;
            self.fence(&mut tx)?;
            unlimited(&mut tx)?;
            // One transaction: the tenant's link to a shared package is what says the package has
            // a holder, and once it is given up nothing but this removal would find the package.
            delete_superseded(&mut tx, self.scope, &superseded)?;
            drop_unlinked_shared(&mut tx, &shared)?;
            tx.commit().map_err(definite)?;
            Ok::<_, PersistError>(())
        })
    }

    fn install_package(&self, package: &NewPackage) -> Result<InstallOutcome, InstallError> {
        crate::off_runtime(|| {
            let _gate = self.gate();
            let mut guard = self.inner.lock()?;
            let mut tx = guard.client.transaction().map_err(definite)?;
            self.fence(&mut tx)?;
            unlimited(&mut tx)?;
            let (outcome, heaviest) = install_in_tx(&mut tx, self.scope, package)?;
            tx.commit().map_err(definite)?;
            retire_if_swollen(&mut guard, heaviest);
            Ok(outcome)
        })
    }

    fn install_package_in_pieces(
        &self,
        name: &str,
        version: &str,
        fhir_version: &str,
        feed: &mut (dyn FnMut(&mut dyn PackageRows) -> Result<(), InstallError> + Send),
    ) -> Result<InstallOutcome, InstallError> {
        crate::off_runtime(|| {
            let _gate = self.gate();
            let mut guard = self.inner.lock()?;
            let mut tx = guard.client.transaction().map_err(definite)?;
            self.fence(&mut tx)?;
            unlimited(&mut tx)?;
            let mut installer = Installer::begin(&mut tx, self.scope, name, version, fhir_version)?;
            feed(&mut installer)?;
            let (outcome, heaviest) = installer.finish()?;
            tx.commit().map_err(definite)?;
            retire_if_swollen(&mut guard, heaviest);
            Ok(outcome)
        })
    }

    fn give_shared_package(
        &self,
        name: &str,
        version: &str,
        content: &str,
    ) -> Result<Option<InstallOutcome>, InstallError> {
        let Scope::Tenant(tenant) = self.scope else {
            return Ok(None);
        };
        crate::off_runtime(|| {
            Ok(
                match self.activate_shared(tenant, name, version, None, content)? {
                    Shared::Activated(outcome) => Some(outcome),
                    Shared::Own | Shared::Missing => None,
                },
            )
        })
    }

    fn shared_package_digests(
        &self,
        name: &str,
        version: &str,
    ) -> Result<Vec<String>, PersistError> {
        if !matches!(self.scope, Scope::Tenant(_)) {
            return Ok(Vec::new());
        }
        crate::off_runtime(|| {
            let mut guard = self.inner.lock()?;
            let rows = guard
                .client
                .query(
                    "SELECT digest FROM packages \
                     WHERE instance_id = 0 AND name = $1 AND version = $2 AND digest IS NOT NULL",
                    &[&name, &version],
                )
                .map_err(definite)?;
            Ok(rows.iter().map(|row| row.get(0)).collect())
        })
    }

    fn install_shared_package_in_pieces(
        &self,
        name: &str,
        version: &str,
        fhir_version: &str,
        content: &str,
        feed: &mut (dyn FnMut(&mut dyn PackageRows) -> Result<(), InstallError> + Send),
    ) -> Result<InstallOutcome, InstallError> {
        match self.scope {
            Scope::Classic => self.install_package_in_pieces(name, version, fhir_version, feed),
            Scope::Tenant(tenant) => crate::off_runtime(|| {
                self.install_shared(tenant, name, version, fhir_version, content, feed)
            }),
        }
    }

    fn set_search_parameter_status(
        &self,
        package_id: i64,
        url: &str,
        base: &str,
        status: ParamStatus,
    ) -> Result<(), PersistError> {
        crate::off_runtime(|| {
            let _gate = self.gate();
            let mut guard = self.inner.lock()?;
            let mut tx = guard.client.transaction().map_err(definite)?;
            self.fence(&mut tx)?;
            let status = status.as_str().to_string();
            let url = url.to_string();
            let base = base.to_string();
            overlay::own_parameter(&mut tx, self.scope, package_id, &url, &base)?;
            tx.execute(
                &format!(
                    "UPDATE search_parameters SET status = $1 \
                     WHERE {}package_id = $2 AND url = $3 AND base = $4 AND status = 'unsupported'",
                    self.scope.and()
                ),
                &[&status, &package_id, &url, &base],
            )
            .map_err(definite)?;
            tx.commit().map_err(definite)
        })
    }

    fn ensure_local_package(&self, fhir_version: &str) -> Result<i64, PersistError> {
        crate::off_runtime(|| {
            let _gate = self.gate();
            let mut guard = self.inner.lock()?;
            let mut tx = guard.client.transaction().map_err(definite)?;
            self.fence(&mut tx)?;
            let existing = tx
                .query_opt(
                    &format!(
                        "SELECT id FROM packages WHERE {}name = 'refhir.local' AND version = '0'",
                        self.scope.and()
                    ),
                    &[],
                )
                .map_err(definite)?;
            if let Some(row) = existing {
                return Ok(row.get(0));
            }
            let current = tx
                .query_opt(&sql_first_fhir_version(self.scope), &[])
                .map_err(definite)?;
            let version = current
                .map(|row| row.get::<_, String>(0))
                .unwrap_or_else(|| fhir_version.to_string());
            let inserted = tx
                .query_one(
                    &format!(
                        "INSERT INTO packages ({}name, version, fhir_version) \
                         VALUES ({}'refhir.local', '0', $1) RETURNING id",
                        self.scope.cols(),
                        self.scope.vals()
                    ),
                    &[&version],
                )
                .map_err(definite)?;
            let id: i64 = inserted.get(0);
            if let Scope::Tenant(tenant) = self.scope {
                // The tenant's own package: its rows are the tenant's.
                link_package(&mut tx, tenant, id, tenant)?;
            }
            tx.commit().map_err(definite)?;
            Ok(id)
        })
    }

    fn upsert_search_parameter(
        &self,
        package_id: i64,
        param: &NewSearchParameter,
    ) -> Result<bool, PersistError> {
        crate::off_runtime(|| {
            let _gate = self.gate();
            let mut guard = self.inner.lock()?;
            let mut tx = guard.client.transaction().map_err(definite)?;
            self.fence(&mut tx)?;
            overlay::own_parameter(&mut tx, self.scope, package_id, &param.url, &param.base)?;
            let prior = tx
                .query_opt(
                    &format!(
                        "SELECT code, param_type, COALESCE(expression, ''), status FROM {} \
                     WHERE package_id = $1 AND url = $2 AND base = $3",
                        overlay::parameters(self.scope, "p")
                    ),
                    &[&package_id, &param.url, &param.base],
                )
                .map_err(definite)?;
            let incoming = param.expression.clone().unwrap_or_default();
            if let Some(row) = prior {
                let code: String = row.get(0);
                let param_type: String = row.get(1);
                let expression: String = row.get(2);
                if code == param.code && param_type == param.param_type && expression == incoming {
                    tx.execute(
                        &format!(
                            "UPDATE search_parameters SET json = $1 \
                             WHERE {}package_id = $2 AND url = $3 AND base = $4",
                            self.scope.and()
                        ),
                        &[&param.json, &package_id, &param.url, &param.base],
                    )
                    .map_err(definite)?;
                    tx.commit().map_err(definite)?;
                    return Ok(false);
                }
            }
            let status = param.status.as_str();
            tx.execute(
                &format!(
                    "INSERT INTO search_parameters \
                     ({}package_id, url, base, code, param_type, expression, status, json) \
                     VALUES ({}$1, $2, $3, $4, $5, $6, $7, $8) \
                     ON CONFLICT {} DO UPDATE SET \
                     code = EXCLUDED.code, param_type = EXCLUDED.param_type, \
                     expression = EXCLUDED.expression, status = EXCLUDED.status, \
                     json = EXCLUDED.json{}",
                    self.scope.cols(),
                    self.scope.vals(),
                    self.scope.conflict("package_id, url, base"),
                    match self.scope {
                        Scope::Classic => "",
                        Scope::Tenant(_) => ", removed = false",
                    }
                ),
                &[
                    &package_id,
                    &param.url,
                    &param.base,
                    &param.code,
                    &param.param_type,
                    &param.expression,
                    &status,
                    &param.json,
                ],
            )
            .map_err(definite)?;
            tx.commit().map_err(definite)?;
            Ok(true)
        })
    }

    fn delete_search_parameter(&self, package_id: i64, url: &str) -> Result<(), PersistError> {
        crate::off_runtime(|| {
            let _gate = self.gate();
            let mut guard = self.inner.lock()?;
            let mut tx = guard.client.transaction().map_err(definite)?;
            self.fence(&mut tx)?;
            overlay::delete_parameters(&mut tx, self.scope, package_id, url, None)?;
            tx.commit().map_err(definite)
        })
    }

    fn upsert_terminology(
        &self,
        package_id: i64,
        row: &NewTerminology,
    ) -> Result<(), PersistError> {
        crate::off_runtime(|| {
            let _gate = self.gate();
            let mut guard = self.inner.lock()?;
            let mut tx = guard.client.transaction().map_err(definite)?;
            self.fence(&mut tx)?;
            tx.execute(
                &format!(
                    "INSERT INTO terminology ({}package_id, resource_type, url, json) \
                     VALUES ({}$1, $2, $3, $4) \
                     ON CONFLICT {} DO UPDATE SET \
                     resource_type = EXCLUDED.resource_type, json = EXCLUDED.json",
                    self.scope.cols(),
                    self.scope.vals(),
                    self.scope.conflict("package_id, url")
                ),
                &[&package_id, &row.resource_type, &row.url, &row.json],
            )
            .map_err(definite)?;
            tx.commit().map_err(definite)
        })
    }

    fn delete_terminology(&self, package_id: i64, url: &str) -> Result<(), PersistError> {
        crate::off_runtime(|| {
            let _gate = self.gate();
            let mut guard = self.inner.lock()?;
            let mut tx = guard.client.transaction().map_err(definite)?;
            self.fence(&mut tx)?;
            let url = url.to_string();
            tx.execute(
                &format!(
                    "DELETE FROM terminology WHERE {}package_id = $1 AND url = $2",
                    self.scope.and()
                ),
                &[&package_id, &url],
            )
            .map_err(definite)?;
            tx.commit().map_err(definite)
        })
    }

    fn replace_expansions(
        &self,
        package_id: i64,
        expansions: &[NewExpansion],
    ) -> Result<(), PersistError> {
        crate::off_runtime(|| {
            let _gate = self.gate();
            let mut guard = self.inner.lock()?;
            let mut tx = guard.client.transaction().map_err(definite)?;
            self.fence(&mut tx)?;
            tx.execute(
                &format!(
                    "DELETE FROM value_set_expansion WHERE {}package_id = $1",
                    self.scope.and()
                ),
                &[&package_id],
            )
            .map_err(definite)?;
            let insert = format!(
                "INSERT INTO value_set_expansion ({}package_id, url, json) VALUES ({}$1, $2, $3)",
                self.scope.cols(),
                self.scope.vals()
            );
            for expansion in expansions {
                tx.execute(&insert, &[&package_id, &expansion.url, &expansion.json])
                    .map_err(definite)?;
            }
            if let Scope::Tenant(tenant) = self.scope {
                overlay::only_own_expansions(&mut tx, tenant, package_id)?;
            }
            tx.commit().map_err(definite)?;
            Ok(())
        })
    }

    fn complete_backfill(
        &self,
        backfill_id: i64,
        package_id: i64,
        base: &str,
    ) -> Result<(), PersistError> {
        crate::off_runtime(|| {
            let _gate = self.gate();
            let mut guard = self.inner.lock()?;
            let mut tx = guard.client.transaction().map_err(definite)?;
            // Marking parameters ready changes what search may use, so a stale primary must not
            // be able to do it after a successor took over.
            self.fence(&mut tx)?;
            if let Scope::Tenant(tenant) = self.scope {
                overlay::finish_jobs(&mut tx, tenant, &[(backfill_id, package_id, base)])?;
                return tx.commit().map_err(definite);
            }
            let urls: Vec<String> = tx
                .query(
                    &format!(
                        "SELECT url FROM backfill_parameter WHERE {}backfill_id = $1",
                        self.scope.and()
                    ),
                    &[&backfill_id],
                )
                .map_err(definite)?
                .iter()
                .map(|row| row.get(0))
                .collect();
            if urls.is_empty() {
                tx.execute(
                    &format!(
                        "UPDATE search_parameters SET status = 'ready' \
                         WHERE {}package_id = $1 AND base = $2 AND status = 'pending'",
                        self.scope.and()
                    ),
                    &[&package_id, &base],
                )
                .map_err(definite)?;
            }
            for url in urls {
                tx.execute(
                    &format!(
                        "UPDATE search_parameters SET status = 'ready' \
                         WHERE {}package_id = $1 AND base = $2 AND url = $3 AND status = 'pending'",
                        self.scope.and()
                    ),
                    &[&package_id, &base, &url],
                )
                .map_err(definite)?;
            }
            tx.commit().map_err(definite)
        })
    }

    fn mark_base_ready(&self, package_id: i64, base: &str) -> Result<(), PersistError> {
        crate::off_runtime(|| {
            let _gate = self.gate();
            let mut guard = self.inner.lock()?;
            let mut tx = guard.client.transaction().map_err(definite)?;
            self.fence(&mut tx)?;
            if let Scope::Tenant(tenant) = self.scope {
                // Id 0 is no job's, so this covers every parameter that waits.
                overlay::finish_jobs(&mut tx, tenant, &[(0, package_id, base)])?;
                return tx.commit().map_err(definite);
            }
            tx.execute(
                &format!(
                    "UPDATE search_parameters SET status = 'ready' \
                     WHERE {}package_id = $1 AND base = $2 AND status = 'pending'",
                    self.scope.and()
                ),
                &[&package_id, &base],
            )
            .map_err(definite)?;
            tx.commit().map_err(definite)
        })
    }

    fn insert_backfill(
        &self,
        package_id: i64,
        watermark_ts: i64,
        tablet: &str,
        urls: &[String],
    ) -> Result<i64, PersistError> {
        crate::off_runtime(|| {
            let _gate = self.gate();
            let mut guard = self.inner.lock()?;
            let mut tx = guard.client.transaction().map_err(definite)?;
            self.fence(&mut tx)?;
            // A job with no list of its own indexes what waits now: the shared parameters, which it
            // only says it covers, and the tenant's own, which are listed below.
            let (column, covers) = match self.scope {
                Scope::Tenant(tenant) if urls.is_empty() => {
                    (", covers_shared", overlay::covers_shared(tenant, "$3"))
                }
                _ => ("", String::new()),
            };
            let row = tx
                .query_one(
                    &format!(
                        "INSERT INTO index_backfills \
                     ({}package_id, watermark_ts, tablet, cursor_id, done{column}) \
                     VALUES ({}$1, $2, $3, NULL, 0{}{covers}) RETURNING id",
                        self.scope.cols(),
                        self.scope.vals(),
                        if covers.is_empty() { "" } else { ", " }
                    ),
                    &[&package_id, &watermark_ts, &tablet],
                )
                .map_err(definite)?;
            let backfill_id: i64 = row.get(0);
            if urls.is_empty() {
                tx.execute(
                    &format!(
                        "INSERT INTO backfill_parameter ({}backfill_id, url) \
                         SELECT {}$1, url FROM search_parameters \
                         WHERE {}package_id = $2 AND base = $3 AND status = 'pending'",
                        self.scope.cols(),
                        self.scope.vals(),
                        self.scope.and()
                    ),
                    &[&backfill_id, &package_id, &tablet],
                )
                .map_err(definite)?;
            } else {
                let insert = format!(
                    "INSERT INTO backfill_parameter ({}backfill_id, url) VALUES ({}$1, $2) \
                     ON CONFLICT {} DO NOTHING",
                    self.scope.cols(),
                    self.scope.vals(),
                    self.scope.conflict("backfill_id, url")
                );
                for url in urls {
                    tx.execute(&insert, &[&backfill_id, url])
                        .map_err(definite)?;
                }
            }
            tx.commit().map_err(definite)?;
            Ok(backfill_id)
        })
    }

    fn insert_backfills(
        &self,
        package_id: i64,
        watermark_ts: i64,
        tablets: &[String],
    ) -> Result<(), PersistError> {
        if tablets.is_empty() {
            return Ok(());
        }
        crate::off_runtime(|| {
            let _gate = self.gate();
            let mut guard = self.inner.lock()?;
            let mut tx = guard.client.transaction().map_err(definite)?;
            self.fence(&mut tx)?;
            let (column, covers) = match self.scope {
                Scope::Tenant(tenant) => (
                    ", covers_shared",
                    format!(", {}", overlay::covers_shared(tenant, "tablet")),
                ),
                Scope::Classic => ("", String::new()),
            };
            // The jobs are numbered in the order of `tablets`, which is the order they run in.
            let ids: Vec<i64> = tx
                .query(
                    &format!(
                        "INSERT INTO index_backfills \
                         ({}package_id, watermark_ts, tablet, cursor_id, done{column}) \
                         SELECT {}$1, $2, tablet, NULL, 0{covers} FROM UNNEST($3::text[]) AS tablets(tablet) \
                         RETURNING id",
                        self.scope.cols(),
                        self.scope.vals()
                    ),
                    &[&package_id, &watermark_ts, &tablets],
                )
                .map_err(definite)?
                .iter()
                .map(|row| row.get(0))
                .collect();
            tx.execute(
                &format!(
                    "INSERT INTO backfill_parameter ({}backfill_id, url) \
                     SELECT {}job.id, parameter.url FROM index_backfills job \
                     JOIN search_parameters parameter \
                       ON {}parameter.package_id = job.package_id \
                      AND parameter.base = job.tablet AND parameter.status = 'pending' \
                     WHERE {}job.id = ANY($1)",
                    self.scope.cols(),
                    self.scope.vals(),
                    self.scope.and_in("parameter"),
                    self.scope.and_in("job")
                ),
                &[&ids],
            )
            .map_err(definite)?;
            tx.commit().map_err(definite)
        })
    }

    fn complete_empty_backfills(&self, jobs: &[StoredBackfill]) -> Result<(), PersistError> {
        if jobs.is_empty() {
            return Ok(());
        }
        crate::off_runtime(|| {
            let _gate = self.gate();
            let mut guard = self.inner.lock()?;
            let mut tx = guard.client.transaction().map_err(definite)?;
            self.fence(&mut tx)?;
            let ours = self.lease.epoch().unwrap_or(0) as i64;
            let ids: Vec<i64> = jobs.iter().map(|job| job.id).collect();
            // The same checks as claiming each job, on all of them under one lock.
            let rows = tx
                .query(
                    &format!(
                        "SELECT id, done, claimed_epoch FROM index_backfills \
                         WHERE {}id = ANY($1) ORDER BY id FOR UPDATE",
                        self.scope.and()
                    ),
                    &[&ids],
                )
                .map_err(definite)?;
            let mut open: Vec<i64> = Vec::new();
            for row in &rows {
                let id: i64 = row.get(0);
                let done: i32 = row.get(1);
                let held: Option<i64> = row.get(2);
                if done != 0 {
                    continue;
                }
                if let Some(held) = held.filter(|held| *held > ours) {
                    return Err(PersistError::Fenced(format!(
                        "backfill {id} is claimed by writer epoch {held}, this process holds {ours}"
                    )));
                }
                open.push(id);
            }
            if open.is_empty() {
                return Ok(());
            }
            // What `complete_backfill` does for each job: the parameters snapshotted onto it
            // become ready, or every pending one of its package and type when it has no snapshot.
            if let Scope::Tenant(tenant) = self.scope {
                let finished: Vec<(i64, i64, &str)> = jobs
                    .iter()
                    .filter(|job| open.contains(&job.id))
                    .map(|job| (job.id, job.package_id, job.tablet.as_str()))
                    .collect();
                overlay::finish_jobs(&mut tx, tenant, &finished)?;
            } else {
                tx.execute(
                    "UPDATE search_parameters parameter SET status = 'ready' \
                     FROM index_backfills job \
                     WHERE job.id = ANY($1) AND parameter.package_id = job.package_id \
                       AND parameter.base = job.tablet AND parameter.status = 'pending' \
                       AND (NOT EXISTS (SELECT 1 FROM backfill_parameter snapshot \
                                        WHERE snapshot.backfill_id = job.id) \
                            OR EXISTS (SELECT 1 FROM backfill_parameter snapshot \
                                       WHERE snapshot.backfill_id = job.id \
                                         AND snapshot.url = parameter.url))",
                    &[&open],
                )
                .map_err(definite)?;
            }
            tx.execute(
                &format!(
                    "UPDATE index_backfills SET claimed_epoch = $1, done = 1 \
                     WHERE {}id = ANY($2)",
                    self.scope.and()
                ),
                &[&ours, &open],
            )
            .map_err(definite)?;
            tx.commit().map_err(definite)
        })
    }

    fn update_backfill(
        &self,
        id: i64,
        cursor_id: Option<&str>,
        done: bool,
    ) -> Result<(), PersistError> {
        crate::off_runtime(|| {
            let _gate = self.gate();
            let mut guard = self.inner.lock()?;
            let mut tx = guard.client.transaction().map_err(definite)?;
            // The cursor is what a takeover resumes from, so only the lease holder may move it.
            self.fence(&mut tx)?;
            let done_flag: i32 = if done { 1 } else { 0 };
            tx.execute(
                &format!(
                    "UPDATE index_backfills SET cursor_id = $1, done = $2 WHERE {}id = $3",
                    self.scope.and()
                ),
                &[&cursor_id, &done_flag, &id],
            )
            .map_err(definite)?;
            tx.commit().map_err(definite)
        })
    }

    fn load_backfills(&self) -> Result<Vec<StoredBackfill>, PersistError> {
        crate::off_runtime(|| {
            let mut guard = self.inner.lock()?;
            let rows = guard
                .client
                .query(
                    &format!(
                        "SELECT id, package_id, watermark_ts, tablet, cursor_id, done, \
                         claimed_epoch FROM index_backfills{} ORDER BY id",
                        self.scope.where_only()
                    ),
                    &[],
                )
                .map_err(definite)?;
            Ok(rows
                .iter()
                .map(|row| {
                    let done: i32 = row.get(5);
                    StoredBackfill {
                        id: row.get(0),
                        package_id: row.get(1),
                        watermark_ts: row.get(2),
                        tablet: row.get(3),
                        cursor_id: row.get(4),
                        done: done != 0,
                        claimed_epoch: row.get(6),
                    }
                })
                .collect())
        })
    }

    fn claim_backfill(&self, id: i64) -> Result<bool, PersistError> {
        crate::off_runtime(|| {
            let _gate = self.gate();
            let mut guard = self.inner.lock()?;
            let mut tx = guard.client.transaction().map_err(definite)?;
            self.fence(&mut tx)?;
            let ours = self.lease.epoch().unwrap_or(0) as i64;
            let row = tx
                .query_opt(
                    &format!(
                        "SELECT done, claimed_epoch FROM index_backfills \
                         WHERE {}id = $1 FOR UPDATE",
                        self.scope.and()
                    ),
                    &[&id],
                )
                .map_err(definite)?;
            let Some(row) = row else {
                return Ok(false);
            };
            let done: i32 = row.get(0);
            let held: Option<i64> = row.get(1);
            if done != 0 {
                return Ok(false);
            }
            if let Some(held) = held.filter(|held| *held > ours) {
                return Err(PersistError::Fenced(format!(
                    "backfill {id} is claimed by writer epoch {held}, this process holds {ours}"
                )));
            }
            tx.execute(
                &format!(
                    "UPDATE index_backfills SET claimed_epoch = $1 WHERE {}id = $2",
                    self.scope.and()
                ),
                &[&ours, &id],
            )
            .map_err(definite)?;
            tx.commit().map_err(definite)?;
            Ok(true)
        })
    }
}

fn install_in_tx(
    tx: &mut Transaction<'_>,
    scope: Scope,
    package: &NewPackage,
) -> Result<(InstallOutcome, usize), InstallError> {
    let mut installer = Installer::begin(
        tx,
        scope,
        &package.name,
        &package.version,
        &package.fhir_version,
    )?;
    installer.structure_definitions(&package.structure_definitions)?;
    installer.search_parameters(&package.search_parameters)?;
    installer.terminology(&package.terminology)?;
    installer.expansions(&package.expansions)?;
    installer.finish()
}

/// A package being stored inside a transaction, a few rows at a time.
///
/// A package the store already has (same name and version) takes only terminology, which is added
/// to what it has, and expansions, which replace what it has. A package it does not have gets its
/// definitions and search parameters too, and the search parameters are checked against the ones
/// installed, except those of the versions of the same package it replaces, which stay stored until
/// they are collected. Each call stores the rows it is given in statements of its own, so what is
/// held at once is the rows of one call, however large the package.
struct Installer<'a, 'c> {
    tx: &'a mut Transaction<'c>,
    scope: Scope,
    package_id: i64,
    /// Whose rows hold the package: 0 when it is one every tenant shares, which a tenant cannot add
    /// to. Only meaningful for a tenant.
    owner: i32,
    /// Whether the package was there before this install.
    existing: bool,
    newly_pending: Vec<PendingParam>,
    /// Whether the package's earlier expansions have been cleared for this install's.
    expansions_cleared: bool,
    /// The most JSON text any one call was given.
    heaviest: usize,
    /// The versions of this package that are in force, which this install replaces: their search
    /// parameters take no part in a clash with the package's, and lend it their status when
    /// they index the same. Empty for a package that was there before.
    predecessors: Vec<i64>,
    /// The packages that an earlier install replaced, whose rows are still stored: they are not
    /// looked at when the package's search parameters are checked against what is installed.
    superseded: Vec<i64>,
}

impl<'a, 'c> Installer<'a, 'c> {
    fn begin(
        tx: &'a mut Transaction<'c>,
        scope: Scope,
        name: &str,
        version: &str,
        fhir_version: &str,
    ) -> Result<Self, InstallError> {
        let existing = tx
            .query_opt(&sql_find_package(scope), &[&name, &version])
            .map_err(definite)?;
        if let Some(row) = existing {
            let package_id: i64 = row.get(0);
            // Whose rows hold the package: a tenant's list says, and a classic database has no list.
            let owner: i32 = match scope {
                Scope::Classic => 0,
                Scope::Tenant(_) => row.get(1),
            };
            return Ok(Self {
                tx,
                scope,
                package_id,
                owner,
                existing: true,
                newly_pending: Vec::new(),
                expansions_cleared: false,
                heaviest: 0,
                predecessors: Vec::new(),
                superseded: Vec::new(),
            });
        }
        let current = tx
            .query_opt(&sql_first_fhir_version(scope), &[])
            .map_err(definite)?;
        if let Some(row) = current {
            let existing: String = row.get(0);
            if existing != fhir_version {
                return Err(InstallError::FhirVersion {
                    existing,
                    incoming: fhir_version.to_string(),
                });
            }
        }
        let (superseded, predecessors) = replaced_by(tx, scope, name, version)?;
        let inserted = tx
            .query_one(
                &format!(
                    "INSERT INTO packages ({}name, version, fhir_version) VALUES ({}$1, $2, $3) \
                     RETURNING id",
                    scope.cols(),
                    scope.vals()
                ),
                &[&name, &version, &fhir_version],
            )
            .map_err(definite)?;
        let package_id: i64 = inserted.get(0);
        if let Scope::Tenant(tenant) = scope {
            link_package(tx, tenant, package_id, tenant)?;
        }
        Ok(Self {
            tx,
            scope,
            package_id,
            owner: 0,
            existing: false,
            newly_pending: Vec::new(),
            expansions_cleared: false,
            heaviest: 0,
            predecessors,
            superseded,
        })
    }

    fn note(&mut self, bytes: usize) {
        self.heaviest = self.heaviest.max(bytes);
    }

    fn clear_expansions(&mut self) -> Result<(), InstallError> {
        if !self.expansions_cleared {
            self.tx
                .execute(
                    &format!(
                        "DELETE FROM value_set_expansion WHERE {}package_id = $1",
                        self.scope.and()
                    ),
                    &[&self.package_id],
                )
                .map_err(definite)?;
            self.expansions_cleared = true;
        }
        Ok(())
    }

    /// The outcome, and the most JSON text any one call was given.
    fn finish(mut self) -> Result<(InstallOutcome, usize), InstallError> {
        // A package that is installed again and brings no expansions has none afterwards.
        self.clear_expansions()?;
        if let (Scope::Tenant(tenant), 0, true) = (self.scope, self.owner, self.existing) {
            overlay::only_own_expansions(self.tx, tenant, self.package_id)?;
        }
        Ok((
            InstallOutcome {
                package_id: self.package_id,
                inserted: !self.existing,
                newly_pending: self.newly_pending,
                shared: false,
            },
            self.heaviest,
        ))
    }
}

impl PackageRows for Installer<'_, '_> {
    fn structure_definitions(
        &mut self,
        rows: &[NewStructureDefinition],
    ) -> Result<(), InstallError> {
        if self.existing {
            return Ok(());
        }
        self.note(rows.iter().map(|row| row.json.len()).sum());
        insert_structure_definitions(self.tx, self.scope, self.package_id, rows)
    }

    fn search_parameters(&mut self, rows: &[NewSearchParameter]) -> Result<(), InstallError> {
        if self.existing {
            return Ok(());
        }
        self.note(rows.iter().map(|row| row.json.len()).sum());
        let pending = insert_search_parameters(
            self.tx,
            self.scope,
            self.package_id,
            rows,
            (&self.predecessors, &self.superseded),
        )?;
        self.newly_pending.extend(pending);
        Ok(())
    }

    fn terminology(&mut self, rows: &[NewTerminology]) -> Result<(), InstallError> {
        // A package every tenant shares is the same for all of them: what an install of it brings
        // is not added to it.
        if matches!(self.scope, Scope::Tenant(_)) && self.owner == 0 && self.existing {
            return Ok(());
        }
        self.note(rows.iter().map(|row| row.json.len()).sum());
        insert_terminology(self.tx, self.scope, self.package_id, rows)
    }

    fn expansions(&mut self, rows: &[NewExpansion]) -> Result<(), InstallError> {
        self.clear_expansions()?;
        self.note(rows.iter().map(|row| row.json.len()).sum());
        insert_expansions(
            self.tx,
            "value_set_expansion",
            &self.scope.cols(),
            &self.scope.vals(),
            self.package_id,
            rows,
        )
    }
}

/// How much JSON text one call of an install may carry before the connection it went over is
/// closed once the install is stored. A connection copies each statement into a buffer that it
/// keeps at the size of the largest it has sent, for as long as it lives, so a connection that
/// has stored a package of 100 MB in pieces of several megabytes keeps about 16 MB, which the
/// server would then hold for as long as it ran. A small install is not worth a new connection.
const RETIRE_AFTER_BYTES: usize = 1024 * 1024;

/// Close the connection of an install that was large (see [`RETIRE_AFTER_BYTES`]); the pool
/// opens another when it is next asked for one.
fn retire_if_swollen(connection: &mut PoolGuard<'_, crate::Inner>, heaviest: usize) {
    if heaviest > RETIRE_AFTER_BYTES {
        connection.discard();
    }
}

/// The most JSON text one statement carries. A package is thousands of rows and tens of
/// megabytes, and every round trip to the server costs the same however small the row, so rows
/// go in a statement at a time, as many as fit under this, and no more of them are copied into
/// a statement than that.
const INSERT_BYTES: usize = 8 * 1024 * 1024;

/// Split `rows` into runs whose `size` adds up to about [`INSERT_BYTES`]. A row larger than that
/// is a run of its own.
fn runs<T>(rows: &[T], size: impl Fn(&T) -> usize) -> Vec<&[T]> {
    runs_within(rows, INSERT_BYTES, size)
}

fn runs_within<T>(rows: &[T], limit: usize, size: impl Fn(&T) -> usize) -> Vec<&[T]> {
    let mut runs = Vec::new();
    let (mut start, mut held) = (0, 0);
    for (at, row) in rows.iter().enumerate() {
        let bytes = size(row);
        if at > start && held + bytes > limit {
            runs.push(&rows[start..at]);
            (start, held) = (at, 0);
        }
        held += bytes;
    }
    if start < rows.len() {
        runs.push(&rows[start..]);
    }
    runs
}

fn insert_structure_definitions(
    tx: &mut Transaction<'_>,
    scope: Scope,
    package_id: i64,
    definitions: &[NewStructureDefinition],
) -> Result<(), InstallError> {
    let insert = format!(
        "INSERT INTO structure_definitions \
         ({}package_id, url, type_name, kind, is_abstract, json) \
         SELECT {}$1, url, type_name, kind, is_abstract, json \
         FROM UNNEST($2::text[], $3::text[], $4::text[], $5::int4[], $6::text[]) \
              AS rows(url, type_name, kind, is_abstract, json)",
        scope.cols(),
        scope.vals()
    );
    for run in runs(definitions, |row| row.json.len() + row.url.len()) {
        let urls: Vec<&str> = run.iter().map(|row| row.url.as_str()).collect();
        let types: Vec<&str> = run.iter().map(|row| row.type_name.as_str()).collect();
        let kinds: Vec<&str> = run.iter().map(|row| row.kind.as_str()).collect();
        let flags: Vec<i32> = run.iter().map(|row| i32::from(row.is_abstract)).collect();
        let documents: Vec<&str> = run.iter().map(|row| row.json.as_str()).collect();
        tx.execute(
            &insert,
            &[&package_id, &urls, &types, &kinds, &flags, &documents],
        )
        .map_err(definite)?;
    }
    Ok(())
}

/// Store the search parameters of a package, and say which of them wait for a backfill. What the
/// rows already stored decide about each one (see [`plan_package_parameters`]) is read in one
/// query for all of them, not one per parameter. The rows of the `predecessors` packages are read as
/// the ones the package replaces, and those of the `superseded` packages, which an earlier install
/// replaced, are not read.
fn insert_search_parameters(
    tx: &mut Transaction<'_>,
    scope: Scope,
    package_id: i64,
    parameters: &[NewSearchParameter],
    packages: (&[i64], &[i64]),
) -> Result<Vec<PendingParam>, InstallError> {
    let plan = plan_search_parameters(tx, scope, package_id, parameters, packages)?;
    store_search_parameters(tx, scope, package_id, parameters, &plan.inserts)?;
    Ok(plan.newly_pending)
}

/// The first half of [`insert_search_parameters`]: decides about each parameter, and removes the
/// stored ones that yield to the package's.
fn plan_search_parameters(
    tx: &mut Transaction<'_>,
    scope: Scope,
    package_id: i64,
    parameters: &[NewSearchParameter],
    (predecessors, superseded): (&[i64], &[i64]),
) -> Result<PackageParameterPlan, InstallError> {
    if parameters.is_empty() {
        return Ok(PackageParameterPlan::default());
    }
    let bases: Vec<&str> = parameters.iter().map(|row| row.base.as_str()).collect();
    let codes: Vec<&str> = parameters.iter().map(|row| row.code.as_str()).collect();
    let stored = tx
        .query(
            &format!(
                "SELECT base, code, package_id, url, COALESCE(expression, ''), param_type, status, \
                        json \
                 FROM {} \
                 WHERE (base, code) IN (SELECT * FROM UNNEST($1::text[], $2::text[])) \
                   AND NOT (package_id = ANY($3))",
                overlay::parameters(scope, "p")
            ),
            &[&bases, &codes, &superseded],
        )
        .map_err(definite)?
        .iter()
        .map(|row| {
            let package_id: i64 = row.get(2);
            StoredParameterRow {
                base: row.get(0),
                code: row.get(1),
                row: InstalledParam {
                    package_id,
                    url: row.get(3),
                    expression: row.get(4),
                    param_type: row.get(5),
                    status: row.get(6),
                    json: row.get(7),
                    predecessor: predecessors.contains(&package_id),
                },
            }
        })
        .collect();
    let plan = plan_package_parameters(package_id, parameters, stored)?;
    for removal in &plan.removals {
        overlay::delete_parameters(
            tx,
            scope,
            removal.package_id,
            &removal.url,
            Some((&removal.base, &removal.code)),
        )?;
    }
    Ok(plan)
}

/// The second half of [`insert_search_parameters`]: stores the `inserts` among the parameters, each
/// a position in the list and the status to store it with.
fn store_search_parameters(
    tx: &mut Transaction<'_>,
    scope: Scope,
    package_id: i64,
    parameters: &[NewSearchParameter],
    inserts: &[(usize, ParamStatus)],
) -> Result<(), InstallError> {
    for run in runs(inserts, |(at, _)| {
        parameters[*at].json.len() + parameters[*at].url.len()
    }) {
        let rows: Vec<(&NewSearchParameter, ParamStatus)> = run
            .iter()
            .map(|(at, status)| (&parameters[*at], *status))
            .collect();
        insert_parameters(tx, ParameterTable::Own(scope), package_id, &rows)?;
    }
    Ok(())
}

/// What a package of this `name` and `version`, about to be stored, finds: the packages an earlier
/// install replaced and that are still stored (superseded), and the versions of the package that
/// the tenant has, in force, and older than `version` or ordering the same (a package of that exact
/// version is not among them: it was found before), which this one replaces (its predecessors).
fn replaced_by(
    tx: &mut Transaction<'_>,
    scope: Scope,
    name: &str,
    version: &str,
) -> Result<(Vec<i64>, Vec<i64>), InstallError> {
    let packages: Vec<StoredPackage> = tx
        .query(&sql_load_packages(scope), &[])
        .map_err(definite)?
        .iter()
        .map(|row| StoredPackage {
            id: row.get(0),
            name: row.get(1),
            version: row.get(2),
            fhir_version: row.get(3),
        })
        .collect();
    let superseded = superseded_package_ids(&packages);
    let predecessors = packages
        .iter()
        .filter(|package| {
            package.name == name
                && !superseded.contains(&package.id)
                && compare_versions(&package.version, version).is_le()
        })
        .map(|package| package.id)
        .collect();
    Ok((superseded, predecessors))
}

/// Remove packages that newer versions replaced from the tenant, with everything they hold:
/// definitions, search parameters, terminology, expansions, and the backfills that were queued for
/// them.
///
/// Every statement is limited to the tenant's own rows. A package that every tenant shares keeps
/// its definitions and terminology under the shared catalog (instance 0), which no tenant's
/// statement reaches, so the tenant gives up its link to it and the rows it has in place of shared
/// ones; [`drop_unlinked_shared`] removes the shared copy when no tenant has it.
fn delete_superseded(
    tx: &mut Transaction<'_>,
    scope: Scope,
    superseded: &[i64],
) -> Result<(), PersistError> {
    let and = scope.and();
    for statement in [
        format!("DELETE FROM search_parameters WHERE {and}package_id = ANY($1)"),
        format!(
            "DELETE FROM backfill_parameter WHERE {and}backfill_id IN \
             (SELECT id FROM index_backfills WHERE {and}package_id = ANY($1))"
        ),
        format!("DELETE FROM index_backfills WHERE {and}package_id = ANY($1)"),
        format!("DELETE FROM value_set_expansion WHERE {and}package_id = ANY($1)"),
    ] {
        tx.execute(&statement, &[&superseded]).map_err(definite)?;
    }
    if let Scope::Tenant(tenant) = scope {
        tx.execute(
            &format!(
                "DELETE FROM tenant_packages WHERE instance_id = {tenant} AND package_id = ANY($1)"
            ),
            &[&superseded],
        )
        .map_err(definite)?;
    }
    // The package's own rows go together with its row in the list of packages.
    let own = [
        format!("DELETE FROM structure_definitions WHERE {and}package_id = ANY($1)"),
        format!("DELETE FROM terminology WHERE {and}package_id = ANY($1)"),
        format!("DELETE FROM packages WHERE {and}id = ANY($1)"),
    ];
    match scope {
        Scope::Classic => {
            for statement in &own {
                tx.execute(statement, &[&superseded]).map_err(definite)?;
            }
        }
        Scope::Tenant(_) => {
            // A link of another tenant that still names the package stops the removal of its row
            // with a foreign key violation. This crate never makes such a link (a tenant's own
            // package is linked by that tenant alone) but the database permits it, and a tenant
            // cannot see through its row policy whether there is one. Then the package's own rows
            // stay, which that tenant reads through its link, and only they: the statements above
            // are not undone, so this tenant has given up its link and what it held per tenant.
            // Nothing removes the rows left once the other tenant gives the package up, since no
            // statement of a tenant reaches another tenant's rows.
            let mut attempt = tx.savepoint("drop_superseded").map_err(definite)?;
            let mut kept = false;
            for statement in &own {
                match attempt.execute(statement, &[&superseded]) {
                    Ok(_) => {}
                    Err(err)
                        if err.code()
                            == Some(&postgres::error::SqlState::FOREIGN_KEY_VIOLATION) =>
                    {
                        kept = true;
                        break;
                    }
                    Err(err) => return Err(definite(err)),
                }
            }
            if !kept {
                attempt.commit().map_err(definite)?;
            }
        }
    }
    Ok(())
}

/// Remove from the catalog every tenant shares the packages in `candidates`, which this tenant
/// has just given up, unless another tenant still has them. This tenant cannot see the others'
/// links (its row policy hides them), so each package goes in a savepoint of its own and the
/// foreign key from a link to the package says whether anyone still has it: then that one is
/// undone. The last tenant to give a package up removes it.
///
/// A tenant that is being given the package links it before it reads anything else of it
/// ([`PostgresPersistence::activate_shared`]), and the row is locked here before anything is
/// removed, so the two cannot interleave: whichever comes second waits, and finds the other's
/// outcome (a link to a package that was removed fails, and the tenant is given the package
/// again from a copy built anew).
pub(crate) fn drop_unlinked_shared(
    tx: &mut Transaction<'_>,
    candidates: &[i64],
) -> Result<(), PersistError> {
    if candidates.is_empty() {
        return Ok(());
    }
    // Only this transaction may write the shared catalog, and only from here on.
    tx.batch_execute("SET LOCAL refhir.shared_writer = 'on'")
        .map_err(definite)?;
    for package_id in candidates {
        let mut attempt = tx.savepoint("drop_shared").map_err(definite)?;
        match drop_shared_package(&mut attempt, *package_id) {
            Ok(()) => attempt.commit().map_err(definite)?,
            Err(err) if err.code() == Some(&postgres::error::SqlState::FOREIGN_KEY_VIOLATION) => {}
            Err(err) => return Err(definite(err)),
        }
    }
    Ok(())
}

/// Remove a package from the catalog every tenant shares, with everything it holds there. Fails
/// with a foreign key violation while a tenant has it.
fn drop_shared_package(tx: &mut Transaction<'_>, package_id: i64) -> Result<(), postgres::Error> {
    let held = tx.query_opt(
        "SELECT 1 FROM packages WHERE instance_id = 0 AND id = $1 FOR UPDATE",
        &[&package_id],
    )?;
    if held.is_none() {
        return Ok(());
    }
    for statement in [
        "DELETE FROM base_search_parameters WHERE package_id = $1",
        "DELETE FROM base_expansions WHERE package_id = $1",
        "DELETE FROM structure_definitions WHERE instance_id = 0 AND package_id = $1",
        "DELETE FROM terminology WHERE instance_id = 0 AND package_id = $1",
        "DELETE FROM packages WHERE instance_id = 0 AND id = $1",
    ] {
        tx.execute(statement, &[&package_id])?;
    }
    Ok(())
}

/// Where a run of search parameters goes: a tenant's (or a classic database's) own table, or the
/// shared catalog's, which keeps each row's place in the
/// package (`ord`, counting from `first_ord`) since a package may define one parameter twice.
enum ParameterTable {
    Own(Scope),
    Catalog { first_ord: i64 },
}

/// Inserts a run of search parameters, each with the status to store it with, as one statement.
fn insert_parameters(
    tx: &mut Transaction<'_>,
    table: ParameterTable,
    package_id: i64,
    rows: &[(&NewSearchParameter, ParamStatus)],
) -> Result<(), PersistError> {
    let urls: Vec<&str> = rows.iter().map(|(row, _)| row.url.as_str()).collect();
    let bases: Vec<&str> = rows.iter().map(|(row, _)| row.base.as_str()).collect();
    let codes: Vec<&str> = rows.iter().map(|(row, _)| row.code.as_str()).collect();
    let types: Vec<&str> = rows
        .iter()
        .map(|(row, _)| row.param_type.as_str())
        .collect();
    let expressions: Vec<Option<&str>> = rows
        .iter()
        .map(|(row, _)| row.expression.as_deref())
        .collect();
    let statuses: Vec<&str> = rows.iter().map(|(_, status)| status.as_str()).collect();
    let documents: Vec<&str> = rows.iter().map(|(row, _)| row.json.as_str()).collect();
    match table {
        ParameterTable::Own(scope) => tx.execute(
            &format!(
                "INSERT INTO search_parameters \
                 ({}package_id, url, base, code, param_type, expression, status, json) \
                 SELECT {}$1, url, base, code, param_type, expression, status, json \
                 FROM UNNEST($2::text[], $3::text[], $4::text[], $5::text[], $6::text[], \
                             $7::text[], $8::text[]) \
                      AS rows(url, base, code, param_type, expression, status, json)",
                scope.cols(),
                scope.vals()
            ),
            &[
                &package_id,
                &urls,
                &bases,
                &codes,
                &types,
                &expressions,
                &statuses,
                &documents,
            ],
        ),
        ParameterTable::Catalog { first_ord } => tx.execute(
            "INSERT INTO base_search_parameters \
             (package_id, ord, url, base, code, param_type, expression, status, json) \
             SELECT $1, $2::bigint + n, url, base, code, param_type, expression, status, json \
             FROM UNNEST($3::text[], $4::text[], $5::text[], $6::text[], $7::text[], \
                         $8::text[], $9::text[]) \
                  WITH ORDINALITY AS rows(url, base, code, param_type, expression, \
                                          status, json, n)",
            &[
                &package_id,
                &first_ord,
                &urls,
                &bases,
                &codes,
                &types,
                &expressions,
                &statuses,
                &documents,
            ],
        ),
    }
    .map_err(definite)?;
    Ok(())
}

fn insert_terminology(
    tx: &mut Transaction<'_>,
    scope: Scope,
    package_id: i64,
    rows: &[NewTerminology],
) -> Result<(), InstallError> {
    for run in runs(rows, |row| row.json.len() + row.url.len()) {
        let types: Vec<&str> = run.iter().map(|row| row.resource_type.as_str()).collect();
        let urls: Vec<&str> = run.iter().map(|row| row.url.as_str()).collect();
        let documents: Vec<&str> = run.iter().map(|row| row.json.as_str()).collect();
        // The first of two rows for one URL stays, as it did when they went in one at a time.
        tx.execute(
            &format!(
                "INSERT INTO terminology ({}package_id, resource_type, url, json) \
                 SELECT {}$1, resource_type, url, json \
                 FROM UNNEST($2::text[], $3::text[], $4::text[]) AS rows(resource_type, url, json) \
                 ON CONFLICT {} DO NOTHING",
                scope.cols(),
                scope.vals(),
                scope.conflict("package_id, url")
            ),
            &[&package_id, &types, &urls, &documents],
        )
        .map_err(definite)?;
    }
    Ok(())
}

/// Inserts expansions into `table`, with `cols` and `vals` (a tenant's `instance_id, ` and its id, or
/// nothing for a table that has no tenant column) in front of the package id.
fn insert_expansions(
    tx: &mut Transaction<'_>,
    table: &str,
    cols: &str,
    vals: &str,
    package_id: i64,
    rows: &[NewExpansion],
) -> Result<(), InstallError> {
    for run in runs(rows, |row| row.json.len() + row.url.len()) {
        let urls: Vec<&str> = run.iter().map(|row| row.url.as_str()).collect();
        let documents: Vec<&str> = run.iter().map(|row| row.json.as_str()).collect();
        tx.execute(
            &format!(
                "INSERT INTO {table} ({cols}package_id, url, json) \
                 SELECT {vals}$1, url, json FROM UNNEST($2::text[], $3::text[]) AS rows(url, json)"
            ),
            &[&package_id, &urls, &documents],
        )
        .map_err(definite)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::runs_within;

    #[test]
    fn rows_go_in_runs_that_stay_under_the_limit_except_for_one_row_that_is_larger() {
        let sizes = [4usize, 4, 4, 30, 1, 1, 9, 2];
        let runs = runs_within(&sizes, 10, |size| *size);
        let shape: Vec<&[usize]> = runs.to_vec();
        assert_eq!(
            shape,
            [
                &[4, 4][..],
                &[4][..],
                &[30][..],
                &[1, 1][..],
                &[9][..],
                &[2][..]
            ]
        );
        // Nothing is dropped or reordered, whatever the limit.
        for limit in [1, 3, 10, 1000] {
            let joined: Vec<usize> = runs_within(&sizes, limit, |size| *size).concat();
            assert_eq!(joined, sizes);
        }
        assert!(runs_within::<usize>(&[], 10, |size| *size).is_empty());
    }
}
