-- ReFHIR connects as an ordinary role that owns its database, not as the superuser the image
-- makes: a superuser bypasses row-level security, and can do far more than ReFHIR needs if
-- anything ever runs SQL it should not. Runs once, when the volume is first created.
CREATE ROLE refhir_app LOGIN PASSWORD 'refhir_app' NOSUPERUSER NOBYPASSRLS NOCREATEDB NOCREATEROLE;
ALTER DATABASE refhir OWNER TO refhir_app;
