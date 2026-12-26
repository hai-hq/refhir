-- Version 6: a composite index holds a pair key for each token of the first component and each
-- value of the second, when that is a number, a quantity, or a date. The same change as version 5
-- of the SQLite schema (see `crates/sqlite/migrations/0005_composite_pairs.sql`): each `composite`
-- parameter goes back to `pending`, and a backfill is queued for the type that holds it. The server
-- runs the backfills as it starts.
--
-- FROZEN once released: add a new numbered migration instead of editing this file.

UPDATE search_parameters SET status = 'reindexing'
WHERE param_type = 'composite' AND status = 'ready';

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
