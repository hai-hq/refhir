-- Version 12: where each follower of the change log has got to, for each tenant. The same table as
-- version 8 of the classic layout, with `instance_id` and the row-level security of version 3.
--
-- FROZEN once released: add a new numbered migration instead of editing this file.

CREATE TABLE feed_checkpoints (
    instance_id INTEGER NOT NULL,
    sink TEXT NOT NULL,
    ts BIGINT NOT NULL,
    PRIMARY KEY (instance_id, sink)
);

ALTER TABLE feed_checkpoints ENABLE ROW LEVEL SECURITY;
ALTER TABLE feed_checkpoints FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_rows ON feed_checkpoints
    USING (instance_id = (SELECT refhir_tenant())) WITH CHECK (instance_id = (SELECT refhir_tenant()));
