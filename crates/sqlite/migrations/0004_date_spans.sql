-- Version 4: a date index holds a span key for each resource whose dates reach across days. A
-- search with a lower and an upper bound on one date parameter reads the days between them and
-- the span keys, and not every date on one side of a bound. A resource stored before this release
-- has no span key, so a search would miss one that begins before the window and ends after it.
-- Each `date` parameter goes back to `pending` and a backfill is queued for the type that holds
-- it, as in version 3. The server runs the backfills as it starts, and a resource whose keys are
-- already complete is not written again.
--
-- FROZEN once released: add a new numbered migration instead of editing this file.

UPDATE search_parameters SET status = 'reindexing'
WHERE param_type = 'date' AND status = 'ready';

INSERT INTO index_backfills (package_id, watermark_ts, tablet, cursor_id, done, claimed_epoch)
SELECT DISTINCT package_id, (SELECT COALESCE(MAX(ts), 0) FROM documents), base, NULL, 0, -1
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
