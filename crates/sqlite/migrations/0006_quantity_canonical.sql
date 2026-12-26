-- Version 6: a quantity index holds a value whose code is a UCUM unit in the canonical unit of its
-- dimension, and not in its own unit. A search such as `value-quantity=gt80|http://unitsofmeasure.org|kg`
-- then reads the values stored in g and [lb_av] too. A resource stored before this release has its
-- value in its own unit, so a search would miss it. Each `quantity` parameter goes back to
-- `pending` and a backfill is queued for the type that holds it, as in version 5. The backfill
-- removes the old key of each resource and writes the new one.
--
-- FROZEN once released: add a new numbered migration instead of editing this file.

UPDATE search_parameters SET status = 'reindexing'
WHERE param_type = 'quantity' AND status = 'ready';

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
