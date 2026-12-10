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

impl LocalIndex {
    pub fn open(database: &Path) -> Result<Self, index::Error> {
        let index = Index::open_existing_pinned(database)?;
        let api = Api::new(index.clone(), Arc::new(ReadOnly))?;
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
    async fn local_stream_follows_committed_revisions() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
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
        std::fs::rename(&database, temp.path().join("old.sqlite")).unwrap();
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
