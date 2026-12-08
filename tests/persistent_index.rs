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
