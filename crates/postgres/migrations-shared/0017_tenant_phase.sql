-- Version 17: what is being done to a tenant that is not served. `loading` is one whose rows are
-- being written from an archive, and `removing` one whose rows are being removed; `NULL` is any
-- other. Only the shared layout has a registry, so the classic layout has no migration like it.
--
-- A tenant that loads is also marked deleted and due to be removed, and whoever loads it holds its
-- writer lease. So no process serves it, not even one of a release that does not know the column,
-- and if the loader stops half way the next look for tenants to remove takes what it left.
--
-- FROZEN once released: add a new numbered migration instead of editing this file.

ALTER TABLE refhir_tenants
    ADD COLUMN phase TEXT CHECK (phase IN ('loading', 'removing'));
