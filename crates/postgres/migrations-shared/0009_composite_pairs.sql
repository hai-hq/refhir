-- Version 9: a composite index holds a pair key for each token of the first component and each
-- value of the second, when that is a number, a quantity, or a date. The same change as version 5
-- of the SQLite schema (see `crates/sqlite/migrations/0005_composite_pairs.sql`), made for each
-- tenant in turn as in version 8 of this layout: each `composite` parameter goes back to `pending`,
-- and a backfill is queued for the type that holds it.
--
-- FROZEN once released: add a new numbered migration instead of editing this file.

DO $migrate$
DECLARE
    tenant integer;
BEGIN
    FOR tenant IN SELECT id FROM refhir_tenants WHERE id > 0 ORDER BY id LOOP
        PERFORM set_config('refhir.tenant', tenant::text, true);

        UPDATE search_parameters SET status = 'reindexing'
        WHERE instance_id = tenant AND param_type = 'composite' AND status = 'ready';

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
