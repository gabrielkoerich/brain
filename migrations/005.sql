DROP TRIGGER IF EXISTS chunks_ai;
DROP TRIGGER IF EXISTS chunks_ad;
DROP TRIGGER IF EXISTS chunks_au;

CREATE TRIGGER chunks_ai AFTER INSERT ON chunks BEGIN
    INSERT INTO chunks_fts (rowid, text) VALUES (new.id, new.text);
    INSERT INTO chunks_tri (rowid, text)
        SELECT new.id, new.text FROM docs
        WHERE docs.id = new.doc_id AND docs.path NOT LIKE 'sessions/%';
END;

CREATE TRIGGER chunks_ad AFTER DELETE ON chunks BEGIN
    INSERT INTO chunks_fts (chunks_fts, rowid, text) VALUES ('delete', old.id, old.text);
    INSERT INTO chunks_tri (chunks_tri, rowid, text) VALUES ('delete', old.id, old.text);
END;

CREATE TRIGGER chunks_au AFTER UPDATE ON chunks BEGIN
    INSERT INTO chunks_fts (chunks_fts, rowid, text) VALUES ('delete', old.id, old.text);
    INSERT INTO chunks_fts (rowid, text) VALUES (new.id, new.text);
    INSERT INTO chunks_tri (chunks_tri, rowid, text) VALUES ('delete', old.id, old.text);
    INSERT INTO chunks_tri (rowid, text)
        SELECT new.id, new.text FROM docs
        WHERE docs.id = new.doc_id AND docs.path NOT LIKE 'sessions/%';
END;

INSERT INTO chunks_tri (chunks_tri, rowid, text)
    SELECT 'delete', c.id, c.text FROM chunks c
    JOIN docs d ON d.id = c.doc_id
    WHERE d.path LIKE 'sessions/%';

DELETE FROM vectors WHERE chunk_id IN (
    SELECT c.id FROM chunks c
    JOIN docs d ON d.id = c.doc_id
    WHERE d.path LIKE 'sessions/%'
);
