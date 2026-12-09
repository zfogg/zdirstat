CREATE TABLE state (revision INTEGER NOT NULL);
INSERT INTO state VALUES (0);
CREATE TABLE roots (path BLOB PRIMARY KEY, revision INTEGER NOT NULL, scan BLOB, reference BLOB);
CREATE TABLE entries (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    root BLOB NOT NULL REFERENCES roots(path),
    path BLOB NOT NULL,
    parent INTEGER REFERENCES entries(id) DEFERRABLE INITIALLY DEFERRED,
    object BLOB,
    data BLOB NOT NULL,
    extension BLOB,
    UNIQUE (root, path)
);
CREATE INDEX children ON entries(root, parent, id);
CREATE INDEX entries_by_root ON entries(root, id);
CREATE INDEX objects ON entries(root, object) WHERE object IS NOT NULL;
CREATE TABLE clocks (
    root BLOB NOT NULL, path BLOB NOT NULL, stamp BLOB NOT NULL, incarnation BLOB,
    PRIMARY KEY(root, path)
);
CREATE TABLE commits (
    revision INTEGER PRIMARY KEY,
    data BLOB NOT NULL,
    format INTEGER NOT NULL,
    payload_size INTEGER
);
