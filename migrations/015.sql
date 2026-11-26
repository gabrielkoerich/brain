-- Session chunks move out of chunks_fts into session_fts. src/split.rs fills both new tables by
-- rowid ranges, then swaps notes_fts in as chunks_fts, so chunks_fts answers until then
CREATE VIRTUAL TABLE notes_fts USING fts5 (
    text,
    content = 'chunks',
    content_rowid = 'id',
    tokenize = 'unicode61 remove_diacritics 2'
);

CREATE VIRTUAL TABLE session_fts USING fts5 (
    text,
    content = 'chunks',
    content_rowid = 'id',
    tokenize = 'unicode61 remove_diacritics 2'
);

-- The last chunk id the fill copied. The row goes with the swap
CREATE TABLE fts_split (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    cursor INTEGER NOT NULL
);

INSERT INTO fts_split (id, cursor) VALUES (1, 0);

-- A chunk past the cursor is not in the new tables yet, and the fill copies it as it is then
CREATE TRIGGER split_ai AFTER INSERT ON chunks
WHEN new.id <= (SELECT cursor FROM fts_split) BEGIN
    INSERT INTO notes_fts (rowid, text)
        SELECT new.id, new.text FROM docs
        WHERE docs.id = new.doc_id AND docs.path NOT LIKE 'sessions/%';
    INSERT INTO session_fts (rowid, text)
        SELECT new.id, new.text FROM docs
        WHERE docs.id = new.doc_id AND docs.path LIKE 'sessions/%';
END;

CREATE TRIGGER split_ad AFTER DELETE ON chunks
WHEN old.id <= (SELECT cursor FROM fts_split) BEGIN
    INSERT INTO notes_fts (notes_fts, rowid, text)
        SELECT 'delete', old.id, old.text
        WHERE NOT EXISTS (
            SELECT 1 FROM docs WHERE docs.id = old.doc_id AND docs.path LIKE 'sessions/%'
        );
    INSERT INTO session_fts (session_fts, rowid, text)
        SELECT 'delete', old.id, old.text FROM docs
        WHERE docs.id = old.doc_id AND docs.path LIKE 'sessions/%';
END;

CREATE TRIGGER split_au AFTER UPDATE OF text ON chunks
WHEN new.id <= (SELECT cursor FROM fts_split) BEGIN
    INSERT INTO notes_fts (notes_fts, rowid, text)
        SELECT 'delete', old.id, old.text FROM docs
        WHERE docs.id = new.doc_id AND docs.path NOT LIKE 'sessions/%';
    INSERT INTO notes_fts (rowid, text)
        SELECT new.id, new.text FROM docs
        WHERE docs.id = new.doc_id AND docs.path NOT LIKE 'sessions/%';
    INSERT INTO session_fts (session_fts, rowid, text)
        SELECT 'delete', old.id, old.text FROM docs
        WHERE docs.id = new.doc_id AND docs.path LIKE 'sessions/%';
    INSERT INTO session_fts (rowid, text)
        SELECT new.id, new.text FROM docs
        WHERE docs.id = new.doc_id AND docs.path LIKE 'sessions/%';
END;
