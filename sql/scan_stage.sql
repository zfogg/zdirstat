CREATE TABLE scan_nodes (
    position INTEGER PRIMARY KEY,
    pending INTEGER NOT NULL DEFAULT 0,
    node BLOB NOT NULL
);
CREATE INDEX scan_pending_nodes ON scan_nodes(position) WHERE pending = 1;
