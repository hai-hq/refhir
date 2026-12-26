//! What a tenant has of the packages it shares with other tenants.
//!
//! The search parameters and value set expansions of a shared package are stored once, in
//! `base_search_parameters` and `base_expansions`, and every tenant that has the package reads them
//! there. A tenant stores a row of its own, in `search_parameters` or `value_set_expansion`, only
//! where it differs, and that row takes the place of the shared one with the same key:
//!
//! - a row with `removed` says that the tenant does not have the shared row;
//! - any other row is what the tenant has in its place.
//!
//! A search parameter's status follows the tenant's own indexing, and a new tenant indexes them
//! all. That is not a difference in each row: `tenant_packages.waiting` lists the resource types
//! whose shared parameters the tenant has yet to index. A parameter that the package gives as
//! `pending` is `pending` while its type is listed and `ready` once it is not.
//!
//! A key that a package defines twice is always a row of the tenant's own, since the key alone does
//! not say which definition the tenant has.
//!
//! The rows of a package that is the tenant's own are all in the tenant's tables, as every row is in
//! a database without tenants, so what is here gives those the statement they always had.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use postgres::Transaction;
use refhir_persistence::{NewSearchParameter, PackageParameterPlan, ParamStatus, PersistError};

use crate::definite;
use crate::scope::Scope;

/// The status of the shared parameter `b` for a tenant whose link to the package is `t`.
const SHARED_STATUS: &str = "CASE WHEN b.status = 'pending' AND b.base <> ALL (t.waiting) \
                             THEN 'ready' ELSE b.status END";

/// For a `FROM`: the search parameters of `scope`, known as `alias`. A tenant's have three columns
/// more: `seq`, the place of the package in the tenant's list (NULL for a package it does not
/// have); `shared`, whether the row is the shared one; and `waiting`, whether it is a shared one
/// that waits for its index.
pub(crate) fn parameters(scope: Scope, alias: &str) -> String {
    let Scope::Tenant(id) = scope else {
        return format!("search_parameters {alias}");
    };
    format!(
        "(SELECT s.package_id, s.url, s.base, s.code, s.param_type, s.expression, s.status, \
                 s.json, t.seq, false AS shared, false AS waiting \
          FROM search_parameters s \
          LEFT JOIN tenant_packages t ON t.instance_id = {id} AND t.package_id = s.package_id \
          WHERE s.instance_id = {id} AND NOT s.removed \
          UNION ALL \
          SELECT b.package_id, b.url, b.base, b.code, b.param_type, b.expression, \
                 {SHARED_STATUS}, b.json, t.seq, true, \
                 b.status = 'pending' AND b.base = ANY (t.waiting) \
          FROM tenant_packages t JOIN base_search_parameters b ON b.package_id = t.package_id \
          WHERE t.instance_id = {id} AND t.owner = 0 AND NOT EXISTS ( \
              SELECT 1 FROM search_parameters o \
              WHERE o.instance_id = {id} AND o.package_id = b.package_id \
                AND o.url = b.url AND o.base = b.base)) {alias}"
    )
}

/// For a `FROM`: the value set expansions of `scope`, known as `alias`. A tenant's have `seq` as
/// well, as in [`parameters`].
pub(crate) fn expansions(scope: Scope, alias: &str) -> String {
    let Scope::Tenant(id) = scope else {
        return format!("value_set_expansion {alias}");
    };
    format!(
        "(SELECT s.package_id, s.url, s.json, t.seq FROM value_set_expansion s \
          LEFT JOIN tenant_packages t ON t.instance_id = {id} AND t.package_id = s.package_id \
          WHERE s.instance_id = {id} AND NOT s.removed \
          UNION ALL \
          SELECT b.package_id, b.url, b.json, t.seq \
          FROM tenant_packages t JOIN base_expansions b ON b.package_id = t.package_id \
          WHERE t.instance_id = {id} AND t.owner = 0 AND NOT EXISTS ( \
              SELECT 1 FROM value_set_expansion o \
              WHERE o.instance_id = {id} AND o.package_id = b.package_id \
                AND o.url = b.url)) {alias}"
    )
}

/// Records what the tenant has of a shared package it was just given: `plan` is what installing
/// `parameters`, the package's search parameters in the package's order, came to for this tenant.
/// Stores nothing for a tenant that has them all as the package gives them.
pub(crate) fn give_parameters(
    tx: &mut Transaction<'_>,
    tenant: i32,
    package_id: i64,
    parameters: &[NewSearchParameter],
    plan: &PackageParameterPlan,
) -> Result<Vec<(usize, ParamStatus)>, PersistError> {
    let planned: HashMap<usize, ParamStatus> = plan.inserts.iter().copied().collect();
    let key = |param: &NewSearchParameter| (param.url.clone(), param.base.clone());
    let mut definitions: HashMap<(String, String), usize> = HashMap::new();
    for param in parameters {
        *definitions.entry(key(param)).or_default() += 1;
    }
    // The types whose parameters all wait. One with some that wait and some that do not (the older
    // version of the package indexed those) is not listed, and the ones that wait are own rows.
    let mut waits: BTreeSet<&str> = BTreeSet::new();
    let mut indexed: BTreeSet<&str> = BTreeSet::new();
    for (at, param) in parameters.iter().enumerate() {
        if param.status != ParamStatus::Pending || definitions[&key(param)] > 1 {
            continue;
        }
        match planned.get(&at) {
            Some(ParamStatus::Pending) => waits.insert(&param.base),
            Some(_) => indexed.insert(&param.base),
            None => false,
        };
    }
    let waiting: Vec<&str> = waits.difference(&indexed).copied().collect();

    let mut own: Vec<(usize, ParamStatus)> = Vec::new();
    let mut kept: BTreeMap<(String, String), bool> = BTreeMap::new();
    for (at, param) in parameters.iter().enumerate() {
        let status = planned.get(&at).copied();
        *kept.entry(key(param)).or_default() |= status.is_some();
        let shared = match param.status {
            _ if definitions[&key(param)] > 1 => None,
            ParamStatus::Pending if waiting.binary_search(&param.base.as_str()).is_err() => {
                Some(ParamStatus::Ready)
            }
            status => Some(status),
        };
        if let Some(status) = status.filter(|_| status != shared) {
            own.push((at, status));
        }
    }
    if !waiting.is_empty() {
        tx.execute(
            &format!(
                "UPDATE tenant_packages SET waiting = $2 \
                 WHERE instance_id = {tenant} AND package_id = $1"
            ),
            &[&package_id, &waiting],
        )
        .map_err(definite)?;
    }
    let (urls, bases): (Vec<&str>, Vec<&str>) = kept
        .iter()
        .filter(|(_, kept)| !**kept)
        .map(|((url, base), _)| (url.as_str(), base.as_str()))
        .unzip();
    if !urls.is_empty() {
        remove_parameters(
            tx,
            tenant,
            package_id,
            "(b.url, b.base) IN (SELECT * FROM UNNEST($2::text[], $3::text[]))",
            &[&package_id, &urls, &bases],
        )?;
    }
    Ok(own)
}

/// Records that the tenant does not have the shared parameters `b` of package `$1` that meet
/// `condition`, except where it has a row of its own.
fn remove_parameters(
    tx: &mut Transaction<'_>,
    tenant: i32,
    package_id: i64,
    condition: &str,
    values: &[&(dyn postgres::types::ToSql + Sync)],
) -> Result<(), PersistError> {
    debug_assert!(package_id != 0);
    tx.execute(
        &format!(
            "INSERT INTO search_parameters \
             (instance_id, package_id, url, base, code, param_type, status, json, removed) \
             SELECT DISTINCT ON (b.url, b.base) {tenant}, b.package_id, b.url, b.base, b.code, \
                    b.param_type, 'ready', '', true \
             FROM tenant_packages t JOIN base_search_parameters b ON b.package_id = t.package_id \
             WHERE t.instance_id = {tenant} AND t.owner = 0 AND b.package_id = $1 AND {condition} \
             ON CONFLICT DO NOTHING"
        ),
        values,
    )
    .map_err(definite)?;
    Ok(())
}

/// Removes search parameters of a package: the ones of `url`, and of `(base, code)` only when that
/// is given.
pub(crate) fn delete_parameters(
    tx: &mut Transaction<'_>,
    scope: Scope,
    package_id: i64,
    url: &str,
    only: Option<(&str, &str)>,
) -> Result<(), PersistError> {
    let mut values: Vec<&(dyn postgres::types::ToSql + Sync)> = vec![&package_id, &url];
    let condition = |table: &str| match only {
        Some(_) => format!("{table}url = $2 AND {table}base = $3 AND {table}code = $4"),
        None => format!("{table}url = $2"),
    };
    let (own, shared) = (condition(""), condition("b."));
    if let Some((base, code)) = &only {
        values.push(base);
        values.push(code);
    }
    tx.execute(
        &format!(
            "DELETE FROM search_parameters WHERE {}package_id = $1 AND {own}",
            scope.and()
        ),
        &values,
    )
    .map_err(definite)?;
    match scope {
        Scope::Classic => Ok(()),
        Scope::Tenant(tenant) => remove_parameters(tx, tenant, package_id, &shared, &values),
    }
}

/// Gives the tenant a row of its own for a shared search parameter, as it has it, so that a
/// statement on the tenant's rows can change it. Does nothing where it has one, or has removed it,
/// or the package is not a shared one.
pub(crate) fn own_parameter(
    tx: &mut Transaction<'_>,
    scope: Scope,
    package_id: i64,
    url: &str,
    base: &str,
) -> Result<(), PersistError> {
    let Scope::Tenant(tenant) = scope else {
        return Ok(());
    };
    tx.execute(
        &format!(
            "INSERT INTO search_parameters \
             (instance_id, package_id, url, base, code, param_type, expression, status, json) \
             SELECT {tenant}, package_id, url, base, code, param_type, expression, status, json \
             FROM {} WHERE shared AND package_id = $1 AND url = $2 AND base = $3 \
             ON CONFLICT DO NOTHING",
            parameters(scope, "p")
        ),
        &[&package_id, &url, &base],
    )
    .map_err(definite)?;
    Ok(())
}

/// Removes the tenant's own search parameters that say what the shared ones say, in `packages`.
pub(crate) fn drop_same_parameters(
    tx: &mut Transaction<'_>,
    tenant: i32,
    packages: &[i64],
) -> Result<(), PersistError> {
    tx.execute(
        &format!(
            "DELETE FROM search_parameters s USING tenant_packages t, base_search_parameters b \
             WHERE s.instance_id = {tenant} AND s.package_id = ANY ($1) AND NOT s.removed \
               AND t.instance_id = {tenant} AND t.package_id = s.package_id AND t.owner = 0 \
               AND b.package_id = s.package_id AND b.url = s.url AND b.base = s.base \
               AND s.status = {SHARED_STATUS} AND s.code = b.code \
               AND s.param_type = b.param_type AND s.expression IS NOT DISTINCT FROM b.expression \
               AND s.json = b.json AND NOT EXISTS ( \
                   SELECT 1 FROM base_search_parameters twice \
                   WHERE twice.package_id = b.package_id AND twice.url = b.url \
                     AND twice.base = b.base AND twice.ord <> b.ord)"
        ),
        &[&packages],
    )
    .map_err(definite)?;
    Ok(())
}

/// The search parameters that backfill jobs indexed are ready. A job is (id, package id, type), and
/// covers the parameters of its package and type that waited when it was made: the shared ones when
/// it says so, and those of the tenant's own that it lists. A job that says neither covers
/// every one that waits.
pub(crate) fn finish_jobs(
    tx: &mut Transaction<'_>,
    tenant: i32,
    jobs: &[(i64, i64, &str)],
) -> Result<(), PersistError> {
    let ids: Vec<i64> = jobs.iter().map(|job| job.0).collect();
    let packages: Vec<i64> = jobs.iter().map(|job| job.1).collect();
    let bases: Vec<&str> = jobs.iter().map(|job| job.2).collect();
    let listed = format!(
        "SELECT 1 FROM backfill_parameter l \
         WHERE l.instance_id = {tenant} AND l.backfill_id = job.id"
    );
    let done = format!(
        "WITH job AS (SELECT given.id, given.package_id, given.base, \
             COALESCE(held.covers_shared, false) AS covers_shared \
         FROM UNNEST($1::bigint[], $2::bigint[], $3::text[]) AS given(id, package_id, base) \
         LEFT JOIN index_backfills held ON held.instance_id = {tenant} AND held.id = given.id)"
    );
    // A type leaves the list as a whole, so a shared parameter of it that no job covers becomes a
    // row of the tenant's own, which still waits.
    tx.execute(
        &format!(
            "{done} INSERT INTO search_parameters \
             (instance_id, package_id, url, base, code, param_type, expression, status, json) \
             SELECT {tenant}, package_id, url, base, code, param_type, expression, status, json \
             FROM {} WHERE p.waiting \
               AND (p.package_id, p.base) IN (SELECT package_id, base FROM job) \
               AND NOT EXISTS (SELECT 1 FROM job \
                   WHERE job.package_id = p.package_id AND job.base = p.base \
                     AND (job.covers_shared OR NOT EXISTS ({listed}) \
                          OR EXISTS ({listed} AND l.url = p.url)))",
            parameters(Scope::Tenant(tenant), "p")
        ),
        &[&ids, &packages, &bases],
    )
    .map_err(definite)?;
    tx.execute(
        &format!(
            "UPDATE tenant_packages t SET waiting = ARRAY( \
                 SELECT held.base FROM UNNEST(t.waiting) WITH ORDINALITY AS held(base, n) \
                 WHERE (t.package_id, held.base) NOT IN ( \
                     SELECT * FROM UNNEST($1::bigint[], $2::text[])) \
                 ORDER BY held.n) \
             WHERE t.instance_id = {tenant} AND t.package_id = ANY ($1) AND t.waiting && $2"
        ),
        &[&packages, &bases],
    )
    .map_err(definite)?;
    tx.execute(
        &format!(
            "{done} UPDATE search_parameters s SET status = 'ready' \
             WHERE s.instance_id = {tenant} AND s.status = 'pending' \
               AND EXISTS (SELECT 1 FROM job \
                   WHERE job.package_id = s.package_id AND job.base = s.base \
                     AND (EXISTS ({listed} AND l.url = s.url) \
                          OR (NOT job.covers_shared AND NOT EXISTS ({listed}))))"
        ),
        &[&ids, &packages, &bases],
    )
    .map_err(definite)?;
    drop_same_parameters(tx, tenant, &packages)
}

/// Whether a backfill job for `tablet` of package `$1` covers shared parameters, as an expression.
pub(crate) fn covers_shared(tenant: i32, tablet: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM tenant_packages t \
                 WHERE t.instance_id = {tenant} AND t.package_id = $1 AND t.owner = 0 \
                   AND {tablet} = ANY (t.waiting))"
    )
}

/// Stores `json` as the tenant's expansion of a value set, or removes the expansion.
pub(crate) fn change_expansion(
    tx: &mut Transaction<'_>,
    tenant: i32,
    package_id: i64,
    url: &str,
    json: Option<&str>,
) -> Result<(), PersistError> {
    match json {
        Some(json) => tx.execute(
            &format!(
                "INSERT INTO value_set_expansion (instance_id, package_id, url, json) \
                 VALUES ({tenant}, $1, $2, $3) \
                 ON CONFLICT (instance_id, package_id, url) \
                 DO UPDATE SET json = excluded.json, removed = false"
            ),
            &[&package_id, &url, &json],
        ),
        None => tx.execute(
            &format!(
                "DELETE FROM value_set_expansion \
                 WHERE instance_id = {tenant} AND package_id = $1 AND url = $2"
            ),
            &[&package_id, &url],
        ),
    }
    .map_err(definite)?;
    if json.is_none() {
        tx.execute(
            &format!(
                "{} AND b.url = $2 ON CONFLICT DO NOTHING",
                remove_expansions(tenant)
            ),
            &[&package_id, &url],
        )
        .map_err(definite)?;
    }
    Ok(())
}

/// The start of a statement that records that the tenant does not have the shared expansions `b`
/// of package `$1`.
fn remove_expansions(tenant: i32) -> String {
    format!(
        "INSERT INTO value_set_expansion (instance_id, package_id, url, json, removed) \
         SELECT {tenant}, b.package_id, b.url, '', true \
         FROM tenant_packages t JOIN base_expansions b ON b.package_id = t.package_id \
         WHERE t.instance_id = {tenant} AND t.owner = 0 AND b.package_id = $1"
    )
}

/// After the tenant's own expansions of a package were replaced as a whole: the ones it holds now
/// are all it has of the package, so a shared one with no row of its own is removed.
pub(crate) fn only_own_expansions(
    tx: &mut Transaction<'_>,
    tenant: i32,
    package_id: i64,
) -> Result<(), PersistError> {
    tx.execute(
        &format!("{} ON CONFLICT DO NOTHING", remove_expansions(tenant)),
        &[&package_id],
    )
    .map_err(definite)?;
    drop_same_expansions(tx, tenant, &[package_id])
}

/// Removes the tenant's own expansions that are the same as the shared ones, in `packages`.
pub(crate) fn drop_same_expansions(
    tx: &mut Transaction<'_>,
    tenant: i32,
    packages: &[i64],
) -> Result<(), PersistError> {
    tx.execute(
        &format!(
            "DELETE FROM value_set_expansion s USING tenant_packages t, base_expansions b \
             WHERE s.instance_id = {tenant} AND s.package_id = ANY ($1) AND NOT s.removed \
               AND t.instance_id = {tenant} AND t.package_id = s.package_id AND t.owner = 0 \
               AND b.package_id = s.package_id AND b.url = s.url AND b.json = s.json"
        ),
        &[&packages],
    )
    .map_err(definite)?;
    Ok(())
}
