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
CREATE TEMP TABLE commit_object(
  root BLOB NOT NULL,
  object_key BLOB NOT NULL,
  dirty INTEGER NOT NULL,
  needs_refresh INTEGER NOT NULL,
  owner INTEGER,
  PRIMARY KEY(root, object_key)
) WITHOUT ROWID;
CREATE TEMP TABLE commit_subtree(
  root BLOB NOT NULL,
  entry INTEGER NOT NULL,
  PRIMARY KEY(root, entry)
) WITHOUT ROWID;
CREATE TEMP TABLE commit_delta(
  root BLOB NOT NULL,
  kind INTEGER NOT NULL,
  entry INTEGER NOT NULL,
  data BLOB NOT NULL,
  PRIMARY KEY(root, kind, entry)
) WITHOUT ROWID;
