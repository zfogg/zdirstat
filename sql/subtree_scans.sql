CREATE TABLE subtree_scans (
    root BLOB NOT NULL REFERENCES roots(path),
    entry INTEGER NOT NULL REFERENCES entries(id) ON DELETE CASCADE,
    path BLOB NOT NULL, scan BLOB NOT NULL, PRIMARY KEY(root, entry)
);
