CREATE TABLE tasks (
    doc_id INTEGER NOT NULL REFERENCES docs(id) ON DELETE CASCADE,
    line INTEGER NOT NULL,
    hash TEXT NOT NULL,
    heading TEXT,
    text TEXT NOT NULL,
    done INTEGER NOT NULL,
    due TEXT,
    tags TEXT NOT NULL DEFAULT '',
    note_tags TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (doc_id, line)
);

CREATE INDEX tasks_open_due ON tasks (done, due);

-- An empty hash makes the next ingest read these notes again and fill their tasks
UPDATE docs SET hash = '' WHERE path NOT LIKE 'sessions/%' AND id IN (
    SELECT doc_id FROM chunks
    WHERE text LIKE '%[ ]%' OR text LIKE '%[x]%'
);
