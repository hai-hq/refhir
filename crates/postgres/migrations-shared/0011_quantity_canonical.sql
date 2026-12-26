-- Version 11: a quantity index holds a value whose code is a UCUM unit in the canonical unit of
-- its dimension. The same change as version 6 of the SQLite schema (see
-- `crates/sqlite/migrations/0006_quantity_canonical.sql`), made for each tenant in turn: each
-- `quantity` parameter that the tenant has indexed goes back to `pending`, and a backfill is
-- queued for the type that holds it.
--
-- Since version 10, a tenant reads the parameters of a shared package in place. A shared
-- `quantity` parameter that the tenant has indexed gets a `pending` row of the tenant's own, which
-- its backfill lists. When the backfill is done, that row is the same as the shared one again, and
-- the server removes it.
--
-- FROZEN once released: add a new numbered migration instead of editing this file.

DO $migrate$
DECLARE
    tenant integer;
BEGIN
    FOR tenant IN SELECT id FROM refhir_tenants WHERE id > 0 ORDER BY id LOOP
        PERFORM set_config('refhir.tenant', tenant::text, true);

        UPDATE search_parameters SET status = 'reindexing'
        WHERE instance_id = tenant AND param_type = 'quantity' AND status = 'ready'
          AND NOT removed;

        INSERT INTO search_parameters
            (instance_id, package_id, url, base, code, param_type, expression, status, json)
        SELECT tenant, b.package_id, b.url, b.base, b.code, b.param_type, b.expression,
            'reindexing', b.json
        FROM tenant_packages t
        JOIN base_search_parameters b ON b.package_id = t.package_id
        WHERE t.instance_id = tenant AND t.owner = 0 AND b.param_type = 'quantity'
          AND (b.status = 'ready' OR (b.status = 'pending' AND b.base <> ALL (t.waiting)))
          AND NOT EXISTS (
              SELECT 1 FROM search_parameters own
              WHERE own.instance_id = tenant AND own.package_id = b.package_id
                AND own.url = b.url AND own.base = b.base);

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
