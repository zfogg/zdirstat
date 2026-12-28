#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
#[ignore = "requires ZDIRSTAT_NTFS_TEST_IMAGE with the sample fixture"]
fn fenced_direct_query_reads_an_immutable_ntfs_fixture() {
    use std::{io, ops::ControlFlow};
    use zdirstat::api::direct::mft::{Checkpoint, Guarded, Raw, children};

    let image = std::env::var_os("ZDIRSTAT_NTFS_TEST_IMAGE").unwrap();
    let volume = ntfs_mft::Volume::from_device_path(image).unwrap();
    let mft = volume.raw_mft().unwrap();
    let root = mft.read_record(5).unwrap().unwrap().file_reference.get();
    // The test owns an immutable image for this read. This is not a live
    // journal-continuity proof and must not be used for a mounted volume.
    let source = Guarded::new(
        Raw(&mft),
        || {
            Ok(Checkpoint {
                instance: [1; 16],
                volume: [2; 16],
                journal: 3,
                generation: 4,
                continuity: zdirstat::api::direct::mft::DirectContinuity::Fenced,
            })
        },
        |parent, path: &std::path::Path| {
            if parent == root && path == std::path::Path::new("/") {
                Ok(())
            } else {
                Err(io::Error::from(io::ErrorKind::PermissionDenied))
            }
        },
    );
    let mut cursor = None;
    let mut sample_found = false;
    loop {
        let page = children(
            &source,
            root,
            std::path::Path::new("/"),
            cursor.as_ref(),
            4_096,
            64,
            || ControlFlow::Continue(()),
        )
        .unwrap();
        sample_found |= page.children.iter().any(|child| child.name == "sample");
        cursor = page.next;
        if cursor.is_none() {
            break;
        }
    }
    assert!(sample_found);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn rejects_a_non_ntfs_image() {
    let path = tempfile::NamedTempFile::new().unwrap();
    path.as_file().set_len(1024 * 1024).unwrap();
    assert!(zdirstat::scan::ntfs::probe_device(path.path()).is_err());
}

#[test]
fn preferred_mft_scan_falls_back_for_an_unavailable_volume() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("sample.txt"), b"hello").unwrap();
    let snapshot = zdirstat::scan::NativeSnapshotProvider
        .scan_with_ntfs(dir.path(), None, |_| std::ops::ControlFlow::Continue(()))
        .unwrap();
    let file = snapshot
        .entries()
        .find(|entry| entry.path.ends_with("sample.txt"))
        .unwrap();
    assert_eq!(
        file.observed_bytes.apparent,
        zdirstat::snapshot::Bytes::Known(5)
    );
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires ZDIRSTAT_FILE_BACKED_NTFS_MOUNT using ntfs-3g on an image file"]
fn file_backed_ntfs_mount_falls_back_when_raw_identity_is_unverified() {
    use std::ops::ControlFlow;
    let root =
        std::path::PathBuf::from(std::env::var_os("ZDIRSTAT_FILE_BACKED_NTFS_MOUNT").unwrap())
            .join("sample");
    let mut fallback = false;
    let mut mft = false;
    let snapshot = zdirstat::scan::NativeSnapshotProvider
        .scan_with_ntfs(&root, None, |event| {
            fallback |= matches!(event, zdirstat::scan::ScanEvent::Fallback);
            mft |= matches!(event, zdirstat::scan::ScanEvent::Provider("ntfs-mft"));
            ControlFlow::Continue(())
        })
        .unwrap();
    assert!(fallback && !mft);
    assert!(
        snapshot
            .entries()
            .any(|entry| entry.path == root.join("hello.txt"))
    );
}

#[test]
#[ignore = "requires ZDIRSTAT_NTFS_TEST_IMAGE with the sample fixture"]
fn directory_index_streams_scoped_sequence_verified_children() {
    use std::{
        io::{BufReader, ErrorKind},
        ops::ControlFlow,
    };
    use zdirstat::scan::ntfs::index::{DirectoryIndex, Namespace, Visit};

    let image = std::env::var_os("ZDIRSTAT_NTFS_TEST_IMAGE").unwrap();
    let file = std::fs::File::open(image).unwrap();
    let mut index = DirectoryIndex::new(BufReader::with_capacity(1024 * 1024, file)).unwrap();
    let root = index.root_reference().unwrap();
    let mut sample = None;
    assert_eq!(
        index
            .visit_children(
                root,
                || false,
                |child| {
                    assert_ne!(child.name, [b'.' as u16], "root self-link is not a child");
                    if child.name == "sample".encode_utf16().collect::<Vec<_>>()
                        && child.namespace != Namespace::Dos
                    {
                        assert!(child.directory);
                        sample = Some(child.reference);
                    }
                    ControlFlow::Continue(())
                }
            )
            .unwrap(),
        Visit::Complete
    );
    let sample = sample.expect("sample directory missing from NTFS index");
    let mut names = Vec::new();
    let mut hello = None;
    let mut sub = None;
    assert_eq!(
        index
            .visit_children(
                sample,
                || false,
                |child| {
                    if child.namespace != Namespace::Dos {
                        let name = String::from_utf16(&child.name).unwrap();
                        if name == "hello.txt" {
                            hello = Some(child.reference);
                        }
                        if name == "sub" && child.directory {
                            sub = Some(child.reference);
                        }
                        names.push(name);
                    }
                    ControlFlow::Continue(())
                }
            )
            .unwrap(),
        Visit::Complete
    );
    assert!(names.iter().any(|name| name == "hello.txt"));
    assert!(names.iter().any(|name| name == "sub"));
    let mut hardlink = None;
    assert_eq!(
        index
            .visit_children(
                sub.unwrap(),
                || false,
                |child| {
                    if child.name == "hardlink.txt".encode_utf16().collect::<Vec<_>>()
                        && child.namespace != Namespace::Dos
                    {
                        hardlink = Some(child.reference);
                    }
                    ControlFlow::Continue(())
                }
            )
            .unwrap(),
        Visit::Complete
    );
    assert_eq!(hello, hardlink);
    assert!(hello.is_some());
    let mut paths = Vec::new();
    index
        .walk(
            sample,
            String::new(),
            8,
            || false,
            |parent, child| {
                if child.namespace == Namespace::Dos {
                    return Ok(None);
                }
                let name = String::from_utf16(&child.name).unwrap();
                let path = if parent.is_empty() {
                    name
                } else {
                    format!("{parent}/{name}")
                };
                paths.push(path.clone());
                Ok(child.directory.then_some(path))
            },
        )
        .unwrap();
    assert!(paths.iter().any(|path| path == "hello.txt"));
    assert!(paths.iter().any(|path| path == "sub/hardlink.txt"));
    let overflow = index
        .walk(
            root,
            (),
            1,
            || false,
            |_, child| Ok(child.directory.then_some(())),
        )
        .unwrap_err();
    assert!(overflow.to_string().contains("queue limit"));
    assert_eq!(
        index
            .walk(sample, (), 0, || false, |_, _| Ok(None))
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidInput
    );
    assert_eq!(
        index
            .walk(sample, (), 8, || true, |_, _| Ok(None))
            .unwrap_err()
            .kind(),
        ErrorKind::Interrupted
    );

    assert_eq!(
        index
            .visit_children(sample, || false, |_| ControlFlow::Break(()))
            .unwrap(),
        Visit::Stopped
    );
    assert_eq!(
        index
            .visit_children(sample, || true, |_| ControlFlow::Continue(()))
            .unwrap_err()
            .kind(),
        ErrorKind::Interrupted
    );
    assert_eq!(
        index
            .visit_children(
                sample ^ (1u64 << 48),
                || false,
                |_| ControlFlow::Continue(())
            )
            .unwrap_err()
            .kind(),
        ErrorKind::NotFound
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
#[ignore = "requires ZDIRSTAT_NTFS_TEST_IMAGE with the sample fixture"]
fn volume_reader_opens_ntfs_image_for_scoped_index() {
    let path = std::env::var_os("ZDIRSTAT_NTFS_TEST_IMAGE").unwrap();
    let volume = ntfs_mft::Volume::from_device_path(path).unwrap();
    let reader = zdirstat::scan::ntfs::volume::open(&volume).unwrap();
    let mut index =
        zdirstat::scan::ntfs::index::DirectoryIndex::new(std::io::BufReader::new(reader)).unwrap();
    assert_ne!(index.root_reference().unwrap(), 0);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
#[ignore = "requires ZDIRSTAT_NTFS_TEST_IMAGE with the sample fixture"]
fn scoped_records_match_index_names_and_hard_links() {
    use std::{io::BufReader, ops::ControlFlow, path::Path};
    let path = std::env::var_os("ZDIRSTAT_NTFS_TEST_IMAGE").unwrap();
    let volume = ntfs_mft::Volume::from_device_path(path).unwrap();
    let mft = volume.raw_mft().unwrap();
    let reader = zdirstat::scan::ntfs::volume::open(&volume).unwrap();
    let mut index =
        zdirstat::scan::ntfs::index::DirectoryIndex::new(BufReader::new(reader)).unwrap();
    let root = index.root_reference().unwrap();
    let mut sample = None;
    index
        .visit_children(
            root,
            || false,
            |child| {
                if child.name == "sample".encode_utf16().collect::<Vec<_>>() && child.directory {
                    sample = Some(child.reference);
                }
                ControlFlow::Continue(())
            },
        )
        .unwrap();
    let sample = sample.unwrap();
    let mut progress = 0;
    let records = zdirstat::scan::ntfs::read_scoped_records(&mut index, &mft, sample, |done, _| {
        progress = done;
        ControlFlow::Continue(())
    })
    .unwrap();
    assert!(progress >= 3);
    let paths = zdirstat::scan::ntfs::paths_under(
        &records.entries,
        sample & 0x0000_ffff_ffff_ffff,
        Path::new("sample"),
    )
    .unwrap();
    assert!(
        paths
            .iter()
            .any(|path| path.path == Path::new("sample/hello.txt"))
    );
    assert!(
        paths
            .iter()
            .any(|path| path.path == Path::new("sample/sub/hardlink.txt"))
    );
    assert_eq!(paths.len(), 4);
    assert!(
        matches!(zdirstat::scan::ntfs::read_scoped_records(&mut index, &mft, sample, |_, _| ControlFlow::Break(())), Err(error) if error.kind() == std::io::ErrorKind::Interrupted)
    );
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires ZDIRSTAT_NTFS_TEST_MOUNT and raw-device permission"]
fn volume_reader_opens_selected_ntfs_mount() {
    let path = std::env::var_os("ZDIRSTAT_NTFS_TEST_MOUNT").unwrap();
    let volume = ntfs_mft::Volume::from_mount_point(path).unwrap();
    let mft = volume.raw_mft().unwrap();
    let root = mft.read_record(5).unwrap().unwrap();
    let reader = zdirstat::scan::ntfs::volume::open(&volume).unwrap();
    let mut index =
        zdirstat::scan::ntfs::index::DirectoryIndex::new(std::io::BufReader::new(reader)).unwrap();
    assert_eq!(index.root_reference().unwrap(), root.file_reference.get());
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires ZDIRSTAT_NON_NTFS_TEST_DIR on a non-NTFS filesystem"]
fn progressive_stream_resets_when_non_ntfs_falls_back_to_walk() {
    use std::time::{Duration, Instant};
    use zdirstat::scan::progressive::{LoadingEvent, LoadingScan};

    let parent = std::env::var_os("ZDIRSTAT_NON_NTFS_TEST_DIR").unwrap();
    let dir = tempfile::tempdir_in(parent).unwrap();
    std::fs::write(dir.path().join("file"), b"hello").unwrap();
    let scan = LoadingScan::start(dir.path().to_owned(), true, 2);
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut reset = false;
    let mut observed = false;
    loop {
        match scan.try_recv() {
            Ok(LoadingEvent::Reset { generation: 1 }) => reset = true,
            Ok(LoadingEvent::Records { .. }) => panic!("non-NTFS volume entered MFT scanning"),
            Ok(LoadingEvent::Observation {
                generation: 1,
                observation,
            }) if observation.path.ends_with("file") => observed = true,
            Ok(LoadingEvent::Finished {
                generation: 1,
                result,
            }) => {
                result.unwrap();
                break;
            }
            Ok(_) => {}
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(error) => panic!("scan stream ended early: {error}"),
        }
    }
    assert!(reset && observed);
}

#[cfg(windows)]
#[test]
#[ignore = "requires Administrator access to a writable NTFS volume"]
fn elevated_windows_mft_matches_sparse_and_compressed_file_allocation() {
    use std::io::{Seek, SeekFrom, Write};

    let fixture = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(fixture.path()).unwrap();
    let sparse = root.join("sparse.bin");
    std::fs::File::create(&sparse).unwrap();
    assert!(
        std::process::Command::new("fsutil")
            .args(["sparse", "setflag"])
            .arg(&sparse)
            .status()
            .unwrap()
            .success()
    );
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .open(&sparse)
        .unwrap();
    file.set_len(1024 * 1024).unwrap();
    file.seek(SeekFrom::Start(512 * 1024)).unwrap();
    file.write_all(&[1; 4096]).unwrap();
    // Stabilize this disposable fixture before comparing two observations.
    // Windows can defer sparse allocation after the write returns.
    file.sync_all().unwrap();
    drop(file);
    let compressed = root.join("compressed.bin");
    std::fs::write(&compressed, vec![b'x'; 1024 * 1024]).unwrap();
    assert!(
        std::process::Command::new("compact")
            .args(["/c", "/i"])
            .arg(fixture.path().join("compressed.bin"))
            .status()
            .unwrap()
            .success()
    );
    let native = zdirstat::scan::NativeSnapshotProvider
        .scan(&root, None, |_| std::ops::ControlFlow::Continue(()))
        .unwrap();
    let mut used_mft = false;
    let mft = zdirstat::scan::NativeSnapshotProvider
        .scan_with_ntfs(&root, None, |event| {
            used_mft |= matches!(event, zdirstat::scan::ScanEvent::Provider("ntfs-mft"));
            std::ops::ControlFlow::Continue(())
        })
        .unwrap();
    assert!(used_mft, "MFT scan fell back to native traversal");
    for path in [&sparse, &compressed] {
        let native = native.entries().find(|entry| &entry.path == path).unwrap();
        let mft = mft.entries().find(|entry| &entry.path == path).unwrap();
        assert_eq!(mft.observed_bytes, native.observed_bytes, "{path:?}");
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
#[ignore = "requires ZDIRSTAT_NTFS_TEST_MOUNT and access to its backing device"]
fn direct_mft_queries_verify_file_references_and_page_children() {
    use std::{ops::ControlFlow, os::unix::fs::MetadataExt};
    use zdirstat::scan::direct_mft::{Cursor, children_page, read_raw_reference};
    let mount = std::path::PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_MOUNT").unwrap());
    let root = mount.join("sample");
    let volume = ntfs_mft::Volume::from_mount_point(&mount).unwrap();
    let mft = volume.raw_mft().unwrap();
    let root_record = mft
        .read_record(std::fs::metadata(&root).unwrap().ino())
        .unwrap()
        .unwrap();
    let file_record = mft
        .read_record(std::fs::metadata(root.join("hello.txt")).unwrap().ino())
        .unwrap()
        .unwrap();
    let parent = root_record.file_reference.get();
    let file = file_record.file_reference.get();
    assert_eq!(read_raw_reference(&mft, file).unwrap().real_size, 5);
    assert_eq!(
        read_raw_reference(&mft, file ^ (1u64 << 48))
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::NotFound
    );
    let mut cursor = Cursor::default();
    let mut names = Vec::new();
    loop {
        let page =
            children_page(&mft, parent, cursor, 128, 1, || ControlFlow::Continue(())).unwrap();
        names.extend(page.children.into_iter().map(|entry| entry.name));
        match page.next {
            Some(next) => cursor = next,
            None => break,
        }
    }
    assert!(names.contains(&std::ffi::OsString::from("hello.txt")));
    assert!(names.contains(&std::ffi::OsString::from("sub")));
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
#[ignore = "requires ZDIRSTAT_NTFS_TEST_MOUNT and access to its backing device"]
fn scans_mounted_ntfs_directory_from_records() {
    let mount = std::path::PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_MOUNT").unwrap());
    let root = mount.join("sample");
    let mut used_mft = false;
    let mut found = 0;
    let mut sized = 0;
    let mut observed_paths = std::collections::HashSet::new();
    let snapshot = zdirstat::scan::NativeSnapshotProvider
        .scan_with_ntfs(&root, None, |event| {
            used_mft |= matches!(event, zdirstat::scan::ScanEvent::Provider("ntfs-mft"));
            if let zdirstat::scan::ScanEvent::Observed(observation) = &event {
                if observation.path != root {
                    assert!(
                        observed_paths.contains(observation.path.parent().unwrap()),
                        "child arrived before parent: {:?}",
                        observation.path
                    );
                }
                observed_paths.insert(observation.path.clone());
            }
            match event {
                zdirstat::scan::ScanEvent::MftProgress {
                    verifying: false, ..
                } => panic!("subtree scan read the whole-volume MFT"),
                zdirstat::scan::ScanEvent::FileFound => found += 1,
                zdirstat::scan::ScanEvent::Observed(observation)
                    if observation.kind == zdirstat::snapshot::EntryKind::File =>
                {
                    assert!(found > sized, "a file must be discovered before sizing");
                    sized += 1;
                }
                _ => {}
            }
            std::ops::ControlFlow::Continue(())
        })
        .unwrap();
    assert!(
        used_mft,
        "the scan unexpectedly fell back to filesystem traversal"
    );
    assert_eq!((sized, found), (2, 2));
    let native = zdirstat::scan::NativeSnapshotProvider
        .scan(&root, None, |_| std::ops::ControlFlow::Continue(()))
        .unwrap();
    assert_eq!(snapshot.entries().len(), native.entries().len());
    assert_eq!(
        snapshot.root().coverage,
        zdirstat::snapshot::Coverage::Partial
    );
    assert!(
        matches!((snapshot.root().subtree_bytes.apparent, native.root().subtree_bytes.apparent),
        (zdirstat::snapshot::Bytes::Partial(actual), zdirstat::snapshot::Bytes::Known(expected)) if actual == expected)
    );
    let first = snapshot
        .entries()
        .find(|entry| entry.path == root.join("hello.txt"))
        .unwrap();
    let alias = snapshot
        .entries()
        .find(|entry| entry.path == root.join("sub/hardlink.txt"))
        .unwrap();
    assert_eq!(
        first.observed_bytes.apparent,
        zdirstat::snapshot::Bytes::Known(5)
    );
    assert_eq!(first.object, alias.object);
    let cancelled = zdirstat::scan::NativeSnapshotProvider
        .scan_with_ntfs(&root, None, |event| {
            if matches!(event, zdirstat::scan::ScanEvent::FileFound) {
                std::ops::ControlFlow::Break(())
            } else {
                std::ops::ControlFlow::Continue(())
            }
        })
        .unwrap_err();
    assert_eq!(cancelled.kind(), std::io::ErrorKind::Interrupted);
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires ZDIRSTAT_NTFS_TEST_MOUNT and raw-device permission"]
fn cancelled_mft_index_generation_is_not_committed_or_retried_as_walk() {
    use std::ops::ControlFlow;
    let mount = std::path::PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_MOUNT").unwrap());
    let root = mount.join("sample");
    let database = tempfile::tempdir().unwrap();
    let index = zdirstat::index::Index::open(database.path().join("index.sqlite3")).unwrap();
    let before = index.read().unwrap().watermark();
    let mut observed = 0;
    let mut fell_back = false;
    let result = index.scan_with_method(&root, true, |event| {
        fell_back |= matches!(event, zdirstat::scan::ScanEvent::Fallback);
        if matches!(event, zdirstat::scan::ScanEvent::Observed(_)) {
            observed += 1;
        }
        if observed >= 2 {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    });
    assert!(result.is_err());
    assert!(observed >= 2, "expected a provisional child observation");
    assert!(
        !fell_back,
        "published MFT generation fell back without rollback"
    );
    let read = index.read().unwrap();
    assert_eq!(read.watermark(), before);
    assert!(read.snapshot(&root).unwrap().is_none());
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires ZDIRSTAT_NTFS_BASE_IMAGE, ntfs-3g, and mount permission"]
fn unfenced_mft_scan_retains_missing_prior_entries() {
    use std::{io::Write, ops::ControlFlow};
    // Keep this mutating regression isolated: a mounted ntfs-3g filesystem
    // can retain raw MFT changes in userspace after a file is removed, which
    // would otherwise contaminate later tests using the shared image.
    struct ScratchMount {
        directory: Option<tempfile::TempDir>,
        mount: std::path::PathBuf,
    }
    impl Drop for ScratchMount {
        fn drop(&mut self) {
            let unmounted = std::process::Command::new("umount")
                .arg(&self.mount)
                .status()
                .is_ok_and(|status| status.success());
            if !unmounted && let Some(directory) = self.directory.take() {
                eprintln!(
                    "could not unmount NTFS test fixture; retained {:?}",
                    directory.keep()
                );
            }
        }
    }
    let directory = tempfile::tempdir().unwrap();
    let image = directory.path().join("volume.img");
    let mount = directory.path().join("mount");
    std::fs::copy(
        std::env::var_os("ZDIRSTAT_NTFS_BASE_IMAGE")
            .expect("set ZDIRSTAT_NTFS_BASE_IMAGE to an unmounted NTFS fixture"),
        &image,
    )
    .unwrap();
    std::fs::create_dir(&mount).unwrap();
    let _scratch = ScratchMount {
        directory: Some(directory),
        mount: mount.clone(),
    };
    assert!(
        std::process::Command::new("mount")
            .args(["-t", "ntfs-3g", "-o", "loop"])
            .arg(&image)
            .arg(&mount)
            .status()
            .unwrap()
            .success()
    );
    let temp = tempfile::tempdir_in(mount).unwrap();
    let path = temp.path().join("previous.txt");
    let mut file = std::fs::File::create(&path).unwrap();
    file.write_all(b"previous").unwrap();
    file.sync_all().unwrap();
    drop(file);
    let provider = zdirstat::scan::NativeSnapshotProvider;
    let mut used = false;
    let first = provider
        .scan_with_ntfs(temp.path(), None, |event| {
            used |= matches!(event, zdirstat::scan::ScanEvent::Provider("ntfs-mft"));
            ControlFlow::Continue(())
        })
        .unwrap();
    assert!(used, "initial scan unexpectedly fell back");
    assert!(first.entries().any(|entry| entry.path == path));
    let database = tempfile::tempdir().unwrap();
    let index = zdirstat::index::Index::open(database.path().join("index.sqlite3")).unwrap();
    let mut index_used = false;
    let update = index
        .scan_with_method(temp.path(), true, |event| {
            index_used |= matches!(event, zdirstat::scan::ScanEvent::Provider("ntfs-mft"));
            ControlFlow::Continue(())
        })
        .unwrap();
    assert!(index_used, "initial index scan unexpectedly fell back");
    index.commit(&[update]).unwrap();
    std::fs::remove_file(&path).unwrap();
    used = false;
    let second = provider
        .scan_with_ntfs(temp.path(), Some(&first), |event| {
            used |= matches!(event, zdirstat::scan::ScanEvent::Provider("ntfs-mft"));
            ControlFlow::Continue(())
        })
        .unwrap();
    assert!(used, "rescan unexpectedly fell back");
    assert_eq!(
        second.root().coverage,
        zdirstat::snapshot::Coverage::Partial
    );
    assert!(
        second
            .entries()
            .any(|entry| entry.path == path && entry.stale)
    );
    index_used = false;
    let update = index
        .scan_with_method(temp.path(), true, |event| {
            index_used |= matches!(event, zdirstat::scan::ScanEvent::Provider("ntfs-mft"));
            ControlFlow::Continue(())
        })
        .unwrap();
    assert!(index_used, "index rescan unexpectedly fell back");
    index.commit(&[update]).unwrap();
    let indexed = index
        .read()
        .unwrap()
        .by_path(temp.path(), &path)
        .unwrap()
        .unwrap();
    assert!(
        indexed.entry.stale,
        "unfenced refresh deleted the prior index entry"
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
#[ignore = "requires ZDIRSTAT_NTFS_TEST_MOUNT and access to its backing device"]
fn staged_mft_retains_a_file_removed_during_discovery() {
    use std::ops::ControlFlow;
    let mount = std::path::PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_MOUNT").unwrap());
    let root = tempfile::tempdir_in(mount).unwrap();
    for number in 0..300 {
        std::fs::write(root.path().join(format!("item-{number:03}")), b"data").unwrap();
    }
    let target = root.path().join("item-255");
    let db = tempfile::tempdir().unwrap();
    let index = zdirstat::index::Index::open(db.path().join("index.sqlite3")).unwrap();
    let first = index
        .scan_with_method(root.path(), true, |_| ControlFlow::Continue(()))
        .unwrap();
    index.commit(&[first]).unwrap();
    let mut deleted = false;
    let second = index
        .scan_with_method(root.path(), true, |event| {
            if matches!(
                event,
                zdirstat::scan::ScanEvent::MftProgress {
                    processed: 256,
                    verifying: false,
                    ..
                }
            ) && !deleted
            {
                std::fs::remove_file(&target).unwrap();
                deleted = true;
            }
            ControlFlow::Continue(())
        })
        .unwrap();
    assert!(deleted);
    index.commit(&[second]).unwrap();
    let reader = index.read().unwrap();
    assert!(reader.by_path(root.path(), &target).unwrap().is_some());
    assert_eq!(
        reader
            .by_path(root.path(), root.path())
            .unwrap()
            .unwrap()
            .entry
            .coverage,
        zdirstat::snapshot::Coverage::Partial
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
#[ignore = "requires ZDIRSTAT_NTFS_TEST_MOUNT and access to its backing device"]
fn progressive_mft_stream_reports_scoped_discovery_before_sizing() {
    use std::time::{Duration, Instant};
    use zdirstat::scan::progressive::{LoadingEvent, LoadingScan};
    use zdirstat::snapshot::EntryKind;

    let root = std::path::PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_MOUNT").unwrap())
        .join("sample");
    let scan = LoadingScan::start(root, true, 2);
    let deadline = Instant::now() + Duration::from_secs(30);
    let (mut found, mut sized, mut discovery) = (0, 0, false);
    loop {
        match scan.try_recv() {
            Ok(LoadingEvent::Reset { .. }) => panic!("MFT scan fell back"),
            Ok(LoadingEvent::FileFound { generation: 0 }) => {
                assert!(!discovery);
                found += 1;
            }
            Ok(LoadingEvent::DiscoveryFinished { generation: 0 }) => {
                assert_eq!(found, 2);
                discovery = true;
            }
            Ok(LoadingEvent::Observation { observation, .. })
                if observation.kind == EntryKind::File =>
            {
                assert!(found > sized);
                sized += 1;
            }
            Ok(LoadingEvent::Finished { result, .. }) => {
                result.unwrap();
                break;
            }
            Ok(_) => {}
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(error) => panic!("scan stream ended early: {error}"),
        }
    }
    assert!(discovery);
    assert_eq!((found, sized), (2, 2));
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
#[ignore = "requires ZDIRSTAT_NTFS_TEST_MOUNT and raw-device access"]
fn cancellation_during_mft_discovery_stops_the_scan() {
    use std::ops::ControlFlow;
    use zdirstat::scan::{NativeSnapshotProvider, ScanEvent};
    let root = std::path::PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_MOUNT").unwrap())
        .join("sample");
    let mut found = false;
    let result = NativeSnapshotProvider.scan_with_ntfs(&root, None, |event| {
        if matches!(event, ScanEvent::FileFound) {
            found = true;
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    });
    assert!(found);
    assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::Interrupted);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
#[ignore = "requires ZDIRSTAT_NTFS_TEST_MOUNT and access to its backing device"]
fn indexer_scans_mounted_ntfs_from_records() {
    use std::time::{Duration, Instant};
    use zdirstat::daemon::{RefreshHandle, Runtime, Settings};

    let mount = std::path::PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_MOUNT").unwrap());
    let root = mount.join("sample");
    let temp = tempfile::tempdir().unwrap();
    let index = zdirstat::index::Index::open(temp.path().join("index.sqlite3")).unwrap();
    let settings = Settings {
        roots: vec![root.clone()],
        ntfs_mft: true,
        resumable_initial_walk: false,
        ..Settings::default()
    };
    let handle = RefreshHandle::new(settings.roots.clone()).unwrap();
    let runtime = Runtime::start(index.clone(), settings, handle, |_| Ok(()), |_| {}).unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    let entry = loop {
        if let Some(entry) = index
            .read()
            .unwrap()
            .by_path(&root, &root.join("hello.txt"))
            .unwrap()
        {
            break entry.entry;
        }
        assert!(Instant::now() < deadline, "MFT index did not finish");
        std::thread::sleep(Duration::from_millis(20));
    };
    // The NTFS reader deliberately leaves resident allocation unknown; native
    // Linux traversal reports blocks, making this an assertion of provider choice.
    assert_eq!(
        entry.observed_bytes.apparent,
        zdirstat::snapshot::Bytes::Known(5)
    );
    assert_eq!(
        entry.observed_bytes.allocated,
        zdirstat::snapshot::Bytes::Unknown
    );
    drop(runtime);
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires ZDIRSTAT_NTFS_TEST_MOUNT and its sparse-fixture"]
fn sparse_file_uses_physical_mft_run_allocation() {
    use std::os::unix::fs::MetadataExt;
    let root = std::path::PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_MOUNT").unwrap())
        .join("sparse-fixture");
    let file = root.join("sparse.bin");
    let native = std::fs::metadata(&file).unwrap();
    let mut used_mft = false;
    let snapshot = zdirstat::scan::NativeSnapshotProvider
        .scan_with_ntfs(&root, None, |event| {
            used_mft |= matches!(event, zdirstat::scan::ScanEvent::Provider("ntfs-mft"));
            std::ops::ControlFlow::Continue(())
        })
        .unwrap();
    assert!(used_mft);
    let entry = snapshot.entries().find(|entry| entry.path == file).unwrap();
    assert_eq!(
        entry.observed_bytes.apparent,
        zdirstat::snapshot::Bytes::Known(native.len())
    );
    assert_eq!(
        entry.observed_bytes.allocated,
        zdirstat::snapshot::Bytes::Known(native.blocks() * 512)
    );
    assert_eq!(
        entry.observed_bytes.allocated,
        zdirstat::snapshot::Bytes::Known(4096)
    );
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires ZDIRSTAT_NTFS_TEST_MOUNT and its compressed-fixture"]
fn compressed_file_uses_physical_mft_run_allocation() {
    use std::os::unix::fs::MetadataExt;
    let root = std::path::PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_MOUNT").unwrap())
        .join("compressed-fixture");
    let file = root.join("compressed.bin");
    let native = std::fs::metadata(&file).unwrap();
    let mut used_mft = false;
    let snapshot = zdirstat::scan::NativeSnapshotProvider
        .scan_with_ntfs(&root, None, |event| {
            used_mft |= matches!(event, zdirstat::scan::ScanEvent::Provider("ntfs-mft"));
            std::ops::ControlFlow::Continue(())
        })
        .unwrap();
    assert!(used_mft);
    let entry = snapshot.entries().find(|entry| entry.path == file).unwrap();
    assert_eq!(
        entry.observed_bytes.apparent,
        zdirstat::snapshot::Bytes::Known(native.len())
    );
    assert_eq!(
        entry.observed_bytes.allocated,
        zdirstat::snapshot::Bytes::Known(native.blocks() * 512)
    );
    assert_eq!(
        entry.observed_bytes.allocated,
        zdirstat::snapshot::Bytes::Known(65536)
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
#[ignore = "requires ZDIRSTAT_NTFS_TEST_IMAGE pointing to a disposable NTFS image"]
fn reads_ntfs_image_geometry() {
    let image = std::env::var_os("ZDIRSTAT_NTFS_TEST_IMAGE").unwrap();
    let geometry = zdirstat::scan::ntfs::probe_device(image.as_ref()).unwrap();
    assert!(geometry.cluster_size.is_power_of_two());
    assert!(geometry.file_record_size.is_power_of_two());
    assert!(geometry.record_capacity > 24);

    let volume = ntfs_mft::Volume::from_device_path(image).unwrap();
    let raw = volume.raw_mft().unwrap();
    let mut progress = Vec::new();
    let records = zdirstat::scan::ntfs::read_records(
        &raw,
        std::num::NonZeroUsize::new(2).unwrap(),
        |done, total| progress.push((done, total)),
    )
    .unwrap();
    assert!(records.unaccounted_slots.is_empty());
    assert_eq!(records.unknown_bitmap_slots, 0);
    let evidence = zdirstat::scan::ntfs::inspect_records(&raw, &records).unwrap();
    let file_index = records
        .entries
        .iter()
        .position(|entry| entry.file_name.to_string_lossy() == "hello.txt")
        .unwrap();
    assert!(!evidence[file_index].changed_or_unreadable);
    assert!(matches!(
        evidence[file_index].metadata.unwrap().unnamed_data,
        ntfs_mft::MftFieldState::Present { complete: true }
    ));
    assert!(records.entries.iter().any(|entry| {
        entry
            .links
            .iter()
            .any(|link| link.file_name.to_string_lossy() == "hello.txt")
            && entry
                .links
                .iter()
                .any(|link| link.file_name.to_string_lossy() == "hardlink.txt")
    }));
    assert!(progress.iter().all(|(done, total)| done <= total));
    let sample = records
        .entries
        .iter()
        .find(|entry| entry.is_directory && entry.file_name.to_string_lossy() == "sample")
        .unwrap();
    let mut stream = ntfs_mft::MftStream::from_reader(
        raw.byte_reader().unwrap(),
        ntfs_mft::MftStreamOptions::new(raw.file_record_size())
            .unwrap()
            .resolve_extensions(true),
    )
    .unwrap();
    let inspected = stream.read_record(sample.record_number).unwrap();
    assert!(matches!(
        inspected.metadata.file_names,
        ntfs_mft::MftFieldState::Present { complete: true }
    ));
    let paths = zdirstat::scan::ntfs::paths_under(
        &records.entries,
        sample.record_number,
        "/sample".as_ref(),
    )
    .unwrap();
    let names: Vec<_> = paths.iter().map(|entry| entry.path.as_path()).collect();
    assert!(names.contains(&std::path::Path::new("/sample/hello.txt")));
    assert!(names.contains(&std::path::Path::new("/sample/sub/hardlink.txt")));
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
#[ignore = "requires ZDIRSTAT_NTFS_TEST_MOUNT (volume root) and access to its backing device"]
fn resumable_mft_initial_scan_interrupts_resumes_and_cleans_up_on_mounted_ntfs() {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    };
    use std::time::{Duration, Instant};
    use zdirstat::daemon::{RefreshHandle, Runtime, Settings};

    let mount = dunce::canonicalize(std::env::var_os("ZDIRSTAT_NTFS_TEST_MOUNT").unwrap()).unwrap();
    let temp = tempfile::tempdir().unwrap();
    let db_path = temp.path().join("index.sqlite3");
    let index = zdirstat::index::Index::open(&db_path).unwrap();

    let find_mft_checkpoints = |dir: &std::path::Path| -> Vec<std::path::PathBuf> {
        let mut found = Vec::new();
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(".zdirstat-checkpoints-"))
                && path.is_dir()
            {
                for cp in std::fs::read_dir(&path).unwrap() {
                    let cp_path = cp.unwrap().path();
                    if cp_path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with("mft-") && n.ends_with(".sqlite3"))
                    {
                        found.push(cp_path);
                    }
                }
            }
        }
        found
    };

    // Run 1: start resumable NTFS MFT scan on the mounted volume root, let the
    // first batch commit and acknowledge, then interrupt during the second commit.
    let settings = Settings {
        roots: vec![mount.clone()],
        ntfs_mft: true,
        resumable_initial_walk: true,
        index_file: Some(db_path.clone()),
        ..Settings::default()
    };
    let handle1 = RefreshHandle::new(settings.roots.clone()).unwrap();
    let commits_seen = Arc::new(AtomicUsize::new(0));
    let saw_mft_provider = Arc::new(AtomicBool::new(false));
    let saw_fallback = Arc::new(AtomicBool::new(false));
    let (interrupt_tx, interrupt_rx) = mpsc::channel();
    let (resume_publish_tx, resume_publish_rx) = mpsc::channel::<()>();

    let commits_counter = Arc::clone(&commits_seen);
    let provider_flag = Arc::clone(&saw_mft_provider);
    let fallback_flag = Arc::clone(&saw_fallback);
    let runtime1 = Runtime::start(
        index.clone(),
        settings.clone(),
        handle1,
        move |_commits| {
            let count = commits_counter.fetch_add(1, Ordering::AcqRel) + 1;
            if count == 2 {
                // Batch 1 is already committed AND acked; hold briefly while
                // main thread requests shutdown so runtime1 cancels before finishing.
                let _ = interrupt_tx.send(());
                let _ = resume_publish_rx.recv_timeout(Duration::from_secs(5));
            }
            Ok(())
        },
        move |progress| {
            if progress.provider == Some("ntfs-mft") {
                provider_flag.store(true, Ordering::Release);
            }
            if progress.fallback_reason.is_some() {
                fallback_flag.store(true, Ordering::Release);
            }
        },
    )
    .unwrap();

    interrupt_rx.recv_timeout(Duration::from_secs(30)).expect(
        "resumable MFT scan did not commit at least 2 batches (volume needs >1024 entries)",
    );
    // Release publish after drop(runtime1) has set the stop flag so batch 2
    // completes cleanly while the scan is guaranteed to cancel before finishing.
    let unblocker = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(50));
        let _ = resume_publish_tx.send(());
    });
    drop(runtime1);
    unblocker.join().unwrap();

    assert!(
        saw_mft_provider.load(Ordering::Acquire),
        "Run 1 must use the ntfs-mft provider"
    );
    assert!(
        !saw_fallback.load(Ordering::Acquire),
        "Run 1 must not fall back from MFT on a readable NTFS volume root"
    );
    assert!(
        index
            .read()
            .unwrap()
            .completed_scan(&mount)
            .unwrap()
            .is_none(),
        "Run 1 was interrupted before finalization"
    );

    // Verify durable on-disk MFT checkpoint exists with non-zero progress.
    let checkpoints = find_mft_checkpoints(temp.path());
    assert_eq!(
        checkpoints.len(),
        1,
        "expected exactly one persisted MFT checkpoint after interruption, found: {checkpoints:?}"
    );
    let cp_conn = rusqlite::Connection::open(&checkpoints[0]).unwrap();
    let (phase, next_record, emitted_cursor, emitted_count): (i64, i64, i64, i64) = cp_conn
        .query_row(
            "SELECT phase, next_record, emitted_cursor, emitted_count FROM mft_checkpoint_meta WHERE id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    drop(cp_conn);
    assert_eq!(
        phase, 3,
        "expected EmittingBatches phase (3) after 2 batches"
    );
    assert!(next_record > 0, "expected scanned MFT records > 0");
    assert!(
        emitted_cursor >= 0 && emitted_count > 0,
        "expected durable acked emit cursor before interruption, got cursor={emitted_cursor}, count={emitted_count}"
    );

    // Run 2: restart a fresh runtime on the same index and verify it resumes
    // from the persisted MFT checkpoint, finishes cleanly, and removes checkpoint files.
    let handle2 = RefreshHandle::new(settings.roots.clone()).unwrap();
    let (done_tx, done_rx) = mpsc::channel();
    let runtime2 = Runtime::start(
        index.clone(),
        settings.clone(),
        handle2,
        |_| Ok(()),
        move |progress| {
            if !progress.active {
                let _ = done_tx.send(progress);
            }
        },
    )
    .unwrap();

    let finished = done_rx
        .recv_timeout(Duration::from_secs(60))
        .expect("resumed MFT scan did not finish");
    assert!(
        finished.error.is_none(),
        "resumed scan failed: {finished:?}"
    );
    assert_eq!(finished.provider, Some("ntfs-mft"), "{finished:?}");
    assert_eq!(finished.fallback_reason, None, "{finished:?}");
    drop(runtime2);

    // Checkpoint and sidecars must be cleaned up after finalization.
    let remaining_checkpoints = find_mft_checkpoints(temp.path());
    assert!(
        remaining_checkpoints.is_empty(),
        "MFT checkpoint must be deleted after completion, found: {remaining_checkpoints:?}"
    );

    // Verify committed data and UNFENCED_NTFS_ISSUE in index.sqlite3.
    let read = index.read().unwrap();
    let report = read
        .completed_scan(&mount)
        .unwrap()
        .expect("completed_scan must be recorded after resumed MFT completion");
    assert!(
        report.issues.iter().any(|issue| {
            issue.kind == std::io::ErrorKind::Unsupported
                && issue
                    .message
                    .contains("journal continuity was not verified")
        }),
        "completed scan should record UNFENCED_NTFS_ISSUE: {:?}",
        report.issues
    );

    // Resident file: apparent == Known(5), allocated == Unknown (proves MFT provider).
    let hello = read
        .by_path(&mount, &mount.join("sample/hello.txt"))
        .unwrap()
        .expect("sample/hello.txt must be indexed")
        .entry;
    assert_eq!(
        hello.observed_bytes.apparent,
        zdirstat::snapshot::Bytes::Known(5)
    );
    assert_eq!(
        hello.observed_bytes.allocated,
        zdirstat::snapshot::Bytes::Unknown
    );

    // Hard link shares the same filesystem object identity as hello.txt.
    let hardlink = read
        .by_path(&mount, &mount.join("sample/sub/hardlink.txt"))
        .unwrap()
        .expect("sample/sub/hardlink.txt must be indexed")
        .entry;
    assert_eq!(hello.object, hardlink.object);

    // Non-resident bulk files created across multiple emit batches are all indexed.
    let first_bulk = read
        .by_path(&mount, &mount.join("bulk/dir_00/file_0000.bin"))
        .unwrap()
        .expect("bulk/dir_00/file_0000.bin must be indexed")
        .entry;
    let last_bulk = read
        .by_path(&mount, &mount.join("bulk/dir_24/file_2499.bin"))
        .unwrap()
        .expect("bulk/dir_24/file_2499.bin must be indexed")
        .entry;
    assert_eq!(
        first_bulk.observed_bytes.apparent,
        zdirstat::snapshot::Bytes::Known(8192)
    );
    assert_eq!(
        first_bulk.observed_bytes.allocated,
        zdirstat::snapshot::Bytes::Known(8192)
    );
    assert_eq!(
        last_bulk.observed_bytes.apparent,
        zdirstat::snapshot::Bytes::Known(8192)
    );
    assert_eq!(
        last_bulk.observed_bytes.allocated,
        zdirstat::snapshot::Bytes::Known(8192)
    );
    drop(read);

    // Run 3: post-completion restart leaves no checkpoint behind and keeps data intact.
    let handle3 = RefreshHandle::new(settings.roots.clone()).unwrap();
    let runtime3 = Runtime::start(index.clone(), settings, handle3, |_| Ok(()), |_| {}).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    drop(runtime3);
    assert!(
        find_mft_checkpoints(temp.path()).is_empty(),
        "post-completion restart must not leave behind an MFT checkpoint"
    );
}
