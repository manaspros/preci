CREATE TABLE IF NOT EXISTS runs (
    id          TEXT PRIMARY KEY,
    "commit"    TEXT NOT NULL,
    report_json TEXT NOT NULL,
    created_at  TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS chunks (
    id         INTEGER PRIMARY KEY,
    run        TEXT NOT NULL,
    check_name TEXT NOT NULL,
    from_line  INTEGER NOT NULL,
    to_line    INTEGER NOT NULL,
    body       TEXT NOT NULL
);

-- A failure chunk and a window may start on the same line; both stay. Search dedupes by start line.
DROP INDEX IF EXISTS chunks_key;
CREATE UNIQUE INDEX IF NOT EXISTS chunks_range ON chunks (run, check_name, from_line, to_line);

-- Passing checks are indexed on first search; this lists the ones still waiting.
CREATE TABLE IF NOT EXISTS lazy_checks (
    run        TEXT NOT NULL,
    check_name TEXT NOT NULL,
    log_path   TEXT NOT NULL,
    PRIMARY KEY (run, check_name)
);

CREATE VIRTUAL TABLE IF NOT EXISTS chunks_words USING fts5(
    body, content = 'chunks', content_rowid = 'id', tokenize = 'porter unicode61'
);

CREATE VIRTUAL TABLE IF NOT EXISTS chunks_tri USING fts5(
    body, content = 'chunks', content_rowid = 'id', tokenize = 'trigram'
);

CREATE TRIGGER IF NOT EXISTS chunks_ai AFTER INSERT ON chunks BEGIN
    INSERT INTO chunks_words (rowid, body) VALUES (new.id, new.body);
    INSERT INTO chunks_tri (rowid, body) VALUES (new.id, new.body);
END;

CREATE TRIGGER IF NOT EXISTS chunks_ad AFTER DELETE ON chunks BEGIN
    INSERT INTO chunks_words (chunks_words, rowid, body) VALUES ('delete', old.id, old.body);
    INSERT INTO chunks_tri (chunks_tri, rowid, body) VALUES ('delete', old.id, old.body);
END;
