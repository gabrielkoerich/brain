CREATE TABLE doc_tags (
    doc_id INTEGER NOT NULL REFERENCES docs(id) ON DELETE CASCADE,
    tag TEXT NOT NULL,
    PRIMARY KEY (doc_id, tag)
) WITHOUT ROWID;

CREATE INDEX doc_tags_tag ON doc_tags (tag);

CREATE TABLE doc_props (
    doc_id INTEGER NOT NULL REFERENCES docs(id) ON DELETE CASCADE,
    key TEXT NOT NULL,
    value TEXT NOT NULL,
    PRIMARY KEY (doc_id, key, value)
) WITHOUT ROWID;

CREATE INDEX doc_props_key ON doc_props (key, value);
