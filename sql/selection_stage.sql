CREATE TABLE selection_marks (
    position INTEGER PRIMARY KEY,
    path BLOB NOT NULL UNIQUE,
    mark BLOB NOT NULL
);
