CREATE TABLE type_stage_cohorts (
    position INTEGER PRIMARY KEY,
    key BLOB NOT NULL UNIQUE,
    cohort BLOB NOT NULL
);
