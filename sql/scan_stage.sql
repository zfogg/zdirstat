CREATE TABLE scan_nodes(position INTEGER PRIMARY KEY, pending INTEGER NOT NULL DEFAULT 0, path BLOB NOT NULL, path_order BLOB NOT NULL, node BLOB NOT NULL);
CREATE UNIQUE INDEX scan_node_paths ON scan_nodes(path);
CREATE UNIQUE INDEX scan_node_path_order ON scan_nodes(path_order);
CREATE
INDEX scan_pending_nodes
  ON scan_nodes(position)
WHERE
  pending = 1;
