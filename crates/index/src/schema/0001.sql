
    CREATE TABLE runs (
        id              INTEGER PRIMARY KEY,
        job_id          TEXT NOT NULL UNIQUE,
        mode            TEXT NOT NULL,
        source          TEXT NOT NULL,
        started_at      TEXT,
        finished_at     TEXT,
        stopped_because TEXT
    );
    CREATE TABLE targets (
        id      INTEGER PRIMARY KEY,
        host    TEXT NOT NULL UNIQUE,
        label   TEXT,
        grp     TEXT,
        victim  TEXT
    );
    CREATE TABLE run_targets (
        run_id    INTEGER NOT NULL REFERENCES runs(id),
        target_id INTEGER NOT NULL REFERENCES targets(id),
        PRIMARY KEY (run_id, target_id)
    ) WITHOUT ROWID;
    CREATE TABLE entries (
        id         INTEGER PRIMARY KEY,
        target_id  INTEGER NOT NULL REFERENCES targets(id),
        path       TEXT NOT NULL,
        name       TEXT NOT NULL,
        size       INTEGER,
        mtime_text TEXT,
        kind       TEXT NOT NULL,
        source     TEXT NOT NULL,
        fetch_url  TEXT,
        first_run  INTEGER NOT NULL REFERENCES runs(id),
        last_run   INTEGER NOT NULL REFERENCES runs(id),
        UNIQUE (target_id, path)
    );
    CREATE INDEX entries_by_last_run  ON entries (target_id, last_run);
    CREATE INDEX entries_by_first_run ON entries (target_id, first_run);
    CREATE INDEX entries_by_fetch_url ON entries (fetch_url);
    CREATE TABLE entry_versions (
        entry_id INTEGER NOT NULL REFERENCES entries(id),
        run_id   INTEGER NOT NULL REFERENCES runs(id),
        size     INTEGER,
        last_run INTEGER NOT NULL REFERENCES runs(id),
        PRIMARY KEY (entry_id, run_id)
    ) WITHOUT ROWID;
    CREATE VIRTUAL TABLE entries_fts USING fts5(
        path, content='entries', content_rowid='id', tokenize='unicode61 remove_diacritics 2');
    CREATE TRIGGER entries_fts_insert AFTER INSERT ON entries BEGIN
        INSERT INTO entries_fts(rowid, path) VALUES (new.id, new.path);
    END;
    CREATE TRIGGER entries_fts_delete AFTER DELETE ON entries BEGIN
        INSERT INTO entries_fts(entries_fts, rowid, path) VALUES ('delete', old.id, old.path);
    END;
    CREATE TABLE hits (
        id         INTEGER PRIMARY KEY,
        entry_id   INTEGER NOT NULL REFERENCES entries(id),
        rule       TEXT NOT NULL,
        score      INTEGER NOT NULL,
        reason     TEXT NOT NULL,
        span_start INTEGER,
        span_end   INTEGER,
        UNIQUE (entry_id, rule)
    );
    CREATE INDEX hits_by_score ON hits (score DESC);
    CREATE TABLE downloads (
        id            INTEGER PRIMARY KEY,
        entry_id      INTEGER REFERENCES entries(id),
        url           TEXT NOT NULL,
        sha256        TEXT NOT NULL,
        size          INTEGER,
        etag          TEXT,
        last_modified TEXT,
        job_id        TEXT NOT NULL,
        custody_json  TEXT NOT NULL,
        UNIQUE (url, job_id, sha256)
    );
    CREATE INDEX downloads_by_entry ON downloads (entry_id);
    