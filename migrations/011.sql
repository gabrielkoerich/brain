-- A session chunk is never in chunks_tri, and FTS5 reports a 'delete' of a row it does not hold as malformed
DROP TRIGGER IF EXISTS chunks_ad;
DROP TRIGGER IF EXISTS chunks_au;

-- The cascade from docs runs after the doc row is gone, so a doc deletes its chunks first
CREATE TRIGGER docs_bd BEFORE DELETE ON docs BEGIN
    DELETE FROM chunks WHERE doc_id = old.id;
END;

CREATE TRIGGER chunks_ad AFTER DELETE ON chunks BEGIN
    INSERT INTO chunks_fts (chunks_fts, rowid, text) VALUES ('delete', old.id, old.text);
    INSERT INTO chunks_tri (chunks_tri, rowid, text)
        SELECT 'delete', old.id, old.text
        WHERE NOT EXISTS (
            SELECT 1 FROM docs WHERE docs.id = old.doc_id AND docs.path LIKE 'sessions/%'
        );
END;

-- An upsert keeps a chunk whose text did not change and only moves its ordinal or heading
CREATE TRIGGER chunks_au AFTER UPDATE OF text ON chunks BEGIN
    INSERT INTO chunks_fts (chunks_fts, rowid, text) VALUES ('delete', old.id, old.text);
    INSERT INTO chunks_fts (rowid, text) VALUES (new.id, new.text);
    INSERT INTO chunks_tri (chunks_tri, rowid, text)
        SELECT 'delete', old.id, old.text FROM docs
        WHERE docs.id = new.doc_id AND docs.path NOT LIKE 'sessions/%';
    INSERT INTO chunks_tri (rowid, text)
        SELECT new.id, new.text FROM docs
        WHERE docs.id = new.doc_id AND docs.path NOT LIKE 'sessions/%';
END;

-- Deletes the old trigger sent for session chunks may have skewed the index, so it starts over
INSERT INTO chunks_tri (chunks_tri) VALUES ('delete-all');
INSERT INTO chunks_tri (rowid, text)
    SELECT c.id, c.text FROM chunks c
    JOIN docs d ON d.id = c.doc_id
    WHERE d.path NOT LIKE 'sessions/%';
