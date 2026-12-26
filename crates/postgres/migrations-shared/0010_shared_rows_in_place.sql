-- Version 10: of a package that tenants share, a tenant keeps only what differs from the shared copy.
--
-- Before, a tenant that was given a shared package got a copy of its search parameters and value
-- set expansions, about 12 MB for the packages of R4, nearly all of it the same for every tenant.
-- Now a tenant reads `base_search_parameters` and `base_expansions` in place, and a row of its own
-- in `search_parameters` or `value_set_expansion` takes the place of the shared one with its key.
--
--   * `removed`: the tenant does not have the shared row with this key.
--   * `tenant_packages.waiting`: the resource types whose shared search parameters the tenant has
--     not indexed yet. A shared parameter that the package gives as `pending` is `pending` for the
--     tenant while its type is listed, and `ready` once it is not.
--   * `index_backfills.covers_shared`: the job indexes the shared parameters of its type, which
--     `backfill_parameter` then does not list.
--
-- What tenants already hold is compared with the shared copies, and what is the same goes. The
-- rows that stay are set aside while the tables are emptied, so that the space is given back to
-- the disk now, and not after a `VACUUM FULL`.
--
-- FROZEN once released, like the migrations before it.

ALTER TABLE tenant_packages ADD COLUMN waiting TEXT[] NOT NULL DEFAULT '{}';
ALTER TABLE search_parameters ADD COLUMN removed BOOLEAN NOT NULL DEFAULT false;
ALTER TABLE value_set_expansion ADD COLUMN removed BOOLEAN NOT NULL DEFAULT false;
ALTER TABLE index_backfills ADD COLUMN covers_shared BOOLEAN NOT NULL DEFAULT false;

CREATE TEMP TABLE kept_parameters (LIKE search_parameters) ON COMMIT DROP;
CREATE TEMP TABLE kept_expansions (LIKE value_set_expansion) ON COMMIT DROP;
CREATE TEMP TABLE kept_snapshots (LIKE backfill_parameter) ON COMMIT DROP;
CREATE TEMP TABLE shared_parameters ON COMMIT DROP AS
    SELECT *, 0::bigint AS definitions FROM base_search_parameters WITH NO DATA;

DO $migrate$
DECLARE
    tenant integer;
BEGIN
    -- The shared rows, read as the catalog that tenants share. A key that a package defines twice
    -- is always the tenant's own row, which says which definition it has.
    PERFORM set_config('refhir.tenant', '0', true);
    INSERT INTO shared_parameters
        SELECT *, count(*) OVER (PARTITION BY package_id, url, base) FROM base_search_parameters;
    CREATE INDEX ON shared_parameters (package_id, url, base);
    ANALYZE shared_parameters;

    FOR tenant IN SELECT id FROM refhir_tenants WHERE id > 0 ORDER BY id LOOP
        PERFORM set_config('refhir.tenant', tenant::text, true);

        INSERT INTO kept_parameters
        SELECT own.* FROM search_parameters own
        WHERE own.instance_id = tenant AND NOT EXISTS (
            SELECT 1 FROM tenant_packages link
            JOIN shared_parameters shared ON shared.package_id = link.package_id
            WHERE link.instance_id = tenant AND link.owner = 0
              AND shared.package_id = own.package_id AND shared.url = own.url
              AND shared.base = own.base AND shared.definitions = 1
              AND own.status = CASE shared.status WHEN 'pending' THEN 'ready' ELSE shared.status END
              AND own.code = shared.code AND own.param_type = shared.param_type
              AND own.expression IS NOT DISTINCT FROM shared.expression
              AND own.json = shared.json);
        INSERT INTO kept_parameters
            (instance_id, package_id, url, base, code, param_type, status, json, removed)
        SELECT DISTINCT ON (shared.package_id, shared.url, shared.base)
            tenant, shared.package_id, shared.url, shared.base, shared.code, shared.param_type,
            'ready', '', true
        FROM tenant_packages link
        JOIN shared_parameters shared ON shared.package_id = link.package_id
        WHERE link.instance_id = tenant AND link.owner = 0 AND NOT EXISTS (
            SELECT 1 FROM search_parameters own
            WHERE own.instance_id = tenant AND own.package_id = shared.package_id
              AND own.url = shared.url AND own.base = shared.base);

        INSERT INTO kept_expansions
        SELECT own.* FROM value_set_expansion own
        WHERE own.instance_id = tenant AND NOT EXISTS (
            SELECT 1 FROM tenant_packages link
            JOIN base_expansions shared ON shared.package_id = link.package_id
            WHERE link.instance_id = tenant AND link.owner = 0
              AND shared.package_id = own.package_id AND shared.url = own.url
              AND shared.json = own.json);
        INSERT INTO kept_expansions (instance_id, package_id, url, json, removed)
        SELECT tenant, shared.package_id, shared.url, '', true
        FROM tenant_packages link
        JOIN base_expansions shared ON shared.package_id = link.package_id
        WHERE link.instance_id = tenant AND link.owner = 0 AND NOT EXISTS (
            SELECT 1 FROM value_set_expansion own
            WHERE own.instance_id = tenant AND own.package_id = shared.package_id
              AND own.url = shared.url);

        -- What a finished job indexed is not read again.
        INSERT INTO kept_snapshots
        SELECT listed.* FROM backfill_parameter listed
        JOIN index_backfills job
          ON job.instance_id = tenant AND job.id = listed.backfill_id AND job.done = 0
        WHERE listed.instance_id = tenant;
    END LOOP;

    TRUNCATE search_parameters, value_set_expansion, backfill_parameter;

    FOR tenant IN SELECT id FROM refhir_tenants WHERE id > 0 ORDER BY id LOOP
        PERFORM set_config('refhir.tenant', tenant::text, true);
        INSERT INTO search_parameters SELECT * FROM kept_parameters WHERE instance_id = tenant;
        INSERT INTO value_set_expansion SELECT * FROM kept_expansions WHERE instance_id = tenant;
        INSERT INTO backfill_parameter SELECT * FROM kept_snapshots WHERE instance_id = tenant;
    END LOOP;
    PERFORM set_config('refhir.tenant', '', true);
END
$migrate$;
