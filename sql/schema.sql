CREATE TABLE state(revision INTEGER NOT NULL);
INSERT INTO state
VALUES
  (0);
CREATE TABLE roots(id INTEGER PRIMARY KEY AUTOINCREMENT, path BLOB NOT NULL UNIQUE, revision INTEGER NOT NULL, scan BLOB, reference BLOB);
CREATE TABLE entries(id INTEGER PRIMARY KEY AUTOINCREMENT, root_id INTEGER NOT NULL REFERENCES roots(id), parent INTEGER REFERENCES entries(id) DEFERRABLE INITIALLY DEFERRED, name BLOB NOT NULL, object BLOB, data BLOB NOT NULL, extension BLOB, UNIQUE(root_id, parent, name));
CREATE UNIQUE
INDEX entries_root_entry
  ON entries(root_id)
WHERE
  parent IS NULL;
CREATE
INDEX children
  ON entries(root_id, parent, id);
CREATE
INDEX entries_by_root
  ON entries(root_id, id);
CREATE
INDEX objects
  ON entries(root_id, object)
WHERE
  object IS NOT NULL;
CREATE TABLE clocks(root BLOB NOT NULL, path BLOB NOT NULL, stamp BLOB NOT NULL, incarnation BLOB, PRIMARY KEY(root, path));
CREATE TABLE commits(revision INTEGER PRIMARY KEY, data BLOB NOT NULL, format INTEGER NOT NULL, payload_size INTEGER);
