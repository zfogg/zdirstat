use std::{
    io,
    ops::ControlFlow,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

use zdirstat::{
    api::{
        Api, Client, ListenerConfig, Refresh, RefreshReply,
        direct_live::DirectLiveEvent,
        direct_mft::{self, DirectQuery, DirectoryProgress, LinkIdentity, ObservedLink, QueryPage},
    },
    index::{Index, IndexedEntry},
    loading::LoadingReporter,
    scan::Observation,
    snapshot::{ByteSizes, Bytes, EntryKind, ObjectId},
};

struct NoRoots;
impl Refresh for NoRoots {
    fn roots(&self) -> Vec<PathBuf> {
        Vec::new()
    }
    fn request(&self, _: &Path) -> RefreshReply {
        RefreshReply::Fresh
    }
}

fn observed(
    root: &Path,
    id: u64,
    name: &str,
    kind: EntryKind,
    size: u64,
    time: u64,
) -> IndexedEntry {
    ObservedLink {
        id,
        parent_id: 1,
        link: LinkIdentity {
            parent: 1,
            reference: id,
            name: name.into(),
        },
        observation: Observation {
            path: root.join(name),
            kind,
            object: Some(ObjectId {
                volume: 1,
                file: u128::from(id),
            }),
            links: Some(1),
            bytes: ByteSizes {
                apparent: Bytes::Known(size),
                allocated: Bytes::Known(size),
            },
            observed_at: SystemTime::UNIX_EPOCH + Duration::from_secs(time),
            modified_at: None,
            created_at: None,
        },
    }
    .into_provisional_indexed()
}

struct Source {
    root: PathBuf,
    allow_update: Arc<AtomicBool>,
    sent: bool,
}
impl DirectQuery for Source {
    fn verify(&self) -> io::Result<()> {
        Ok(())
    }
    fn page(
        &mut self,
        id: u64,
        _: Option<&str>,
        _: usize,
        _: usize,
        _: &mut dyn FnMut() -> ControlFlow<()>,
    ) -> io::Result<QueryPage> {
        match id {
            1 => Ok(QueryPage {
                entries: vec![
                    observed(&self.root, 2, "file", EntryKind::File, 1, 1),
                    observed(&self.root, 3, "nested", EntryKind::Directory, 0, 1),
                ],
                next: None,
            }),
            3 => Ok(QueryPage {
                entries: Vec::new(),
                next: None,
            }),
            _ => Err(io::ErrorKind::NotFound.into()),
        }
    }
    fn scan_next(
        &mut self,
        _: usize,
        _: usize,
        _: &mut dyn FnMut() -> ControlFlow<()>,
    ) -> io::Result<Option<Vec<IndexedEntry>>> {
        Ok(None)
    }
    fn follow_next(
        &mut self,
        _: usize,
        _: &mut dyn FnMut() -> ControlFlow<()>,
    ) -> io::Result<Option<Vec<IndexedEntry>>> {
        if self.allow_update.load(Ordering::Acquire) && !self.sent {
            self.sent = true;
            Ok(Some(vec![observed(
                &self.root,
                2,
                "file",
                EntryKind::File,
                7,
                2,
            )]))
        } else {
            Ok(None)
        }
    }
    fn lookup(&self, _: u64) -> io::Result<Observation> {
        Err(io::ErrorKind::Unsupported.into())
    }
    fn take_directory_updates(&mut self, _: usize) -> io::Result<Vec<DirectoryProgress>> {
        Ok(Vec::new())
    }
}

struct WaitForUpdate {
    allow_update: Arc<AtomicBool>,
    published: Arc<AtomicBool>,
}
impl LoadingReporter for WaitForUpdate {
    fn advance(&self, _: u64) {
        self.allow_update.store(true, Ordering::Release);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !self.published.load(Ordering::Acquire) {
            assert!(
                Instant::now() < deadline,
                "the live update was not published"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    fn finish(&self) {}
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn text_snapshot_applies_file_update_received_while_loading_pages() {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join("root");
    std::fs::create_dir(&root).unwrap();
    let index = Index::open(temporary.path().join("index.sqlite")).unwrap();
    let api = Api::new(index, Arc::new(NoRoots)).unwrap();
    let allow_update = Arc::new(AtomicBool::new(false));
    let source = Source {
        root: root.clone(),
        allow_update: allow_update.clone(),
        sent: false,
    };
    let (sender, worker) = direct_mft::spawn_direct_worker(8, move |requests| {
        direct_mft::serve_direct_requests(&mut { source }, requests);
        Ok(())
    })
    .unwrap();
    let instance = api.attach_direct(root.clone(), sender).unwrap();
    let listener = ListenerConfig {
        port: 0,
        ..Default::default()
    }
    .bind(api.clone())
    .await
    .unwrap();
    let address = *listener
        .addresses()
        .iter()
        .find(|address| address.is_ipv4())
        .unwrap();
    let (stop, shutdown) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(listener.serve(async {
        let _ = shutdown.await;
    }));
    let client = Client::new(&format!("http://{address}"), None, None).unwrap();
    let mut observer = client.subscribe_direct_mft(&root, &instance).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if matches!(
                observer.recv().await.unwrap(),
                DirectLiveEvent::Finished { .. }
            ) {
                break;
            }
        }
    })
    .await
    .unwrap();
    let published = Arc::new(AtomicBool::new(false));
    let seen = published.clone();
    let observer = tokio::spawn(async move {
        loop {
            match observer.recv().await {
                Ok(DirectLiveEvent::Batch { entries, .. }) if !entries.is_empty() => {
                    seen.store(true, Ordering::Release);
                    return;
                }
                Ok(_) => {}
                Err(error) => panic!("observer failed: {error}"),
            }
        }
    });
    let progress = WaitForUpdate {
        allow_update,
        published,
    };
    let snapshot = tokio::time::timeout(
        Duration::from_secs(10),
        zdirstat::api::direct_snapshot::load(&client, &root, &progress),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(snapshot.root().subtree_bytes.apparent, Bytes::Partial(7));
    assert_eq!(
        snapshot
            .entries()
            .find(|entry| entry.path == root.join("file"))
            .unwrap()
            .observed_bytes
            .apparent,
        Bytes::Known(7)
    );
    observer.await.unwrap();
    assert!(api.detach_direct(&root).unwrap());
    stop.send(()).unwrap();
    server.await.unwrap().unwrap();
    worker.join().unwrap().unwrap();
}
