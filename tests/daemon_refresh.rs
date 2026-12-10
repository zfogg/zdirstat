use std::{
    fs,
    num::NonZeroU32,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
        mpsc::{self, Receiver},
    },
    time::{Duration, Instant},
};

use zdirstat::{
    daemon::{Progress, RefreshHandle, RefreshRequest, Runtime, Settings},
    index::Index,
    snapshot::{ByteMetric, Bytes},
};

fn until(receiver: &Receiver<Progress>, predicate: impl Fn(&Progress) -> bool) -> Progress {
    let until = Instant::now() + Duration::from_secs(12);
    let mut last = None;
    loop {
        let progress = receiver
            .recv_timeout(until.saturating_duration_since(Instant::now()))
            .unwrap_or_else(|error| {
                panic!("waiting for refresh status: {error}; last status {last:?}")
            });
        if predicate(&progress) {
            return progress;
        }
        last = Some(progress);
    }
}

fn complete(progress: &Progress) -> bool {
    !progress.active && progress.error.is_none()
}

fn apparent(index: &Index, root: &Path) -> Option<Bytes> {
    index
        .read()
        .unwrap()
        .snapshot(root)
        .unwrap()
        .map(|snapshot| snapshot.root().subtree_bytes.get(ByteMetric::Apparent))
}

#[test]
fn managed_initial_scan_commits_and_reconciles_after_restart() {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join("root");
    fs::create_dir_all(root.join("nested")).unwrap();
    fs::write(root.join("nested").join("first"), b"123").unwrap();
    let index = Index::open(temporary.path().join("index.sqlite3")).unwrap();
    let settings = Settings {
        roots: vec![root.clone()],
        managed_service: true,
        fast_initial_scan: true,
        ..Settings::default()
    };
    let run = |settings: Settings| {
        let handle = RefreshHandle::new(settings.roots.clone()).unwrap();
        let (send, receive) = mpsc::channel();
        let runtime = Runtime::start(
            index.clone(),
            settings,
            handle,
            |_| Ok(()),
            move |status| {
                let _ = send.send(status);
            },
        )
        .unwrap();
        until(&receive, complete);
        drop(runtime);
    };
    run(settings.clone());
    assert_eq!(apparent(&index, &root), Some(Bytes::Known(3)));
    fs::remove_file(root.join("nested").join("first")).unwrap();
    fs::write(root.join("nested").join("second"), b"12345").unwrap();
    run(settings);
    assert_eq!(apparent(&index, &root), Some(Bytes::Known(5)));
}

#[test]
fn managed_scan_excludes_its_own_state() {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join("root");
    let state = root.join("state");
    fs::create_dir_all(&state).unwrap();
    fs::write(root.join("visible"), b"ok").unwrap();
    fs::write(state.join("ignored"), b"not indexed").unwrap();
    let index = Index::open(temporary.path().join("index.sqlite3")).unwrap();
    let settings = Settings {
        roots: vec![root.clone()],
        state_directory: Some(state.clone()),
        managed_service: true,
        fast_initial_scan: true,
        ..Settings::default()
    };
    let handle = RefreshHandle::new(settings.roots.clone()).unwrap();
    let (send, receive) = mpsc::channel();
    let runtime = Runtime::start(
        index.clone(),
        settings,
        handle,
        |_| Ok(()),
        move |p| {
            let _ = send.send(p);
        },
    )
    .unwrap();
    until(&receive, complete);
    assert!(
        index
            .read()
            .unwrap()
            .by_path(&root, &state)
            .unwrap()
            .is_none()
    );
    assert_eq!(apparent(&index, &root), Some(Bytes::Known(2)));
    drop(runtime);
}

#[test]
fn interrupted_managed_initial_scan_resumes() {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join("root");
    for branch in ["a", "b", "c"] {
        fs::create_dir_all(root.join(branch)).unwrap();
        for number in 0..16 {
            fs::write(root.join(branch).join(number.to_string()), b"x").unwrap();
        }
    }
    let index = Index::open(temporary.path().join("index.sqlite3")).unwrap();
    let settings = Settings {
        roots: vec![root.clone()],
        managed_service: true,
        observations_per_second: NonZeroU32::new(25).unwrap(),
        ..Settings::default()
    };
    let handle = RefreshHandle::new(settings.roots.clone()).unwrap();
    let (send, receive) = mpsc::channel();
    let runtime = Runtime::start(
        index.clone(),
        settings.clone(),
        handle,
        |_| Ok(()),
        move |p| {
            let _ = send.send(p);
        },
    )
    .unwrap();
    until(&receive, |p| p.active && p.observed >= 20);
    drop(runtime);
    fs::write(root.join("a").join("offline"), b"12").unwrap();
    let handle = RefreshHandle::new(settings.roots.clone()).unwrap();
    let (send, receive) = mpsc::channel();
    let runtime = Runtime::start(
        index.clone(),
        settings,
        handle,
        |_| Ok(()),
        move |p| {
            let _ = send.send(p);
        },
    )
    .unwrap();
    until(&receive, complete);
    assert_eq!(apparent(&index, &root), Some(Bytes::Known(50)));
    drop(runtime);
}

#[test]
fn managed_scan_indexes_many_small_directories() {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join("root");
    for number in 0..20 {
        let directory = root.join(number.to_string());
        fs::create_dir_all(&directory).unwrap();
        fs::write(directory.join("file"), b"x").unwrap();
    }
    let index = Index::open(temporary.path().join("index.sqlite3")).unwrap();
    let settings = Settings {
        roots: vec![root.clone()],
        managed_service: true,
        fast_initial_scan: true,
        ..Settings::default()
    };
    let handle = RefreshHandle::new(settings.roots.clone()).unwrap();
    let (send, receive) = mpsc::channel();
    let started = Instant::now();
    let runtime = Runtime::start(
        index.clone(),
        settings,
        handle,
        |_| Ok(()),
        move |p| {
            let _ = send.send(p);
        },
    )
    .unwrap();
    until(&receive, complete);
    eprintln!(
        "20 directories and 20 files indexed in {:?}",
        started.elapsed()
    );
    assert_eq!(apparent(&index, &root), Some(Bytes::Known(20)));
    drop(runtime);
}

#[test]
fn watches_changed_branch_and_preserves_fresh_sibling_across_indexed_reads() {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join("scan me");
    let changed = root.join("changed");
    let fresh = root.join("fresh");
    fs::create_dir_all(&changed).unwrap();
    fs::create_dir_all(&fresh).unwrap();
    let file = changed.join("file");
    let top_file = root.join("top level");
    fs::write(&file, b"123").unwrap();
    fs::write(&top_file, b"").unwrap();
    fs::write(fresh.join("unchanged"), b"4567").unwrap();

    let settings = Settings {
        roots: vec![root],
        ..Settings::default()
    };
    let handle = RefreshHandle::new(settings.roots.clone()).unwrap();
    let root = &handle.roots()[0];
    let changed = root.join("changed");
    let fresh = root.join("fresh");
    let file = changed.join("file");
    let top_file = root.join("top level");
    assert_eq!(handle.request_refresh(root), RefreshRequest::AlreadyPending);
    assert_eq!(
        handle.request_refresh(temporary.path()),
        RefreshRequest::UnknownRoot
    );

    let index = Index::open(temporary.path().join("index.sqlite3")).unwrap();
    let (send, receive) = mpsc::channel();
    let runtime = Runtime::start(
        index.clone(),
        settings.clone(),
        handle.clone(),
        |_| Ok(()),
        move |progress| {
            send.send(progress).unwrap();
        },
    )
    .unwrap();
    until(&receive, complete);
    let quiet = Instant::now() + Duration::from_secs(4);
    while handle.request_refresh(root) != RefreshRequest::Fresh {
        assert!(
            Instant::now() < quiet,
            "watcher did not settle after the first scan"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let before = index.read().unwrap();
    let last_fresh = before
        .by_path(root, &fresh)
        .unwrap()
        .unwrap()
        .entry
        .observed_at;
    assert_eq!(apparent(&index, root), Some(Bytes::Known(7)));

    fs::write(&file, b"12345678").unwrap();
    until(&receive, |progress| {
        complete(progress) && (progress.path == changed || progress.path == file)
    });
    assert_eq!(apparent(&index, root), Some(Bytes::Known(12)));
    assert_eq!(
        index
            .read()
            .unwrap()
            .by_path(root, &fresh)
            .unwrap()
            .unwrap()
            .entry
            .observed_at,
        last_fresh,
    );
    assert_eq!(
        before
            .snapshot(root)
            .unwrap()
            .unwrap()
            .root()
            .subtree_bytes
            .apparent,
        Bytes::Known(7)
    );
    fs::write(&top_file, b"12").unwrap();
    until(&receive, |progress| {
        complete(progress) && progress.path == top_file
    });
    assert_eq!(apparent(&index, root), Some(Bytes::Known(14)));
    assert_eq!(
        index
            .read()
            .unwrap()
            .by_path(root, &fresh)
            .unwrap()
            .unwrap()
            .entry
            .observed_at,
        last_fresh
    );
    drop(before);
    drop(runtime);
    assert_eq!(handle.request_refresh(root), RefreshRequest::Stopping);

    fs::remove_file(file).unwrap();
    let handle = RefreshHandle::new(settings.roots.clone()).unwrap();
    let (send, receive) = mpsc::channel();
    assert_eq!(apparent(&index, root), Some(Bytes::Known(14)));
    let _runtime = Runtime::start(
        index.clone(),
        settings,
        handle,
        |_| Ok(()),
        move |progress| {
            send.send(progress).unwrap();
        },
    )
    .unwrap();
    until(&receive, complete);
    assert_eq!(apparent(&index, root), Some(Bytes::Known(6)));
}

#[test]
fn reconciliation_requested_during_commit_runs_a_new_full_scan() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("root");
    let hidden = root.join("watcher-excluded");
    fs::create_dir_all(&hidden).unwrap();
    let file = hidden.join("will-be-removed");
    fs::write(&file, "prior scan sees this").unwrap();
    let handle = RefreshHandle::new(vec![root]).unwrap();
    let root = handle.roots().remove(0);
    let settings = Settings {
        roots: vec![root.clone()],
        state_directory: Some(root.join("watcher-excluded")),
        ..Settings::default()
    };
    let index = Index::open(fixture.path().join("index.sqlite3")).unwrap();
    let (entered, committing) = mpsc::sync_channel(1);
    let (release, gate) = mpsc::sync_channel(1);
    let gate = Mutex::new(Some(gate));
    let _worker = Runtime::start(
        index.clone(),
        settings,
        handle.clone(),
        |_| Ok(()),
        move |progress| {
            if progress.committing
                && let Some(gate) = gate.lock().unwrap().take()
            {
                entered.send(()).unwrap();
                gate.recv_timeout(Duration::from_secs(12)).unwrap();
            }
        },
    )
    .unwrap();
    committing.recv_timeout(Duration::from_secs(12)).unwrap();
    fs::remove_file(&file).unwrap();
    let (completion, mut result) = tokio::sync::oneshot::channel();
    assert!(handle.reconcile_after_mutation(&root, completion));
    assert_eq!(
        result.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    );
    release.send(()).unwrap();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            tokio::time::timeout(Duration::from_secs(12), result)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        });
    let snapshot = index.read().unwrap().snapshot(&root).unwrap().unwrap();
    assert!(
        !snapshot
            .entries()
            .any(|entry| entry.path.ends_with("will-be-removed"))
    );
}

#[test]
fn stop_cancels_uncommitted_first_scan_and_wakes_the_throttle() {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join("first scan");
    fs::create_dir(&root).unwrap();
    for number in 0..32 {
        fs::write(root.join(number.to_string()), b"123").unwrap();
    }
    let settings = Settings {
        roots: vec![root],
        observations_per_second: NonZeroU32::MIN,
        ..Settings::default()
    };
    let handle = RefreshHandle::new(settings.roots.clone()).unwrap();
    let root = &handle.roots()[0];
    let index = Index::open(temporary.path().join("index.sqlite3")).unwrap();
    let (send, receive) = mpsc::channel();
    let runtime = Runtime::start(
        index.clone(),
        settings,
        handle.clone(),
        |_| Ok(()),
        move |progress| {
            send.send(progress).unwrap();
        },
    )
    .unwrap();
    until(&receive, |progress| {
        progress.active && progress.observed > 0
    });
    assert_eq!(apparent(&index, root), None);
    for _ in 0..16 {
        assert_eq!(handle.request_refresh(root), RefreshRequest::AlreadyPending);
    }
    let start = Instant::now();
    drop(runtime);
    assert!(start.elapsed() < Duration::from_secs(2));
    assert_eq!(apparent(&index, root), None);
    assert_eq!(index.read().unwrap().watermark().0, 0);
}

#[test]
fn publication_failure_retries_the_committed_revision() {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join("scan");
    fs::create_dir(&root).unwrap();
    let settings = Settings {
        roots: vec![root],
        ..Settings::default()
    };
    let handle = RefreshHandle::new(settings.roots.clone()).unwrap();
    let index = Index::open(temporary.path().join("index.sqlite3")).unwrap();
    let observer = index.clone();
    let attempts = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&attempts);
    let (send, receive) = mpsc::channel();
    let _runtime = Runtime::start(
        index,
        settings,
        handle,
        move |commits| {
            assert_eq!(commits.len(), 1);
            assert_eq!(commits[0].revision.0, 1);
            assert_eq!(observer.read().unwrap().watermark().0, 1);
            if count.fetch_add(1, Ordering::SeqCst) == 0 {
                return Err(std::io::Error::other("subscriber temporarily unavailable").into());
            }
            Ok(())
        },
        move |progress| {
            send.send(progress).unwrap();
        },
    )
    .unwrap();
    until(&receive, complete);
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
}

#[test]
fn dirty_branch_commits_while_another_root_is_reconciling() {
    let temporary = tempfile::tempdir().unwrap();
    let small = temporary.path().join("a hot root");
    let large = temporary.path().join("z cold root");
    fs::create_dir_all(small.join("branch")).unwrap();
    fs::create_dir(&large).unwrap();
    let file = small.join("branch/data");
    fs::write(&file, b"old").unwrap();
    for number in 0..64 {
        fs::write(large.join(number.to_string()), b"x").unwrap();
    }
    let settings = Settings {
        roots: vec![small, large],
        observations_per_second: NonZeroU32::new(8).unwrap(),
        ..Settings::default()
    };
    let handle = RefreshHandle::new(settings.roots.clone()).unwrap();
    let roots = handle.roots();
    let small = &roots[0];
    let large = &roots[1];
    let file = small.join("branch/data");
    let index = Index::open(temporary.path().join("index.sqlite3")).unwrap();
    let (send, receive) = mpsc::channel();
    let runtime = Runtime::start(
        index.clone(),
        settings,
        handle,
        |_| Ok(()),
        move |progress| {
            send.send(progress).unwrap();
        },
    )
    .unwrap();
    until(&receive, |progress| {
        complete(progress) && progress.root == *small
    });
    until(&receive, |progress| {
        progress.active && progress.root == *large && progress.observed > 0
    });
    fs::write(&file, b"dirty branch").unwrap();
    let start = Instant::now();
    until(&receive, |progress| {
        complete(progress)
            && progress.root == *small
            && (progress.path == small.join("branch") || progress.path == file)
    });
    assert!(start.elapsed() < Duration::from_secs(4));
    assert_eq!(apparent(&index, small), Some(Bytes::Known(12)));
    assert_eq!(apparent(&index, large), None);
    drop(runtime);
    assert_eq!(apparent(&index, large), None);
}
