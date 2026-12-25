use std::{collections::BTreeMap, fs, ops::ControlFlow};

use zdirstat::{
    scan::{DustSnapshotProvider, NativeSnapshotProvider},
    snapshot::Entry,
};

#[test]
fn cancellation_discards_the_dust_snapshot() {
    let tree = tempfile::tempdir().unwrap();
    let cancelled = std::sync::atomic::AtomicBool::new(true);
    let error = DustSnapshotProvider
        .dust_try_open_cancellable(tree.path(), &cancelled)
        .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::Interrupted);
}

#[test]
fn reporting_walk_updates_shared_file_progress() {
    use std::sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    };
    use zdirstat::loading::{LoadingKind, LoadingSource, LoadingTracker, ScanCounts};
    let tree = tempfile::tempdir().unwrap();
    fs::write(tree.path().join("first"), b"one").unwrap();
    fs::write(tree.path().join("second"), b"two").unwrap();
    let counts = Mutex::new(ScanCounts::default());
    let tracker = LoadingTracker::new(LoadingKind::Files);
    let saw_files_during_walk = AtomicBool::new(false);
    let snapshot = DustSnapshotProvider
        .dust_open_reporting(tree.path(), false, &|event| {
            if let Some(progress) = counts.lock().unwrap().observe(&event) {
                if progress.completed > 0 {
                    saw_files_during_walk.store(true, Ordering::Relaxed);
                }
                tracker.update(progress.kind, progress.completed, progress.total);
            }
        })
        .unwrap();
    let progress = tracker.progress();
    assert_eq!(progress.kind, LoadingKind::Files);
    assert_eq!(progress.completed, snapshot.root().descendants.files);
    assert_eq!(progress.total, Some(snapshot.root().descendants.files));
    assert_eq!(progress.completed, 2);
    assert!(saw_files_during_walk.load(Ordering::Relaxed));
    let apparent = DustSnapshotProvider
        .dust_open_reporting(tree.path(), true, &|_| {})
        .unwrap();
    let expected = DustSnapshotProvider
        .dust_open_apparent(tree.path())
        .unwrap();
    let actual_entries: BTreeMap<_, _> = apparent
        .entries()
        .map(|entry| (&entry.path, comparable(entry)))
        .collect();
    let expected_entries: BTreeMap<_, _> = expected
        .entries()
        .map(|entry| (&entry.path, comparable(entry)))
        .collect();
    assert_eq!(actual_entries, expected_entries);
}

#[test]
fn reporting_walk_progress_is_readable_before_scan_finishes() {
    use std::{
        sync::{
            Mutex,
            atomic::{AtomicBool, Ordering},
            mpsc,
        },
        time::Duration,
    };
    use zdirstat::loading::{LoadingKind, LoadingSource, LoadingTracker, ScanCounts};

    let tree = tempfile::tempdir().unwrap();
    fs::write(tree.path().join("first"), b"one").unwrap();
    fs::write(tree.path().join("second"), b"two").unwrap();
    let counts = Mutex::new(ScanCounts::default());
    let tracker = LoadingTracker::new(LoadingKind::Files);
    let paused = AtomicBool::new(false);
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let release_rx = Mutex::new(release_rx);
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| {
            DustSnapshotProvider.dust_open_reporting(tree.path(), false, &|event| {
                let progress = { counts.lock().unwrap().observe(&event) };
                if let Some(progress) = progress {
                    tracker.update(progress.kind, progress.completed, progress.total);
                    if progress.completed > 0 && !paused.swap(true, Ordering::SeqCst) {
                        entered_tx.send(()).unwrap();
                        release_rx
                            .lock()
                            .unwrap()
                            .recv_timeout(Duration::from_secs(5))
                            .unwrap();
                    }
                }
            })
        });
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(tracker.progress().completed > 0);
        assert!(!worker.is_finished());
        release_tx.send(()).unwrap();
        worker.join().unwrap().unwrap();
    });
}

fn comparable(entry: &Entry) -> Entry {
    let mut entry = entry.clone();
    entry.observed_at = None;
    entry
}

#[test]
fn dust_snapshot_matches_native_metadata_and_hard_link_accounting() {
    let tree = tempfile::tempdir().unwrap();
    let directory = tree.path().join("nested");
    fs::create_dir(&directory).unwrap();
    fs::create_dir(tree.path().join("empty")).unwrap();
    fs::write(directory.join("wide-名-😀"), b"unicode").unwrap();
    for index in 0..80 {
        fs::write(
            directory.join(format!("parallel-{index:03}")),
            [index as u8],
        )
        .unwrap();
    }
    fs::File::create(directory.join("sparse"))
        .unwrap()
        .set_len(1024 * 1024)
        .unwrap();
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        use std::{ffi::OsString, os::unix::ffi::OsStringExt};
        fs::write(
            directory.join(OsString::from_vec(vec![b'n', 0xff])),
            b"native",
        )
        .unwrap();
    }
    let original = directory.join("original");
    fs::write(&original, b"payload").unwrap();
    match fs::hard_link(&original, tree.path().join("alias")) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::Unsupported => return,
        Err(error) => panic!("hard-link creation failed: {error}"),
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(&original, tree.path().join("link")).unwrap();
    let dust = DustSnapshotProvider
        .dust_try_open(tree.path())
        .unwrap()
        .expect("Dust traversal should handle this fixture without fallback");
    let native = NativeSnapshotProvider
        .scan(tree.path(), None, |_| ControlFlow::Continue(()))
        .unwrap();
    let dust_entries: BTreeMap<_, _> = dust
        .entries()
        .map(|entry| (&entry.path, comparable(entry)))
        .collect();
    let native_entries: BTreeMap<_, _> = native
        .entries()
        .map(|entry| (&entry.path, comparable(entry)))
        .collect();
    assert_eq!(dust_entries, native_entries);
    assert_eq!(dust.issues(), native.issues());
    let reporting = DustSnapshotProvider
        .dust_open_reporting(tree.path(), false, &|_| {})
        .unwrap();
    let reporting_entries: BTreeMap<_, _> = reporting
        .entries()
        .map(|entry| (&entry.path, comparable(entry)))
        .collect();
    assert_eq!(reporting_entries, native_entries);
    assert_eq!(reporting.issues(), native.issues());
}

#[cfg(windows)]
#[test]
fn sparse_file_keeps_dust_walk_and_native_apparent_and_allocated_bytes() {
    use std::{os::windows::fs::MetadataExt, process::Command};
    use zdirstat::snapshot::Bytes;

    let tree = tempfile::tempdir().unwrap();
    let path = tree.path().join("sparse");
    fs::File::create(&path).unwrap();
    let sparse = Command::new("fsutil.exe")
        .args(["sparse", "setflag"])
        .arg(&path)
        .output();
    if !sparse.is_ok_and(|output| output.status.success()) {
        return;
    }
    let file = fs::OpenOptions::new().write(true).open(&path).unwrap();
    file.set_len(1024 * 1024).unwrap();
    if file.metadata().unwrap().file_attributes() & 0x200 == 0 {
        return;
    }
    drop(file);
    let alias = tree.path().join("sparse-alias");
    let linked = match fs::hard_link(&path, &alias) {
        Ok(()) => true,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
            ) =>
        {
            false
        }
        Err(error) => panic!("sparse hard-link creation failed: {error}"),
    };

    let native = NativeSnapshotProvider
        .scan(tree.path(), None, |_| ControlFlow::Continue(()))
        .unwrap();
    let native_file = native.entries().find(|entry| entry.path == path).unwrap();
    if native_file.observed_bytes.allocated == Bytes::Known(1024 * 1024) {
        return;
    }
    let dust = DustSnapshotProvider
        .dust_try_open(tree.path())
        .unwrap()
        .expect("sparse files should retain the Dust traversal");
    eprintln!("verified Dust traversal on an NTFS sparse file");
    let dust_file = dust.entries().find(|entry| entry.path == path).unwrap();
    assert_eq!(comparable(dust_file), comparable(native_file));
    assert_eq!(dust_file.observed_bytes.apparent, Bytes::Known(1024 * 1024));
    assert_eq!(dust.root().subtree_bytes, native.root().subtree_bytes);
    assert_eq!(
        dust.root().subtree_bytes.apparent,
        Bytes::Known(1024 * 1024)
    );
    if linked {
        let alias = dust.entries().find(|entry| entry.path == alias).unwrap();
        assert_eq!(alias.object, dust_file.object);
        eprintln!("verified sparse hard-link attribution");
    }
    let apparent = DustSnapshotProvider
        .dust_try_open_apparent(tree.path())
        .unwrap()
        .expect("apparent mode should retain the Dust traversal");
    let apparent_file = apparent.entries().find(|entry| entry.path == path).unwrap();
    assert_eq!(apparent_file.object, native_file.object);
    assert_eq!(
        apparent_file.observed_bytes.apparent,
        Bytes::Known(1024 * 1024)
    );
    assert_eq!(apparent_file.observed_bytes.allocated, Bytes::Unknown);
    assert_eq!(
        apparent.root().subtree_bytes.apparent,
        Bytes::Known(1024 * 1024)
    );
}
