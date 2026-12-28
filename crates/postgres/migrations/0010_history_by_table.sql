-- Version 10: the document log of one table in timestamp order, so that a page of a type's history
-- reads only that page and not the whole log.
--
-- FROZEN once released: add a new numbered migration instead of editing this file.

CREATE INDEX IF NOT EXISTS documents_by_table_and_ts ON documents (table_id, ts, id);
