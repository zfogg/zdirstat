CREATE TABLE mft_records(number INTEGER PRIMARY KEY, reference INTEGER NOT NULL, directory INTEGER NOT NULL, reparse INTEGER NOT NULL, observation BLOB NOT NULL);
CREATE TABLE mft_links(parent INTEGER NOT NULL, record INTEGER NOT NULL, name BLOB NOT NULL, PRIMARY KEY(parent,record,name)) WITHOUT ROWID;
CREATE TABLE mft_paths(position INTEGER PRIMARY KEY, record INTEGER NOT NULL, path BLOB NOT NULL UNIQUE, parent INTEGER, expanded INTEGER NOT NULL DEFAULT 0);
CREATE INDEX mft_pending ON mft_paths(position) WHERE expanded = 0;
CREATE TABLE mft_seen_dirs(reference INTEGER PRIMARY KEY) WITHOUT ROWID;
CREATE TABLE mft_expected_links(parent INTEGER NOT NULL, record INTEGER NOT NULL, name BLOB NOT NULL, PRIMARY KEY(parent,record,name)) WITHOUT ROWID;
