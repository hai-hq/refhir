-- Version 11: a token index holds each resource by the system of its codes too, so that a search for
-- a system alone (`identifier=http://example.org/mrn|`) reads the resources that have one. A reference
-- index holds each resource by the identifier of its reference, which `owner:identifier=` reads. A
-- resource stored before this release has neither key, so a search would miss it. Each `token` and
-- `reference` parameter goes back to `pending` and a backfill is queued for the type that holds it,
-- as in version 6. The backfill adds the new keys, leaves the ones that are still right, and removes
-- a key that this release no longer makes for the resource.
--
-- A type with no document has nothing to index, so its parameters stay ready. A backfill of such a
-- parameter that an earlier release did not finish starts again from the first resource, since what
-- it had done lacks the new keys.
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
