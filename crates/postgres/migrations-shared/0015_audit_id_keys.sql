-- Version 15: a random key for each tenant. The server shows a tenant the ids of its audit and
-- request log rows through a permutation under this key, so the gaps in the one sequence that all
-- tenants share do not tell a tenant how many rows the others wrote.
--
-- FROZEN once released: add a new numbered migration instead of editing this file.

ALTER TABLE refhir_tenants
    ADD COLUMN id_key BYTEA NOT NULL DEFAULT (
        decode(replace(gen_random_uuid()::text, '-', ''), 'hex')
        || decode(replace(gen_random_uuid()::text, '-', ''), 'hex')
    );
