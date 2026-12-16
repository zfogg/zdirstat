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
    path::PathBuf,
    time::{Duration, Instant},
};

pub struct LocalIndexSource {
    pub database: PathBuf,
    pub requested: PathBuf,
}
impl SnapshotSource for LocalIndexSource {
    fn load(
        &mut self,
        progress: &dyn LoadingReporter,
        publish: &mut dyn FnMut(Snapshot) -> ControlFlow<()>,
    ) -> Result<Snapshot, Box<dyn std::error::Error + Send + Sync>> {
        self.load_cancellable_with_preview(progress, &|| false, publish)
    }
}

impl LocalIndexSource {
    /// Stop reading a pinned index snapshot when its consumer closes.
    #[cfg(test)]
    pub(crate) fn load_cancellable(
        &mut self,
        progress: &dyn LoadingReporter,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Snapshot, Box<dyn std::error::Error + Send + Sync>> {
        self.load_cancellable_with_entries(progress, cancelled, &mut |_| {})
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
        let requested = std::path::absolute(&self.requested)?;
        let canonical = dunce::canonicalize(&requested).unwrap_or_else(|_| requested.clone());
        let read = super::Index::read_existing(&self.database).map_err(|error| format!("cannot read local index {:?}: {error}. Start the indexer or use --server HOST --indexed to connect to the service.", self.database))?;
        let mut roots = read.roots()?;
        roots.sort_by_key(|root| std::cmp::Reverse(root.components().count()));
        for root in roots {
            check_cancelled(cancelled)?;
            let entry = match read.by_path(&root, &requested)? {
                Some(entry) => Some(entry),
                None if canonical != requested => read.by_path(&root, &canonical)?,
                None => None,
            };
            if let Some(entry) = entry {
                if entry.entry.kind != EntryKind::Directory {
                    return Err(
                        format!("indexed path {:?} is not a directory", entry.entry.path).into(),
                    );
                }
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
                return Ok(snapshot);
            }
        }
        Err(format!(
            "path {requested:?} is not in local index {:?}, or its first scan is still pending",
            self.database
        )
        .into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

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
        let error = source
            .load_cancellable(&reporter, &|| reporter.cancelled.load(Ordering::Acquire))
            .unwrap_err();
        assert!(
            matches!(error.downcast_ref::<super::super::Error>(), Some(super::super::Error::Scan(error)) if error.kind() == std::io::ErrorKind::Interrupted)
        );
        assert!(!reporter.finished.load(Ordering::Acquire));
        assert_eq!(index.read().unwrap().watermark(), revision);
    }
}
