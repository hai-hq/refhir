-- The bytes of the files each client holds, live link or not, kept by triggers so that every writer
-- counts them, and a client cannot hold more by letting links expire before the sweep.
CREATE TABLE link_client_bytes (
  client_id text PRIMARY KEY,
  bytes     bigint NOT NULL DEFAULT 0
);
INSERT INTO link_client_bytes (client_id, bytes)
  SELECT l.client_id, sum(f.bytes) FROM link_files f JOIN links l ON l.id = f.link_id
  WHERE l.client_id IS NOT NULL GROUP BY l.client_id;

CREATE FUNCTION link_files_count() RETURNS trigger AS $$
BEGIN
  IF TG_OP = 'INSERT' THEN
    INSERT INTO link_client_bytes (client_id, bytes)
      SELECT client_id, NEW.bytes FROM links WHERE id = NEW.link_id AND client_id IS NOT NULL
      ON CONFLICT (client_id) DO UPDATE SET bytes = link_client_bytes.bytes + EXCLUDED.bytes;
    RETURN NEW;
  END IF;
  UPDATE link_client_bytes SET bytes = bytes - OLD.bytes
    WHERE client_id = (SELECT client_id FROM links WHERE id = OLD.link_id);
  RETURN OLD;
END
$$ LANGUAGE plpgsql;
CREATE TRIGGER link_files_count AFTER INSERT OR DELETE ON link_files FOR EACH ROW EXECUTE FUNCTION link_files_count();

-- Files go before their link, so that the count above still finds the link's client.
CREATE FUNCTION links_drop_files() RETURNS trigger AS $$
BEGIN
  DELETE FROM link_files WHERE link_id = OLD.id;
  RETURN OLD;
END
$$ LANGUAGE plpgsql;
CREATE TRIGGER links_drop_files BEFORE DELETE ON links FOR EACH ROW EXECUTE FUNCTION links_drop_files();

-- A client's live links, counted on every create.
CREATE INDEX links_live ON links (client_id, expires_at) WHERE active;
