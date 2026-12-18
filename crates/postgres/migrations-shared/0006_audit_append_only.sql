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
