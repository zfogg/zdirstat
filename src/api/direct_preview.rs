//! Disk-backed, non-authoritative preview of one fresh direct-MFT stream.
//!
//! The identity table is temporary and is removed with the preview. It fences
//! IDs and native paths across batches without retaining a full tree in RAM.
use crate::{
    index::{
        IndexedEntry, NativePath, Revision,
        preview::{PreviewDirectory, PreviewIndex},
    },
    scan::Observation,
    snapshot::{
        ByteAttribution, ByteSizes, Bytes, Coverage, EntryKind, ScanIssue, Snapshot, SnapshotTimes,
    },
};
use rusqlite::{Connection, OptionalExtension, params};
use std::{
    io,
    path::{Path, PathBuf},
    sync::Arc,
    time::SystemTime,
};

pub(crate) struct DirectPreview {
    // Close the identity database before the temporary preview directory.
    identities: Connection,
    preview: PreviewIndex,
    root: PathBuf,
    scope: PathBuf,
    files: u64,
    poisoned: bool,
    started: SystemTime,
}

/// Load a fresh direct stream without consulting a previous snapshot. The
/// staging databases are temporary and do not become the service index.
pub async fn load_fresh_direct(
    client: &super::Client,
    requested: &Path,
    progress: &dyn crate::loading::LoadingProgressReporter,
) -> Result<Snapshot, super::Error> {
    use super::{direct_live::DirectLiveEvent, direct_mft::DirectContinuity};
    let (root, scope, mut stream) = client
        .start_fresh_direct_mft(requested, progress, || false)
        .await?;
    if stream.continuity() == DirectContinuity::Unknown {
        return Err(super::Error::DirectUnavailable);
    }
    let instance = stream.instance().to_owned();
    let mut preview = DirectPreview::new(root.clone(), scope)?;
    loop {
        match stream.recv().await? {
            DirectLiveEvent::Batch {
                entries,
                directories,
                ..
            } => {
                preview.ingest(&entries, &directories)?;
                progress.report(crate::loading::LoadingProgress {
                    kind: crate::loading::LoadingKind::Files,
                    completed: preview.files(),
                    total: None,
                });
            }
            DirectLiveEvent::Finished { .. } => {
                client.verify_direct_mft_root(&root, &instance).await?;
                let snapshot = preview.snapshot()?;
                client.verify_direct_mft_root(&root, &instance).await?;
                progress.report(crate::loading::LoadingProgress {
                    kind: crate::loading::LoadingKind::Files,
                    completed: preview.files(),
                    total: Some(preview.files()),
                });
                return Ok(snapshot);
            }
            DirectLiveEvent::Invalidated { .. } => return Err(super::Error::DirectResnapshot),
        }
    }
}

impl DirectPreview {
    pub(crate) fn new(root: PathBuf, scope: PathBuf) -> io::Result<Self> {
        if !root.is_absolute()
            || !scope.starts_with(&root)
            || scope
                .components()
                .any(|part| matches!(part, std::path::Component::ParentDir))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid direct preview scope",
            ));
        }
        let started = SystemTime::now();
        let mut preview = PreviewIndex::new(root.clone())?;
        let owner = preview.owner();
        let identities = Connection::open(owner.path().join("direct-identities.sqlite"))
            .map_err(io::Error::other)?;
        identities.execute_batch("CREATE TABLE identities (id BLOB PRIMARY KEY, path BLOB NOT NULL UNIQUE, directory INTEGER NOT NULL) WITHOUT ROWID;")
            .map_err(io::Error::other)?;
        identities
            .execute(
                "INSERT INTO identities VALUES (?1, ?2, 1)",
                params![1_u64.to_be_bytes().as_slice(), NativePath::new(&root).0],
            )
            .map_err(io::Error::other)?;
        // The root is a scope placeholder, not a complete metadata claim.
        preview.accept_provisional(&Observation {
            path: root.clone(),
            kind: EntryKind::Directory,
            object: None,
            links: None,
            bytes: ByteSizes {
                apparent: Bytes::Unknown,
                allocated: Bytes::Unknown,
            },
            observed_at: started,
            modified_at: None,
            created_at: None,
        })?;
        Ok(Self {
            identities,
            preview,
            root,
            scope,
            files: 0,
            poisoned: false,
            started,
        })
    }

    pub(crate) fn ingest(
        &mut self,
        entries: &[IndexedEntry],
        directories: &[super::direct_mft::DirectoryProgress],
    ) -> io::Result<()> {
        if self.poisoned {
            return Err(io::Error::other("direct preview is invalidated"));
        }
        let result = self.ingest_batch(entries, directories);
        if result.is_err() {
            self.poisoned = true;
        }
        result
    }

    fn ingest_batch(
        &mut self,
        entries: &[IndexedEntry],
        directories: &[super::direct_mft::DirectoryProgress],
    ) -> io::Result<()> {
        if entries.len() > super::direct_live::MAX_BATCH_ITEMS
            || directories.len() > super::direct_live::MAX_DIRECTORY_UPDATES
            || super::direct_live::validate_entry_bytes(entries).is_err()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "direct preview batch exceeds its limit",
            ));
        }
        let transaction = self.identities.transaction().map_err(io::Error::other)?;
        let mut observations = Vec::with_capacity(entries.len());
        for indexed in entries {
            let entry = &indexed.entry;
            let parent = entry
                .parent
                .ok_or_else(|| io::Error::other("direct preview entry has no parent"))?;
            let path = &entry.path;
            if entry.id.0 <= 1
                || entry.id == parent
                || !path.starts_with(&self.root)
                || path == &self.root
                || path
                    .components()
                    .any(|part| matches!(part, std::path::Component::ParentDir))
                || entry.stale
                || entry.coverage == Coverage::Complete
                || indexed.direct_coverage == Coverage::Complete
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid direct preview observation",
                ));
            }
            let parent_row: Option<(Vec<u8>, bool)> = transaction
                .query_row(
                    "SELECT path, directory FROM identities WHERE id = ?1",
                    [parent.0.to_be_bytes().as_slice()],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(io::Error::other)?;
            let (parent_path, is_directory) = parent_row.ok_or_else(|| {
                io::Error::other("direct preview observation arrived before its parent")
            })?;
            if !is_directory
                || path.parent().map(NativePath::new).map(|path| path.0) != Some(parent_path)
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "direct preview parent identity mismatch",
                ));
            }
            transaction
                .execute(
                    "INSERT INTO identities VALUES (?1, ?2, ?3)",
                    params![
                        entry.id.0.to_be_bytes().as_slice(),
                        NativePath::new(path).0,
                        entry.kind == EntryKind::Directory
                    ],
                )
                .map_err(|error| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("duplicate direct preview identity: {error}"),
                    )
                })?;
            observations.push(Observation {
                path: path.clone(),
                kind: entry.kind,
                object: entry.object,
                links: indexed.links,
                bytes: entry.observed_bytes,
                observed_at: entry.observed_at.ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "direct observation lacks a timestamp",
                    )
                })?,
                modified_at: entry.modified_at,
                created_at: entry.created_at,
            });
        }
        for directory in directories {
            let valid: Option<bool> = transaction
                .query_row(
                    "SELECT directory FROM identities WHERE id = ?1",
                    [directory.id.0.to_be_bytes().as_slice()],
                    |row| row.get(0),
                )
                .optional()
                .map_err(io::Error::other)?;
            if valid != Some(true) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "unknown direct preview directory",
                ));
            }
        }
        transaction.commit().map_err(io::Error::other)?;
        for observation in observations {
            if observation.kind == EntryKind::File {
                self.files = self.files.saturating_add(1);
            }
            self.preview.accept_provisional(&observation)?;
        }
        Ok(())
    }

    pub(crate) fn publish(&mut self) -> io::Result<bool> {
        if self.poisoned {
            return Err(io::Error::other("direct preview is invalidated"));
        }
        let result = self.publish_inner();
        if result.is_err() {
            self.poisoned = true;
        }
        result
    }
    fn publish_inner(&mut self) -> io::Result<bool> {
        self.preview.flush()?;
        let kind: Option<bool> = self
            .identities
            .query_row(
                "SELECT directory FROM identities WHERE path = ?1",
                [NativePath::new(&self.scope).0],
                |row| row.get(0),
            )
            .optional()
            .map_err(io::Error::other)?;
        if kind == Some(false) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "requested direct scope is not a directory",
            ));
        }
        Ok(kind == Some(true))
    }
    pub(crate) fn scope(&self) -> &Path {
        &self.scope
    }
    pub(crate) fn database(&self) -> PathBuf {
        self.preview.database()
    }
    pub(crate) fn owner(&self) -> Arc<PreviewDirectory> {
        self.preview.owner()
    }
    pub(crate) fn revision(&self) -> Revision {
        self.preview.revision()
    }
    pub(crate) fn files(&self) -> u64 {
        self.files
    }

    /// Materialize the selected scope for a noninteractive renderer. The
    /// temporary index is read in pages; allocation failures are explicit.
    pub(crate) fn snapshot(&mut self) -> io::Result<Snapshot> {
        if !self.publish()? {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "requested directory was not observed during the refresh",
            ));
        }
        let read = crate::index::Index::read_existing(self.database()).map_err(io::Error::other)?;
        let root = read
            .by_path(&self.root, &self.scope)
            .map_err(io::Error::other)?
            .ok_or_else(|| io::Error::other("direct preview scope disappeared"))?
            .entry;
        let mut entries = Vec::new();
        let mut after = None;
        loop {
            let page = read
                .entries_after(&self.root, after, 512)
                .map_err(io::Error::other)?;
            if page.is_empty() {
                break;
            }
            after = page.last().map(|entry| entry.entry.id);
            entries.try_reserve(page.len()).map_err(io::Error::other)?;
            for indexed in page {
                let mut entry = indexed.entry;
                if !entry.path.starts_with(&self.scope) {
                    continue;
                }
                if entry.id == root.id {
                    entry.parent = None;
                }
                entries.push(entry);
            }
        }
        Snapshot::new(
            root.id,
            entries,
            SnapshotTimes {
                started_at: self.started,
                finished_at: SystemTime::now(),
                reference_at: self.started,
            },
            ByteAttribution::OncePerObject,
            vec![ScanIssue {
                path: self.scope.clone(),
                kind: io::ErrorKind::Unsupported,
                message:
                    "Direct MFT results are provisional; notifications can be delayed or missed"
                        .into(),
            }],
        )
        .map_err(io::Error::other)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::direct_mft::{LinkIdentity, ObservedLink};

    fn entry(id: u64, parent: u64, path: PathBuf, kind: EntryKind) -> IndexedEntry {
        ObservedLink {
            id,
            parent_id: parent,
            link: LinkIdentity {
                parent,
                reference: id,
                name: path.file_name().unwrap().to_owned(),
            },
            observation: Observation {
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
    fn preview_is_disk_backed_scoped_and_partial() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let scope = root.join("sub");
        let mut preview = DirectPreview::new(root.clone(), scope.clone()).unwrap();
        assert!(!preview.publish().unwrap());
        preview
            .ingest(
                &[
                    entry(2, 1, scope.clone(), EntryKind::Directory),
                    entry(3, 2, scope.join("fresh"), EntryKind::File),
                ],
                &[],
            )
            .unwrap();
        assert!(preview.publish().unwrap());
        assert_eq!(preview.files(), 1);
        let read = crate::index::Index::read_existing(preview.database()).unwrap();
        let child = read.by_path(&root, &scope.join("fresh")).unwrap().unwrap();
        assert_eq!(child.entry.coverage, Coverage::Partial);
        assert_eq!(child.entry.observed_bytes.apparent, Bytes::Known(7));
        let directory = read.by_path(&root, &scope).unwrap().unwrap();
        assert_eq!(directory.entry.coverage, Coverage::Partial);
        assert!(!preview.owner().path().as_os_str().is_empty());
        drop(read);
        let snapshot = preview.snapshot().unwrap();
        assert_eq!(snapshot.root().path, scope);
        assert!(
            snapshot
                .entries()
                .any(|entry| entry.path.ends_with("fresh"))
        );
        assert!(snapshot.entries().all(|entry| !entry.stale));
        assert!(
            snapshot
                .issues()
                .iter()
                .any(|issue| issue.message.contains("provisional"))
        );
    }

    #[test]
    fn preview_accepts_large_bounded_live_batches() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let mut preview = DirectPreview::new(root.clone(), root.clone()).unwrap();
        let entries: Vec<_> = (2..1026)
            .map(|id| entry(id, 1, root.join(format!("file-{id}")), EntryKind::File))
            .collect();
        preview.ingest(&entries, &[]).unwrap();
        assert!(preview.publish().unwrap());
        assert_eq!(preview.files(), 1024);
        let read = crate::index::Index::read_existing(preview.database()).unwrap();
        assert!(
            read.by_path(&root, &root.join("file-1025"))
                .unwrap()
                .is_some()
        );
        drop(read);
        let oversized = vec![entries[0].clone(); super::super::direct_live::MAX_BATCH_ITEMS + 1];
        assert!(preview.ingest(&oversized, &[]).is_err());

        let mut byte_bounded = DirectPreview::new(root.clone(), root.clone()).unwrap();
        let large = entry(
            2,
            1,
            root.join("x".repeat(4 * 1024 * 1024)),
            EntryKind::File,
        );
        assert!(byte_bounded.ingest(&[large], &[]).is_err());
        assert!(byte_bounded.publish().is_err());
    }

    #[test]
    fn preview_fails_closed_on_stale_or_inconsistent_identity() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let mut preview = DirectPreview::new(root.clone(), root.clone()).unwrap();
        preview
            .ingest(&[entry(2, 1, root.join("sub"), EntryKind::Directory)], &[])
            .unwrap();
        preview.publish().unwrap();
        assert!(
            preview
                .ingest(&[entry(3, 2, root.join("wrong"), EntryKind::File)], &[])
                .is_err()
        );
        assert!(preview.publish().is_err());
        assert!(preview.ingest(&[], &[]).is_err());

        let mut duplicate = DirectPreview::new(root.clone(), root.clone()).unwrap();
        duplicate
            .ingest(&[entry(2, 1, root.join("same"), EntryKind::File)], &[])
            .unwrap();
        assert!(
            duplicate
                .ingest(&[entry(2, 1, root.join("other"), EntryKind::File)], &[])
                .is_err()
        );
    }
}
