//! Explicit post-mutation reconciliation for a locally scanned index.

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};

use super::{ReconcileCompletion, Refresh, RefreshReply, server::WeakApi};
use crate::{
    index::{Index, Revision},
    snapshot::Entry,
};

#[derive(Clone)]
pub(super) struct LocalRefresh {
    inner: Arc<Inner>,
}

struct Inner {
    index: Index,
    database: PathBuf,
    root: Entry,
    ntfs_mft: bool,
    busy: AtomicBool,
    api: Mutex<Option<WeakApi>>,
}

struct BusyGuard(Arc<Inner>);

impl Drop for BusyGuard {
    fn drop(&mut self) {
        self.0.busy.store(false, Ordering::Release);
    }
}

impl LocalRefresh {
    pub fn new(index: Index, database: PathBuf, root: Entry, ntfs_mft: bool) -> Self {
        Self {
            inner: Arc::new(Inner {
                index,
                database,
                root,
                ntfs_mft,
                busy: AtomicBool::new(false),
                api: Mutex::new(None),
            }),
        }
    }

    pub fn bind(&self, api: &super::Api) {
        *self.inner.api.lock().expect("local refresh API mutex") = Some(api.downgrade());
    }

    fn start(&self, root: &Path, completion: ReconcileCompletion) -> bool {
        if root != self.inner.root.path
            || self
                .inner
                .busy
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
        {
            return false;
        }
        let worker = self.clone();
        let result = thread::Builder::new()
            .name("zdirstat-local-reconcile".into())
            .spawn(move || {
                let guard = BusyGuard(Arc::clone(&worker.inner));
                let result = worker.reconcile_root().map_err(|error| error.to_string());
                drop(guard);
                let _ = completion.send(result);
            });
        if result.is_err() {
            self.inner.busy.store(false, Ordering::Release);
            return false;
        }
        true
    }

    fn reconcile_root(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let parent = self
            .inner
            .database
            .parent()
            .ok_or("index has no parent directory")?;
        let (_lease, database) =
            super::WriterLease::acquire_for_index(parent, &self.inner.database)?;
        if dunce::simplified(&database) != dunce::simplified(&self.inner.database) {
            return Err("index path changed before reconciliation".into());
        }
        drop(self.inner.index.read()?);
        verify_root(&self.inner.root)?;
        let update = self.inner.index.scan_with_method(
            &self.inner.root.path,
            self.inner.ntfs_mft,
            |_| std::ops::ControlFlow::Continue(()),
        )?;
        verify_root(&self.inner.root)?;
        drop(self.inner.index.read()?);
        if let Some(revision) = self.inner.index.commit_revision(&[update])? {
            let api = self
                .inner
                .api
                .lock()
                .expect("local refresh API mutex")
                .as_ref()
                .and_then(WeakApi::upgrade)
                .ok_or("local index view has stopped")?;
            loop {
                let current = api.published_revision();
                if current >= revision {
                    break;
                }
                let end = current.0.saturating_add(64).min(revision.0);
                let revisions: Vec<_> = ((current.0 + 1)..=end).map(Revision).collect();
                api.publish_revisions(&revisions)?;
            }
        }
        let read = self.inner.index.read()?;
        let mut after = None;
        loop {
            let page = read.entries_after(&self.inner.root.path, after, 512)?;
            if page.is_empty() {
                break;
            }
            if page.iter().any(|entry| entry.entry.stale) {
                return Err("local reconciliation retained stale entries".into());
            }
            after = page.last().map(|entry| entry.entry.id);
        }
        Ok(())
    }
}

pub(super) fn verify_root(root: &Entry) -> std::io::Result<()> {
    crate::scan::check_directory(root)?;
    let (observed, issues) = crate::scan::observe_file(&root.path)?;
    if !issues.is_empty()
        || observed.kind != crate::snapshot::EntryKind::Directory
        || observed.object != root.object
        || observed.created_at != root.created_at
    {
        return Err(std::io::Error::other(
            "local scan root changed before reconciliation",
        ));
    }
    Ok(())
}

impl Refresh for LocalRefresh {
    fn roots(&self) -> Vec<PathBuf> {
        vec![self.inner.root.path.clone()]
    }
    fn request(&self, root: &Path) -> RefreshReply {
        if root == self.inner.root.path {
            RefreshReply::Fresh
        } else {
            RefreshReply::Busy
        }
    }
    fn reconcile(&self, root: &Path, completion: ReconcileCompletion) -> bool {
        self.start(root, completion)
    }
    fn reconcile_path(&self, root: &Path, path: &Path, completion: ReconcileCompletion) -> bool {
        super::mutation_path_in_scope(root, path) && self.start(root, completion)
    }
}
