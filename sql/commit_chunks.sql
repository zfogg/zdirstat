CREATE TABLE commit_chunks (
    revision INTEGER NOT NULL REFERENCES commits(revision) ON DELETE CASCADE,
    ordinal INTEGER NOT NULL,
    data BLOB NOT NULL CHECK (length(data) BETWEEN 1 AND 262144),
    PRIMARY KEY (revision, ordinal)
) WITHOUT ROWID;
