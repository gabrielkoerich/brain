CREATE TABLE docs (
    id INTEGER PRIMARY KEY,
    path TEXT NOT NULL UNIQUE,
    hash TEXT NOT NULL,
    rev INTEGER NOT NULL DEFAULT 1,
    title TEXT NOT NULL DEFAULT '',
    type TEXT NOT NULL,
    scope TEXT NOT NULL CHECK (scope IN ('global', 'project', 'personal', 'finance')),
    project TEXT,
    status TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('active', 'stale', 'archived', 'superseded')),
    created TEXT,
    updated TEXT,
    agent TEXT,
    source TEXT
);

CREATE TABLE chunks (
    id INTEGER PRIMARY KEY,
    doc_id INTEGER NOT NULL REFERENCES docs(id) ON DELETE CASCADE,
    ordinal INTEGER NOT NULL,
    heading TEXT,
    text TEXT NOT NULL,
    UNIQUE (doc_id, ordinal)
);

CREATE INDEX chunks_doc_id ON chunks(doc_id);

CREATE VIRTUAL TABLE chunks_fts USING fts5 (
    text,
    content = 'chunks',
    content_rowid = 'id',
    tokenize = 'unicode61 remove_diacritics 2'
);

CREATE VIRTUAL TABLE chunks_tri USING fts5 (
    text,
    content = 'chunks',
    content_rowid = 'id',
    tokenize = 'trigram remove_diacritics 1'
);

CREATE TRIGGER chunks_ai AFTER INSERT ON chunks BEGIN
    INSERT INTO chunks_fts (rowid, text) VALUES (new.id, new.text);
    INSERT INTO chunks_tri (rowid, text) VALUES (new.id, new.text);
END;

CREATE TRIGGER chunks_ad AFTER DELETE ON chunks BEGIN
    INSERT INTO chunks_fts (chunks_fts, rowid, text) VALUES ('delete', old.id, old.text);
    INSERT INTO chunks_tri (chunks_tri, rowid, text) VALUES ('delete', old.id, old.text);
END;

CREATE TRIGGER chunks_au AFTER UPDATE ON chunks BEGIN
    INSERT INTO chunks_fts (chunks_fts, rowid, text) VALUES ('delete', old.id, old.text);
    INSERT INTO chunks_fts (rowid, text) VALUES (new.id, new.text);
    INSERT INTO chunks_tri (chunks_tri, rowid, text) VALUES ('delete', old.id, old.text);
    INSERT INTO chunks_tri (rowid, text) VALUES (new.id, new.text);
END;

CREATE TABLE links (
    src INTEGER NOT NULL REFERENCES docs(id) ON DELETE CASCADE,
    dst TEXT NOT NULL,
    PRIMARY KEY (src, dst)
);

CREATE TABLE checkpoints (
    source TEXT NOT NULL,
    external_id TEXT NOT NULL,
    hash TEXT NOT NULL,
    mtime INTEGER NOT NULL,
    PRIMARY KEY (source, external_id)
);

CREATE TABLE events (
    id INTEGER PRIMARY KEY,
    ts TEXT NOT NULL,
    kind TEXT NOT NULL,
    payload TEXT NOT NULL
);

CREATE TABLE ledger (
    id INTEGER PRIMARY KEY,
    ts TEXT NOT NULL,
    kind TEXT NOT NULL,
    path TEXT,
    payload TEXT NOT NULL
);

CREATE TABLE tokens (
    id INTEGER PRIMARY KEY,
    client TEXT NOT NULL UNIQUE,
    hash TEXT NOT NULL,
    created TEXT NOT NULL
);

CREATE TABLE queries (
    id INTEGER PRIMARY KEY,
    ts TEXT NOT NULL,
    query TEXT NOT NULL,
    args TEXT,
    hit_count INTEGER
);
