-- Version 9: what the object store holds for the database's `Binary` resources, and how large each
-- object is. The same table as version 8 of the SQLite schema (see
-- `crates/sqlite/migrations/0008_binary_objects.sql`).
--
-- FROZEN once released: add a new numbered migration instead of editing this file.

CREATE TABLE binary_objects (
    sha256 TEXT NOT NULL PRIMARY KEY,
    bytes BIGINT NOT NULL
);
