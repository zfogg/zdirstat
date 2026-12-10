CREATE TABLE candidate_stage_nodes (
    position INTEGER PRIMARY KEY,
    entry INTEGER NOT NULL UNIQUE,
    data BLOB NOT NULL
);
CREATE TABLE candidate_stage_objects (
    object BLOB PRIMARY KEY,
    data BLOB NOT NULL
);

CREATE TABLE candidate_stage_issues (path BLOB PRIMARY KEY);
