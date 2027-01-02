-- Version 12: a quantity index holds a value under a UCUM key only when the value is in the UCUM
-- system: in the canonical unit of its dimension, or in its own unit when it has none. A value with
-- no system, or another system, is held under its own code. The UCUM keys then hold only values
-- that a search in the UCUM system matches, so such a search counts its matches from the index and
-- reads only the documents of the page.
--
-- A resource stored before this release has a canonical key for a value in another system, and no
-- UCUM key for a UCUM value whose unit has no canonical unit. Each `quantity` parameter of a type
-- that has a document goes back to `pending` and a backfill is queued for the type, as in version
-- 11. The backfill writes the new key and removes the old one.
--
-- FROZEN once released: add a new numbered migration instead of editing this file.

UPDATE index_backfills
SET cursor_id = NULL, watermark_ts = (SELECT COALESCE(MAX(ts), 0) FROM documents)
WHERE done = 0 AND EXISTS (
    SELECT 1 FROM search_parameters p
    WHERE p.package_id = index_backfills.package_id AND p.base = index_backfills.tablet
      AND p.param_type = 'quantity' AND p.status = 'pending');

UPDATE search_parameters SET status = 'reindexing'
WHERE param_type = 'quantity' AND status = 'ready'
  AND EXISTS (SELECT 1 FROM documents d WHERE d.table_id = CAST(search_parameters.base AS BLOB));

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
