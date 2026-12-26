-- Version 6: where each follower of the change log has got to. A follower reads the commits after
-- its checkpoint, up to the published watermark, and stores its new checkpoint here. R4
-- Subscription delivery is the first follower.
--
-- FROZEN once released: add a new numbered migration instead of editing this file.

CREATE TABLE feed_checkpoints (
    sink TEXT NOT NULL PRIMARY KEY,
    ts INTEGER NOT NULL
);
