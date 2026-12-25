use super::*;
use crate::file_type::SuffixRules;

#[test]
fn object_path_lookup_is_root_scoped_and_bounded() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    let other = temp.path().join("other");
    std::fs::create_dir(&root).unwrap();
    std::fs::create_dir(&other).unwrap();
    let first = root.join("first");
    let second = root.join("second");
    let third = other.join("third");
    std::fs::write(&first, b"fixture").unwrap();
    std::fs::hard_link(&first, &second).unwrap();
    std::fs::hard_link(&first, &third).unwrap();
    let index = Index::open(temp.path().join("index.sqlite")).unwrap();
    let scan = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
    index.commit(&[scan]).unwrap().unwrap();
    let read = index.read().unwrap();
    let object = read
        .by_path(&root, &first)
        .unwrap()
        .unwrap()
        .entry
        .object
        .unwrap();
    let mut paths = read.paths_for_object(&root, object, 2).unwrap();
    paths.sort();
    assert_eq!(paths, vec![first, second]);
    assert!(read.paths_for_object(&root, object, 1).is_err());
    let missing = ObjectId {
        volume: object.volume,
        file: object.file.wrapping_add(1),
    };
    assert!(read.paths_for_object(&root, missing, 2).unwrap().is_empty());
}

#[test]
fn descendant_range_preserves_component_boundaries_and_native_names() {
    #[cfg(windows)]
    let root = Path::new(r"C:\");
    #[cfg(unix)]
    let root = Path::new("/");
    #[cfg(windows)]
    let native = {
        use std::os::windows::ffi::OsStringExt;
        std::ffi::OsString::from_wide(&[0xd800, b'x' as u16])
    };
    #[cfg(unix)]
    let native = {
        use std::os::unix::ffi::OsStringExt;
        std::ffi::OsString::from_vec(vec![0xff, b'x'])
    };
    let scope = root.join("branch");
    let (lower, upper) = descendants_range(&scope);
    let within = |path: &Path| {
        let key = NativePath::new(path).0;
        key.as_slice() >= lower.as_slice() && key.as_slice() < upper.as_slice()
    };
    assert!(within(&scope.join(&native)));
    assert!(within(&scope.join("nested").join("file")));
    assert!(!within(&scope));
    assert!(!within(&root.join("branch-extra").join("file")));
    let (root_lower, root_upper) = descendants_range(root);
    let child = NativePath::new(&scope).0;
    assert!(child >= root_lower && child < root_upper);
}

#[test]
fn nested_file_type_reads_only_decode_keys_in_the_browse_subtree() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    let inside = root.join("nested/inside.PDF");
    let outside = root.join("nested-other/outside.JPG");
    for file in [&inside, &outside] {
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, b"fixture").unwrap();
    }
    let database = temp.path().join("index.sqlite");
    let index = Index::open(&database).unwrap();
    let scan = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
    index.commit(&[scan]).unwrap().unwrap();
    {
        let connection = connect(&database, true, false).unwrap();
        let outside_name = entry_name(
            &NativePath::new(&normalized(&root).unwrap()),
            &NativePath::new(&normalized(&outside).unwrap()),
        )
        .unwrap();
        assert_eq!(
            connection
                .execute(
                    "UPDATE entries SET extension=7 WHERE name=?",
                    [&outside_name.0],
                )
                .unwrap(),
            1
        );
    }
    let read = index.read().unwrap();
    let snapshot = read.snapshot(&root).unwrap().unwrap();
    let nested = snapshot
        .entries()
        .find(|entry| entry.path.ends_with("nested"))
        .unwrap();
    let (snapshot, types) = read
        .snapshot_with_file_types(&root, Some(nested.id))
        .unwrap()
        .unwrap();
    let key = SuffixRules.classify(&inside);
    let members = types.members(&key);
    assert_eq!(members.len(), 1);
    assert!(
        snapshot
            .entry(members[0])
            .unwrap()
            .path
            .ends_with("nested/inside.PDF")
    );
    assert!(read.snapshot_with_file_types(&root, None).is_err());
}

#[test]
fn recursive_query_rejects_overflow_and_excludes_other_roots() {
    let connection = Connection::open_in_memory().unwrap();
    connection.execute_batch(sqlite_sql!("schema")).unwrap();
    connection
        .execute_batch(
            "INSERT INTO roots(id,path,revision) VALUES (1,x'01',1), (2,x'02',1);
             INSERT INTO entries(id,root_id,name,parent,data) VALUES
               (1,1,x'11',NULL,x'00'), (2,1,x'12',1,x'00'),
               (3,1,x'13',2,x'00'), (4,2,x'21',1,x'00');",
        )
        .unwrap();
    let read = |limit| {
        ListSubtree::builder()
            .root(&[1])
            .id(1)
            .limit(i64::from(limit) + 1)
            .build()
            .map_bounded(&connection, limit, |row| Ok(row.id))
    };
    assert_eq!(read(3).unwrap(), [1, 2, 3]);
    assert!(matches!(
        read(2),
        Err(Error::LimitExceeded {
            operation: "ListSubtree",
            limit: 2,
            unit: "rows",
        })
    ));
}

#[test]
fn replay_bounds_pages_and_omits_oversize_blobs_in_sql() {
    let connection = Connection::open_in_memory().unwrap();
    connection.execute_batch(sqlite_sql!("schema")).unwrap();
    connection.execute_batch(
        "INSERT INTO commits(revision,data,format) VALUES (1,zeroblob(3),2), (2,zeroblob(5),2);",
    ).unwrap();
    let rows = PageCommits::builder()
        .after(0)
        .through(2)
        .limit(2)
        .max_bytes(3)
        .build()
        .map(&connection, |row| {
            Ok::<_, Error>((row.data.len(), row.size))
        })
        .unwrap();
    assert_eq!(rows, [(3, 3), (0, 5)]);
    let read = Read {
        connection,
        watermark: Revision(2),
        _pinned: None,
    };
    assert!(matches!(
        read.commits_after(Revision(0), MAX_PAGE_ROWS + 1),
        Err(Error::LimitExceeded {
            operation: "index page",
            unit: "rows",
            ..
        })
    ));
    let mut total = i64::from(MAX_PAYLOAD_BYTES) - 3;
    charge_payload("commit replay page", &mut total, 3).unwrap();
    assert!(matches!(
        charge_payload("commit replay page", &mut total, 1),
        Err(Error::LimitExceeded {
            operation: "commit replay page",
            unit: "encoded bytes",
            ..
        })
    ));
}

#[test]
fn managed_scan_crosses_staging_batches_and_replays_multiple_chunks() {
    use std::fs;

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    fs::create_dir(&root).unwrap();
    for directory in 0..5 {
        let branch = root.join(directory.to_string());
        fs::create_dir(&branch).unwrap();
        for file in 0..260 {
            let name = format!("tiny-{file:04}-{}.txt", "a".repeat(72));
            fs::write(branch.join(name), b"x").unwrap();
        }
    }
    let database = temp.path().join("index.sqlite");
    let index = Index::open(&database).unwrap();
    let update = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
    assert!(fs::read_dir(temp.path()).unwrap().all(|entry| {
        !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("zdirstat-scan-")
    }));
    let commit = index.commit(&[update]).unwrap().unwrap();
    let read = index.read().unwrap();
    let root_entry = read.by_path(&root, &root).unwrap().unwrap();
    assert_eq!(root_entry.entry.descendants.files, 1300);
    assert_eq!(root_entry.entry.descendants.directories, 5);
    let first_page = read
        .children_after(&root, root_entry.entry.id, None, 2)
        .unwrap();
    let second_page = read
        .children_after(&root, root_entry.entry.id, Some(first_page[1].entry.id), 2)
        .unwrap();
    let previous = read
        .children_before(&root, root_entry.entry.id, second_page[0].entry.id, 2)
        .unwrap();
    assert_eq!(
        previous.iter().rev().collect::<Vec<_>>(),
        first_page.iter().collect::<Vec<_>>()
    );
    let first = read.commit_chunk(commit.revision, 0).unwrap().unwrap();
    let last = read.commit_chunk(commit.revision, 1).unwrap().unwrap();
    assert_eq!(first.0, last.0);
    assert_eq!(first.1.len(), 256 * 1024);
    assert_eq!(read.commits_after(Revision(0), 1).unwrap(), [commit]);
}

#[test]
fn migrates_v1_extensions_and_replays_existing_commits() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("book.PDF"), b"pdf").unwrap();
    std::fs::write(root.join("backup.TAR.GZ"), b"tarball").unwrap();
    std::fs::write(root.join(".profile"), b"profile").unwrap();
    let database = temp.path().join("index.sqlite");
    let index = Index::open(&database).unwrap();
    let scan = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
    let original = index.commit(&[scan]).unwrap().unwrap();
    let connection = connect(&database, true, false).unwrap();
    let size = ReadCommitSize::builder()
        .revision(1)
        .build()
        .one(&connection)
        .unwrap()
        .size;
    // Recreate the previous layout and journal serialization from these rows.
    let old: Vec<_> = crate::index::replay::read(&connection, 1, size)
        .unwrap()
        .into_iter()
        .map(|root| {
            (
                root.root,
                root.upsert,
                root.removed,
                root.reference,
                root.scan,
            )
        })
        .collect();
    connection
        .execute(
            "UPDATE commits SET data=?",
            [bincode::serialize(&old).unwrap()],
        )
        .unwrap();
    connection
        .execute_batch(
            "DROP INDEX files_by_extension;
             ALTER TABLE entries DROP COLUMN extension;
             DROP TABLE commit_chunks;
             ALTER TABLE commits DROP COLUMN payload_size;
             ALTER TABLE commits DROP COLUMN format;
             ALTER TABLE clocks DROP COLUMN incarnation;
             DROP TABLE subtree_scans;
             PRAGMA user_version=1;",
        )
        .unwrap();
    drop(connection);
    {
        use crate::candidates::{Report, Rules};

        let read = Index::read_existing(&database).unwrap();
        let rules = Rules {
            large_bytes: 1,
            ..Rules::default()
        };
        let candidates = Report::from_index(&read, &root, &rules).unwrap().unwrap();
        assert_eq!(candidates.revision, Some(original.revision));
        assert_eq!(candidates.candidates().len(), 3);
        let (snapshot, types) = read.snapshot_with_file_types(&root, None).unwrap().unwrap();
        assert!(
            read.completed_subtree_scan(&root, snapshot.root().id)
                .unwrap()
                .is_none()
        );
        assert_eq!(types.scope().revision, Some(original.revision));
        for file in ["book.PDF", "backup.TAR.GZ", ".profile"] {
            let key = SuffixRules.classify(Path::new(file));
            let members = types.members(&key);
            assert_eq!(members.len(), 1, "{file}");
            assert_eq!(snapshot.entry(members[0]).unwrap().path, root.join(file));
        }
        assert_eq!(schema_version(&read.connection).unwrap(), 1);
    }
    let migrated = Index::open(&database).unwrap();
    let read = migrated.read().unwrap();
    assert_eq!(read.watermark(), original.revision);
    assert_eq!(read.commits_after(Revision(0), 10).unwrap(), [original]);
    assert_eq!(
        read.entries_by_extension(&root, Some(OsStr::new("pdf")), None, 10)
            .unwrap()[0]
            .entry
            .path,
        root.join("book.PDF")
    );
    assert_eq!(
        read.entries_by_extension(&root, None, None, 10).unwrap()[0]
            .entry
            .path,
        root.join(".profile")
    );
    let followup = migrated.scan(&root, |_| ControlFlow::Continue(())).unwrap();
    assert_eq!(
        migrated.commit(&[followup]).unwrap().unwrap().revision,
        Revision(2)
    );
    assert_eq!(
        migrated
            .read()
            .unwrap()
            .commits_after(Revision(0), 10)
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn candidate_issue_overlay_resolves_missing_paths_and_rejects_unavailable_evidence() {
    use crate::{
        candidates::indexed_issue_ancestors,
        index::Index,
        snapshot::{ScanIssue, SnapshotTimes},
    };
    use std::{
        fs,
        ops::ControlFlow,
        time::{Duration, UNIX_EPOCH},
    };
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    fs::create_dir_all(root.join("a")).unwrap();
    fs::create_dir_all(root.join("b/nested")).unwrap();
    let database = temp.path().join("index.sqlite");
    let index = Index::open(&database).unwrap();
    index
        .commit(&[index.scan(&root, |_| ControlFlow::Continue(())).unwrap()])
        .unwrap();
    let read = index.read().unwrap();
    let a = read
        .by_path(&root, &root.join("a"))
        .unwrap()
        .unwrap()
        .entry
        .id;
    let b = read
        .by_path(&root, &root.join("b"))
        .unwrap()
        .unwrap()
        .entry
        .id;
    drop(read);
    for id in [a, b] {
        index
            .commit(&[index
                .scan_subtree(&root, id, |_| ControlFlow::Continue(()))
                .unwrap()])
            .unwrap();
    }
    let issue = |path| ScanIssue {
        path,
        kind: std::io::ErrorKind::PermissionDenied,
        message: "test".into(),
    };
    let make = |second, issues: Vec<ScanIssue>| {
        let time = UNIX_EPOCH + Duration::from_secs(second);
        bincode::serialize(&Scan::new(
            SnapshotTimes {
                started_at: time,
                finished_at: time,
                reference_at: time,
            },
            &issues,
        ))
        .unwrap()
    };
    let connection = Connection::open(&database).unwrap();
    let key = NativePath::new(&root).0;
    connection
        .execute(
            "UPDATE roots SET scan=?1 WHERE path=?2",
            rusqlite::params![
                make(
                    1,
                    vec![
                        issue(root.join("a/old")),
                        issue(root.join("b/old")),
                        issue(root.join("orphan/missing"))
                    ]
                ),
                key
            ],
        )
        .unwrap();
    connection
        .execute(
            "UPDATE subtree_scans SET scan=?1 WHERE entry=?2",
            rusqlite::params![make(2, vec![]), a.0 as i64],
        )
        .unwrap();
    connection
        .execute(
            "UPDATE subtree_scans SET scan=?1 WHERE entry=?2",
            rusqlite::params![
                make(3, vec![issue(root.join("b/nested/missing"))]),
                b.0 as i64
            ],
        )
        .unwrap();
    let read = index.read().unwrap();
    let issues = indexed_issue_ancestors(&read, &root, &|| false).unwrap();
    assert_eq!(
        issues,
        [root.clone(), root.join("b/nested")].into_iter().collect()
    );
    assert!(
        matches!(indexed_issue_ancestors(&read,&root,&||true),Err(Error::Scan(error)) if error.kind()==std::io::ErrorKind::Interrupted)
    );
    drop(read);
    connection
        .execute(
            "UPDATE roots SET scan=NULL WHERE path=?1",
            rusqlite::params![NativePath::new(&root).0],
        )
        .unwrap();
    assert!(matches!(
        indexed_issue_ancestors(&index.read().unwrap(), &root, &|| false),
        Err(Error::Invalid("candidate scan evidence unavailable"))
    ));
    connection
        .execute(
            "UPDATE roots SET scan=zeroblob(?1) WHERE path=?2",
            rusqlite::params![i64::from(MAX_PAYLOAD_BYTES) + 1, NativePath::new(&root).0],
        )
        .unwrap();
    assert!(matches!(
        indexed_issue_ancestors(&index.read().unwrap(), &root, &|| false),
        Err(Error::LimitExceeded { .. })
    ));
}

#[test]
fn compact_data_roundtrip_and_size_savings() {
    use crate::snapshot::Bytes;
    let ts = Stamp(1_735_128_000_123_456_789);
    let sample = Data {
        metadata: Metadata {
            kind: EntryKind::File,
            object: Some(ObjectId {
                volume: 42,
                file: u128::from(u64::MAX) + 7,
            }),
            links: Some(1),
            bytes: ByteSizes {
                apparent: Bytes::Known(4096),
                allocated: Bytes::Known(4096),
            },
            observed: Some(ts),
            object_observed: Some(ts),
            modified: Some(ts),
            created: Some(Stamp(-500_000_000)),
            direct: Coverage::Complete,
            stale: false,
        },
        rollup: Rollup {
            coverage: Coverage::Complete,
            contribution: Some(ByteSizes {
                apparent: Bytes::Known(4096),
                allocated: Bytes::Known(4096),
            }),
            counts: Counts {
                files: 1,
                directories: 0,
            },
            newest: Some(ts),
            earliest: Some(Stamp(-500_000_000)),
        },
    };
    let encoded = encode_data(&sample).unwrap();
    let legacy = bincode::serialize(&sample).unwrap();
    assert!(
        encoded.len() * 2 < legacy.len(),
        "expected compact encoding ({}) to be < 50% of bincode ({})",
        encoded.len(),
        legacy.len()
    );
    assert_eq!(decode_data(&encoded).unwrap(), sample);
    assert_eq!(decode_data(&legacy).unwrap(), sample);

    // Ensure Partial and Unknown ByteSizes round-trip faithfully.
    let mut partial = sample.clone();
    partial.metadata.bytes = ByteSizes {
        apparent: Bytes::Partial(1234),
        allocated: Bytes::Unknown,
    };
    partial.rollup.contribution = Some(ByteSizes {
        apparent: Bytes::Unknown,
        allocated: Bytes::Partial(5678),
    });
    let partial_encoded = encode_data(&partial).unwrap();
    assert_eq!(decode_data(&partial_encoded).unwrap(), partial);
}

#[test]
fn commit_pruning_caps_history_and_enables_incremental_vacuum() {
    use std::ops::ControlFlow;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("a.txt"), b"hello").unwrap();
    let db = dir.path().join("index.sqlite3");
    let index = Index::open(&db).unwrap();
    let conn = connect(&db, false, false).unwrap();
    let auto_vacuum: i64 = conn
        .query_row("PRAGMA auto_vacuum", [], |row| row.get(0))
        .unwrap();
    assert_eq!(auto_vacuum, 2); // 2 = INCREMENTAL
    drop(conn);

    for i in 0..3_u64 {
        std::fs::write(root.join("a.txt"), format!("hello-{i}")).unwrap();
        let update = index
            .scan_with_method(&root, false, |_| ControlFlow::Continue(()))
            .unwrap();
        index.commit(&[update]).unwrap();
    }
    let mut conn = connect(&db, true, false).unwrap();
    {
        let tx = conn.transaction().unwrap();
        for rev in 4..=20_i64 {
            tx.execute(
                "INSERT INTO commits(revision, data, format, payload_size) VALUES (?1, x'01', 3, 1)",
                [rev],
            )
            .unwrap();
        }
        assert!(
            crate::index::writer::prune_commits_with_limit(&tx, 20, 5, 64 * 1024 * 1024).unwrap()
        );
        tx.commit().unwrap();
    }
    conn.execute_batch("PRAGMA incremental_vacuum(2048);")
        .unwrap();
    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM commits", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 5);
}

#[test]
fn schema_v4_stores_basenames_and_root_ids_and_migrates_v3() {
    use std::ops::ControlFlow;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("very-long-root-directory-name");
    let sub = root.join("nested-sub-directory");
    std::fs::create_dir_all(&sub).unwrap();
    let leaf = sub.join("tiny.txt");
    std::fs::write(&leaf, b"hi").unwrap();
    let root = normalized(&root).unwrap();

    let db = dir.path().join("index.sqlite3");
    let index = Index::open(&db).unwrap();
    let scan = index
        .scan_with_method(&root, false, |_| ControlFlow::Continue(()))
        .unwrap();
    index.commit(&[scan]).unwrap();

    // Verify entries table stores only the basename "tiny.txt", not the full path.
    let conn = connect(&db, false, false).unwrap();
    let leaf_entry = index
        .read()
        .unwrap()
        .by_path(&root, &leaf)
        .unwrap()
        .unwrap();
    let stored_name: Vec<u8> = conn
        .query_row(
            "SELECT name FROM entries WHERE id = ?1",
            [leaf_entry.entry.id.0 as i64],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        NativePath(stored_name).decode().unwrap(),
        Path::new("tiny.txt")
    );
    drop(conn);

    // Build a synthetic v3 database and verify migrate_v3 upgrades it cleanly to v4.
    let v3_db = dir.path().join("v3.sqlite3");
    let conn = connect(&v3_db, true, true).unwrap();
    conn.execute_batch(
        "PRAGMA journal_mode=WAL;
             CREATE TABLE state(revision INTEGER NOT NULL);
             INSERT INTO state VALUES (1);
             CREATE TABLE roots(path BLOB PRIMARY KEY, revision INTEGER NOT NULL, scan BLOB, reference BLOB);
             CREATE TABLE entries(id INTEGER PRIMARY KEY AUTOINCREMENT, root BLOB NOT NULL REFERENCES roots(path), path BLOB NOT NULL, parent INTEGER REFERENCES entries(id), object BLOB, data BLOB NOT NULL, extension BLOB, UNIQUE(root, path));
             CREATE TABLE clocks(root BLOB NOT NULL, path BLOB NOT NULL, stamp BLOB NOT NULL, incarnation BLOB, PRIMARY KEY(root, path));
             CREATE TABLE commits(revision INTEGER PRIMARY KEY, data BLOB NOT NULL, format INTEGER NOT NULL, payload_size INTEGER);
             CREATE TABLE commit_chunks(revision INTEGER NOT NULL REFERENCES commits(revision) ON DELETE CASCADE, ordinal INTEGER NOT NULL, data BLOB NOT NULL, PRIMARY KEY(revision, ordinal)) WITHOUT ROWID;
             CREATE TABLE subtree_scans(root BLOB NOT NULL REFERENCES roots(path), entry INTEGER NOT NULL REFERENCES entries(id) ON DELETE CASCADE, path BLOB NOT NULL, scan BLOB NOT NULL, PRIMARY KEY(root, entry));
             CREATE INDEX files_by_extension ON entries(root, extension, id) WHERE extension IS NOT NULL;",
    )
    .unwrap();
    let root_native = NativePath::new(&root);
    let direct_leaf = root.join("tiny.txt");
    let leaf_native = NativePath::new(&normalized(&direct_leaf).unwrap());
    let zero_bytes = ByteSizes {
        apparent: crate::snapshot::Bytes::Known(0),
        allocated: crate::snapshot::Bytes::Known(0),
    };
    let data_bytes = bincode::serialize(&Data {
        metadata: Metadata {
            kind: EntryKind::Directory,
            object: None,
            links: Some(1),
            bytes: zero_bytes,
            observed: None,
            object_observed: None,
            modified: None,
            created: None,
            direct: Coverage::Complete,
            stale: false,
        },
        rollup: Rollup {
            coverage: Coverage::Complete,
            contribution: Some(zero_bytes),
            counts: Counts {
                files: 1,
                directories: 0,
            },
            newest: None,
            earliest: None,
        },
    })
    .unwrap();
    conn.execute(
        "INSERT INTO roots(path, revision) VALUES (?1, 1)",
        [&root_native.0],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO entries(id, root, path, parent, data) VALUES (1, ?1, ?1, NULL, ?2)",
        rusqlite::params![&root_native.0, &data_bytes],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO entries(id, root, path, parent, data) VALUES (2, ?1, ?2, 1, ?3)",
        rusqlite::params![&root_native.0, &leaf_native.0, &data_bytes],
    )
    .unwrap();
    conn.pragma_update(None, "application_id", APPLICATION_ID)
        .unwrap();
    conn.pragma_update(None, "user_version", 3).unwrap();
    drop(conn);

    let migrated = Index::open(&v3_db).unwrap();
    let found = migrated
        .read()
        .unwrap()
        .by_path(&root, &normalized(&direct_leaf).unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(found.entry.id, EntryId(2));
    assert_eq!(found.entry.path, normalized(&direct_leaf).unwrap());
}
