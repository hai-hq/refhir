-- Version 14: each tenant's document log of one table in timestamp order, so that a page of a
-- type's history reads only that page and not the whole log. Version 10 of the classic layout, with
-- `instance_id` first.
--
-- FROZEN once released: add a new numbered migration instead of editing this file.

CREATE INDEX IF NOT EXISTS documents_by_table_and_ts ON documents (instance_id, table_id, ts, id);
