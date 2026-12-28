-- Version 11: a token index holds each resource by the system of its codes too, and a reference
-- index by the identifier of its reference. The same change as version 11 of the SQLite schema (see
-- `crates/sqlite/migrations/0011_token_systems.sql`): each `token` and `reference` parameter of a
-- type that has a document goes back to `pending`, and a backfill is queued for the type. The
-- server runs the backfills as it starts.
--
-- FROZEN once released: add a new numbered migration instead of editing this file.

UPDATE index_backfills
SET cursor_id = NULL, watermark_ts = (SELECT COALESCE(MAX(ts), 0) FROM documents)
WHERE done = 0 AND EXISTS (
    SELECT 1 FROM search_parameters p
    WHERE p.package_id = index_backfills.package_id AND p.base = index_backfills.tablet
      AND p.param_type IN ('token', 'reference') AND p.status = 'pending');

UPDATE search_parameters SET status = 'reindexing'
WHERE param_type IN ('token', 'reference') AND status = 'ready'
  AND EXISTS (
      SELECT 1 FROM documents d WHERE d.table_id = convert_to(search_parameters.base, 'UTF8'));

INSERT INTO index_backfills (package_id, watermark_ts, tablet, cursor_id, done, claimed_epoch)
SELECT DISTINCT package_id, (SELECT COALESCE(MAX(ts), 0) FROM documents), base, NULL::text, 0, -1::bigint
FROM search_parameters
WHERE status = 'reindexing'
ORDER BY package_id, base;

INSERT INTO backfill_parameter (backfill_id, url)
SELECT b.id, p.url
FROM index_backfills b
JOIN search_parameters p
    ON p.package_id = b.package_id AND p.base = b.tablet AND p.status = 'reindexing'
WHERE b.claimed_epoch = -1;

UPDATE search_parameters SET status = 'pending' WHERE status = 'reindexing';
UPDATE index_backfills SET claimed_epoch = NULL WHERE claimed_epoch = -1;
