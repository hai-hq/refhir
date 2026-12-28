-- The bytes of the files each client holds, live link or not, kept by triggers so that every writer
-- counts them, and a client cannot hold more by letting links expire before the sweep.
CREATE TABLE link_client_bytes (
  client_id TEXT PRIMARY KEY,
  bytes     INTEGER NOT NULL DEFAULT 0
) STRICT;
INSERT INTO link_client_bytes (client_id, bytes)
  SELECT l.client_id, SUM(f.bytes) FROM link_files f JOIN links l ON l.id = f.link_id
  WHERE l.client_id IS NOT NULL GROUP BY l.client_id;

CREATE TRIGGER link_files_added AFTER INSERT ON link_files
BEGIN
  INSERT INTO link_client_bytes (client_id, bytes)
    SELECT client_id, NEW.bytes FROM links WHERE id = NEW.link_id AND client_id IS NOT NULL
    ON CONFLICT (client_id) DO UPDATE SET bytes = bytes + excluded.bytes;
END;
CREATE TRIGGER link_files_removed AFTER DELETE ON link_files
BEGIN
  UPDATE link_client_bytes SET bytes = bytes - OLD.bytes
    WHERE client_id = (SELECT client_id FROM links WHERE id = OLD.link_id);
END;

-- Files go before their link, so that the count above still finds the link's client.
CREATE TRIGGER links_drop_files BEFORE DELETE ON links
BEGIN
  DELETE FROM link_files WHERE link_id = OLD.id;
END;

-- A client's live links, counted on every create.
CREATE INDEX links_live ON links (client_id, expires_at) WHERE active = 1;
