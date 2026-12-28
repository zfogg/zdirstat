PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
PRAGMA temp_store = MEMORY;
PRAGMA cache_size = -16384;

CREATE TABLE IF NOT EXISTS mft_checkpoint_meta (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    schema_version INTEGER NOT NULL,
    root BLOB NOT NULL,
    root_object BLOB NOT NULL,
    volume_serial INTEGER NOT NULL,
    total_records INTEGER NOT NULL,
    phase INTEGER NOT NULL,
    next_record INTEGER NOT NULL,
    next_ext_record INTEGER NOT NULL,
    stitched_extensions INTEGER NOT NULL,
    total_extensions INTEGER NOT NULL,
    next_path_position INTEGER NOT NULL,
    expanded_paths INTEGER NOT NULL,
    emitted_cursor INTEGER NOT NULL,
    emitted_count INTEGER NOT NULL,
    unaccounted_count INTEGER NOT NULL,
    unknown_bitmap_slots INTEGER NOT NULL,
    incomplete INTEGER NOT NULL,
    started_at BLOB NOT NULL
);

CREATE TABLE IF NOT EXISTS mft_records (
    number INTEGER PRIMARY KEY,
    reference INTEGER NOT NULL,
    directory INTEGER NOT NULL,
    reparse INTEGER NOT NULL,
    has_unnamed_data INTEGER NOT NULL,
    names_complete INTEGER NOT NULL,
    observation BLOB NOT NULL
);

CREATE TABLE IF NOT EXISTS mft_links (
    parent INTEGER NOT NULL,
    record INTEGER NOT NULL,
    name BLOB NOT NULL,
    PRIMARY KEY (parent, record, name)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS mft_extensions (
    ext_record INTEGER PRIMARY KEY,
    base_reference INTEGER NOT NULL,
    links BLOB NOT NULL
);

CREATE TABLE IF NOT EXISTS mft_paths (
    position INTEGER PRIMARY KEY,
    record INTEGER NOT NULL,
    path BLOB NOT NULL UNIQUE,
    parent INTEGER,
    expanded INTEGER NOT NULL DEFAULT 0
);

CREATE INDEX IF NOT EXISTS mft_pending ON mft_paths(position) WHERE expanded = 0;

CREATE TABLE IF NOT EXISTS mft_seen_dirs (
    reference INTEGER PRIMARY KEY
) WITHOUT ROWID;
