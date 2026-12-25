-- Version 6: where each follower of the change log has got to. The same table as version 5 of the
-- SQLite schema (see `crates/sqlite/migrations/0005_feed_checkpoints.sql`).
--
-- FROZEN once released: add a new numbered migration instead of editing this file.

CREATE TABLE feed_checkpoints (
    sink TEXT NOT NULL PRIMARY KEY,
    ts BIGINT NOT NULL
);
