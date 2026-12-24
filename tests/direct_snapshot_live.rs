use std::{
    io,
    ops::ControlFlow,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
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
    snapshot::{ByteSizes, Bytes, EntryId, EntryKind, ObjectId},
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

fn hardlink(root: &Path, id: u64, size: u64) -> IndexedEntry {
    let mut entry = observed(root, id, "file", EntryKind::File, size, 1);
    entry.entry.object.as_mut().unwrap().file = 2;
    entry.links = Some(2);
    entry.entry.subtree_bytes = ByteSizes {
        apparent: Bytes::Unknown,
        allocated: Bytes::Unknown,
    };
    entry
}

struct Source {
    root: PathBuf,
    allow_update: Arc<AtomicBool>,
    sent: bool,
    duplicate_once: bool,
    duplicate_path_pages: bool,
    nested_same_name: bool,
    hardlinks: bool,
    conflicting_hardlinks: bool,
    root_reads: Arc<AtomicUsize>,
    scan_calls: Arc<AtomicUsize>,
}
impl DirectQuery for Source {
    fn verify(&self) -> io::Result<()> {
        Ok(())
    }
    fn page(
        &mut self,
        id: u64,
        cursor: Option<&str>,
        _: usize,
        _: usize,
        _: &mut dyn FnMut() -> ControlFlow<()>,
    ) -> io::Result<QueryPage> {
        match id {
            1 if self.duplicate_path_pages => {
                if cursor.is_none() {
                    self.root_reads.fetch_add(1, Ordering::AcqRel);
                    Ok(QueryPage {
                        entries: vec![observed(&self.root, 2, "file", EntryKind::File, 1, 1)],
                        next: Some("1".repeat(48)),
                    })
                } else {
                    Ok(QueryPage {
                        entries: vec![observed(&self.root, 4, "file", EntryKind::File, 1, 1)],
                        next: None,
                    })
                }
            }
            1 => {
                self.root_reads.fetch_add(1, Ordering::AcqRel);
                Ok(QueryPage {
                    entries: vec![
                        if self.hardlinks {
                            hardlink(&self.root, 2, 1)
                        } else {
                            observed(&self.root, 2, "file", EntryKind::File, 1, 1)
                        },
                        observed(&self.root, 3, "nested", EntryKind::Directory, 0, 1),
                    ],
                    next: None,
                })
            }
            3 => {
                let entries = if self.duplicate_once {
                    self.duplicate_once = false;
                    let mut child =
                        observed(&self.root.join("nested"), 2, "other", EntryKind::File, 1, 1);
                    child.entry.parent = Some(EntryId(3));
                    vec![child]
                } else if self.nested_same_name || self.hardlinks {
                    let mut child = if self.hardlinks {
                        hardlink(
                            &self.root.join("nested"),
                            4,
                            1 + u64::from(self.conflicting_hardlinks),
                        )
                    } else {
                        observed(&self.root.join("nested"), 4, "file", EntryKind::File, 1, 1)
                    };
                    child.entry.parent = Some(EntryId(3));
                    vec![child]
                } else {
                    Vec::new()
                };
                Ok(QueryPage {
                    entries,
                    next: None,
                })
            }
            _ => Err(io::ErrorKind::NotFound.into()),
        }
    }
    fn scan_next(
        &mut self,
        _: usize,
        _: usize,
        _: &mut dyn FnMut() -> ControlFlow<()>,
    ) -> io::Result<Option<Vec<IndexedEntry>>> {
        self.scan_calls.fetch_add(1, Ordering::AcqRel);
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_server_indexed_renders_direct_pages_without_refresh() {
    struct CountingRefresh(Arc<AtomicUsize>);
    impl Refresh for CountingRefresh {
        fn roots(&self) -> Vec<PathBuf> {
            Vec::new()
        }
        fn request(&self, _: &Path) -> RefreshReply {
            self.0.fetch_add(1, Ordering::AcqRel);
            RefreshReply::Fresh
        }
    }
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    std::fs::create_dir(&root).unwrap();
    let root = dunce::canonicalize(root).unwrap();
    let index = Index::open(temp.path().join("index.sqlite")).unwrap();
    let refresh_calls = Arc::new(AtomicUsize::new(0));
    let api = Api::new(index, Arc::new(CountingRefresh(refresh_calls.clone()))).unwrap();
    let root_reads = Arc::new(AtomicUsize::new(0));
    let scan_calls = Arc::new(AtomicUsize::new(0));
    let source = Source {
        root: root.clone(),
        allow_update: Arc::new(AtomicBool::new(false)),
        sent: false,
        duplicate_once: false,
        duplicate_path_pages: false,
        nested_same_name: true,
        hardlinks: false,
        conflicting_hardlinks: false,
        root_reads: root_reads.clone(),
        scan_calls: scan_calls.clone(),
    };
    let (sender, worker) = direct_mft::spawn_direct_worker(8, move |requests| {
        direct_mft::serve_direct_requests(&mut { source }, requests);
        Ok(())
    })
    .unwrap();
    api.attach_direct(root.clone(), sender).unwrap();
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
    let text_path = temp.path().join("map.txt");
    let png_path = temp.path().join("map.png");
    for destination in [None, Some(text_path.clone()), Some(png_path.clone())] {
        let root = root.clone();
        let endpoint = format!("http://{address}");
        let output_path = destination.clone();
        let output = tokio::task::spawn_blocking(move || {
            let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_zdirstat"));
            command
                .args([
                    "--server",
                    &endpoint,
                    "--indexed",
                    "--metric",
                    "apparent",
                    "--glyphs",
                    "ascii",
                ])
                .arg(root)
                .stdin(std::process::Stdio::null());
            if let Some(path) = output_path {
                command.arg("--output-file").arg(path);
            }
            command.output().unwrap()
        })
        .await
        .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        if destination.is_none() {
            let text = String::from_utf8(output.stdout).unwrap();
            assert!(text.contains("file"), "{text}");
            assert!(text.contains("Coverage: partial"), "{text}");
            assert!(
                text.contains("Unknown apparent bytes: count unavailable"),
                "{text}"
            );
        }
    }
    let text = std::fs::read_to_string(text_path).unwrap();
    assert!(text.contains("file"), "{text}");
    assert!(
        std::fs::read(png_path)
            .unwrap()
            .starts_with(b"\x89PNG\r\n\x1a\n")
    );
    assert!(root_reads.load(Ordering::Acquire) >= 9);
    assert_eq!(scan_calls.load(Ordering::Acquire), 0);
    assert_eq!(refresh_calls.load(Ordering::Acquire), 0);
    api.detach_direct(&root).unwrap();
    let _ = stop.send(());
    server.await.unwrap().unwrap();
    worker.join().unwrap().unwrap();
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
        duplicate_once: false,
        duplicate_path_pages: false,
        nested_same_name: false,
        hardlinks: false,
        conflicting_hardlinks: false,
        root_reads: Arc::new(AtomicUsize::new(0)),
        scan_calls: Arc::new(AtomicUsize::new(0)),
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

#[tokio::test]
async fn existing_snapshot_retries_inconsistent_pages_without_starting_a_scan() {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join("root");
    std::fs::create_dir(&root).unwrap();
    let index = Index::open(temporary.path().join("index.sqlite")).unwrap();
    let api = Api::new(index, Arc::new(NoRoots)).unwrap();
    let root_reads = Arc::new(AtomicUsize::new(0));
    let scan_calls = Arc::new(AtomicUsize::new(0));
    let source = Source {
        root: root.clone(),
        allow_update: Arc::new(AtomicBool::new(false)),
        sent: false,
        duplicate_once: true,
        duplicate_path_pages: false,
        nested_same_name: true,
        hardlinks: false,
        conflicting_hardlinks: false,
        root_reads: root_reads.clone(),
        scan_calls: scan_calls.clone(),
    };
    let (sender, worker) = direct_mft::spawn_direct_worker(8, move |requests| {
        direct_mft::serve_direct_requests(&mut { source }, requests);
        Ok(())
    })
    .unwrap();
    api.attach_direct(root.clone(), sender).unwrap();
    let client = Client::in_process(api.clone());
    let progress =
        zdirstat::loading::LoadingTracker::new(zdirstat::loading::LoadingKind::RemoteIndex);
    let snapshot = zdirstat::api::direct_snapshot::load_existing(&client, &root, &progress)
        .await
        .unwrap();
    assert_eq!(snapshot.root().subtree_bytes.apparent, Bytes::Partial(2));
    assert!(
        snapshot
            .entries()
            .any(|entry| entry.path == root.join("nested").join("file"))
    );
    assert_eq!(root_reads.load(Ordering::Acquire), 2);
    assert_eq!(scan_calls.load(Ordering::Acquire), 0);
    assert!(api.detach_direct(&root).unwrap());
    worker.join().unwrap().unwrap();
}

#[tokio::test]
async fn duplicate_names_across_directory_pages_are_rejected() {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join("root");
    std::fs::create_dir(&root).unwrap();
    let index = Index::open(temporary.path().join("index.sqlite")).unwrap();
    let api = Api::new(index, Arc::new(NoRoots)).unwrap();
    let root_reads = Arc::new(AtomicUsize::new(0));
    let scan_calls = Arc::new(AtomicUsize::new(0));
    let source = Source {
        root: root.clone(),
        allow_update: Arc::new(AtomicBool::new(false)),
        sent: false,
        duplicate_once: false,
        duplicate_path_pages: true,
        nested_same_name: false,
        hardlinks: false,
        conflicting_hardlinks: false,
        root_reads: root_reads.clone(),
        scan_calls: scan_calls.clone(),
    };
    let (sender, worker) = direct_mft::spawn_direct_worker(8, move |requests| {
        direct_mft::serve_direct_requests(&mut { source }, requests);
        Ok(())
    })
    .unwrap();
    api.attach_direct(root.clone(), sender).unwrap();
    let client = Client::in_process(api.clone());
    let progress =
        zdirstat::loading::LoadingTracker::new(zdirstat::loading::LoadingKind::RemoteIndex);
    let result = zdirstat::api::direct_snapshot::load_existing(&client, &root, &progress).await;
    assert!(matches!(
        result,
        Err(zdirstat::api::Error::DirectResnapshot)
    ));
    assert_eq!(root_reads.load(Ordering::Acquire), 3);
    assert_eq!(scan_calls.load(Ordering::Acquire), 0);
    assert!(api.detach_direct(&root).unwrap());
    worker.join().unwrap().unwrap();
}

#[tokio::test]
async fn direct_snapshot_accounts_verified_hard_links_once_and_rejects_conflicts() {
    for conflict in [false, true] {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let index = Index::open(temporary.path().join("index.sqlite")).unwrap();
        let api = Api::new(index, Arc::new(NoRoots)).unwrap();
        let source = Source {
            root: root.clone(),
            allow_update: Arc::new(AtomicBool::new(false)),
            sent: false,
            duplicate_once: false,
            duplicate_path_pages: false,
            nested_same_name: false,
            hardlinks: true,
            conflicting_hardlinks: conflict,
            root_reads: Arc::new(AtomicUsize::new(0)),
            scan_calls: Arc::new(AtomicUsize::new(0)),
        };
        let (sender, worker) = direct_mft::spawn_direct_worker(8, move |requests| {
            direct_mft::serve_direct_requests(&mut { source }, requests);
            Ok(())
        })
        .unwrap();
        api.attach_direct(root.clone(), sender).unwrap();
        let client = Client::in_process(api.clone());
        let progress =
            zdirstat::loading::LoadingTracker::new(zdirstat::loading::LoadingKind::RemoteIndex);
        let result = zdirstat::api::direct_snapshot::load_existing(&client, &root, &progress).await;
        if conflict {
            assert!(matches!(
                result,
                Err(zdirstat::api::Error::DirectResnapshot)
            ));
        } else {
            let snapshot = result.unwrap();
            assert_eq!(snapshot.root().subtree_bytes.apparent, Bytes::Partial(1));
            assert_eq!(
                snapshot
                    .entries()
                    .find(|entry| entry.path == root.join("file"))
                    .unwrap()
                    .subtree_bytes
                    .apparent,
                Bytes::Partial(1)
            );
            assert_eq!(
                snapshot
                    .entries()
                    .find(|entry| entry.path == root.join("nested").join("file"))
                    .unwrap()
                    .subtree_bytes
                    .apparent,
                Bytes::Unknown
            );
        }
        assert!(api.detach_direct(&root).unwrap());
        worker.join().unwrap().unwrap();
    }
}
