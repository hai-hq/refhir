-- Version 10: the search index stored in its primary key order (WITHOUT ROWID), so that a range read
-- finds each row's document in the key it reads, not by a second lookup in the table.
--
-- FROZEN once released: add a new numbered migration instead of editing this file.

CREATE TABLE indexes_clustered (
    index_id BLOB NOT NULL,
    ts INTEGER NOT NULL,
    key BLOB NOT NULL,
    deleted INTEGER NOT NULL,
    table_id BLOB NULL,
    document_id BLOB NULL,
    PRIMARY KEY (index_id, key, ts)
) WITHOUT ROWID;
INSERT INTO indexes_clustered (index_id, ts, key, deleted, table_id, document_id)
    SELECT index_id, ts, key, deleted, table_id, document_id FROM indexes
    ORDER BY index_id, key, ts;
DROP TABLE indexes;
ALTER TABLE indexes_clustered RENAME TO indexes;
CREATE INDEX indexes_by_ts ON indexes (ts);
