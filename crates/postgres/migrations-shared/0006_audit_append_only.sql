-- Audit rows are written once and never changed: ReFHIR only inserts them, and deletes the oldest
-- past their retention. A statement that tries to change one is refused, so a mistake or a
-- statement smuggled into some other query cannot rewrite the trail quietly. (The table's owner
-- can still drop this trigger; the hash chain, checked each day, is what shows that.)
CREATE FUNCTION audit_log_refuse_update() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'audit rows are not changed once written';
END;
$$;

CREATE TRIGGER audit_log_append_only
    BEFORE UPDATE ON audit_log
    FOR EACH ROW EXECUTE FUNCTION audit_log_refuse_update();

-- A role other than the table's owner may add audit rows and read them, but not change or delete
-- them, whatever it was granted before (a database-wide grant included). Run ReFHIR as such a role
-- and neither ReFHIR nor anything that takes it over can rewrite the trail or drop this trigger;
-- the owner keeps every right and deletes rows past their retention (docs/governance.md).
REVOKE UPDATE, DELETE, TRUNCATE ON audit_log FROM PUBLIC;
DO $$
DECLARE
    holder text;
BEGIN
    FOR holder IN
        SELECT DISTINCT a.grantee::regrole::text
        FROM pg_class c, aclexplode(c.relacl) a
        WHERE c.oid = 'audit_log'::regclass
          AND a.privilege_type IN ('UPDATE', 'DELETE', 'TRUNCATE')
          AND a.grantee <> 0
          AND a.grantee <> c.relowner
    LOOP
        EXECUTE 'REVOKE UPDATE, DELETE, TRUNCATE ON audit_log FROM ' || holder;
    END LOOP;
END
$$;
