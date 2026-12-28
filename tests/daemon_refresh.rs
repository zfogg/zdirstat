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
    index::{EntryDelta, Index},
    snapshot::{ByteMetric, Bytes, Coverage},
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
fn resumable_initial_batches_report_commit_then_resume_scanning() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("file"), b"data").unwrap();
    let settings = Settings {
        roots: vec![root],
        ntfs_mft: false,
        resumable_initial_walk: true,
        observations_per_second: NonZeroU32::new(100_000).unwrap(),
        ..Settings::default()
    };
    let index = Index::open(temp.path().join("index.sqlite3")).unwrap();
    let handle = RefreshHandle::new(settings.roots.clone()).unwrap();
    let (send, receive) = mpsc::channel();
    let runtime = Runtime::start(
        index,
        settings,
        handle,
        |_| Ok(()),
        move |progress| {
            let _ = send.send(progress);
        },
    )
    .unwrap();
    let committing = until(&receive, |progress| progress.active && progress.committing);
    let scanning = until(&receive, |progress| progress.active && !progress.committing);
    assert_eq!(committing.root, scanning.root);
    assert!(scanning.observed >= committing.observed);
    drop(runtime);
}

#[test]
fn resumed_initial_walk_reports_its_catch_up_pass() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    fs::create_dir(&root).unwrap();
    for number in 0..80 {
        fs::write(root.join(format!("file-{number:03}")), b"x").unwrap();
    }
    let settings = Settings {
        roots: vec![root],
        ntfs_mft: false,
        resumable_initial_walk: true,
        observations_per_second: NonZeroU32::new(30).unwrap(),
        ..Settings::default()
    };
    let index = Index::open(temp.path().join("index.sqlite3")).unwrap();
    let handle = RefreshHandle::new(settings.roots.clone()).unwrap();
    let (send, receive) = mpsc::channel();
    let runtime = Runtime::start(
        index.clone(),
        settings.clone(),
        handle,
        |_| Ok(()),
        move |progress| {
            let _ = send.send(progress);
        },
    )
    .unwrap();
    until(&receive, |progress| {
        progress.active && progress.observed >= 5
    });
    drop(runtime);

    let handle = RefreshHandle::new(settings.roots.clone()).unwrap();
    let (send, receive) = mpsc::channel();
    let runtime = Runtime::start(
        index,
        settings,
        handle,
        |_| Ok(()),
        move |progress| {
            let _ = send.send(progress);
        },
    )
    .unwrap();
    let progress = until(&receive, |progress| progress.active && progress.catch_up);
    assert_eq!(progress.loading.unwrap().completed, 0);
    let api_progress: zdirstat::api::Progress = progress.into();
    assert_eq!(
        api_progress.message.as_deref(),
        Some("Rechecking previously visited directories. Scanner: walk")
    );
    let display = api_progress.display_loading().unwrap();
    assert_eq!(
        display.kind,
        zdirstat::loading::LoadingKind::RecheckingFiles
    );
    assert!(zdirstat::loading::progress_line(display, 0, true).contains("Rechecking files 0/0"));
    assert_eq!(
        serde_json::to_value(&api_progress).unwrap()["loading"]["kind"],
        "files"
    );
    assert!(
        serde_json::to_value(display).is_err(),
        "the display-only phase must never be sent on the wire"
    );
    drop(runtime);
}

#[cfg(unix)]
#[test]
fn initial_scan_reports_issue_examples_while_still_active() {
    use std::os::unix::fs::PermissionsExt;

    if zdirstat::util::elevation::is_elevated().unwrap() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    let blocked = root.join("blocked");
    fs::create_dir_all(&blocked).unwrap();
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o000)).unwrap();
    let settings = Settings {
        roots: vec![root.clone()],
        ntfs_mft: false,
        resumable_initial_walk: true,
        ..Settings::default()
    };
    let handle = RefreshHandle::new(settings.roots.clone()).unwrap();
    let index = Index::open(temp.path().join("index.sqlite")).unwrap();
    let (send, receive) = mpsc::channel();
    let runtime = Runtime::start(
        index,
        settings,
        handle,
        |_| Ok(()),
        move |status| {
            let _ = send.send(status);
        },
    )
    .unwrap();
    let progress = until(&receive, |status| {
        status.active && status.issue_examples.is_some()
    });
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(progress.error.is_none());
    assert!(progress.issues > 0);
    let mut failed = progress.clone();
    failed.active = false;
    failed.error = Some("scan stopped".into());
    let failed: zdirstat::api::Progress = failed.into();
    assert_eq!(failed.phase, zdirstat::api::RefreshPhase::Failed);
    let failed_message = failed.message.unwrap();
    assert!(failed_message.contains("scan stopped"), "{failed_message}");
    assert!(
        failed_message.contains("PermissionDenied"),
        "{failed_message}"
    );
    let api_progress: zdirstat::api::Progress = progress.into();
    assert_eq!(api_progress.phase, zdirstat::api::RefreshPhase::Scanning);
    let examples = api_progress.message.unwrap();
    assert!(examples.contains("blocked"), "{examples}");
    assert!(examples.contains("PermissionDenied"), "{examples}");
    drop(runtime);
}

#[cfg(unix)]
#[test]
fn reconciliation_reports_issue_examples_through_runtime() {
    use std::os::unix::fs::PermissionsExt;

    if zdirstat::util::elevation::is_elevated().unwrap() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    let blocked = root.join("blocked");
    fs::create_dir_all(&blocked).unwrap();
    fs::write(blocked.join("retained"), b"data").unwrap();
    let handle = RefreshHandle::new(vec![root]).unwrap();
    let root = handle.roots().remove(0);
    let blocked = root.join("blocked");
    let index = Index::open(temp.path().join("index.sqlite")).unwrap();
    let update = index
        .scan(&root, |_| std::ops::ControlFlow::Continue(()))
        .unwrap();
    index.commit_revision(&[update]).unwrap();
    struct Restore(std::path::PathBuf);
    impl Drop for Restore {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700));
        }
    }
    let _restore = Restore(blocked.clone());
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o000)).unwrap();
    let settings = Settings {
        roots: vec![root],
        ntfs_mft: false,
        resumable_initial_walk: false,
        observations_per_second: NonZeroU32::new(100_000).unwrap(),
        ..Settings::default()
    };
    let (send, receive) = mpsc::channel();
    let runtime = Runtime::start(
        index,
        settings,
        handle,
        |_| Ok(()),
        move |status| {
            let _ = send.send(status);
        },
    )
    .unwrap();
    let progress = until(&receive, |status| {
        status.active && status.issue_examples.is_some()
    });
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(progress.issues > 0);
    let api: zdirstat::api::Progress = progress.into();
    let message = api.message.unwrap();
    assert!(
        message.contains("blocked") && message.contains("PermissionDenied"),
        "{message}"
    );
    drop(runtime);
}

#[test]
fn a_root_added_after_start_is_scanned_and_watched() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("tree");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("one"), b"123").unwrap();
    let settings = Settings {
        ntfs_mft: false,
        ..Settings::default()
    };
    let handle = RefreshHandle::new(Vec::new()).unwrap();
    let index = Index::open(temp.path().join("index.sqlite")).unwrap();
    let (send, receive) = mpsc::channel();
    let runtime = Runtime::start(
        index.clone(),
        settings,
        handle.clone(),
        |_| Ok(()),
        move |progress| {
            let _ = send.send(progress);
        },
    )
    .unwrap();
    assert!(handle.add_root(root.clone()).unwrap());
    assert!(!handle.add_root(root).unwrap());
    let root = handle.roots().remove(0);
    until(&receive, |progress| {
        progress.root == root && complete(progress)
    });
    assert_eq!(apparent(&index, &root), Some(Bytes::Known(3)));
    fs::write(root.join("two"), b"45").unwrap();
    until(&receive, |progress| {
        progress.root == root
            && complete(progress)
            && apparent(&index, &root) == Some(Bytes::Known(5))
    });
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
fn revision_publication_failure_retries_the_committed_revision() {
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
    let _runtime = Runtime::start_revisions_with_preview(
        index,
        settings,
        handle,
        move |commits| {
            assert_eq!(commits.len(), 1);
            assert_eq!(commits[0].0, 1);
            assert_eq!(observer.read().unwrap().watermark().0, 1);
            if count.fetch_add(1, Ordering::SeqCst) == 0 {
                return Err(std::io::Error::other("subscriber temporarily unavailable").into());
            }
            Ok(())
        },
        move |progress| {
            send.send(progress).unwrap();
        },
        |_| {},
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

#[test]
fn requested_directory_commits_while_initial_root_scan_is_running() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("root");
    let requested = root.join("requested");
    fs::create_dir_all(&requested).unwrap();
    fs::write(requested.join("needed"), b"needed").unwrap();
    fs::write(requested.join("changed"), b"old").unwrap();
    fs::write(requested.join("linked"), b"shared").unwrap();
    fs::hard_link(requested.join("linked"), root.join("alias")).unwrap();
    for number in 0..100 {
        fs::write(root.join(format!("other-{number:03}")), b"other").unwrap();
    }
    let handle = RefreshHandle::new(vec![root]).unwrap();
    let root = handle.roots()[0].clone();
    let requested = root.join("requested");
    let index = Index::open(fixture.path().join("index.sqlite")).unwrap();
    let settings = Settings {
        roots: vec![root.clone()],
        ntfs_mft: false,
        observations_per_second: NonZeroU32::new(50).unwrap(),
        ..Settings::default()
    };
    let (send, receive) = mpsc::channel();
    let (committed, commits) = mpsc::channel();
    let _runtime = Runtime::start(
        index.clone(),
        settings,
        handle.clone(),
        move |batch| {
            let _ = committed.send(batch.to_vec());
            Ok(())
        },
        move |status| {
            let _ = send.send(status);
        },
    )
    .unwrap();
    until(&receive, |status| {
        status.root == root && status.active && status.observed > 0
    });
    assert_eq!(handle.request_refresh(&requested), RefreshRequest::Queued);
    until(&receive, |status| {
        status.root == requested && complete(status)
    });
    let read = index.read().unwrap();
    assert!(
        read.by_path(&requested, &requested.join("needed"))
            .unwrap()
            .is_some()
    );
    let partial = read
        .snapshot(&root)
        .unwrap()
        .expect("the requested cache seeds the parent");
    assert_ne!(partial.root().coverage, Coverage::Complete);
    let seeded = read
        .by_path(&root, &requested.join("needed"))
        .unwrap()
        .unwrap()
        .entry;
    let cached_time = read
        .by_path(&requested, &requested.join("needed"))
        .unwrap()
        .unwrap()
        .entry
        .observed_at;
    drop(read);
    fs::write(requested.join("changed"), b"newer contents").unwrap();
    until(&receive, |status| status.root == root && complete(status));
    let read = index.read().unwrap();
    assert_eq!(
        read.by_path(&root, &requested.join("needed"))
            .unwrap()
            .unwrap()
            .entry
            .observed_bytes
            .apparent,
        Bytes::Known(6)
    );
    assert_eq!(
        read.by_path(&root, &requested.join("changed"))
            .unwrap()
            .unwrap()
            .entry
            .observed_bytes
            .apparent,
        Bytes::Known(14)
    );
    let linked = read
        .by_path(&root, &requested.join("linked"))
        .unwrap()
        .unwrap()
        .entry;
    let alias = read
        .by_path(&root, &root.join("alias"))
        .unwrap()
        .unwrap()
        .entry;
    assert_eq!(linked.object, alias.object);
    assert!(matches!(
        (linked.subtree_bytes.apparent, alias.subtree_bytes.apparent),
        (Bytes::Known(6), Bytes::Known(0)) | (Bytes::Known(0), Bytes::Known(6))
    ));
    let full = commits
        .try_iter()
        .flatten()
        .flat_map(|commit| commit.roots)
        .find(|delta| delta.root == root && delta.completed_scan.is_some())
        .expect("broad root commit was published");
    assert!(
        !full
            .entries
            .iter()
            .any(|delta| matches!(delta, EntryDelta::Upsert(entry) if entry.entry.id == seeded.id)),
        "unchanged seeded file was rewritten by the broad scan"
    );
    drop(read);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let read = index.read().unwrap();
        let changed = read
            .by_path(&requested, &requested.join("changed"))
            .unwrap()
            .unwrap();
        if changed.entry.observed_bytes.apparent == Bytes::Known(14) {
            assert_eq!(
                read.by_path(&requested, &requested.join("needed"))
                    .unwrap()
                    .unwrap()
                    .entry
                    .observed_at,
                cached_time
            );
            break;
        }
        assert!(
            Instant::now() < deadline,
            "watcher did not refresh the requested cache"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(handle.roots(), vec![root]);
}

#[test]
fn demand_scan_starts_when_both_background_workers_are_busy() {
    let fixture = tempfile::tempdir().unwrap();
    let first = fixture.path().join("first");
    let second = fixture.path().join("second");
    let wanted = first.join("wanted");
    fs::create_dir_all(&wanted).unwrap();
    fs::create_dir_all(&second).unwrap();
    fs::write(wanted.join("payload"), b"hello").unwrap();
    for number in 0..100 {
        fs::write(first.join(format!("file-{number:03}")), b"one").unwrap();
        fs::write(second.join(format!("file-{number:03}")), b"two").unwrap();
    }
    let handle = RefreshHandle::new(vec![first, second]).unwrap();
    let roots = handle.roots();
    let first = roots
        .iter()
        .find(|root| root.ends_with("first"))
        .unwrap()
        .clone();
    let second = roots
        .iter()
        .find(|root| root.ends_with("second"))
        .unwrap()
        .clone();
    let wanted = first.join("wanted");
    let index = Index::open(fixture.path().join("index.sqlite")).unwrap();
    let settings = Settings {
        roots,
        ntfs_mft: false,
        observations_per_second: NonZeroU32::new(50).unwrap(),
        ..Settings::default()
    };
    let (send, receive) = mpsc::channel();
    let _runtime = Runtime::start(
        index.clone(),
        settings,
        handle.clone(),
        |_| Ok(()),
        move |status| {
            let _ = send.send(status);
        },
    )
    .unwrap();
    until(&receive, |status| {
        status.root == first && status.active && status.observed > 0
    });
    fs::write(second.join("file-000"), b"changed").unwrap();
    until(&receive, |status| {
        status.root == second && status.active && status.observed > 0
    });
    assert_eq!(handle.request_refresh(&wanted), RefreshRequest::Queued);
    until(&receive, |status| status.root == wanted && complete(status));
    let read = index.read().unwrap();
    assert_ne!(
        read.snapshot(&first).unwrap().unwrap().root().coverage,
        Coverage::Complete
    );
    assert!(read.snapshot(&second).unwrap().is_none());
    assert!(
        read.by_path(&wanted, &wanted.join("payload"))
            .unwrap()
            .is_some()
    );
}
