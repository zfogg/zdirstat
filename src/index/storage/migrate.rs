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
        queries::batch(
            connection,
            "CreateExtensionIndex",
            sqlite_sql!("extension_index"),
        )?;
    } else {
        connection.execute_batch(
            "CREATE INDEX IF NOT EXISTS files_by_extension ON entries(root_id, extension, id) WHERE extension IS NOT NULL;",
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
