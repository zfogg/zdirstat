//! A read-only, socket-free API over an existing local index.

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use crate::index::{self, Index, Revision};

use super::{Api, Client, Refresh, RefreshReply};

struct ReadOnly;

impl Refresh for ReadOnly {
    fn roots(&self) -> Vec<PathBuf> {
        Vec::new()
    }

    fn request(&self, _: &Path) -> RefreshReply {
        RefreshReply::Busy
    }
}

/// Retains the original database and publishes its committed revisions locally.
pub struct LocalIndex {
    index: Index,
    api: Api,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

/// The exact indexed identities observed when a local directory was selected.
#[derive(Clone)]
pub struct LocalDirectory {
    pub source: crate::snapshot::Entry,
    pub directory: crate::snapshot::Entry,
    pub revision: Revision,
    pub require_exact_revision: bool,
}

impl LocalIndex {
    pub fn open(database: &Path) -> Result<Self, index::Error> {
        Self::open_with_owner(database, None)
    }

    pub(crate) fn open_with_owner(
        database: &Path,
        owner: Option<Arc<dyn Send + Sync>>,
    ) -> Result<Self, index::Error> {
        Self::open_inner(database, owner, None)
    }

    pub(crate) fn open_refreshable(
        database: &Path,
        source: crate::snapshot::Entry,
        authority: &crate::cleanup::NativeCleanupRoot,
        ntfs_mft: bool,
        owner: Option<Arc<dyn Send + Sync>>,
    ) -> Result<Self, index::Error> {
        if !authority.matches_indexed(&source) {
            return Err(index::Error::Invalid(
                "local cleanup root no longer matches the indexed source",
            ));
        }
        super::local_refresh::verify_root(&source)?;
        Self::open_inner(database, owner, Some((source, ntfs_mft)))
    }

    fn open_inner(
        database: &Path,
        owner: Option<Arc<dyn Send + Sync>>,
        local_refresh: Option<(crate::snapshot::Entry, bool)>,
    ) -> Result<Self, index::Error> {
        let database = dunce::canonicalize(database).map_err(index::Error::Scan)?;
        let index = Index::open_existing_pinned_with_owner(&database, owner)?;
        let refresh = local_refresh.map(|(source, ntfs_mft)| {
            super::local_refresh::LocalRefresh::new(
                index.clone(),
                database.clone(),
                source,
                ntfs_mft,
            )
        });
        let provider: Arc<dyn Refresh> = match &refresh {
            Some(refresh) => Arc::new(refresh.clone()),
            None => Arc::new(ReadOnly),
        };
        let api = Api::new(index.clone(), provider)?;
        if let Some(refresh) = &refresh {
            refresh.bind(&api);
        }
        let mut cursor = api.published_revision();
        let worker_index = index.clone();
        let worker_api = api.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let cancelled = stop.clone();
        let worker = thread::Builder::new()
            .name("zdirstat-local-index-follow".into())
            .spawn(move || {
                while !cancelled.load(Ordering::Acquire) {
                    let watermark = match worker_index.read() {
                        Ok(read) => read.watermark(),
                        Err(_) => break,
                    };
                    if watermark.0 < cursor.0 {
                        break;
                    }
                    let end = cursor.0.saturating_add(64).min(watermark.0);
                    if end > cursor.0 {
                        let revisions: Vec<_> = ((cursor.0 + 1)..=end).map(Revision).collect();
                        if worker_api.publish_revisions(&revisions).is_err() {
                            break;
                        }
                        cursor = Revision(end);
                        continue;
                    }
                    thread::park_timeout(Duration::from_millis(250));
                }
                worker_api.stop();
            })
            .map_err(index::Error::Scan)?;
        Ok(Self {
            index,
            api,
            stop,
            worker: Some(worker),
        })
    }

    pub fn index(&self) -> &Index {
        &self.index
    }

    pub fn client(&self) -> Client {
        Client::in_process(self.api.clone())
    }

    /// Find the indexed source and directory corresponding to a local path.
    pub fn resolve_directory(&self, requested: &Path) -> Result<LocalDirectory, index::Error> {
        let requested = std::path::absolute(requested).map_err(index::Error::Scan)?;
        let canonical = dunce::canonicalize(&requested).unwrap_or_else(|_| requested.clone());
        let read = self.index.read()?;
        let mut roots = read.roots()?;
        roots.sort_by_key(|root| std::cmp::Reverse(root.components().count()));
        for root in roots {
            let entry = match read.by_path(&root, &requested)? {
                Some(entry) => Some(entry),
                None if canonical != requested => read.by_path(&root, &canonical)?,
                None => None,
            };
            if let Some(entry) = entry {
                if entry.entry.kind != crate::snapshot::EntryKind::Directory {
                    return Err(index::Error::Invalid("indexed path is not a directory"));
                }
                let source = read
                    .by_path(&root, &root)?
                    .ok_or(index::Error::Invalid("indexed source root is missing"))?
                    .entry;
                return Ok(LocalDirectory {
                    source,
                    directory: entry.entry,
                    revision: read.watermark(),
                    require_exact_revision: false,
                });
            }
        }
        Err(index::Error::Invalid(
            "path is not present in the local index",
        ))
    }
}

impl Drop for LocalIndex {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.api.stop();
        if let Some(worker) = self.worker.take() {
            worker.thread().unpark();
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn local_cleanup_reconciliation_refreshes_index_and_refuses_replaced_root() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("selected"), b"data").unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let database = temp.path().join("index.sqlite");
        let index = Index::open(&database).unwrap();
        let update = index
            .scan_with_method(&root, false, |_| std::ops::ControlFlow::Continue(()))
            .unwrap();
        index.commit_revision(&[update]).unwrap();
        let source = index
            .read()
            .unwrap()
            .by_path(&root, &root)
            .unwrap()
            .unwrap()
            .entry;
        let authority = crate::cleanup::NativeCleanupRoot::capture(&root).unwrap();
        let local =
            LocalIndex::open_refreshable(&database, source, &authority, false, None).unwrap();
        let client = local.client();
        std::fs::remove_file(root.join("selected")).unwrap();
        client.reconcile_after_mutation(&root).await.unwrap();
        assert!(
            local
                .index()
                .read()
                .unwrap()
                .by_path(&root, &root.join("selected"))
                .unwrap()
                .is_none()
        );
        let retired = temp.path().join("old-root");
        std::fs::rename(&root, &retired).unwrap();
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("replacement"), b"keep").unwrap();
        assert!(client.reconcile_after_mutation(&root).await.is_err());
        assert_eq!(std::fs::read(root.join("replacement")).unwrap(), b"keep");
        assert!(
            local
                .index()
                .read()
                .unwrap()
                .by_path(&root, &root.join("replacement"))
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn local_stream_follows_committed_revisions() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(root.join("sub")).unwrap();
        std::fs::write(root.join("file"), b"data").unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let database = temp.path().join("index.sqlite");
        let writer = Index::open(&database).unwrap();
        let local = LocalIndex::open(&database).unwrap();
        let mut stream = local.client().subscribe(Revision(0)).await.unwrap();
        let update = writer
            .scan_with_method(&root, false, |_| std::ops::ControlFlow::Continue(()))
            .unwrap();
        let revision = writer.commit_revision(&[update]).unwrap().unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match stream.recv().await.unwrap() {
                    super::super::StreamEvent::Commit { commit } if commit.revision == revision => {
                        break;
                    }
                    super::super::StreamEvent::CommitPaged { revision: received }
                        if received == revision =>
                    {
                        break;
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("local stream should deliver the committed revision");
        let root_selection = local.resolve_directory(&root).unwrap();
        assert_eq!(root_selection.source.path, root);
        assert_eq!(root_selection.directory.path, root);
        let selected = local.resolve_directory(&root.join("sub")).unwrap();
        assert_eq!(selected.source.path, root);
        assert_eq!(selected.directory.path, root.join("sub"));
        assert_eq!(
            local
                .index()
                .read()
                .unwrap()
                .by_path(&selected.source.path, &root.join("sub"))
                .unwrap()
                .unwrap()
                .entry
                .id,
            selected.directory.id
        );
        assert!(local.resolve_directory(&root.join("file")).is_err());
        local.api.stop();
        tokio::time::timeout(Duration::from_secs(5), async {
            while stream.recv().await.is_ok() {}
        })
        .await
        .expect("local stream should stop");
    }

    #[tokio::test]
    async fn replacement_closes_local_stream_and_refuses_new_requests() {
        let temp = tempfile::tempdir().unwrap();
        let database = temp.path().join("index.sqlite");
        drop(Index::open(&database).unwrap());
        let local = LocalIndex::open(&database).unwrap();
        let client = local.client();
        client.status().await.unwrap();
        let mut stream = client.subscribe(Revision(0)).await.unwrap();
        if let Err(error) = std::fs::rename(&database, temp.path().join("old.sqlite")) {
            #[cfg(windows)]
            if error.raw_os_error() == Some(32) {
                // SQLite can deny delete sharing on Windows; in that case the
                // replacement did not happen and the original client remains valid.
                client.status().await.unwrap();
                return;
            }
            panic!("could not replace the test database: {error}");
        }
        drop(Index::open(&database).unwrap());
        tokio::time::timeout(Duration::from_secs(5), async {
            while stream.recv().await.is_ok() {}
        })
        .await
        .expect("replacing the index must stop the old stream");
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match client.status().await {
                    Err(super::super::Error::Disconnected) => break,
                    Err(_) => tokio::time::sleep(Duration::from_millis(25)).await,
                    Ok(_) => panic!("replacement database was accepted"),
                }
            }
        })
        .await
        .expect("the follower must retire the replaced database");
    }
}
