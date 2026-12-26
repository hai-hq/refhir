-- Version 8: what the object store holds for the database's `Binary` resources, and how large each
-- object is. An object has one row however many versions refer to it. Its size is read from here,
-- without asking the store.
--
-- FROZEN once released: add a new numbered migration instead of editing this file.

CREATE TABLE binary_objects (
    sha256 TEXT NOT NULL PRIMARY KEY,
    bytes INTEGER NOT NULL
);
