CREATE TEMP TABLE commit_before(
  root BLOB NOT NULL,
  entry INTEGER NOT NULL,
  prior BLOB NOT NULL,
  PRIMARY KEY(root, entry)
) WITHOUT ROWID;
CREATE TEMP TABLE commit_dirty(
  root BLOB NOT NULL,
  entry INTEGER NOT NULL,
  PRIMARY KEY(root, entry)
) WITHOUT ROWID;
CREATE TEMP TABLE commit_affected(
  root BLOB NOT NULL,
  entry INTEGER NOT NULL,
  parent INTEGER,
  PRIMARY KEY(root, entry)
) WITHOUT ROWID;
CREATE INDEX commit_affected_parent ON commit_affected(root, parent);
