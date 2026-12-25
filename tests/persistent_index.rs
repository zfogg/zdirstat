use std::{
    fs, io,
    num::NonZeroUsize,
    ops::ControlFlow,
    path::{Path, PathBuf},
    sync::{Arc, Barrier},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use tempfile::TempDir;
use zdirstat::{
    index::{Change, EntryDelta, Error, Index, IndexWriter, Revision, Submission, Update},
    scan::{NativeSnapshotProvider, Observation, ScanEvent},
    snapshot::{ByteSizes, Bytes, Counts, Coverage, EntryKind, LocalSnapshotProvider, ObjectId},
    utils::batcher::MIN_BATCH_INTERVAL,
};

struct Fixture {
    _temp: TempDir,
    root: PathBuf,
    database: PathBuf,
    index: Index,
}

mod extensive {
    use super::*;

    #[test]
    #[ignore = "extensive"]
    fn indexed_scan_above_previous_entry_limit_can_refresh_and_page() {
        let f = Fixture::new();
        // Spread the names across directories so the test exercises both a large
        // root and bounded child pages without relying on one huge directory.
        for directory in 0..101 {
            let path = f.root.join(format!("dir-{directory:03}"));
            fs::create_dir(&path).unwrap();
            for file in 0..1000 {
                fs::write(path.join(format!("file-{file:04}")), b"x").unwrap();
            }
        }
        let update = f
            .index
            .scan(&f.root, |_| ControlFlow::Continue(()))
            .unwrap();
        let first = f.index.commit(&[update]).unwrap().unwrap().revision;
        let read = f.index.read().unwrap();
        let root = read.by_path(&f.root, &f.root).unwrap().unwrap();
        assert_eq!(root.entry.descendants.files, 101_000);
        let mut count = 0usize;
        let mut cursor = None;
        loop {
            let page = read.entries_after(&f.root, cursor, 512).unwrap();
            if page.is_empty() {
                break;
            }
            count += page.len();
            cursor = page.last().map(|entry| entry.entry.id);
        }
        assert_eq!(count, 101_102);
        drop(read);
        fs::remove_file(f.root.join("dir-000/file-0000")).unwrap();
        let update = f
            .index
            .scan(&f.root, |_| ControlFlow::Continue(()))
            .unwrap();
        let second = f.index.commit(&[update]).unwrap().unwrap().revision;
        assert!(second > first);
        let read = f.index.read().unwrap();
        assert!(
            read.by_path(&f.root, &f.root.join("dir-000/file-0000"))
                .unwrap()
                .is_none()
        );
        assert_eq!(
            read.by_path(&f.root, &f.root)
                .unwrap()
                .unwrap()
                .entry
                .descendants
                .files,
            100_999
        );
    }
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir(&root).unwrap();
        let database = temp.path().join("index.sqlite");
        let index = Index::open(&database).unwrap();
        Self {
            _temp: temp,
            root,
            database,
            index,
        }
    }

    fn update(&self, changes: Vec<Change>) -> Update {
        Update::changes(
            self.root.clone(),
            self.index
                .read()
                .unwrap()
                .root_revision(&self.root)
                .unwrap(),
            changes,
        )
    }

    fn commit(&self, changes: Vec<Change>) -> Revision {
        self.index
            .commit(&[self.update(changes)])
            .unwrap()
            .unwrap()
            .revision
    }

    fn directory(&self, path: &str) -> Change {
        put(
            self.root.join(path),
            EntryKind::Directory,
            None,
            0,
            10,
            None,
        )
    }

    fn file(&self, path: &str, object: u128, bytes: u64, at: u64, mtime: u64) -> Change {
        put(
            self.root.join(path),
            EntryKind::File,
            Some(object),
            bytes,
            at,
            Some(stamp(mtime)),
        )
    }

    fn remove(&self, path: &str, at: u64) -> Change {
        Change::Remove {
            path: self.root.join(path),
            at: stamp(at),
        }
    }
}

fn stamp(seconds: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(seconds)
}

fn put(
    path: PathBuf,
    kind: EntryKind,
    object: Option<u128>,
    bytes: u64,
    at: u64,
    modified_at: Option<SystemTime>,
) -> Change {
    Change::Put {
        observation: Observation {
            path,
            kind,
            object: object.map(|file| ObjectId {
                volume: u64::MAX,
                file,
            }),
            links: None,
            bytes: ByteSizes {
                apparent: Bytes::Known(bytes),
                allocated: Bytes::Unknown,
            },
            observed_at: stamp(at),
            modified_at,
            created_at: Some(UNIX_EPOCH - Duration::from_nanos(1)),
        },
        coverage: Coverage::Complete,
    }
}

#[test]
fn move_delete_change_and_reopen_recalculate_both_chains_with_stable_ids() {
    let f = Fixture::new();
    let first = f.commit(vec![
        f.directory(""),
        f.directory("from"),
        f.directory("to"),
        f.directory("from/sub"),
        f.file("from/sub/hot", u128::MAX, 12, 12, 7),
        f.file("from/cold", 2, 8, 12, 4),
        f.file("to/second", 3, 3, 12, 5),
    ]);
    let old = f.index.read().unwrap();
    let old_file = old
        .by_path(&f.root, &f.root.join("from/sub/hot"))
        .unwrap()
        .unwrap();
    let movement = Change::Move {
        from: f.root.join("from/sub"),
        to: f.root.join("to/sub"),
        at: stamp(20),
    };
    let second = f.commit(vec![movement.clone()]);
    assert_eq!(
        f.index.read().unwrap().root_revision(&f.root).unwrap(),
        second
    );
    assert!(
        f.index
            .commit(&[f.update(vec![movement])])
            .unwrap()
            .is_none()
    );
    assert_eq!(first, old.watermark());
    assert!(
        old.by_path(&f.root, &f.root.join("to/sub/hot"))
            .unwrap()
            .is_none()
    );
    assert!(old.commits_after(first, 10).unwrap().is_empty());

    let reopened = Index::open(&f.database).unwrap();
    let read = reopened.read().unwrap();
    let from = read
        .by_path(&f.root, &f.root.join("from"))
        .unwrap()
        .unwrap();
    let to = read.by_path(&f.root, &f.root.join("to")).unwrap().unwrap();
    assert_eq!(from.newest_file_mtime, Some(stamp(4)));
    assert_eq!(from.entry.subtree_bytes.apparent, Bytes::Known(8));
    assert_eq!(to.newest_file_mtime, Some(stamp(7)));
    assert_eq!(to.entry.subtree_bytes.apparent, Bytes::Known(15));
    assert_eq!(
        to.entry.descendants,
        Counts {
            files: 2,
            directories: 1
        }
    );
    assert_eq!(to.entry.subtree_bytes.allocated, Bytes::Unknown);
    assert_eq!(
        to.earliest_file_birth,
        Some(UNIX_EPOCH - Duration::from_nanos(1))
    );
    let ancestry = read.ancestry(&f.root, old_file.entry.id).unwrap();
    let names: Vec<_> = ancestry
        .iter()
        .map(|item| item.entry.path.strip_prefix(&f.root).unwrap())
        .collect();
    assert_eq!(
        names,
        [
            Path::new("to/sub/hot"),
            Path::new("to/sub"),
            Path::new("to"),
            Path::new("")
        ]
    );
    assert_eq!(read.children(&f.root, to.entry.id).unwrap().len(), 2);
    assert_eq!(read.subtree(&f.root, to.entry.id).unwrap().len(), 4);
    let first_page = read.entries_after(&f.root, None, 2).unwrap();
    assert_eq!(
        read.entries_after(&f.root, Some(first_page[1].entry.id), 20)
            .unwrap()
            .len(),
        5
    );

    f.commit(vec![f.file("to/sub/hot", u128::MAX, 1, 25, 1)]);
    let last = f.commit(vec![f.remove("to/second", 26)]);
    let read = reopened.read().unwrap();
    assert_eq!(
        read.by_path(&f.root, &f.root.join("to"))
            .unwrap()
            .unwrap()
            .newest_file_mtime,
        Some(stamp(1))
    );
    assert_eq!(
        read.by_path(&f.root, &f.root)
            .unwrap()
            .unwrap()
            .newest_file_mtime,
        Some(stamp(4))
    );
    let commits = read.commits_after(first, 10).unwrap();
    assert_eq!(
        commits
            .iter()
            .map(|commit| commit.revision)
            .collect::<Vec<_>>(),
        [second, Revision(3), last]
    );
    assert!(commits[0].roots[0].entries.iter().any(|change| matches!(change, EntryDelta::Upsert(entry) if entry.entry.id == old_file.entry.id && entry.entry.subtree_bytes.apparent == Bytes::Known(12))));
    assert!(
        commits[2].roots[0]
            .entries
            .iter()
            .any(|change| matches!(change, EntryDelta::Remove(_)))
    );
}

#[test]
fn alias_updates_and_reassignment_preserve_counts_and_missing_bytes() {
    let f = Fixture::new();
    let first = f.commit(vec![
        f.directory(""),
        f.directory("a"),
        f.directory("b"),
        f.file("a/owner", 1, 20, 12, 7),
        f.file("b/alias", 1, 20, 12, 7),
    ]);
    let read = f.index.read().unwrap();
    let size = |read: &zdirstat::index::Read, path| {
        read.by_path(&f.root, &f.root.join(path))
            .unwrap()
            .unwrap()
            .entry
            .subtree_bytes
    };
    assert_eq!(size(&read, "a").apparent, Bytes::Known(20));
    assert_eq!(size(&read, "b").apparent, Bytes::Known(0));
    let same = f.file("b/alias", 1, 20, 12, 7);
    assert!(
        f.index
            .commit(&[Update::changes(f.root.clone(), first, vec![same])])
            .unwrap()
            .is_none()
    );
    f.commit(vec![f.file("b/alias", 1, 30, 13, 8)]);
    let read = f.index.read().unwrap();
    assert_eq!(size(&read, "a").apparent, Bytes::Known(30));
    assert_eq!(
        read.by_path(&f.root, &f.root.join("a/owner"))
            .unwrap()
            .unwrap()
            .entry
            .observed_at,
        Some(stamp(12))
    );
    f.commit(vec![Change::MarkStale {
        path: f.root.join("a"),
        at: stamp(20),
    }]);
    let read = f.index.read().unwrap();
    assert_eq!(size(&read, "a").apparent, Bytes::Unknown);
    assert_eq!(size(&read, "b").apparent, Bytes::Known(30));
    assert_eq!(size(&read, "").apparent, Bytes::Partial(30));
    assert!(
        read.by_path(&f.root, &f.root.join("a/owner"))
            .unwrap()
            .unwrap()
            .entry
            .stale
    );

    f.commit(vec![f.remove("a", 30), f.file("b/alias", 1, 30, 31, 8)]);
    let read = f.index.read().unwrap();
    assert_eq!(size(&read, "").apparent, Bytes::Known(30));
    assert_eq!(
        read.by_path(&f.root, &f.root)
            .unwrap()
            .unwrap()
            .entry
            .descendants
            .files,
        1
    );
    assert!(matches!(
        f.index.commit(&[f.update(vec![f.directory("a")])]),
        Err(Error::Stale(_))
    ));
}

#[test]
fn recreated_directories_reject_delayed_unseen_children_across_reopen() {
    let f = Fixture::new();
    let directory = |object, at| {
        put(
            f.root.join("parent"),
            EntryKind::Directory,
            Some(object),
            0,
            at,
            None,
        )
    };
    f.commit(vec![f.directory(""), directory(1, 11)]);
    f.commit(vec![f.remove("parent", 20)]);
    f.commit(vec![directory(2, 30)]);
    f.commit(vec![put(
        f.root.join("parent/sub"),
        EntryKind::Directory,
        None,
        0,
        31,
        None,
    )]);
    // An ordinary observation changes the metadata clock but leaves the directory instance in place.
    f.commit(vec![directory(2, 40)]);

    let reopened = Index::open(&f.database).unwrap();
    let before = reopened.read().unwrap().watermark();
    let late_path = f.root.join("parent/sub/delayed");
    let update = f.update(vec![f.file("parent/sub/delayed", 3, 5, 25, 3)]);
    assert!(matches!(reopened.commit(&[update]), Err(Error::Stale(path)) if path == late_path));
    assert_eq!(reopened.read().unwrap().watermark(), before);
    f.commit(vec![f.file("parent/sub/valid", 4, 5, 35, 3)]);
    assert!(
        reopened
            .read()
            .unwrap()
            .by_path(&f.root, &late_path)
            .unwrap()
            .is_none()
    );

    // Replacing the inode without an intervening Remove also retires unseen descendants.
    let replacement = f.commit(vec![directory(5, 60)]);
    let rejected_path = f.root.join("parent/replaced");
    let update = f.update(vec![f.file("parent/replaced", 6, 5, 59, 3)]);
    assert!(matches!(reopened.commit(&[update]), Err(Error::Stale(path)) if path == rejected_path));
    let read = reopened.read().unwrap();
    assert_eq!(read.watermark(), replacement);
    assert!(
        read.children(
            &f.root,
            read.by_path(&f.root, &f.root.join("parent"))
                .unwrap()
                .unwrap()
                .entry
                .id
        )
        .unwrap()
        .is_empty()
    );
}

#[test]
fn scan_refresh_matches_native_and_keeps_completed_coverage_while_scanning() {
    let f = Fixture::new();
    fs::create_dir(f.root.join("sub")).unwrap();
    let sparse = fs::File::create(f.root.join("sub/sparse")).unwrap();
    sparse.set_len(2 * 1024 * 1024).unwrap();
    drop(sparse);
    fs::hard_link(f.root.join("sub/sparse"), f.root.join("alias")).unwrap();
    fs::write(f.root.join("gone"), b"sample").unwrap();
    let update = f
        .index
        .scan(&f.root, |_| ControlFlow::Continue(()))
        .unwrap();
    assert!(f.index.read().unwrap().snapshot(&f.root).unwrap().is_none());
    let initial = f.index.commit(&[update]).unwrap().unwrap();
    let nested = f
        .index
        .scan(&f.root.join("sub"), |_| ControlFlow::Continue(()))
        .unwrap();
    let nested_commit = f.index.commit(&[nested]).unwrap().unwrap();
    fs::remove_file(f.root.join("gone")).unwrap();
    let update = f
        .index
        .scan(&f.root, |event| {
            if matches!(event, ScanEvent::Observed(_)) {
                let read = f.index.read().unwrap();
                assert_eq!(read.root_revision(&f.root).unwrap(), initial.revision);
                assert!(
                    read.by_path(&f.root, &f.root.join("gone"))
                        .unwrap()
                        .is_some()
                );
                assert_eq!(
                    read.snapshot(&f.root).unwrap().unwrap().root().coverage,
                    Coverage::Complete
                );
            }
            ControlFlow::Continue(())
        })
        .unwrap();
    let final_revision = f.index.commit(&[update]).unwrap().unwrap().revision;
    assert!(final_revision > nested_commit.revision);
    let native = NativeSnapshotProvider.open(&f.root).unwrap();
    let reopened = Index::open(&f.database).unwrap();
    let read = reopened.read().unwrap();
    let persisted = read.snapshot(&f.root).unwrap().unwrap();
    for metric in [
        zdirstat::snapshot::ByteMetric::Apparent,
        zdirstat::snapshot::ByteMetric::Allocated,
    ] {
        use zdirstat::map::ModificationBytes;
        assert_eq!(
            ModificationBytes::for_directory(&native, native.root().id, metric),
            ModificationBytes::for_directory(&persisted, persisted.root().id, metric),
        );
    }
    for entry in native.entries() {
        let indexed = read.by_path(&f.root, &entry.path).unwrap().unwrap();
        assert_eq!(
            entry.subtree_bytes, indexed.entry.subtree_bytes,
            "{:?}",
            entry.path
        );
        assert_eq!(entry.descendants, indexed.entry.descendants);
        assert_eq!(entry.coverage, indexed.entry.coverage);
        assert_eq!(entry.modified_at, indexed.entry.modified_at);
        assert_eq!(entry.created_at, indexed.entry.created_at);
    }
    assert_eq!(persisted.entries().len(), native.entries().len());
    assert_eq!(
        read.snapshot(&f.root.join("sub"))
            .unwrap()
            .unwrap()
            .root()
            .subtree_bytes
            .apparent,
        Bytes::Known(2 * 1024 * 1024)
    );
    assert_eq!(
        read.root_revision(&f.root.join("sub")).unwrap(),
        nested_commit.revision
    );
    assert_eq!(read.roots().unwrap().len(), 2);

    let cancelled = f.index.scan(&f.root, |event| {
        if matches!(event, ScanEvent::Observed(_)) {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    });
    assert!(
        matches!(cancelled, Err(Error::Scan(error)) if error.kind() == io::ErrorKind::Interrupted)
    );
    assert_eq!(f.index.read().unwrap().watermark(), final_revision);

    fs::rename(&f.root, f.root.with_extension("unavailable")).unwrap();
    let mut errors = Vec::new();
    let refresh = f
        .index
        .scan(&f.root, |event| {
            if let ScanEvent::Issue(issue) = event {
                errors.push(issue.kind);
            }
            ControlFlow::Continue(())
        })
        .unwrap();
    assert_eq!(errors, [io::ErrorKind::NotFound]);
    assert_eq!(
        f.index
            .read()
            .unwrap()
            .snapshot(&f.root)
            .unwrap()
            .unwrap()
            .root()
            .coverage,
        Coverage::Complete
    );
    f.index.commit(&[refresh]).unwrap().unwrap();
    let read = f.index.read().unwrap();
    let stale = read.snapshot(&f.root).unwrap().unwrap();
    assert_eq!(stale.entries().len(), persisted.entries().len());
    assert!(stale.entries().all(|entry| entry.stale));
    assert_eq!(
        read.completed_scan(&f.root).unwrap().unwrap().issues[0].kind,
        io::ErrorKind::NotFound
    );
    fs::rename(f.root.with_extension("unavailable"), &f.root).unwrap();
    let recovered = f
        .index
        .scan(&f.root, |_| ControlFlow::Continue(()))
        .unwrap();
    f.index.commit(&[recovered]).unwrap().unwrap();
    assert!(
        f.index
            .read()
            .unwrap()
            .snapshot(&f.root)
            .unwrap()
            .unwrap()
            .entries()
            .all(|entry| !entry.stale)
    );
}

#[test]
fn native_names_and_unknown_sizes_survive_reopen() {
    #[cfg(unix)]
    let name = {
        use std::os::unix::ffi::OsStringExt;
        std::ffi::OsString::from_vec(b"native-\xff".to_vec())
    };
    #[cfg(windows)]
    let name = {
        use std::os::windows::ffi::OsStringExt;
        std::ffi::OsString::from_wide(&[0x006e, 0xd800])
    };
    let f = Fixture::new();
    let path = f.root.join(name);
    f.commit(vec![
        f.directory(""),
        put(path.clone(), EntryKind::File, None, u64::MAX, 12, None),
    ]);
    let read = Index::open(&f.database).unwrap().read().unwrap();
    let item = read.by_path(&f.root, &path).unwrap().unwrap();
    assert_eq!(item.entry.path, path);
    assert_eq!(item.entry.subtree_bytes.apparent, Bytes::Partial(u64::MAX));
    assert_eq!(item.entry.subtree_bytes.allocated, Bytes::Unknown);
    assert_eq!(
        read.snapshot(&f.root)
            .unwrap()
            .unwrap()
            .root()
            .subtree_bytes
            .apparent,
        Bytes::Partial(u64::MAX)
    );
}

#[test]
fn concurrent_producers_and_failed_multi_root_updates_leave_no_partial_commit() {
    let f = Fixture::new();
    let base = f.commit(vec![f.directory("")]);
    let first = f.update(vec![f.file("a", 1, 2, 12, 1)]);
    let second = f.update(vec![f.file("b", 2, 3, 12, 1)]);
    let gate = Arc::new(Barrier::new(2));
    let results = std::thread::scope(|scope| {
        let launch = |update| {
            let gate = Arc::clone(&gate);
            let index = f.index.clone();
            scope.spawn(move || {
                gate.wait();
                index.commit(&[update])
            })
        };
        [launch(first), launch(second)].map(|handle| handle.join().unwrap())
    });
    assert_eq!(
        results
            .iter()
            .filter(|outcome| matches!(outcome, Ok(Some(_))))
            .count(),
        1
    );
    assert_eq!(
        results
            .iter()
            .filter(|outcome| matches!(outcome, Err(Error::Conflict { .. })))
            .count(),
        1
    );
    let valid = f.update(vec![f.file("maybe", 3, 4, 13, 1)]);
    let invalid = Update::changes(
        f.root.join("unindexed"),
        Revision(0),
        vec![f.file("outside", 4, 5, 13, 1)],
    );
    assert!(matches!(
        f.index.commit(&[valid, invalid]),
        Err(Error::Invalid(_))
    ));
    let read = f.index.read().unwrap();
    assert_eq!(read.watermark(), Revision(base.0 + 1));
    assert!(
        read.by_path(&f.root, &f.root.join("maybe"))
            .unwrap()
            .is_none()
    );
    assert_eq!(read.roots().unwrap(), [f.root]);
}

#[test]
fn watcher_commit_during_refresh_rejects_the_old_refresh_and_keeps_overlaps_atomic() {
    let f = Fixture::new();
    let nested = f.root.join("nested");
    fs::create_dir(&nested).unwrap();
    let path = nested.join("live");
    fs::write(&path, b"a").unwrap();
    let scan = |root: &Path| f.index.scan(root, |_| ControlFlow::Continue(())).unwrap();
    let initial = f
        .index
        .commit(&[scan(&f.root), scan(&nested)])
        .unwrap()
        .unwrap();
    let pinned = f.index.read().unwrap();
    let object = pinned
        .by_path(&f.root, &path)
        .unwrap()
        .unwrap()
        .entry
        .object;
    let mut committed = None;
    let stale_refresh = f
        .index
        .scan(&f.root, |event| {
            if matches!(event, ScanEvent::Started(_)) {
                fs::write(&path, b"updated").unwrap();
                let edit = Change::Put {
                    observation: Observation {
                        path: path.clone(),
                        kind: EntryKind::File,
                        object,
                        links: Some(1),
                        bytes: ByteSizes {
                            apparent: Bytes::Known(7),
                            allocated: Bytes::Unknown,
                        },
                        observed_at: SystemTime::now(),
                        modified_at: Some(stamp(100)),
                        created_at: None,
                    },
                    coverage: Coverage::Complete,
                };
                committed = f
                    .index
                    .commit(&[
                        Update::changes(f.root.clone(), initial.revision, vec![edit.clone()]),
                        Update::changes(nested.clone(), initial.revision, vec![edit]),
                    ])
                    .unwrap();
            }
            ControlFlow::Continue(())
        })
        .unwrap();
    let committed = committed.unwrap();
    assert_eq!(committed.revision, Revision(initial.revision.0 + 1));
    assert_eq!(committed.roots.len(), 2);
    assert!(matches!(
        f.index.commit(&[stale_refresh]),
        Err(Error::Conflict { .. })
    ));
    let read = f.index.read().unwrap();
    for root in [&f.root, &nested] {
        assert_eq!(
            pinned
                .by_path(root, &path)
                .unwrap()
                .unwrap()
                .entry
                .subtree_bytes
                .apparent,
            Bytes::Known(1)
        );
        let indexed = read.by_path(root, &path).unwrap().unwrap();
        assert_eq!(indexed.entry.subtree_bytes.apparent, Bytes::Known(7));
        assert_eq!(indexed.entry.created_at, None);
        assert_eq!(read.root_revision(root).unwrap(), committed.revision);
    }
    assert_eq!(
        read.commits_after(initial.revision, 1).unwrap(),
        [committed]
    );
}

#[test]
fn rejects_unrelated_databases_and_unknown_schema_versions() {
    let fixture = Fixture::new();
    let other = fixture.database.with_extension("other");
    let sql = rusqlite::Connection::open(&other).unwrap();
    sql.execute_batch("CREATE TABLE unrelated (id INTEGER)")
        .unwrap();
    assert!(matches!(
        Index::open(other),
        Err(Error::Invalid("file is not a zdirstat index"))
    ));
    let mode: String = sql
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .unwrap();
    assert_eq!(mode, "delete");
    rusqlite::Connection::open(&fixture.database)
        .unwrap()
        .pragma_update(None, "user_version", 99)
        .unwrap();
    assert!(matches!(
        Index::open(fixture.database),
        Err(Error::Invalid("unsupported index schema version"))
    ));
}

#[test]
fn pipeline_isolates_stale_and_invalid_producers_and_retries_io_without_publishing() {
    let f = Fixture::new();
    let seed = f.commit(vec![f.directory("")]);
    let stale = f.update(vec![f.file("stale", 1, 1, 11, 1)]);
    let previous = f.commit(vec![f.file("present", 2, 2, 11, 1)]);
    let invalid = f.update(vec![
        f.file("rolled-back", 3, 3, 12, 2),
        f.file("missing/child", 4, 4, 12, 2),
    ]);
    let valid = f.update(vec![f.file("fresh", 5, 5, 12, 2)]);
    let size = NonZeroUsize::new(4).unwrap();
    let mut writer = IndexWriter::new(f.index.clone(), size, size);
    let start = Instant::now();
    for (ticket, update) in [(1, stale), (2, invalid), (3, valid)] {
        writer
            .try_push(Submission { ticket, update }, start)
            .unwrap();
    }
    let no_publish = |_: &[zdirstat::index::Commit]| -> Result<(), &'static str> {
        panic!("unexpected publication")
    };
    let pending = writer.drive(
        || start + MIN_BATCH_INTERVAL - Duration::from_nanos(1),
        no_publish,
    );
    assert!(pending.stages.commit.is_none());
    let sql = rusqlite::Connection::open(&f.database).unwrap();
    sql.execute_batch("CREATE TRIGGER refuse_commit BEFORE INSERT ON commits BEGIN SELECT RAISE(ABORT, 'test fault'); END;").unwrap();
    let attempt = start + MIN_BATCH_INTERVAL;
    let failed = writer.drive(|| attempt, no_publish);
    assert!(matches!(
        failed.stages.commit,
        Some(Err(Error::Database(_)))
    ));
    assert!(failed.rejected.is_empty());
    let read = f.index.read().unwrap();
    assert_eq!(read.watermark(), previous);
    assert_eq!(read.commits_after(seed, 4).unwrap().len(), 1);
    assert!(
        read.by_path(&f.root, &f.root.join("fresh"))
            .unwrap()
            .is_none()
    );
    sql.execute_batch("DROP TRIGGER refuse_commit").unwrap();
    let retry = attempt + MIN_BATCH_INTERVAL;
    let mut published = Vec::new();
    let accepted = writer.drive(
        || retry,
        |commits| {
            published.extend_from_slice(commits);
            Err("delivery failure")
        },
    );
    assert!(matches!(accepted.stages.commit, Some(Ok(()))));
    assert!(matches!(
        accepted.stages.publish,
        Some(Err("delivery failure"))
    ));
    assert!(matches!(
        accepted.rejected.as_slice(),
        [
            zdirstat::index::RejectedUpdate {
                ticket: 1,
                error: Error::Conflict { .. },
                ..
            },
            zdirstat::index::RejectedUpdate {
                ticket: 2,
                error: Error::Invalid(_),
                ..
            },
        ]
    ));
    writer.close();
    let recovered = writer.drive(
        || retry + MIN_BATCH_INTERVAL,
        |commits| {
            assert_eq!(commits, published);
            Ok::<_, &'static str>(())
        },
    );
    assert!(recovered.stages.commit.is_none());
    assert!(matches!(recovered.stages.publish, Some(Ok(()))));
    assert!(recovered.rejected.is_empty());
    assert!(writer.is_finished());
    let read = f.index.read().unwrap();
    assert_eq!(read.commits_after(previous, 4).unwrap(), published);
    assert_eq!(read.watermark(), Revision(previous.0 + 1));
    for absent in ["stale", "rolled-back", "missing/child"] {
        assert!(
            read.by_path(&f.root, &f.root.join(absent))
                .unwrap()
                .is_none(),
            "{absent}"
        );
    }
}

#[test]
fn same_root_updates_keep_the_first_preimage_across_a_batch() {
    let f = Fixture::new();
    let initial = f.commit(vec![f.directory(""), f.file("target", 7, 10, 11, 1)]);
    let changed = f.update(vec![f.file("target", 7, 20, 11, 1)]);
    let restored = f.update(vec![f.file("target", 7, 10, 11, 1)]);
    assert!(f.index.commit(&[changed, restored]).unwrap().is_none());
    let read = f.index.read().unwrap();
    assert_eq!(read.watermark(), initial);
    assert_eq!(
        read.by_path(&f.root, &f.root.join("target"))
            .unwrap()
            .unwrap()
            .entry
            .observed_bytes
            .apparent,
        Bytes::Known(10)
    );
}

#[test]
fn revision_only_commit_keeps_the_full_durable_journal() {
    let f = Fixture::new();
    let update = f.update(vec![f.directory(""), f.file("file", 7, 10, 11, 1)]);
    let revision = f.index.commit_revision(&[update]).unwrap().unwrap();
    let read = f.index.read().unwrap();
    let commits = read.commits_after(Revision(0), 4).unwrap();
    assert_eq!(commits.len(), 1);
    assert_eq!(commits[0].revision, revision);
    assert!(commits[0].roots.iter().flat_map(|root| &root.entries).any(|entry| {
        matches!(entry, EntryDelta::Upsert(value) if value.entry.path == f.root.join("file"))
    }));
    assert_eq!(
        read.by_path(&f.root, &f.root)
            .unwrap()
            .unwrap()
            .entry
            .subtree_bytes
            .apparent,
        Bytes::Known(10)
    );
}

#[test]
fn rollup_processes_multiple_disk_backed_leaf_pages_before_parents() {
    let f = Fixture::new();
    let mut changes = vec![f.directory(""), f.directory("a"), f.directory("a/sub")];
    changes.extend(
        (0..1100).map(|index| f.file(&format!("a/sub/file-{index:04}"), index + 1, 1, 11, 1)),
    );
    f.commit(changes);
    let read = f.index.read().unwrap();
    for path in [&f.root, &f.root.join("a"), &f.root.join("a/sub")] {
        let entry = read.by_path(&f.root, path).unwrap().unwrap().entry;
        assert_eq!(entry.descendants.files, 1100);
        assert_eq!(entry.subtree_bytes.apparent, Bytes::Known(1100));
    }
    drop(read);
    f.commit(vec![f.remove("a", 30)]);
    let read = f.index.read().unwrap();
    assert!(
        read.by_path(&f.root, &f.root.join("a/sub/file-1099"))
            .unwrap()
            .is_none()
    );
    assert_eq!(
        read.by_path(&f.root, &f.root)
            .unwrap()
            .unwrap()
            .entry
            .descendants
            .files,
        0
    );
}

#[test]
fn rollup_revisits_earlier_parents_across_broad_leaf_pages() {
    let f = Fixture::new();
    let mut changes = vec![f.directory("")];
    changes.extend((0..300).map(|directory| f.directory(&format!("dir-{directory:03}"))));
    for directory in 0..300 {
        for file in 0..4 {
            changes.push(f.file(
                &format!("dir-{directory:03}/file-{file}"),
                (directory * 4 + file + 1) as u128,
                1,
                11,
                1,
            ));
        }
    }
    f.commit(changes);
    let read = f.index.read().unwrap();
    let root = read.by_path(&f.root, &f.root).unwrap().unwrap().entry;
    assert_eq!(root.descendants.files, 1200);
    assert_eq!(root.descendants.directories, 300);
    assert_eq!(root.subtree_bytes.apparent, Bytes::Known(1200));
    drop(read);

    f.commit(vec![
        f.remove("dir-000", 30),
        f.remove("dir-299", 30),
        f.file("dir-001/file-0", 5, 5, 30, 2),
    ]);
    let read = f.index.read().unwrap();
    let root = read.by_path(&f.root, &f.root).unwrap().unwrap().entry;
    assert_eq!(root.descendants.files, 1192);
    assert_eq!(root.descendants.directories, 298);
    assert_eq!(root.subtree_bytes.apparent, Bytes::Known(1196));
    let child = read
        .by_path(&f.root, &f.root.join("dir-001"))
        .unwrap()
        .unwrap()
        .entry;
    assert_eq!(child.subtree_bytes.apparent, Bytes::Known(8));
}

#[test]
fn rollup_rejects_a_mismatched_object_key_without_partial_commit() {
    let f = Fixture::new();
    let revision = f.commit(vec![
        f.directory(""),
        f.directory("dir"),
        f.file("dir/file", 7, 1, 11, 1),
    ]);
    let read = f.index.read().unwrap();
    let directory = read
        .by_path(&f.root, &f.root.join("dir"))
        .unwrap()
        .unwrap()
        .entry
        .id;
    drop(read);
    let connection = rusqlite::Connection::open(&f.database).unwrap();
    connection
        .execute(
            "UPDATE entries SET object = ?1 WHERE id = ?2",
            rusqlite::params![vec![0u8], directory.0 as i64],
        )
        .unwrap();
    drop(connection);

    let error = f
        .index
        .commit(&[f.update(vec![f.file("dir/file", 7, 5, 30, 2)])]);
    assert!(matches!(
        error,
        Err(Error::Invalid("index object key does not match entry"))
    ));
    let read = f.index.read().unwrap();
    assert_eq!(read.watermark(), revision);
    assert_eq!(
        read.by_path(&f.root, &f.root.join("dir/file"))
            .unwrap()
            .unwrap()
            .entry
            .observed_bytes
            .apparent,
        Bytes::Known(1)
    );
}

#[test]
fn hard_link_owner_is_preserved_across_alias_pages_and_removal() {
    let f = Fixture::new();
    let mut changes = vec![f.directory(""), f.directory("a"), f.directory("b")];
    for directory in ["a", "b"] {
        changes.extend(
            (0..150).map(|index| f.file(&format!("{directory}/file-{index:03}"), 7, 10, 11, 1)),
        );
    }
    f.commit(changes);
    let read = f.index.read().unwrap();
    let a = read
        .by_path(&f.root, &f.root.join("a"))
        .unwrap()
        .unwrap()
        .entry;
    let b = read
        .by_path(&f.root, &f.root.join("b"))
        .unwrap()
        .unwrap()
        .entry;
    assert_eq!(a.subtree_bytes.apparent, Bytes::Known(10));
    assert_eq!(b.subtree_bytes.apparent, Bytes::Known(0));
    drop(read);
    f.commit(vec![f.remove("a", 30)]);
    let read = f.index.read().unwrap();
    let b = read
        .by_path(&f.root, &f.root.join("b"))
        .unwrap()
        .unwrap()
        .entry;
    assert_eq!(b.descendants.files, 150);
    assert_eq!(b.subtree_bytes.apparent, Bytes::Known(10));
}

#[test]
fn interrupted_sqlite_writer_recovers_the_previous_revision() {
    const CHILD: &str = "ZDIRSTAT_TEST_INTERRUPTED_INDEX_PATH";
    if let Some(path) = std::env::var_os(CHILD) {
        let sql = rusqlite::Connection::open(path).unwrap();
        sql.execute_batch("BEGIN IMMEDIATE; DELETE FROM entries; DELETE FROM commits; UPDATE state SET revision=999;").unwrap();
        std::process::exit(42);
    }
    let f = Fixture::new();
    let revision = f.commit(vec![f.directory(""), f.file("persistent", 3, 7, 12, 1)]);
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "interrupted_sqlite_writer_recovers_the_previous_revision",
        ])
        .env(CHILD, &f.database)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(42), "{:?}", output);
    let read = Index::open(&f.database).unwrap().read().unwrap();
    assert_eq!(read.watermark(), revision);
    assert_eq!(
        read.commits_after(Revision(0), 1).unwrap()[0].revision,
        revision
    );
    assert!(
        read.by_path(&f.root, &f.root.join("persistent"))
            .unwrap()
            .is_some()
    );
}

#[test]
fn subtree_refresh_updates_ancestors_and_cross_branch_aliases_without_reobserving_neighbors() {
    let f = Fixture::new();
    for dir in ["a-outside", "middle", "z-scan"] {
        fs::create_dir(f.root.join(dir)).unwrap();
    }
    let outside = f.root.join("a-outside/alias.log");
    let source = f.root.join("z-scan/source.txt");
    let untouched = f.root.join("middle/unchanged");
    fs::write(&source, b"old").unwrap();
    fs::hard_link(&source, &outside).unwrap();
    fs::write(&untouched, b"unchanged").unwrap();
    fs::write(f.root.join("z-scan/removed"), b"old").unwrap();
    let initial = f
        .index
        .scan(&f.root, |_| ControlFlow::Continue(()))
        .unwrap();
    f.index.commit(&[initial]).unwrap().unwrap();
    let before = f.index.read().unwrap();
    let branch = before
        .by_path(&f.root, &f.root.join("z-scan"))
        .unwrap()
        .unwrap();
    let alias = before.by_path(&f.root, &outside).unwrap().unwrap();
    let unchanged = before.by_path(&f.root, &untouched).unwrap().unwrap();
    let original = before.by_path(&f.root, &source).unwrap().unwrap();
    fs::write(&source, b"new contents written through the other name").unwrap();
    fs::remove_file(f.root.join("z-scan/removed")).unwrap();
    fs::write(f.root.join("z-scan/added"), b"added").unwrap();
    let mut observed = Vec::new();
    let update = f
        .index
        .scan_subtree(&f.root, branch.entry.id, |event| {
            if let ScanEvent::Observed(observation) = event {
                observed.push(observation.path.clone());
                assert_eq!(f.index.read().unwrap().watermark(), before.watermark());
            }
            ControlFlow::Continue(())
        })
        .unwrap();
    let commit = f.index.commit(&[update]).unwrap().unwrap();
    let root_delta = &commit.roots[0];
    assert_eq!(observed.len(), 3);
    assert!(
        observed
            .iter()
            .all(|path| path.starts_with(&branch.entry.path))
    );
    assert_eq!(root_delta.subtree_scans[0].entry, branch.entry.id);
    assert!(root_delta.completed_scan.is_none());
    assert!(root_delta.entries.iter().all(
        |delta| !matches!(delta, EntryDelta::Upsert(entry) if entry.entry.id == unchanged.entry.id)
    ));
    let reopened = Index::open(&f.database).unwrap();
    let read = reopened.read().unwrap();
    assert_eq!(read.roots().unwrap(), std::slice::from_ref(&f.root));
    assert_eq!(
        read.by_path(&f.root, &source).unwrap().unwrap().entry.id,
        original.entry.id
    );
    let after_alias = read.by_path(&f.root, &outside).unwrap().unwrap();
    assert_eq!(alias.entry.observed_at, after_alias.entry.observed_at);
    assert_ne!(alias.entry.subtree_bytes, after_alias.entry.subtree_bytes);
    assert_eq!(
        read.by_path(&f.root, &untouched).unwrap().unwrap(),
        unchanged
    );
    assert_eq!(
        read.completed_scan(&f.root).unwrap(),
        before.completed_scan(&f.root).unwrap()
    );
    assert_eq!(
        read.completed_subtree_scan(&f.root, branch.entry.id)
            .unwrap()
            .unwrap(),
        root_delta.subtree_scans[0]
    );
    assert_eq!(
        read.commits_after(before.watermark(), 10).unwrap(),
        [commit]
    );
    let native = NativeSnapshotProvider.open(&f.root).unwrap();
    let indexed = read.snapshot(&f.root).unwrap().unwrap();
    for entry in native.entries() {
        let actual = read.by_path(&f.root, &entry.path).unwrap().unwrap();
        assert_eq!(
            actual.entry.subtree_bytes, entry.subtree_bytes,
            "{:?}",
            entry.path
        );
        assert_eq!(actual.entry.descendants, entry.descendants);
    }
    assert_eq!(indexed.entries().len(), native.entries().len());
}

#[test]
fn subtree_refresh_excludes_siblings_with_the_same_path_prefix() {
    let f = Fixture::new();
    let selected = f.root.join("branch");
    let adjacent = f.root.join("branch-extra");
    fs::create_dir(&selected).unwrap();
    fs::create_dir(&adjacent).unwrap();
    let outside = adjacent.join("outside");
    fs::write(&outside, b"outside").unwrap();
    let initial = f
        .index
        .scan(&f.root, |_| ControlFlow::Continue(()))
        .unwrap();
    f.index.commit(&[initial]).unwrap().unwrap();
    let read = f.index.read().unwrap();
    let selected_id = read.by_path(&f.root, &selected).unwrap().unwrap().entry.id;
    let outside_id = read.by_path(&f.root, &outside).unwrap().unwrap().entry.id;
    drop(read);
    let sql = rusqlite::Connection::open(&f.database).unwrap();
    sql.execute(
        "UPDATE entries SET data=x'00' WHERE id=?",
        [outside_id.0 as i64],
    )
    .unwrap();
    fs::write(selected.join("new"), b"inside").unwrap();
    let scan = f
        .index
        .scan_subtree(&f.root, selected_id, |_| ControlFlow::Continue(()))
        .unwrap();
    f.index.commit(&[scan]).unwrap().unwrap();
    assert!(
        f.index
            .read()
            .unwrap()
            .by_path(&f.root, &selected.join("new"))
            .unwrap()
            .is_some()
    );
}

#[test]
fn subtree_refresh_skips_unrelated_rows_and_merges_disjoint_scans_in_one_revision() {
    let f = Fixture::new();
    for dir in ["left", "right", "untouched"] {
        fs::create_dir(f.root.join(dir)).unwrap();
    }
    for number in 0..256 {
        fs::write(
            f.root.join("untouched").join(number.to_string()),
            b"outside",
        )
        .unwrap();
        fs::write(f.root.join(format!("sibling-{number}")), b"wide parent").unwrap();
    }
    let initial = f
        .index
        .scan(&f.root, |_| ControlFlow::Continue(()))
        .unwrap();
    f.index.commit(&[initial]).unwrap().unwrap();
    let read = f.index.read().unwrap();
    let id = |path: &str| {
        read.by_path(&f.root, &f.root.join(path))
            .unwrap()
            .unwrap()
            .entry
            .id
    };
    assert_eq!(read.children(&f.root, id("")).unwrap().len(), 259);
    let (left, right, unreachable) = (id("left"), id("right"), id("untouched/127"));
    drop(read);
    // A damaged row in the sibling subtree detects any unexpected full-root decode.
    let sql = rusqlite::Connection::open(&f.database).unwrap();
    sql.execute(
        "UPDATE entries SET data=x'00' WHERE id=?",
        [unreachable.0 as i64],
    )
    .unwrap();
    sql.execute_batch(
        "CREATE TABLE watched_writes (entry INTEGER);
        CREATE TRIGGER track_update AFTER UPDATE OF data ON entries BEGIN
            INSERT INTO watched_writes VALUES (NEW.id);
        END;
        CREATE TRIGGER track_insert AFTER INSERT ON entries BEGIN
            INSERT INTO watched_writes VALUES (NEW.id);
        END;",
    )
    .unwrap();
    for dir in ["left", "right"] {
        fs::write(f.root.join(dir).join("new"), dir).unwrap();
    }
    let scan = |id| {
        f.index
            .scan_subtree(&f.root, id, |_| ControlFlow::Continue(()))
            .unwrap()
    };
    let commit = f.index.commit(&[scan(left), scan(right)]).unwrap().unwrap();
    assert_eq!(commit.roots[0].subtree_scans.len(), 2);
    // Two changed branch roots, two new files and their shared ancestor.
    assert_eq!(commit.roots[0].entries.len(), 5);
    let written: i64 = sql
        .query_row(
            "SELECT COUNT(DISTINCT entry) FROM watched_writes",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(written, 5);
    let stale = scan(left);
    f.commit(vec![f.directory("new-sibling")]);
    assert!(matches!(
        f.index.commit(&[stale]),
        Err(Error::Conflict { .. })
    ));
}

#[test]
fn refresh_reuses_unchanged_metadata_and_updates_changed_files() {
    let f = Fixture::new();
    fs::write(f.root.join("unchanged"), b"same").unwrap();
    fs::write(f.root.join("changed"), b"old").unwrap();
    let initial = f
        .index
        .scan(&f.root, |_| ControlFlow::Continue(()))
        .unwrap();
    f.index.commit(&[initial]).unwrap();
    let before = f.index.read().unwrap();
    let unchanged = before
        .by_path(&f.root, &f.root.join("unchanged"))
        .unwrap()
        .unwrap()
        .entry;
    drop(before);
    fs::write(f.root.join("changed"), b"new contents").unwrap();
    let update = f
        .index
        .scan(&f.root, |_| ControlFlow::Continue(()))
        .unwrap();
    let commit = f.index.commit(&[update]).unwrap().unwrap();
    let after = f.index.read().unwrap();
    assert_eq!(
        after
            .by_path(&f.root, &f.root.join("unchanged"))
            .unwrap()
            .unwrap()
            .entry
            .observed_at,
        unchanged.observed_at
    );
    assert!(
        !commit.roots[0].entries.iter().any(
            |delta| matches!(delta, EntryDelta::Upsert(entry) if entry.entry.id == unchanged.id)
        )
    );
    assert_eq!(
        after
            .by_path(&f.root, &f.root.join("changed"))
            .unwrap()
            .unwrap()
            .entry
            .observed_bytes
            .apparent,
        Bytes::Known(12)
    );
}

#[test]
fn subtree_refresh_retains_unavailable_children_and_rejects_changed_enclosing_directories() {
    let f = Fixture::new();
    let outer = f.root.join("outer");
    let branch = outer.join("branch");
    fs::create_dir_all(&branch).unwrap();
    let child = branch.join("present");
    fs::write(&child, b"data").unwrap();
    let nested_dir = branch.join("nested");
    let nested_child = nested_dir.join("deep");
    fs::create_dir(&nested_dir).unwrap();
    fs::write(&nested_child, b"nested data").unwrap();
    let initial = f
        .index
        .scan(&f.root, |_| ControlFlow::Continue(()))
        .unwrap();
    f.index.commit(&[initial]).unwrap().unwrap();
    let read = f.index.read().unwrap();
    let branch_id = read.by_path(&f.root, &branch).unwrap().unwrap().entry.id;
    let child_id = read.by_path(&f.root, &child).unwrap().unwrap().entry.id;
    let nested_child_id = read
        .by_path(&f.root, &nested_child)
        .unwrap()
        .unwrap()
        .entry
        .id;
    fs::rename(&branch, outer.join("offline")).unwrap();
    let scan = || {
        f.index
            .scan_subtree(&f.root, branch_id, |_| ControlFlow::Continue(()))
    };
    f.index.commit(&[scan().unwrap()]).unwrap().unwrap();
    let read = f.index.read().unwrap();
    let retained = read.entry(&f.root, child_id).unwrap().unwrap();
    assert!(retained.entry.stale);
    assert_eq!(retained.entry.coverage, Coverage::Unobserved);
    let nested_retained = read.entry(&f.root, nested_child_id).unwrap().unwrap();
    assert!(nested_retained.entry.stale);
    assert_eq!(nested_retained.entry.coverage, Coverage::Unobserved);
    assert_eq!(
        read.snapshot(&f.root).unwrap().unwrap().issues()[0].kind,
        io::ErrorKind::NotFound
    );
    fs::rename(outer.join("offline"), &branch).unwrap();
    f.index.commit(&[scan().unwrap()]).unwrap().unwrap();
    let read = f.index.read().unwrap();
    assert!(!read.entry(&f.root, child_id).unwrap().unwrap().entry.stale);
    assert!(
        !read
            .entry(&f.root, nested_child_id)
            .unwrap()
            .unwrap()
            .entry
            .stale
    );
    assert!(read.snapshot(&f.root).unwrap().unwrap().issues().is_empty());
    fs::rename(&outer, f.root.join("prior-outer")).unwrap();
    fs::create_dir_all(&branch).unwrap();
    fs::write(&child, b"replacement").unwrap();
    assert!(matches!(scan(), Err(Error::Scan(_))));
    assert_eq!(f.index.read().unwrap().watermark(), read.watermark());
}

#[test]
fn extension_index_tracks_native_names_paging_and_mutations() {
    use std::ffi::OsStr;
    let f = Fixture::new();
    let cases = [
        (".profile", None),
        (".env", None),
        ("Makefile", None),
        ("README", None),
        ("foo.", None),
        ("report.v1.2", None),
        (".config.toml", Some("toml")),
        ("report.final.PDF", Some("pdf")),
        ("backup.TAR.GZ", Some("tar.gz")),
        ("archive.notar.gz", Some("gz")),
        (".tar.gz", Some("gz")),
        ("template.c.j2", Some("c.j2")),
        ("index.d.ts", Some("d.ts")),
        ("notes.v2.j2", Some("j2")),
        ("data.custom", Some("custom")),
    ];
    let mut changes = vec![f.directory(""), f.directory("directory.pdf")];
    for (i, (name, _)) in cases.iter().enumerate() {
        changes.push(f.file(name, i as u128, i as u64, 11, 1));
    }
    #[cfg(unix)]
    let native = {
        use std::os::unix::ffi::OsStringExt;
        std::ffi::OsString::from_vec(vec![0xff, b'A'])
    };
    #[cfg(windows)]
    let native = {
        use std::os::windows::ffi::OsStringExt;
        std::ffi::OsString::from_wide(&[0xd800, b'A' as u16])
    };
    let mut native_name = std::ffi::OsString::from("native.");
    native_name.push(&native);
    changes.push(put(
        f.root.join(&native_name),
        EntryKind::File,
        Some(100),
        1,
        11,
        None,
    ));
    f.commit(changes);
    let read = Index::open(&f.database).unwrap().read().unwrap();
    for (name, group) in cases {
        let members = read
            .entries_by_extension(&f.root, group.map(OsStr::new), None, 100)
            .unwrap();
        assert!(
            members
                .iter()
                .any(|entry| entry.entry.path == f.root.join(name)),
            "{name}"
        );
        assert!(
            members
                .iter()
                .all(|entry| entry.entry.kind == EntryKind::File)
        );
    }
    let query = |read: &zdirstat::index::Read, key| {
        read.entries_by_extension(&f.root, key, None, 100).unwrap()
    };
    let no_extension = query(&read, None);
    assert_eq!(no_extension.len(), 6);
    assert_eq!(query(&read, Some(OsStr::new("PROFILE"))).len(), 0);
    assert_eq!(
        query(&read, Some(&native))[0].entry.path,
        f.root.join(&native_name)
    );
    let pdf = query(&read, Some(OsStr::new("PDF")));
    assert_eq!(pdf.len(), 1);
    let first = read.entries_by_extension(&f.root, None, None, 1).unwrap();
    assert_eq!(
        read.entries_by_extension(&f.root, None, Some(first[0].entry.id), 100)
            .unwrap(),
        no_extension[1..]
    );
    f.commit(vec![
        Change::Move {
            from: f.root.join("report.final.PDF"),
            to: f.root.join("report.txt"),
            at: stamp(20),
        },
        f.remove("backup.TAR.GZ", 20),
    ]);
    let latest = f.index.read().unwrap();
    assert!(query(&latest, Some(OsStr::new("pdf"))).is_empty());
    assert!(query(&latest, Some(OsStr::new("tar.gz"))).is_empty());
    assert_eq!(
        query(&latest, Some(OsStr::new("txt")))[0].entry.id,
        pdf[0].entry.id
    );
    assert_eq!(query(&read, Some(OsStr::new("pdf"))), pdf);

    let sql = rusqlite::Connection::open(&f.database).unwrap();
    let plan: String = sql
        .query_row(
            "EXPLAIN QUERY PLAN SELECT id,name,parent,data FROM entries
         WHERE root_id=(SELECT id FROM roots WHERE path=?) AND extension=? AND id>? ORDER BY id LIMIT ?",
            rusqlite::params![b"root", b"pdf", 0, 100],
            |row| row.get(3),
        )
        .unwrap();
    assert!(plan.contains("files_by_extension"), "{plan}");
}
