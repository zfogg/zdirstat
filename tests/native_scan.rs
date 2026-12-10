use std::{
    fs, io,
    ops::ControlFlow,
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
    time::{Duration, SystemTime},
};

use zdirstat::{
    scan::{NativeSnapshotProvider, ScanEvent},
    snapshot::{
        ByteAttribution, Bytes, Counts, Coverage, Entry, EntryKind, LocalSnapshotProvider, Snapshot,
    },
};

struct Tree(PathBuf);

impl Tree {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let base = std::env::temp_dir();
        loop {
            let suffix = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = base.join(format!("zdirstat-scan-{}-{suffix}", std::process::id()));
            match fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => panic!("cannot create a disposable tree: {error}"),
            }
        }
    }

    fn scan(&self) -> Snapshot {
        NativeSnapshotProvider.open(&self.0).unwrap()
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn at(snapshot: &Snapshot, relative: impl AsRef<Path>) -> &Entry {
    let path = snapshot.root().path.join(relative);
    snapshot.entries().find(|entry| entry.path == path).unwrap()
}

#[test]
fn empty_root_and_invalid_root_have_distinct_results() {
    let tree = Tree::new();
    let snapshot = tree.scan();
    assert_eq!(snapshot.entries().len(), 1);
    assert_eq!(snapshot.root().descendants, Counts::default());
    assert_eq!(snapshot.root().subtree_bytes.apparent, Bytes::Known(0));
    assert_eq!(snapshot.root().subtree_bytes.allocated, Bytes::Known(0));
    assert_eq!(snapshot.root().coverage, Coverage::Complete);
    assert!(snapshot.issues().is_empty());
    let error = NativeSnapshotProvider
        .open(&tree.0.join("absent"))
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::NotFound);
    let interrupted = NativeSnapshotProvider
        .scan(&tree.0, None, |event| {
            assert!(matches!(event, ScanEvent::Started(_)));
            ControlFlow::Break(())
        })
        .unwrap_err();
    assert_eq!(interrupted.kind(), io::ErrorKind::Interrupted);
}

#[test]
fn reports_native_metadata_and_counts_each_path_but_charges_hard_links_once() {
    let tree = Tree::new();
    let docs = tree.0.join("docs");
    let archive = tree.0.join("archive");
    fs::create_dir(&docs).unwrap();
    fs::create_dir(&archive).unwrap();
    let original = docs.join("shared.dat");
    let alias = archive.join("alias.dat");
    fs::write(&original, vec![b's'; 8192]).unwrap();
    match fs::hard_link(&original, &alias) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::Unsupported => {
            eprintln!("filesystem does not support hard links: {error}");
            return;
        }
        Err(error) => panic!("hard-link creation failed: {error}"),
    }
    fs::write(docs.join("mix Ω.dat"), b"new").unwrap();
    let old_time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    fs::OpenOptions::new()
        .write(true)
        .open(&original)
        .unwrap()
        .set_modified(old_time)
        .unwrap();
    let mut events = Vec::new();
    let snapshot = NativeSnapshotProvider
        .scan(&tree.0, None, |event| {
            match event {
                ScanEvent::Observed(entry) => events.push((entry.path.clone(), entry.links)),
                ScanEvent::DirectoryFinished { path, .. } => {
                    assert!(events.iter().any(|(observed, _)| observed == path));
                }
                _ => {}
            }
            ControlFlow::Continue(())
        })
        .unwrap();
    assert_eq!(events.len(), 6);
    assert_eq!(
        snapshot.root().descendants,
        Counts {
            files: 3,
            directories: 2
        }
    );
    assert_eq!(
        at(&snapshot, "docs").descendants,
        Counts {
            files: 2,
            directories: 0
        }
    );
    assert_eq!(snapshot.attribution(), ByteAttribution::OncePerObject);
    let original_entry = at(&snapshot, "docs/shared.dat");
    let alias_entry = at(&snapshot, "archive/alias.dat");
    assert_ne!(original_entry.id, alias_entry.id);
    assert_eq!(original_entry.modified_at, Some(old_time));
    assert_eq!(
        original_entry.created_at,
        fs::metadata(&original).unwrap().created().ok()
    );
    assert_eq!(
        at(&snapshot, "docs").modified_at,
        fs::metadata(&docs).unwrap().modified().ok()
    );
    assert_eq!(original_entry.observed_bytes.apparent, Bytes::Known(8192));
    assert_eq!(original_entry.observed_bytes, alias_entry.observed_bytes);
    assert!(original_entry.observed_at.unwrap() >= snapshot.times().started_at);
    assert!(original_entry.observed_at.unwrap() <= snapshot.times().finished_at);
    assert_ne!(original_entry.observed_at, original_entry.modified_at);
    assert_eq!(snapshot.times().reference_at, snapshot.times().finished_at);
    #[cfg(unix)]
    assert!(
        original_entry.object.is_some(),
        "native Unix file identity expected"
    );
    if let Some(object) = original_entry.object {
        assert_eq!(alias_entry.object, Some(object));
        assert_eq!(alias_entry.subtree_bytes, alias_entry.observed_bytes);
        assert_eq!(original_entry.subtree_bytes.allocated, Bytes::Known(0));
        assert_eq!(snapshot.root().subtree_bytes.apparent, Bytes::Known(8195));
        let extra = at(&snapshot, "docs/mix Ω.dat").observed_bytes.allocated;
        match (alias_entry.observed_bytes.allocated, extra) {
            (Bytes::Known(shared), Bytes::Known(extra)) => {
                assert_eq!(
                    snapshot.root().subtree_bytes.allocated,
                    Bytes::Known(shared + extra)
                );
            }
            _ => assert!(!matches!(
                snapshot.root().subtree_bytes.allocated,
                Bytes::Known(_)
            )),
        }
    } else {
        assert!(matches!(
            snapshot.root().subtree_bytes.apparent,
            Bytes::Partial(_)
        ));
    }
    assert!(
        events
            .iter()
            .any(|(path, links)| path == &alias && *links == Some(2))
    );
    let changed_time = old_time + Duration::from_secs(4);
    fs::OpenOptions::new()
        .write(true)
        .open(&original)
        .unwrap()
        .set_modified(changed_time)
        .unwrap();
    let refreshed = NativeSnapshotProvider
        .scan(&tree.0, Some(&snapshot), |_| ControlFlow::Continue(()))
        .unwrap();
    let updated = at(&refreshed, "docs/shared.dat");
    assert_eq!(updated.modified_at, Some(changed_time));
    assert_eq!(
        updated.created_at,
        fs::metadata(&original).unwrap().created().ok()
    );
    assert_eq!(updated.id, original_entry.id);
    assert_eq!(updated.object, original_entry.object);
    assert!(updated.observed_at.unwrap() >= refreshed.times().started_at);
}

#[test]
fn progress_counts_discovered_and_sized_regular_files() {
    let tree = Tree::new();
    fs::create_dir(tree.0.join("nested")).unwrap();
    fs::write(tree.0.join("one"), b"1").unwrap();
    fs::write(tree.0.join("nested/two"), b"22").unwrap();
    let mut found = 0;
    let mut sized = 0;
    let snapshot = NativeSnapshotProvider
        .scan(&tree.0, None, |event| {
            match event {
                ScanEvent::FileFound => found += 1,
                ScanEvent::Observed(entry) if entry.kind == EntryKind::File => {
                    sized += 1;
                    assert!(sized <= found);
                }
                _ => {}
            }
            ControlFlow::Continue(())
        })
        .unwrap();
    assert_eq!((sized, found), (2, 2));
    assert_eq!(snapshot.root().descendants.files, 2);
}

#[cfg(windows)]
#[test]
fn ntfs_compressed_file_reports_compressed_allocation() {
    use std::{os::windows::fs::MetadataExt, process::Command};

    let tree = Tree::new();
    let path = tree.0.join("compressible");
    let length = 1024 * 1024;
    fs::write(&path, vec![b'x'; length]).unwrap();
    let result = Command::new("compact")
        .args(["/C", "/I", "/Q"])
        .arg(&path)
        .output()
        .unwrap();
    let compressed = fs::metadata(&path).unwrap().file_attributes() & 0x800 != 0;
    if !result.status.success() || !compressed {
        eprintln!(
            "NTFS compression unavailable: {}",
            String::from_utf8_lossy(&result.stdout)
        );
        return;
    }
    let snapshot = tree.scan();
    let entry = at(&snapshot, "compressible");
    assert_eq!(entry.observed_bytes.apparent, Bytes::Known(length as u64));
    let Bytes::Known(allocated) = entry.observed_bytes.allocated else {
        panic!("allocation unavailable: {:?}", snapshot.issues());
    };
    assert!(
        allocated < length as u64,
        "allocated {allocated} bytes for a compressed file"
    );
}

#[test]
fn cancelled_refresh_preserves_unvisited_entries_and_their_ids() {
    let tree = Tree::new();
    fs::create_dir(tree.0.join("dir")).unwrap();
    fs::write(tree.0.join("dir/payload"), b"keep").unwrap();
    let previous = tree.scan();
    let mut callbacks = 0;
    let partial = NativeSnapshotProvider
        .scan(&tree.0, Some(&previous), |event| {
            callbacks += 1;
            match event {
                ScanEvent::Started(_) => ControlFlow::Continue(()),
                ScanEvent::Observed(entry) if entry.kind == EntryKind::Directory => {
                    ControlFlow::Break(())
                }
                event => panic!("callback after cancellation: {event:?}"),
            }
        })
        .unwrap();
    assert_eq!(callbacks, 2);
    let original = at(&previous, "dir/payload");
    let retained = at(&partial, "dir/payload");
    assert!(retained.stale);
    assert_eq!(retained.id, original.id);
    assert_eq!(retained.observed_at, original.observed_at);
    assert_eq!(retained.coverage, Coverage::Unobserved);
    assert_eq!(partial.root().coverage, Coverage::Unobserved);
    assert_eq!(partial.root().subtree_bytes.apparent, Bytes::Partial(4));
    assert_eq!(partial.issues()[0].kind, io::ErrorKind::Interrupted);
    let refreshed = NativeSnapshotProvider
        .scan(&tree.0, Some(&partial), |_| ControlFlow::Continue(()))
        .unwrap();
    assert!(!at(&refreshed, "dir/payload").stale);
    assert_eq!(at(&refreshed, "dir/payload").id, original.id);
    assert_eq!(refreshed.root().coverage, Coverage::Complete);
}

#[test]
fn cancelling_at_the_last_observation_does_not_complete_the_directory() {
    let tree = Tree::new();
    fs::write(tree.0.join("only-child"), b"last").unwrap();
    let mut broke = false;
    let partial = NativeSnapshotProvider
        .scan(&tree.0, None, |event| {
            assert!(!broke, "callback after cancellation: {event:?}");
            if matches!(event, ScanEvent::Observed(entry) if entry.kind == EntryKind::File) {
                broke = true;
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        })
        .unwrap();
    assert!(broke);
    assert_eq!(partial.root().coverage, Coverage::Partial);
    assert_eq!(partial.root().subtree_bytes.apparent, Bytes::Partial(4));
    assert_eq!(partial.issues()[0].kind, io::ErrorKind::Interrupted);
}

#[test]
fn replacing_an_open_directory_discards_provisional_children_and_keeps_prior_rows_stale() {
    let tree = Tree::new();
    let root = tree.0.join("root");
    let active = root.join("active");
    let replacement = tree.0.join("replacement");
    let retired = tree.0.join("retired");
    fs::create_dir_all(&active).unwrap();
    fs::create_dir(&replacement).unwrap();
    for number in 0..80 {
        fs::write(active.join(format!("file-{number}")), b"old").unwrap();
        fs::write(replacement.join(format!("file-{number}")), b"new object").unwrap();
    }
    fs::write(active.join("old-only"), b"old").unwrap();
    fs::write(replacement.join("new-only"), b"new object").unwrap();
    let previous = NativeSnapshotProvider.open(&root).unwrap();
    let original_directory = at(&previous, "active");
    let mut swapped = false;
    let mut completion = None;
    let partial = NativeSnapshotProvider
        .scan(&root, Some(&previous), |event| {
            match event {
                ScanEvent::Observed(entry) if entry.path.parent() == Some(active.as_path()) => {
                    assert_eq!(entry.bytes.apparent, Bytes::Known(3));
                    if !swapped {
                        fs::rename(&active, &retired).unwrap();
                        fs::rename(&replacement, &active).unwrap();
                        swapped = true;
                    }
                }
                ScanEvent::DirectoryFinished { path, coverage } if path == active => {
                    completion = Some(coverage);
                }
                _ => {}
            }
            ControlFlow::Continue(())
        })
        .unwrap();
    assert!(swapped);
    assert_eq!(completion, Some(Coverage::Unobserved));
    assert_eq!(partial.root().coverage, Coverage::Partial);
    assert_eq!(
        partial.root().subtree_bytes.apparent,
        Bytes::Partial(81 * 3)
    );
    assert!(
        partial
            .issues()
            .iter()
            .any(|issue| { issue.path == active && issue.message.contains("directory changed") })
    );
    for prior in previous
        .entries()
        .filter(|entry| entry.path.starts_with(&active))
    {
        let retained = partial.entry(prior.id).unwrap();
        assert!(retained.stale);
        assert_eq!(retained.object, prior.object);
        if prior.id == original_directory.id {
            assert!(retained.observed_at.unwrap() >= partial.times().started_at);
        } else {
            assert_eq!(retained.observed_at, prior.observed_at);
        }
    }

    let refreshed = NativeSnapshotProvider
        .scan(&root, Some(&partial), |_| ControlFlow::Continue(()))
        .unwrap();
    let refreshed_directory = at(&refreshed, "active");
    assert_eq!(refreshed_directory.id, original_directory.id);
    if original_directory.object.is_some() {
        assert!(refreshed_directory.object.is_some());
        assert_ne!(refreshed_directory.object, original_directory.object);
    }
    let original_file = at(&previous, "active/file-0");
    let refreshed_file = at(&refreshed, "active/file-0");
    assert_eq!(refreshed_file.id, original_file.id);
    if original_file.object.is_some() {
        assert!(refreshed_file.object.is_some());
        assert_ne!(refreshed_file.object, original_file.object);
    }
    assert_eq!(refreshed.root().coverage, Coverage::Complete);
    assert_eq!(
        refreshed.root().subtree_bytes.apparent,
        Bytes::Known(81 * 10)
    );
    assert!(
        !refreshed
            .entries()
            .any(|entry| entry.stale || entry.path.ends_with("old-only"))
    );
}

#[test]
fn directory_disappearing_after_observation_keeps_its_previous_children_stale() {
    let tree = Tree::new();
    let victim = tree.0.join("victim");
    fs::create_dir(&victim).unwrap();
    fs::write(victim.join("payload"), b"lost").unwrap();
    fs::write(tree.0.join("survivor"), b"here").unwrap();
    fs::write(tree.0.join("removed_before_refresh"), b"gone").unwrap();
    let previous = tree.scan();
    fs::remove_file(tree.0.join("removed_before_refresh")).unwrap();
    let mut errors = Vec::new();
    let partial = NativeSnapshotProvider
        .scan(&tree.0, Some(&previous), |event| {
            match event {
                ScanEvent::Observed(entry) if entry.path == victim => {
                    fs::remove_dir_all(&victim).unwrap()
                }
                ScanEvent::Issue(issue) => errors.push((issue.path.clone(), issue.kind)),
                _ => {}
            }
            ControlFlow::Continue(())
        })
        .unwrap();
    assert_eq!(errors, [(victim, io::ErrorKind::NotFound)]);
    assert_eq!(partial.root().coverage, Coverage::Partial);
    assert_eq!(partial.root().subtree_bytes.apparent, Bytes::Partial(8));
    assert!(at(&partial, "victim/payload").stale);
    assert!(!at(&partial, "survivor").stale);
    assert!(
        !partial
            .entries()
            .any(|entry| entry.path.ends_with("removed_before_refresh"))
    );
}

#[cfg(unix)]
#[test]
fn unreadable_directory_keeps_last_known_entries_and_downgrades_coverage() {
    use std::os::unix::fs::PermissionsExt;

    let tree = Tree::new();
    let blocked = tree.0.join("blocked");
    fs::create_dir(&blocked).unwrap();
    fs::write(blocked.join("last"), b"remember").unwrap();
    let previous = tree.scan();
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o000)).unwrap();
    let permitted = fs::read_dir(&blocked).is_ok();
    let partial =
        NativeSnapshotProvider.scan(&tree.0, Some(&previous), |_| ControlFlow::Continue(()));
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o700)).unwrap();
    if permitted {
        eprintln!("effective credentials can enumerate the mode-000 directory");
        return;
    }
    let partial = partial.unwrap();
    assert_eq!(partial.root().coverage, Coverage::Partial);
    assert_eq!(at(&partial, "blocked").coverage, Coverage::Unobserved);
    assert!(at(&partial, "blocked/last").stale);
    assert_eq!(
        at(&partial, "blocked/last").id,
        at(&previous, "blocked/last").id
    );
    assert_eq!(partial.root().subtree_bytes.apparent, Bytes::Partial(8));
    assert!(
        partial.issues().iter().any(|issue| {
            issue.path == blocked && issue.kind == io::ErrorKind::PermissionDenied
        })
    );
    fs::write(blocked.join("last"), b"updated").unwrap();
    fs::write(blocked.join("new"), b"another").unwrap();
    let recovered = NativeSnapshotProvider
        .scan(&tree.0, Some(&partial), |_| ControlFlow::Continue(()))
        .unwrap();
    assert_eq!(recovered.root().coverage, Coverage::Complete);
    assert_eq!(recovered.root().subtree_bytes.apparent, Bytes::Known(14));
    assert!(recovered.issues().is_empty());
    let refreshed = at(&recovered, "blocked/last");
    assert_eq!(refreshed.id, at(&previous, "blocked/last").id);
    assert_eq!(refreshed.observed_bytes.apparent, Bytes::Known(7));
    assert!(refreshed.observed_at.unwrap() >= recovered.times().started_at);
    assert!(!refreshed.stale);
    assert!(!at(&recovered, "blocked/new").stale);
}

#[cfg(unix)]
#[test]
fn non_utf8_names_and_symlink_paths_remain_distinct() {
    use std::{
        ffi::OsStr,
        os::unix::{ffi::OsStrExt, fs::symlink},
    };

    let tree = Tree::new();
    let raw = OsStr::from_bytes(b"odd-\xff");
    let replacement = "odd-\u{fffd}";
    let raw_name_supported = match fs::write(tree.0.join(raw), b"a") {
        Ok(()) => true,
        // Darwin filesystems can reject byte sequences that aren't valid UTF-8.
        #[cfg(target_os = "macos")]
        Err(error) if error.raw_os_error() == Some(92) => {
            eprintln!("filesystem rejected a non-UTF-8 filename: {error}");
            false
        }
        Err(error) => panic!("could not create the non-UTF-8 test entry: {error}"),
    };
    fs::write(tree.0.join(replacement), b"b").unwrap();
    symlink(&tree.0, tree.0.join("cycle")).unwrap();
    symlink("missing", tree.0.join("broken")).unwrap();
    let snapshot = tree.scan();
    if raw_name_supported {
        assert_ne!(at(&snapshot, raw).id, at(&snapshot, replacement).id);
    }
    assert_eq!(at(&snapshot, "cycle").kind, EntryKind::Symlink);
    assert_eq!(at(&snapshot, "broken").kind, EntryKind::Symlink);
    assert_eq!(
        snapshot.entries().len(),
        4 + usize::from(raw_name_supported)
    );
    let files = 1 + u64::from(raw_name_supported);
    assert_eq!(snapshot.root().descendants.files, files);
    assert_eq!(snapshot.root().subtree_bytes.apparent, Bytes::Known(files));
    let link_root = tree.0.join("cycle").join("");
    assert_eq!(
        NativeSnapshotProvider.open(&link_root).unwrap().root().kind,
        EntryKind::Symlink
    );
}

#[cfg(windows)]
#[test]
fn windows_file_symlinks_do_not_read_their_targets() {
    use std::os::windows::fs::symlink_file;

    let tree = Tree::new();
    fs::write(tree.0.join("target"), b"content").unwrap();
    let link = tree.0.join("link");
    match symlink_file("target", &link) {
        Ok(()) => {}
        Err(error)
            if error.kind() == io::ErrorKind::PermissionDenied
                || error.raw_os_error() == Some(1314) =>
        {
            eprintln!("symlink creation unavailable: {error}");
            return;
        }
        Err(error) => panic!("could not create a file symlink: {error}"),
    }
    symlink_file("missing", tree.0.join("broken")).unwrap();
    let snapshot = tree.scan();
    assert_eq!(at(&snapshot, "link").kind, EntryKind::Symlink);
    assert_eq!(at(&snapshot, "broken").kind, EntryKind::Symlink);
    assert_eq!(
        at(&snapshot, "link").observed_bytes.allocated,
        Bytes::Unknown
    );
    assert_eq!(snapshot.root().descendants.files, 1);
    assert_eq!(snapshot.root().subtree_bytes.apparent, Bytes::Known(7));
}

#[cfg(windows)]
#[test]
fn windows_junction_does_not_traverse_its_target() {
    use std::process::Command;

    let tree = Tree::new();
    fs::create_dir(tree.0.join("target")).unwrap();
    fs::write(tree.0.join("target/file"), b"ok").unwrap();
    let result = Command::new("cmd")
        .current_dir(&tree.0)
        .args(["/D", "/C", "mklink", "/J", "junction", "target"])
        .output()
        .unwrap();
    if !result.status.success() {
        eprintln!(
            "junction creation unavailable: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        return;
    }
    let snapshot = tree.scan();
    assert_eq!(at(&snapshot, "junction").kind, EntryKind::Symlink);
    assert_eq!(
        snapshot.root().descendants,
        Counts {
            files: 1,
            directories: 1
        }
    );
    assert_eq!(snapshot.entries().len(), 4);
}

#[cfg(any(unix, windows))]
#[test]
fn sparse_allocation_is_measured_independently_of_apparent_size() {
    use std::io::{Seek, SeekFrom, Write};

    let tree = Tree::new();
    let path = tree.0.join("sparse");
    let mut file = fs::File::create(&path).unwrap();
    #[cfg(windows)]
    {
        let result = std::process::Command::new("fsutil")
            .args(["sparse", "setflag"])
            .arg(&path)
            .output()
            .unwrap();
        if !result.status.success() {
            eprintln!(
                "sparse flag unavailable: {}",
                String::from_utf8_lossy(&result.stdout)
            );
            return;
        }
    }
    let length = 8 * 1024 * 1024;
    file.set_len(length).unwrap();
    file.seek(SeekFrom::Start(length - 1)).unwrap();
    file.write_all(b"x").unwrap();
    file.sync_all().unwrap();
    drop(file);

    let snapshot = tree.scan();
    let entry = at(&snapshot, "sparse");
    assert_eq!(entry.observed_bytes.apparent, Bytes::Known(length));
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let actual = fs::metadata(&path).unwrap().blocks() * 512;
        assert_eq!(entry.observed_bytes.allocated, Bytes::Known(actual));
        if actual >= length {
            eprintln!("filesystem did not create a sparse extent");
            return;
        }
    }
    let Bytes::Known(allocated) = entry.observed_bytes.allocated else {
        panic!("allocation unavailable: {:?}", snapshot.issues());
    };
    assert!(
        allocated < length,
        "allocated {allocated} bytes for a sparse file"
    );
    assert_eq!(
        snapshot.root().subtree_bytes.allocated,
        Bytes::Known(allocated)
    );
}
