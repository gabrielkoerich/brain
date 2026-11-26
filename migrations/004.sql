CREATE TABLE uses (
    id INTEGER PRIMARY KEY,
    ts TEXT NOT NULL,
    path TEXT NOT NULL,
    kind TEXT NOT NULL
);

CREATE INDEX uses_path_ts ON uses (path, ts);
