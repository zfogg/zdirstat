//! Direct, read-only snapshots from an existing index.
use crate::{
    flow::{InputFlowThrottle, TimedGate},
    loading::{LoadingReporter, SnapshotSource},
    scan::preview::{IncrementalSnapshotSource, ProgressiveSnapshot},
    snapshot::{EntryKind, Snapshot},
};
use std::{
    cell::{Cell, RefCell},
    ops::ControlFlow,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

pub struct LocalIndexSource {
    pub database: PathBuf,
    pub requested: PathBuf,
}

/// Select the deepest matching root from one pinned read. Equivalent root
/// spellings are rejected if no exact spelling disambiguates them.
pub(crate) fn resolve_local_scope(
    read: &super::Read,
    requested: &Path,
    canonical: &Path,
    cancelled: &dyn Fn() -> bool,
) -> Result<Option<(PathBuf, super::IndexedEntry)>, super::Error> {
    let mut roots = read.roots()?;
    roots.sort_by_key(|root| std::cmp::Reverse(root.components().count()));
    let mut selected: Option<(PathBuf, super::IndexedEntry, usize, bool)> = None;
    let mut ambiguous = false;
    for root in roots {
        if cancelled() {
            return Err(super::Error::Scan(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "local index loading cancelled",
            )));
        }
        let depth = root.components().count();
        if selected
            .as_ref()
            .is_some_and(|(_, _, best, _)| depth < *best)
        {
            break;
        }
        let mut entry = None;
        for path in [requested, canonical] {
            if let Some(mapped) = crate::query::scope_in_root(path, &root)
                && let Some(found) = read.by_path(&root, &mapped)?
            {
                entry = Some(found);
                break;
            }
        }
        if let Some(entry) = entry {
            let exact = requested.starts_with(&root);
            if let Some((_, _, _, old_exact)) = &selected {
                if *old_exact && !exact {
                    continue;
                }
                if *old_exact == exact {
                    ambiguous = true;
                    continue;
                }
            }
            selected = Some((root, entry, depth, exact));
            ambiguous = false;
        }
    }
    if ambiguous {
        return Err(super::Error::Invalid(
            "ambiguous local indexed root aliases",
        ));
    }
    Ok(selected.map(|(root, entry, _, _)| (root, entry)))
}
impl SnapshotSource for LocalIndexSource {
    fn load(
        &mut self,
        progress: &dyn LoadingReporter,
        publish: &mut dyn FnMut(Snapshot) -> ControlFlow<()>,
    ) -> Result<Snapshot, Box<dyn std::error::Error + Send + Sync>> {
        self.load_cancellable_with_preview(progress, &|| progress.is_cancelled(), publish)
    }
}

impl LocalIndexSource {
    /// Open and resolve an indexed directory on a single pinned read.
    pub fn open_pinned(
        &self,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<(super::Read, PathBuf, super::IndexedEntry), Box<dyn std::error::Error + Send + Sync>>
    {
        let requested = std::path::absolute(&self.requested)?;
        let canonical = dunce::canonicalize(&requested).unwrap_or_else(|_| requested.clone());
        let read = super::Index::read_existing(&self.database).map_err(|error| format!("cannot read local index {:?}: {error}. Start the indexer or use --server HOST --indexed to connect to the service.", self.database))?;
        let (root, entry) = resolve_local_scope(&read, &requested, &canonical, cancelled)?
            .ok_or_else(|| format!("path {requested:?} is not in local index {:?}, or its first scan is still pending", self.database))?;
        if entry.entry.kind != EntryKind::Directory {
            return Err(format!("indexed path {:?} is not a directory", entry.entry.path).into());
        }
        Ok((read, root, entry))
    }

    /// Publish bounded provisional views from the same pinned read as the final snapshot.
    pub(crate) fn load_cancellable_with_preview(
        &mut self,
        progress: &dyn LoadingReporter,
        cancelled: &dyn Fn() -> bool,
        publish: &mut dyn FnMut(Snapshot) -> ControlFlow<()>,
    ) -> Result<Snapshot, Box<dyn std::error::Error + Send + Sync>> {
        self.load_cancellable_with_preview_limit(
            progress,
            cancelled,
            publish,
            super::storage::MAX_ENTRIES as usize,
        )
    }

    pub(crate) fn load_cancellable_with_preview_limit(
        &mut self,
        progress: &dyn LoadingReporter,
        cancelled: &dyn Fn() -> bool,
        publish: &mut dyn FnMut(Snapshot) -> ControlFlow<()>,
        preview_limit: usize,
    ) -> Result<Snapshot, Box<dyn std::error::Error + Send + Sync>> {
        let mut preview = ProgressiveSnapshot::new(preview_limit);
        let mut gate = TimedGate::new(Duration::from_millis(500), Instant::now());
        let stopped = Cell::new(false);
        let preview_error = RefCell::new(None);
        let result = self.load_cancellable_with_entries(
            progress,
            &|| cancelled() || stopped.get(),
            &mut |entry| {
                let result = preview.accept_indexed(entry).and_then(|()| {
                    gate.changed();
                    if gate.take_ready(Instant::now()) {
                        preview.snapshot()
                    } else {
                        Ok(None)
                    }
                });
                match result {
                    Ok(Some(snapshot)) => {
                        if publish(snapshot).is_break() {
                            stopped.set(true);
                        }
                    }
                    Ok(None) => {}
                    Err(error) => {
                        *preview_error.borrow_mut() = Some(error);
                        stopped.set(true);
                    }
                }
            },
        );
        if let Some(error) = preview_error.into_inner() {
            return Err(error.into());
        }
        result
    }

    pub(crate) fn load_cancellable_with_entries(
        &mut self,
        progress: &dyn LoadingReporter,
        cancelled: &dyn Fn() -> bool,
        inspect: &mut dyn FnMut(&super::IndexedEntry),
    ) -> Result<Snapshot, Box<dyn std::error::Error + Send + Sync>> {
        fn check_cancelled(cancelled: &dyn Fn() -> bool) -> Result<(), super::Error> {
            if cancelled() {
                Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "local index loading cancelled",
                )
                .into())
            } else {
                Ok(())
            }
        }
        check_cancelled(cancelled)?;
        let (read, root, entry) = self.open_pinned(cancelled)?;
        // This count and the following snapshot come from the same
        // pinned read. It counts indexed paths, including hard links.
        progress.set_total(entry.entry.descendants.files);
        let snapshot = read
            .snapshot_scope_with(&root, &entry.entry.path, |entry| {
                check_cancelled(cancelled)?;
                inspect(entry);
                if entry.entry.kind == EntryKind::File {
                    progress.advance(1);
                }
                Ok(())
            })?
            .ok_or("the index has no committed snapshot yet")?;
        check_cancelled(cancelled)?;
        progress.finish();
        Ok(snapshot)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[cfg(windows)]
    #[test]
    fn local_index_accepts_nonverbatim_scope_for_verbatim_root() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir_all(root.join("nested")).unwrap();
        std::fs::write(root.join("nested/file"), b"data").unwrap();
        let root = std::fs::canonicalize(root).unwrap();
        let database = temp.path().join("index.sqlite3");
        let index = super::super::Index::open(&database).unwrap();
        let update = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        index.commit_revision(&[update]).unwrap();
        let requested = dunce::simplified(&root).join("nested");
        let tracker = crate::loading::LoadingTracker::new(crate::loading::LoadingKind::LocalIndex);
        let mut source = LocalIndexSource {
            database: database.clone(),
            requested: requested.clone(),
        };
        let snapshot = source
            .load(&tracker, &mut |_| ControlFlow::Continue(()))
            .unwrap();
        assert_eq!(snapshot.root().path, root.join("nested"));
        assert!(
            snapshot
                .entries()
                .any(|entry| entry.path == root.join("nested/file"))
        );
        let local = crate::api::LocalIndex::open(&database).unwrap();
        let resolved = local.resolve_directory(&requested).unwrap();
        assert_eq!(resolved.source.path, root);
        assert_eq!(resolved.directory.path, root.join("nested"));
    }

    #[cfg(windows)]
    #[test]
    fn local_index_root_aliases_require_unambiguous_spelling() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("file"), b"data").unwrap();
        let verbatim = std::fs::canonicalize(&root).unwrap();
        let ordinary = dunce::simplified(&verbatim).to_owned();
        let index = super::super::Index::open(temp.path().join("index.sqlite3")).unwrap();
        for path in [&verbatim, &ordinary] {
            let update = index.scan(path, |_| ControlFlow::Continue(())).unwrap();
            index.commit_revision(&[update]).unwrap();
        }
        let read = index.read().unwrap();
        let (exact, _) = resolve_local_scope(&read, &ordinary, &ordinary, &|| false)
            .unwrap()
            .unwrap();
        assert_eq!(exact, ordinary);
        let unknown_spelling = temp.path().join("different-spelling");
        let error =
            resolve_local_scope(&read, &unknown_spelling, &ordinary, &|| false).unwrap_err();
        assert!(error.to_string().contains("ambiguous"));
    }

    #[test]
    fn local_index_rows_build_a_partial_preview_with_committed_ids() {
        use crate::scan::preview::{IncrementalSnapshotSource, ProgressiveSnapshot};
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(root.join("directory")).unwrap();
        std::fs::write(root.join("directory").join("file"), b"data").unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let database = temp.path().join("index.sqlite3");
        let index = super::super::Index::open(&database).unwrap();
        let update = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        index.commit(&[update]).unwrap();
        let mut source = LocalIndexSource {
            database,
            requested: root,
        };
        let tracker = crate::loading::LoadingTracker::new(crate::loading::LoadingKind::LocalIndex);
        let mut preview = ProgressiveSnapshot::new(10);
        let mut first = None;
        let final_snapshot = source
            .load_cancellable_with_entries(&tracker, &|| false, &mut |entry| {
                preview.accept_indexed(entry).unwrap();
                if first.is_none() {
                    first = preview.snapshot().unwrap();
                }
            })
            .unwrap();
        let first = first.unwrap();
        assert_eq!(first.entries().len(), 1);
        assert_eq!(first.root().id, final_snapshot.root().id);
        assert_eq!(first.root().coverage, crate::snapshot::Coverage::Unobserved);
        let partial = preview.snapshot().unwrap().unwrap();
        for entry in final_snapshot.entries() {
            assert!(
                partial
                    .entries()
                    .any(|item| item.path == entry.path && item.id == entry.id)
            );
        }
        let mut publications = Vec::new();
        let loaded = source
            .load(&tracker, &mut |snapshot| {
                publications.push(snapshot);
                ControlFlow::Continue(())
            })
            .unwrap();
        assert!(!publications.is_empty());
        assert_eq!(publications[0].root().id, loaded.root().id);
        let mut called = false;
        let error = source
            .load(&tracker, &mut |_| {
                called = true;
                ControlFlow::Break(())
            })
            .unwrap_err();
        assert!(called);
        assert!(
            matches!(error.downcast_ref::<super::super::Error>(), Some(super::super::Error::Scan(error)) if error.kind() == std::io::ErrorKind::Interrupted)
        );
    }

    #[test]
    fn cancelled_local_index_load_stops_without_finishing_or_mutating_the_index() {
        struct CancelAfterFirst {
            cancelled: AtomicBool,
            finished: AtomicBool,
        }
        impl LoadingReporter for CancelAfterFirst {
            fn is_cancelled(&self) -> bool {
                self.cancelled.load(Ordering::Acquire)
            }
            fn advance(&self, _: u64) {
                self.cancelled.store(true, Ordering::Release);
            }
            fn finish(&self) {
                self.finished.store(true, Ordering::Release);
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("one"), b"one").unwrap();
        std::fs::write(root.join("two"), b"two").unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let database = temp.path().join("index.sqlite3");
        let index = super::super::Index::open(&database).unwrap();
        let update = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        let revision = index.commit_revision(&[update]).unwrap().unwrap();
        let reporter = CancelAfterFirst {
            cancelled: AtomicBool::new(false),
            finished: AtomicBool::new(false),
        };
        let mut source = LocalIndexSource {
            database,
            requested: root,
        };
        let mut invalidated = false;
        let error = source
            .load_with_invalidation(&reporter, &mut |snapshot| {
                invalidated |= snapshot.is_none();
                ControlFlow::Continue(())
            })
            .unwrap_err();
        assert!(
            matches!(error.downcast_ref::<super::super::Error>(), Some(super::super::Error::Scan(error)) if error.kind() == std::io::ErrorKind::Interrupted)
        );
        assert!(!reporter.finished.load(Ordering::Acquire));
        assert!(invalidated);
        assert_eq!(index.read().unwrap().watermark(), revision);
    }

    #[test]
    fn limited_preview_invalidates_then_streamed_map_uses_committed_data() {
        struct SmallPreview(LocalIndexSource);
        impl SnapshotSource for SmallPreview {
            fn load(
                &mut self,
                progress: &dyn LoadingReporter,
                publish: &mut dyn FnMut(Snapshot) -> ControlFlow<()>,
            ) -> Result<Snapshot, Box<dyn std::error::Error + Send + Sync>> {
                self.0
                    .load_cancellable_with_preview_limit(progress, &|| false, publish, 1)
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("file"), b"committed").unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let database = temp.path().join("index.sqlite3");
        let index = super::super::Index::open(&database).unwrap();
        let update = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        let revision = index.commit_revision(&[update]).unwrap().unwrap();
        let mut source = SmallPreview(LocalIndexSource {
            database,
            requested: root.clone(),
        });
        let tracker = crate::loading::LoadingTracker::new(crate::loading::LoadingKind::LocalIndex);
        let mut invalidated = false;
        let error = source
            .load_with_invalidation(&tracker, &mut |snapshot| {
                invalidated |= snapshot.is_none();
                ControlFlow::Continue(())
            })
            .unwrap_err();
        assert!(crate::scan::preview::is_index_preview_limit(error.as_ref()));
        assert!(invalidated);
        let (read, indexed_root, entry) = source.0.open_pinned(&|| false).unwrap();
        assert_eq!(read.watermark(), revision);
        let request = crate::map::LayoutRequest {
            root: entry.entry.id,
            metric: crate::snapshot::ByteMetric::Apparent,
            bounds: crate::map::LayoutRect {
                left: 0.0,
                top: 0.0,
                right: 80.0,
                bottom: 48.0,
            },
        };
        let map = crate::map::Treemap::with_minimum_footprint(4, 4)
            .layout_streamed_tree(
                read,
                indexed_root,
                request,
                crate::map::StagedTreeLimits {
                    max_children: 100,
                    max_retained: 100,
                },
                &|| false,
            )
            .unwrap();
        assert!(
            map.entries
                .values()
                .any(|entry| entry.entry.path == root.join("file"))
        );
        assert_eq!(
            map.entries[&request.root].entry.subtree_bytes.apparent,
            crate::snapshot::Bytes::Known(9)
        );
        assert_eq!(index.read().unwrap().watermark(), revision);
    }
}
