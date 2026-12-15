//! Disposable uniqueness and directory queue for a direct-MFT read.
//!
//! This stage stores path identity only, never file sizes or timestamps. It
//! lives in a protected temporary directory and is removed when dropped.
use std::{
    io,
    path::{Path, PathBuf},
};

use rusqlite::{Connection, OptionalExtension, params};

use crate::{
    index::{IndexedEntry, NativePath, preview::require_preview_space},
    snapshot::{EntryId, EntryKind},
};

use super::Error;

const SPACE_CHECK_INTERVAL: usize = 256;

pub(super) struct DirectTraversalStage {
    // The connection must close before the temporary file is removed on Windows.
    connection: Connection,
    _file: tempfile::TempPath,
    directory: PathBuf,
    since_space_check: usize,
}

fn storage(error: impl std::fmt::Display) -> Error {
    Error::Transport(io::Error::other(format!(
        "temporary direct MFT traversal: {error}"
    )))
}

fn check_space(directory: &Path) -> Result<(), Error> {
    let contextual = |error: io::Error| {
        Error::Transport(io::Error::new(
            error.kind(),
            format!("temporary direct MFT traversal: {error}"),
        ))
    };
    let available = crate::volumes::available_space(directory).map_err(contextual)?;
    require_preview_space(available, 0).map_err(contextual)
}

impl DirectTraversalStage {
    pub fn new(root: EntryId, path: &Path, directory: &Path) -> Result<Self, Error> {
        if !crate::scan::internal_paths::contains(directory) {
            return Err(Error::Protocol(
                "local MFT staging directory is not registered".into(),
            ));
        }
        check_space(directory)?;
        let file = tempfile::Builder::new()
            .prefix("traversal-")
            .suffix(".sqlite")
            .tempfile_in(directory)
            .map_err(storage)?
            .into_temp_path();
        let connection = Connection::open(&file).map_err(storage)?;
        connection.execute_batch(
            "PRAGMA journal_mode=MEMORY; PRAGMA synchronous=OFF; PRAGMA cache_size=-2048;\
             CREATE TABLE seen (id BLOB PRIMARY KEY, parent BLOB NOT NULL, name BLOB NOT NULL, UNIQUE(parent, name)) WITHOUT ROWID;\
             CREATE TABLE queue (sequence INTEGER PRIMARY KEY AUTOINCREMENT, id BLOB NOT NULL UNIQUE, path BLOB NOT NULL, position INTEGER NOT NULL);",
        ).map_err(storage)?;
        let mut stage = Self {
            connection,
            _file: file,
            directory: directory.to_owned(),
            since_space_check: 0,
        };
        stage
            .connection
            .execute(
                "INSERT INTO seen(id, parent, name) VALUES (?1, ?1, X'')",
                params![root.0.to_be_bytes().as_slice()],
            )
            .map_err(storage)?;
        stage
            .connection
            .execute(
                "INSERT INTO queue(id, path, position) VALUES (?1, ?2, 0)",
                params![root.0.to_be_bytes().as_slice(), NativePath::new(path).0],
            )
            .map_err(storage)?;
        stage.since_space_check = 2;
        Ok(stage)
    }

    /// Atomically validate a bounded page and enqueue its child directories.
    pub fn append(
        &mut self,
        parent: EntryId,
        entries: &[IndexedEntry],
        start: usize,
    ) -> Result<(), Error> {
        if entries.len() > super::MAX_QUERY_PAGE as usize {
            return Err(Error::Protocol(
                "direct MFT traversal page limit exceeded".into(),
            ));
        }
        if self.since_space_check >= SPACE_CHECK_INTERVAL {
            check_space(&self.directory)?;
            self.since_space_check = 0;
        }
        let transaction = self.connection.transaction().map_err(storage)?;
        for (offset, indexed) in entries.iter().enumerate() {
            let entry = &indexed.entry;
            if entry.parent != Some(parent) {
                return Err(Error::DirectResnapshot);
            }
            let name = entry.path.file_name().ok_or(Error::DirectResnapshot)?;
            let id = entry.id.0.to_be_bytes();
            let parent_bytes = parent.0.to_be_bytes();
            let name = NativePath::new(Path::new(name));
            match transaction.execute(
                "INSERT INTO seen(id, parent, name) VALUES (?1, ?2, ?3)",
                params![id.as_slice(), parent_bytes.as_slice(), name.0],
            ) {
                Ok(_) => {}
                Err(rusqlite::Error::SqliteFailure(error, _))
                    if error.code == rusqlite::ErrorCode::ConstraintViolation =>
                {
                    return Err(Error::DirectResnapshot);
                }
                Err(error) => return Err(storage(error)),
            }
            if entry.kind == EntryKind::Directory {
                let position = start
                    .checked_add(offset)
                    .and_then(|value| i64::try_from(value).ok())
                    .ok_or_else(|| {
                        Error::Protocol("temporary MFT traversal position overflow".into())
                    })?;
                transaction
                    .execute(
                        "INSERT INTO queue(id, path, position) VALUES (?1, ?2, ?3)",
                        params![id.as_slice(), NativePath::new(&entry.path).0, position],
                    )
                    .map_err(storage)?;
            }
        }
        transaction.commit().map_err(storage)?;
        self.since_space_check = self.since_space_check.saturating_add(entries.len());
        Ok(())
    }

    pub fn next(&mut self) -> Result<Option<(EntryId, PathBuf, usize)>, Error> {
        let transaction = self.connection.transaction().map_err(storage)?;
        let row: Option<(i64, Vec<u8>, Vec<u8>, i64)> = transaction
            .query_row(
                "SELECT sequence, id, path, position FROM queue ORDER BY sequence LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()
            .map_err(storage)?;
        let Some((sequence, bytes, path, position)) = row else {
            return Ok(None);
        };
        let id: [u8; 8] = bytes
            .try_into()
            .map_err(|_| Error::Protocol("invalid temporary MFT identity".into()))?;
        let path = NativePath(path).decode().map_err(storage)?;
        transaction
            .execute("DELETE FROM queue WHERE sequence = ?1", [sequence])
            .map_err(storage)?;
        transaction.commit().map_err(storage)?;
        let position = usize::try_from(position).map_err(storage)?;
        Ok(Some((EntryId(u64::from_be_bytes(id)), path, position)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::direct_mft::{LinkIdentity, ObservedLink};
    use crate::snapshot::{ByteSizes, Bytes};
    use std::time::SystemTime;

    fn entry(id: u64, parent: u64, path: PathBuf, kind: EntryKind) -> IndexedEntry {
        ObservedLink {
            id,
            parent_id: parent,
            link: LinkIdentity {
                parent,
                reference: id,
                name: path.file_name().unwrap().to_owned(),
            },
            observation: crate::scan::Observation {
                path,
                kind,
                object: None,
                links: Some(1),
                bytes: ByteSizes {
                    apparent: Bytes::Known(7),
                    allocated: Bytes::Known(8),
                },
                observed_at: SystemTime::UNIX_EPOCH,
                modified_at: None,
                created_at: None,
            },
        }
        .into_provisional_indexed()
    }

    #[test]
    fn pages_are_atomic_and_directory_queue_preserves_order_and_native_paths() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        assert!(DirectTraversalStage::new(EntryId(1), root, root).is_err());
        let protected = crate::index::preview::PreviewDirectory::create(None).unwrap();
        let mut stage = DirectTraversalStage::new(EntryId(1), root, protected.path()).unwrap();
        let stage_path = stage._file.to_path_buf();
        assert!(crate::scan::internal_paths::contains(&stage_path));
        assert_eq!(
            stage.next().unwrap(),
            Some((EntryId(1), root.to_owned(), 0))
        );
        #[cfg(unix)]
        let first = {
            use std::os::unix::ffi::OsStringExt;
            root.join(std::ffi::OsString::from_vec(vec![b'd', 0xff]))
        };
        #[cfg(not(unix))]
        let first = root.join("directory");
        let directory = entry(2, 1, first.clone(), EntryKind::Directory);
        let file = entry(3, 1, root.join("file"), EntryKind::File);
        let oversized = vec![file.clone(); super::super::MAX_QUERY_PAGE as usize + 1];
        assert!(matches!(
            stage.append(EntryId(1), &oversized, 1),
            Err(Error::Protocol(_))
        ));
        assert!(matches!(
            stage.append(EntryId(1), &[directory.clone(), directory.clone()], 1),
            Err(Error::DirectResnapshot)
        ));
        stage
            .append(EntryId(1), &[directory, file.clone()], 1)
            .unwrap();
        assert_eq!(stage.next().unwrap(), Some((EntryId(2), first, 1)));
        assert_eq!(stage.next().unwrap(), None);
        assert!(matches!(
            stage.append(EntryId(1), &[file], 3),
            Err(Error::DirectResnapshot)
        ));
        let duplicate_name = entry(4, 1, root.join("file"), EntryKind::File);
        assert!(matches!(
            stage.append(EntryId(1), &[duplicate_name], 3),
            Err(Error::DirectResnapshot)
        ));
        drop(stage);
        assert!(!stage_path.exists());
        assert!(crate::scan::internal_paths::contains(&stage_path));
    }
}
