use super::{NativePath, VERSION, decode_data, encode_data, entry_name, extension_for, record};
use crate::index::{
    Error,
    generated::{MigrationEntries, SetEntryExtension},
    queries::{self, ReadQuery, WriteQuery},
};
use rusqlite::Connection;

pub(super) fn migrate_v1(connection: &Connection) -> Result<(), Error> {
    queries::batch(connection, "MigrateV1", sqlite_sql!("migrate_v1"))?;
    let has_incarnation: bool = queries::sqlite_row(
        connection,
        "HasIncarnation",
        sqlite_sql!("has_incarnation"),
        |row| row.get(0),
    )?;
    if !has_incarnation {
        queries::batch(connection, "AddIncarnation", sqlite_sql!("add_incarnation"))?;
    }
    queries::batch(
        connection,
        "CreateSubtreeScans",
        sqlite_sql!("subtree_scans"),
    )?;
    let has_path: i64 = connection.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('entries') WHERE name = 'path'",
        [],
        |row| row.get(0),
    )?;
    // Bound the migration's memory even for a large existing index.
    let mut after = 0;
    loop {
        let page = if has_path > 0 {
            MigrationEntries::builder()
                .after(after)
                .build()
                .map(connection, |row| {
                    record(row.id, row.path, row.parent, &row.data)
                })?
        } else {
            let mut stmt = connection.prepare_cached(
                "SELECT id, name, parent, data FROM entries WHERE id > ?1 ORDER BY id LIMIT 1024",
            )?;
            let mut rows = stmt.query([after])?;
            let mut batch = Vec::new();
            while let Some(row) = rows.next()? {
                batch.push(record(
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    &row.get::<_, Vec<u8>>(3)?,
                )?);
            }
            batch
        };
        if page.is_empty() {
            break;
        }
        for entry in page {
            after = entry.id.0 as i64;
            if let Some(key) = extension_for(&entry.path, entry.data.metadata.kind)? {
                SetEntryExtension::builder()
                    .extension(Some(&key))
                    .id(after)
                    .build()
                    .execute(connection)?;
            }
        }
    }
    if has_path > 0 {
        connection.execute_batch(
            "CREATE INDEX IF NOT EXISTS files_by_extension ON entries(root, extension, id) WHERE extension IS NOT NULL;",
        )?;
    } else {
        queries::batch(
            connection,
            "CreateExtensionIndex",
            sqlite_sql!("extension_index"),
        )?;
    }
    Ok(())
}

pub(super) fn migrate_v2(connection: &Connection) -> Result<(), Error> {
    queries::batch(connection, "MigrateV2", sqlite_sql!("migrate_v2"))?;
    queries::batch(
        connection,
        "CreateCommitChunks",
        sqlite_sql!("commit_chunks"),
    )?;
    connection.pragma_update(None, "user_version", 3)?;
    Ok(())
}

pub(super) fn migrate_v3(connection: &Connection) -> Result<(), Error> {
    let already_v4: i64 = connection.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('entries') WHERE name = 'root_id'",
        [],
        |row| row.get(0),
    )?;
    if already_v4 > 0 {
        connection.pragma_update(None, "user_version", VERSION)?;
        return Ok(());
    }
    connection.execute_batch(
        "CREATE TABLE roots_v4(id INTEGER PRIMARY KEY AUTOINCREMENT, path BLOB NOT NULL UNIQUE, revision INTEGER NOT NULL, scan BLOB, reference BLOB);
         INSERT INTO roots_v4(path, revision, scan, reference) SELECT path, revision, scan, reference FROM roots;
         CREATE TABLE entries_v4(id INTEGER PRIMARY KEY AUTOINCREMENT, root_id INTEGER NOT NULL REFERENCES roots_v4(id), parent INTEGER REFERENCES entries_v4(id) DEFERRABLE INITIALLY DEFERRED, name BLOB NOT NULL, object BLOB, data BLOB NOT NULL, extension BLOB, UNIQUE(root_id, parent, name));
         CREATE TEMP TABLE subtree_scans_v4(root BLOB NOT NULL, entry INTEGER NOT NULL, path BLOB NOT NULL, scan BLOB NOT NULL);
         INSERT INTO subtree_scans_v4(root, entry, path, scan) SELECT root, entry, path, scan FROM subtree_scans;
         DROP TABLE subtree_scans;",
    )?;
    let mut after = 0_i64;
    let mut select = connection.prepare(
        "SELECT e.id, r.id, e.root, e.path, e.parent, e.object, e.data, e.extension
         FROM entries e
         JOIN roots_v4 r ON r.path = e.root
         WHERE e.id > ?1
         ORDER BY e.id
         LIMIT 1024",
    )?;
    let mut insert = connection.prepare(
        "INSERT INTO entries_v4(id, root_id, parent, name, object, data, extension)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
    )?;
    loop {
        let mut rows = select.query([after])?;
        let mut count = 0_usize;
        while let Some(row) = rows.next()? {
            count += 1;
            let id: i64 = row.get(0)?;
            let root_id: i64 = row.get(1)?;
            let root_bytes: Vec<u8> = row.get(2)?;
            let path_bytes: Vec<u8> = row.get(3)?;
            let parent: Option<i64> = row.get(4)?;
            let object: Option<Vec<u8>> = row.get(5)?;
            let data_bytes: Vec<u8> = row.get(6)?;
            let extension: Option<Vec<u8>> = row.get(7)?;
            after = id;
            let name = if parent.is_none() {
                path_bytes
            } else {
                entry_name(&NativePath(root_bytes), &NativePath(path_bytes))?.0
            };
            let compact = encode_data(&decode_data(&data_bytes)?)?;
            insert.execute(rusqlite::params![
                id, root_id, parent, name, object, compact, extension
            ])?;
        }
        if count == 0 {
            break;
        }
    }
    drop(select);
    drop(insert);
    connection.execute_batch(
        "DROP TABLE entries;
         DROP TABLE roots;
         ALTER TABLE roots_v4 RENAME TO roots;
         ALTER TABLE entries_v4 RENAME TO entries;
         CREATE UNIQUE INDEX entries_root_entry ON entries(root_id) WHERE parent IS NULL;
         CREATE INDEX children ON entries(root_id, parent, id);
         CREATE INDEX entries_by_root ON entries(root_id, id);
         CREATE INDEX objects ON entries(root_id, object) WHERE object IS NOT NULL;",
    )?;
    queries::batch(
        connection,
        "CreateExtensionIndex",
        sqlite_sql!("extension_index"),
    )?;
    queries::batch(
        connection,
        "CreateSubtreeScans",
        sqlite_sql!("subtree_scans"),
    )?;
    connection.execute_batch(
        "INSERT INTO subtree_scans(root, entry, path, scan) SELECT root, entry, path, scan FROM subtree_scans_v4;
         DROP TABLE subtree_scans_v4;",
    )?;
    connection.pragma_update(None, "user_version", VERSION)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::*;
    use crate::snapshot::{ByteSizes, Bytes, Counts, EntryKind};

    fn zero_data(kind: EntryKind) -> Data {
        let zero_bytes = ByteSizes {
            apparent: Bytes::Known(0),
            allocated: Bytes::Known(0),
        };
        Data {
            metadata: Metadata {
                kind,
                object: None,
                links: Some(1),
                bytes: zero_bytes,
                observed: None,
                object_observed: None,
                modified: None,
                created: None,
                direct: Coverage::Complete,
                stale: false,
            },
            rollup: Rollup {
                coverage: Coverage::Complete,
                contribution: Some(zero_bytes),
                counts: Counts {
                    files: if kind == EntryKind::File { 1 } else { 0 },
                    directories: 0,
                },
                newest: None,
                earliest: None,
            },
        }
    }

    #[test]
    fn migrates_legacy_v1_with_root_and_path_columns() {
        let dir = tempfile::tempdir().unwrap();
        let root = normalized(&dir.path().join("legacy-v1-root")).unwrap();
        let file = normalized(&root.join("report.PDF")).unwrap();
        let db = dir.path().join("v1.sqlite3");

        let conn = connect(&db, true, true).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE state(revision INTEGER NOT NULL);
             INSERT INTO state VALUES (1);
             CREATE TABLE roots(path BLOB PRIMARY KEY, revision INTEGER NOT NULL, scan BLOB, reference BLOB);
             CREATE TABLE entries(id INTEGER PRIMARY KEY AUTOINCREMENT, root BLOB NOT NULL REFERENCES roots(path), path BLOB NOT NULL, parent INTEGER REFERENCES entries(id), object BLOB, data BLOB NOT NULL, UNIQUE(root, path));
             CREATE TABLE clocks(root BLOB NOT NULL, path BLOB NOT NULL, stamp BLOB NOT NULL, PRIMARY KEY(root, path));
             CREATE TABLE commits(revision INTEGER PRIMARY KEY, data BLOB NOT NULL);",
        )
        .unwrap();
        let root_native = NativePath::new(&root);
        let file_native = NativePath::new(&file);
        conn.execute(
            "INSERT INTO roots(path, revision) VALUES (?1, 1)",
            [&root_native.0],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO entries(id, root, path, parent, data) VALUES (1, ?1, ?1, NULL, ?2)",
            rusqlite::params![
                &root_native.0,
                bincode::serialize(&zero_data(EntryKind::Directory)).unwrap()
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO entries(id, root, path, parent, data) VALUES (2, ?1, ?2, 1, ?3)",
            rusqlite::params![
                &root_native.0,
                &file_native.0,
                bincode::serialize(&zero_data(EntryKind::File)).unwrap()
            ],
        )
        .unwrap();
        conn.pragma_update(None, "application_id", APPLICATION_ID)
            .unwrap();
        conn.pragma_update(None, "user_version", 1).unwrap();
        drop(conn);

        let migrated = Index::open(&db).unwrap();
        let read = migrated.read().unwrap();
        let found = read.by_path(&root, &file).unwrap().unwrap();
        assert_eq!(found.entry.id, EntryId(2));
        assert_eq!(found.entry.path, file);
        let by_ext = read
            .entries_by_extension(&root, Some(OsStr::new("pdf")), None, 10)
            .unwrap();
        assert_eq!(by_ext.len(), 1);
        assert_eq!(by_ext[0].entry.path, file);
        let auto_vacuum: i64 = read
            .connection
            .query_row("PRAGMA auto_vacuum", [], |row| row.get(0))
            .unwrap();
        assert_eq!(auto_vacuum, 2);
    }

    #[test]
    fn migrates_large_v3_and_shrinks_physical_database_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = normalized(
            &dir.path()
                .join("very-long-v3-root-directory-name-for-compaction-test"),
        )
        .unwrap();
        let nested =
            normalized(&root.join("deeply-nested-subdirectory-segment-with-long-name")).unwrap();
        let db = dir.path().join("large-v3.sqlite3");

        let mut conn = connect(&db, true, true).unwrap();
        conn.execute_batch(
            "PRAGMA auto_vacuum=NONE;
             PRAGMA journal_mode=WAL;
             CREATE TABLE state(revision INTEGER NOT NULL);
             INSERT INTO state VALUES (1);
             CREATE TABLE roots(path BLOB PRIMARY KEY, revision INTEGER NOT NULL, scan BLOB, reference BLOB);
             CREATE TABLE entries(id INTEGER PRIMARY KEY AUTOINCREMENT, root BLOB NOT NULL REFERENCES roots(path), path BLOB NOT NULL, parent INTEGER REFERENCES entries(id), object BLOB, data BLOB NOT NULL, extension BLOB, UNIQUE(root, path));
             CREATE TABLE clocks(root BLOB NOT NULL, path BLOB NOT NULL, stamp BLOB NOT NULL, incarnation BLOB, PRIMARY KEY(root, path));
             CREATE TABLE commits(revision INTEGER PRIMARY KEY, data BLOB NOT NULL, format INTEGER NOT NULL, payload_size INTEGER);
             CREATE TABLE commit_chunks(revision INTEGER NOT NULL REFERENCES commits(revision) ON DELETE CASCADE, ordinal INTEGER NOT NULL, data BLOB NOT NULL, PRIMARY KEY(revision, ordinal)) WITHOUT ROWID;
             CREATE TABLE subtree_scans(root BLOB NOT NULL REFERENCES roots(path), entry INTEGER NOT NULL REFERENCES entries(id) ON DELETE CASCADE, path BLOB NOT NULL, scan BLOB NOT NULL, PRIMARY KEY(root, entry));
             CREATE INDEX files_by_extension ON entries(root, extension, id) WHERE extension IS NOT NULL;",
        )
        .unwrap();
        let root_native = NativePath::new(&root);
        let nested_native = NativePath::new(&nested);
        let dir_data = bincode::serialize(&zero_data(EntryKind::Directory)).unwrap();
        let file_data = bincode::serialize(&zero_data(EntryKind::File)).unwrap();
        let ext = NativePath::new(Path::new("txt")).0;

        let tx = conn.transaction().unwrap();
        tx.execute(
            "INSERT INTO roots(path, revision) VALUES (?1, 1)",
            [&root_native.0],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO entries(id, root, path, parent, data) VALUES (1, ?1, ?1, NULL, ?2)",
            rusqlite::params![&root_native.0, &dir_data],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO entries(id, root, path, parent, data) VALUES (2, ?1, ?2, 1, ?3)",
            rusqlite::params![&root_native.0, &nested_native.0, &dir_data],
        )
        .unwrap();
        {
            let mut insert = tx
                .prepare(
                    "INSERT INTO entries(id, root, path, parent, data, extension) VALUES (?1, ?2, ?3, 2, ?4, ?5)",
                )
                .unwrap();
            for i in 0..4000_i64 {
                let leaf = normalized(&nested.join(format!("item-{i:04}.txt"))).unwrap();
                let leaf_native = NativePath::new(&leaf);
                insert
                    .execute(rusqlite::params![
                        i + 3,
                        &root_native.0,
                        &leaf_native.0,
                        &file_data,
                        &ext
                    ])
                    .unwrap();
            }
        }
        tx.pragma_update(None, "application_id", APPLICATION_ID)
            .unwrap();
        tx.pragma_update(None, "user_version", 3).unwrap();
        tx.commit().unwrap();
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
        drop(conn);

        let before_size = std::fs::metadata(&db).unwrap().len();
        let migrated = Index::open(&db).unwrap();
        let after_size = std::fs::metadata(&db).unwrap().len();
        assert!(
            after_size < before_size,
            "expected v3->v4 migration to shrink database file: before={before_size} after={after_size}"
        );

        let read = migrated.read().unwrap();
        let auto_vacuum: i64 = read
            .connection
            .query_row("PRAGMA auto_vacuum", [], |row| row.get(0))
            .unwrap();
        assert_eq!(auto_vacuum, 2);

        let sample = normalized(&nested.join("item-3999.txt")).unwrap();
        let found = read.by_path(&root, &sample).unwrap().unwrap();
        assert_eq!(found.entry.id, EntryId(4002));
        assert_eq!(found.entry.path, sample);
    }
}
