//! Disk-backed, non-authoritative observations from one scan generation.
//!
//! This index is separate from the committed index: a refresh must never show
//! an old row as if it had been observed by the new scan.

use std::{
    io,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::SystemTime,
};

use crate::{
    index::{Change, Index, Revision, Update},
    scan::{Observation, ScanEvent},
    snapshot::{Coverage, EntryKind},
};

const BATCH: usize = 256;

pub(super) struct PreviewIndex {
    // Drop the database before the directory on Windows.
    index: Index,
    directory: Arc<PreviewDirectory>,
    root: PathBuf,
    pending: Vec<Change>,
    revision: Revision,
    last_parent: Option<(PathBuf, bool)>,
    failed_directory: bool,
}

pub(super) struct PreviewDirectory {
    directory: tempfile::TempDir,
    _registration: crate::scan::internal_paths::InternalDirectory,
    installed: AtomicBool,
}

impl PreviewDirectory {
    pub fn acknowledge(&self) {
        self.installed.store(true, Ordering::Release);
    }
    pub fn installed(&self) -> bool {
        self.installed.load(Ordering::Acquire)
    }
}

impl PreviewIndex {
    pub fn new(root: PathBuf) -> io::Result<Self> {
        let directory = tempfile::Builder::new()
            .prefix("zdirstat-preview-")
            .tempdir()?;
        let registration =
            crate::scan::internal_paths::InternalDirectory::register(directory.path())?;
        let index =
            Index::open(directory.path().join("preview.sqlite")).map_err(io::Error::other)?;
        let directory = Arc::new(PreviewDirectory {
            directory,
            _registration: registration,
            installed: AtomicBool::new(false),
        });
        Ok(Self {
            index,
            directory,
            root,
            pending: Vec::with_capacity(BATCH),
            revision: Revision(0),
            last_parent: None,
            failed_directory: false,
        })
    }

    pub fn database(&self) -> PathBuf {
        self.directory.directory.path().join("preview.sqlite")
    }
    pub fn owner(&self) -> Arc<PreviewDirectory> {
        Arc::clone(&self.directory)
    }
    pub fn revision(&self) -> Revision {
        self.revision
    }

    pub fn accept(&mut self, event: ScanEvent<'_>) -> io::Result<()> {
        match event {
            ScanEvent::Observed(observation) => {
                if self.failed_directory {
                    let read = self.index.read().map_err(io::Error::other)?;
                    if read
                        .by_path(&self.root, &observation.path)
                        .map_err(io::Error::other)?
                        .is_some_and(|entry| entry.entry.stale)
                    {
                        return Ok(());
                    }
                }
                if !self.parent_allowed(&observation.path)? {
                    return Ok(());
                }
                if self
                    .last_parent
                    .as_ref()
                    .is_some_and(|(parent, _)| parent == &observation.path)
                {
                    self.last_parent = None;
                }
                self.pending.push(Change::Put {
                    observation: observation.clone(),
                    coverage: if observation.kind == EntryKind::Directory {
                        Coverage::Unobserved
                    } else {
                        Coverage::Complete
                    },
                });
                if self.pending.len() >= BATCH {
                    self.flush()?;
                }
            }
            ScanEvent::DirectoryFinished { path, coverage } => {
                self.finish_directory(path, coverage)?
            }
            // A fallback starts a new generation; the owner must replace this index.
            ScanEvent::Fallback => {
                return Err(io::Error::other("scan preview generation was reset"));
            }
            _ => {}
        }
        Ok(())
    }

    // Directory enumeration can fail after descendant work has already been
    // queued. A stale parent fences those late observations without retaining
    // an unbounded set of failed paths in memory.
    fn parent_allowed(&mut self, path: &Path) -> io::Result<bool> {
        if path == self.root {
            return Ok(true);
        }
        let parent = path
            .parent()
            .ok_or_else(|| io::Error::other("preview observation has no parent"))?;
        if let Some((cached, allowed)) = &self.last_parent
            && cached == parent
        {
            return Ok(*allowed);
        }
        if let Some(kind) = self.pending.iter().rev().find_map(|change| match change {
            Change::Put { observation, .. } if observation.path == parent => Some(observation.kind),
            _ => None,
        }) {
            if kind != EntryKind::Directory {
                return Err(io::Error::other(
                    "scan observation has a non-directory parent",
                ));
            }
            self.last_parent = Some((parent.to_owned(), true));
            return Ok(true);
        }
        let read = self.index.read().map_err(io::Error::other)?;
        let mut ancestor = parent;
        let allowed = loop {
            if let Some(entry) = read
                .by_path(&self.root, ancestor)
                .map_err(io::Error::other)?
            {
                if entry.entry.stale {
                    break false;
                }
                if ancestor == parent {
                    if entry.entry.kind != EntryKind::Directory {
                        return Err(io::Error::other(
                            "scan observation has a non-directory parent",
                        ));
                    }
                    break true;
                }
                return Err(io::Error::other(
                    "scan observation arrived before its parent",
                ));
            }
            if ancestor == self.root {
                return Err(io::Error::other("scan observation arrived before its root"));
            }
            ancestor = ancestor
                .parent()
                .ok_or_else(|| io::Error::other("preview observation is outside its root"))?;
        };
        self.last_parent = Some((parent.to_owned(), allowed));
        Ok(allowed)
    }

    pub fn flush(&mut self) -> io::Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let changes = std::mem::replace(&mut self.pending, Vec::with_capacity(BATCH));
        let update = Update::changes(self.root.clone(), self.revision, changes);
        if let Some(revision) = self
            .index
            .commit_revision(&[update])
            .map_err(io::Error::other)?
        {
            self.revision = revision;
        }
        Ok(())
    }

    fn finish_directory(&mut self, path: &Path, coverage: Coverage) -> io::Result<()> {
        if coverage != Coverage::Unobserved {
            if let Some(Change::Put { coverage: pending_coverage, .. }) = self.pending.iter_mut().rev().find(|change| {
                matches!(change, Change::Put { observation, .. } if observation.path == path)
            }) {
                *pending_coverage = coverage;
                return Ok(());
            }
        } else {
            self.flush()?;
        }
        let read = self.index.read().map_err(io::Error::other)?;
        let Some(directory) = read.by_path(&self.root, path).map_err(io::Error::other)? else {
            return Ok(());
        };
        drop(read);
        if coverage == Coverage::Unobserved {
            self.last_parent = None;
            self.failed_directory = true;
            loop {
                let read = self.index.read().map_err(io::Error::other)?;
                let children = read
                    .children_after(&self.root, directory.entry.id, None, BATCH as u32)
                    .map_err(io::Error::other)?;
                drop(read);
                if children.is_empty() {
                    break;
                }
                let at = SystemTime::now();
                self.pending
                    .extend(children.into_iter().map(|child| Change::Remove {
                        path: child.entry.path,
                        at,
                    }));
                self.flush()?;
            }
            self.pending.push(Change::MarkStale {
                path: path.to_owned(),
                at: SystemTime::now(),
            });
            return self.flush();
        }
        if directory.entry.stale {
            return Ok(());
        }
        let entry = directory.entry;
        self.pending.push(Change::Put {
            observation: Observation {
                path: entry.path,
                kind: entry.kind,
                object: entry.object,
                links: directory.links,
                bytes: entry.observed_bytes,
                observed_at: entry.observed_at.unwrap_or_else(SystemTime::now),
                modified_at: entry.modified_at,
                created_at: entry.created_at,
            },
            coverage,
        });
        if coverage == Coverage::Unobserved || self.pending.len() >= BATCH {
            self.flush()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::{ByteSizes, Bytes};

    fn observed(path: PathBuf, kind: EntryKind) -> Observation {
        Observation {
            path,
            kind,
            object: None,
            links: None,
            bytes: ByteSizes {
                apparent: Bytes::Known(1),
                allocated: Bytes::Known(1),
            },
            observed_at: SystemTime::now(),
            modified_at: None,
            created_at: None,
        }
    }

    #[test]
    fn streams_bounded_batches_and_invalidates_unobserved_children() {
        let fixture = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(fixture.path()).unwrap();
        let mut preview = PreviewIndex::new(root.clone()).unwrap();
        let directory = observed(root.clone(), EntryKind::Directory);
        preview.accept(ScanEvent::Observed(&directory)).unwrap();
        preview
            .accept(ScanEvent::DirectoryFinished {
                path: &root,
                coverage: Coverage::Complete,
            })
            .unwrap();
        assert_eq!(preview.pending.len(), 1);
        for number in 0..700 {
            let file = observed(root.join(format!("file-{number}")), EntryKind::File);
            preview.accept(ScanEvent::Observed(&file)).unwrap();
            assert!(preview.pending.len() < BATCH);
        }
        preview.flush().unwrap();
        let read = preview.index.read().unwrap();
        assert_eq!(
            read.by_path(&root, &root)
                .unwrap()
                .unwrap()
                .entry
                .descendants
                .files,
            700
        );
        assert_eq!(
            read.by_path(&root, &root).unwrap().unwrap().direct_coverage,
            Coverage::Complete
        );
        drop(read);
        preview
            .accept(ScanEvent::DirectoryFinished {
                path: &root,
                coverage: Coverage::Unobserved,
            })
            .unwrap();
        let read = preview.index.read().unwrap();
        let root_entry = read.by_path(&root, &root).unwrap().unwrap();
        assert_eq!(root_entry.entry.descendants.files, 0);
        assert_eq!(root_entry.direct_coverage, Coverage::Unobserved);
        assert!(root_entry.entry.stale);
        assert!(read.by_path(&root, &root.join("file-0")).unwrap().is_none());
        drop(read);
        // Work already queued by the scanner must not revive an unobserved tree.
        let late = observed(root.join("late"), EntryKind::File);
        preview.accept(ScanEvent::Observed(&late)).unwrap();
        preview.accept(ScanEvent::Observed(&directory)).unwrap();
        let replacement = observed(root.clone(), EntryKind::File);
        preview.accept(ScanEvent::Observed(&replacement)).unwrap();
        preview
            .accept(ScanEvent::DirectoryFinished {
                path: &root,
                coverage: Coverage::Complete,
            })
            .unwrap();
        preview.flush().unwrap();
        let read = preview.index.read().unwrap();
        assert!(read.by_path(&root, &root.join("late")).unwrap().is_none());
        assert!(read.by_path(&root, &root).unwrap().unwrap().entry.stale);
    }

    #[test]
    fn late_descendants_of_failed_directory_are_discarded_but_siblings_continue() {
        let fixture = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(fixture.path()).unwrap();
        let mut preview = PreviewIndex::new(root.clone()).unwrap();
        for path in [
            root.clone(),
            root.join("failed"),
            root.join("failed/child"),
            root.join("good"),
        ] {
            let observation = observed(path, EntryKind::Directory);
            preview.accept(ScanEvent::Observed(&observation)).unwrap();
        }
        preview
            .accept(ScanEvent::DirectoryFinished {
                path: &root.join("failed"),
                coverage: Coverage::Unobserved,
            })
            .unwrap();
        let late = observed(root.join("failed/child/late"), EntryKind::File);
        let good = observed(root.join("good/fresh"), EntryKind::File);
        preview.accept(ScanEvent::Observed(&late)).unwrap();
        preview.accept(ScanEvent::Observed(&good)).unwrap();
        preview.flush().unwrap();
        let read = preview.index.read().unwrap();
        assert!(
            read.by_path(&root, &root.join("failed/child/late"))
                .unwrap()
                .is_none()
        );
        assert!(
            read.by_path(&root, &root.join("failed"))
                .unwrap()
                .unwrap()
                .entry
                .stale
        );
        assert!(
            read.by_path(&root, &root.join("good/fresh"))
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn temporary_database_outlives_cloned_local_clients() {
        let fixture = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(fixture.path()).unwrap();
        let mut preview = PreviewIndex::new(root.clone()).unwrap();
        preview
            .accept(ScanEvent::Observed(&observed(root, EntryKind::Directory)))
            .unwrap();
        preview.flush().unwrap();
        let database = preview.database();
        let directory = database.parent().unwrap().to_owned();
        let owner = preview.owner();
        let local =
            crate::api::LocalIndex::open_with_owner(&database, Some(owner.clone())).unwrap();
        let client = local.client();
        let read = local.index().read().unwrap();
        drop(owner);
        drop(preview);
        drop(local);
        assert!(
            directory.exists(),
            "a live client still owns the preview index"
        );
        drop(client);
        assert!(
            directory.exists(),
            "a pinned read still owns the preview index"
        );
        drop(read);
        assert!(
            !directory.exists(),
            "the preview directory should be removed after its last client"
        );
    }
}
