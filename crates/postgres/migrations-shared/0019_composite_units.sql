-- Version 19: a composite index of a token and a quantity holds a range of quantities by where it
-- starts and by where it ends, and holds each value a second time under the token and its unit. The
-- same change as version 13 of the SQLite schema (see
-- `crates/sqlite/migrations/0013_composite_units.sql`), made for each tenant in turn: each
-- `composite` parameter that the tenant has indexed, of a type it has a document of, goes back to
-- `pending`, and a backfill is queued for the type.
--
-- Version 18 queued no backfill, so each `quantity` parameter goes back to `pending` here too, for
-- the change of version 12 of the classic schema.
--
-- A shared parameter gets a `pending` row of the tenant's own, as in version 16, which goes when its
-- backfill is done.
--
-- FROZEN once released: add a new numbered migration instead of editing this file.

DO $migrate$
DECLARE
    tenant integer;
BEGIN
    FOR tenant IN SELECT id FROM refhir_tenants WHERE id > 0 ORDER BY id LOOP
        PERFORM set_config('refhir.tenant', tenant::text, true);

        -- One that `covers_shared` indexes the shared parameters of its type, which have no row here.
        UPDATE index_backfills
        SET cursor_id = NULL,
            watermark_ts = (SELECT COALESCE(MAX(ts), 0) FROM documents WHERE instance_id = tenant)
        WHERE instance_id = tenant AND done = 0 AND (covers_shared OR EXISTS (
            SELECT 1 FROM search_parameters p
            WHERE p.instance_id = tenant AND p.package_id = index_backfills.package_id
              AND p.base = index_backfills.tablet
              AND p.param_type IN ('composite', 'quantity') AND p.status = 'pending'));

        UPDATE search_parameters SET status = 'reindexing'
        WHERE instance_id = tenant AND param_type IN ('composite', 'quantity') AND status = 'ready'
          AND NOT removed
          AND EXISTS (
              SELECT 1 FROM documents d
              WHERE d.instance_id = tenant
                AND d.table_id = convert_to(search_parameters.base, 'UTF8'));

        INSERT INTO search_parameters
            (instance_id, package_id, url, base, code, param_type, expression, status, json)
        SELECT tenant, b.package_id, b.url, b.base, b.code, b.param_type, b.expression,
            'reindexing', b.json
        FROM tenant_packages t
        JOIN base_search_parameters b ON b.package_id = t.package_id
        WHERE t.instance_id = tenant AND t.owner = 0
          AND b.param_type IN ('composite', 'quantity')
          AND (b.status = 'ready' OR (b.status = 'pending' AND b.base <> ALL (t.waiting)))
          AND NOT EXISTS (
              SELECT 1 FROM search_parameters own
              WHERE own.instance_id = tenant AND own.package_id = b.package_id
                AND own.url = b.url AND own.base = b.base)
          AND EXISTS (
              SELECT 1 FROM documents d
              WHERE d.instance_id = tenant AND d.table_id = convert_to(b.base, 'UTF8'));

        INSERT INTO index_backfills
            (instance_id, package_id, watermark_ts, tablet, cursor_id, done, claimed_epoch)
        SELECT DISTINCT tenant, package_id,
            (SELECT COALESCE(MAX(ts), 0) FROM documents WHERE instance_id = tenant),
            base, NULL::text, 0, -1::bigint
        FROM search_parameters
        WHERE instance_id = tenant AND status = 'reindexing'
        ORDER BY package_id, base;

        INSERT INTO backfill_parameter (instance_id, backfill_id, url)
        SELECT tenant, b.id, p.url
        FROM index_backfills b
        JOIN search_parameters p
            ON p.instance_id = b.instance_id AND p.package_id = b.package_id
            AND p.base = b.tablet AND p.status = 'reindexing'
        WHERE b.instance_id = tenant AND b.claimed_epoch = -1;

        UPDATE search_parameters SET status = 'pending'
        WHERE instance_id = tenant AND status = 'reindexing';
        UPDATE index_backfills SET claimed_epoch = NULL
        WHERE instance_id = tenant AND claimed_epoch = -1;
    END LOOP;
    PERFORM set_config('refhir.tenant', '', true);
END
$migrate$;
