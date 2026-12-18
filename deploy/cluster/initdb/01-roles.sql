-- Two ordinary roles instead of the superuser the image makes (a superuser bypasses row-level
-- security, and can do far more than ReFHIR needs). Runs once, when the volume is first created.
--
-- refhir_owner owns the database and its tables: the `migrate` service connects as it to bring
-- the schema up to date, and it is the role that deletes audit rows past their retention.
-- refhir_app is what the servers connect as: it reads and writes every table but may only add to
-- the audit trail, never change, delete or unprotect it, so a server that is taken over cannot
-- rewrite the record of what was done.
CREATE ROLE refhir_owner LOGIN PASSWORD 'refhir_owner' NOSUPERUSER NOBYPASSRLS NOCREATEDB NOCREATEROLE;
CREATE ROLE refhir_app LOGIN PASSWORD 'refhir_app' NOSUPERUSER NOBYPASSRLS NOCREATEDB NOCREATEROLE;
ALTER DATABASE refhir OWNER TO refhir_owner;
\connect refhir
-- Every table and sequence refhir_owner makes is open to refhir_app; the audit_append_only
-- migration then takes back UPDATE, DELETE and TRUNCATE on audit_log.
ALTER DEFAULT PRIVILEGES FOR ROLE refhir_owner IN SCHEMA public
    GRANT SELECT, INSERT, UPDATE, DELETE ON TABLES TO refhir_app;
ALTER DEFAULT PRIVILEGES FOR ROLE refhir_owner IN SCHEMA public
    GRANT USAGE, SELECT ON SEQUENCES TO refhir_app;
