CREATE TABLE candidate_estimate_selection (entry INTEGER PRIMARY KEY);
CREATE TABLE candidate_estimate_objects (
    position INTEGER PRIMARY KEY,
    object BLOB NOT NULL UNIQUE,
    data BLOB NOT NULL
);
