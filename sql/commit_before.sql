CREATE TEMP TABLE commit_before(
  root BLOB NOT NULL,
  entry INTEGER NOT NULL,
  prior BLOB NOT NULL,
  PRIMARY KEY(root, entry)
) WITHOUT ROWID;
