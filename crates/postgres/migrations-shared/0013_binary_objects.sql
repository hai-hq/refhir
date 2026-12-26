-- Version 13: what the object store holds for each tenant's `Binary` resources, and how large each
-- object is. The same table as version 9 of the classic layout, with `instance_id` and the
-- row-level security of version 3.
--
-- FROZEN once released: add a new numbered migration instead of editing this file.

CREATE TABLE binary_objects (
    instance_id INTEGER NOT NULL,
    sha256 TEXT NOT NULL,
    bytes BIGINT NOT NULL,
    PRIMARY KEY (instance_id, sha256)
);

ALTER TABLE binary_objects ENABLE ROW LEVEL SECURITY;
ALTER TABLE binary_objects FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_rows ON binary_objects
    USING (instance_id = (SELECT refhir_tenant())) WITH CHECK (instance_id = (SELECT refhir_tenant()));
