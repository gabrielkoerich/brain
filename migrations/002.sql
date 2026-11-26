CREATE TABLE vectors (
    chunk_id INTEGER NOT NULL REFERENCES chunks(id) ON DELETE CASCADE,
    model TEXT NOT NULL,
    dim INTEGER NOT NULL,
    vec BLOB NOT NULL,
    PRIMARY KEY (chunk_id, model)
);

CREATE TABLE embed_state (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    active_model TEXT,
    active_dim INTEGER
);

INSERT INTO embed_state (id, active_model, active_dim) VALUES (1, NULL, NULL);
