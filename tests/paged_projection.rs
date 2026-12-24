use std::path::{Path, PathBuf};
use tempfile::TempDir;
use zdirstat::{
    index::{EntryDelta, IndexedEntry, Revision},
    snapshot::{ByteSizes, Bytes, Counts, Coverage, Entry, EntryId, EntryKind, ObjectId},
    tui::paged_projection::PagedProjection,
};

fn indexed(root: &Path, id: u64, parent: Option<u64>) -> IndexedEntry {
    let directory = parent.is_none();
    let path = if directory {
        root.to_owned()
    } else {
        root.join(format!("entry-{id:04}"))
    };
    let bytes = ByteSizes {
        apparent: Bytes::Known(id),
        allocated: Bytes::Known(id),
    };
    IndexedEntry {
        entry: Entry {
            id: EntryId(id),
            parent: parent.map(EntryId),
            path,
            kind: if directory {
                EntryKind::Directory
            } else {
                EntryKind::File
            },
            object: Some(ObjectId {
                volume: 1,
                file: id.into(),
            }),
            observed_bytes: bytes,
            subtree_bytes: bytes,
            descendants: Counts::default(),
            observed_at: None,
            modified_at: None,
            created_at: None,
            coverage: Coverage::Complete,
            stale: false,
        },
        links: Some(1),
        direct_coverage: Coverage::Complete,
        newest_file_mtime: None,
        earliest_file_birth: None,
    }
}
fn setup() -> (TempDir, PathBuf, PagedProjection) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    let page = (2..258).map(|id| indexed(&root, id, Some(1))).collect();
    let projection = PagedProjection::new(
        root.clone(),
        Revision(1),
        EntryId(1),
        page,
        vec![indexed(&root, 1, None)],
    )
    .unwrap();
    (temp, root, projection)
}
fn commit(projection: &mut PagedProjection, revision: u64, root: &Path, deltas: &[EntryDelta]) {
    let mut tx = projection.begin(Revision(revision)).unwrap();
    tx.begin_root(root).unwrap();
    for delta in deltas {
        tx.push(delta).unwrap();
    }
    tx.end_root().unwrap();
    tx.finish().unwrap();
}
fn put(entry: IndexedEntry) -> EntryDelta {
    EntryDelta::Upsert(Box::new(entry))
}

#[test]
fn off_page_insert_delete_move_and_reorder_invalidate_bounded_page() {
    let (_temp, root, mut projection) = setup();
    let mut changed = indexed(&root, 2, Some(1));
    changed.entry.subtree_bytes.apparent = Bytes::Known(9999);
    let mut moved = indexed(&root, 3, Some(1));
    moved.entry.path = root.join("moved");
    commit(
        &mut projection,
        2,
        &root,
        &[
            put(indexed(&root, 301, Some(1))),
            EntryDelta::Remove(EntryId(299)),
            put(changed.clone()),
            put(moved),
        ],
    );
    assert!(projection.page_dirty());
    assert_eq!(projection.entry(EntryId(2)), Some(&changed));
    assert!(
        projection
            .identity_changes()
            .iter()
            .any(|change| change.id == EntryId(3) && change.moved && !change.replaced)
    );
    assert_eq!(projection.revision(), Revision(2));
}

#[test]
fn disappearance_and_replacement_survive_coalesced_frames() {
    let (_temp, root, mut projection) = setup();
    commit(&mut projection, 2, &root, &[EntryDelta::Remove(EntryId(2))]);
    let mut replacement = indexed(&root, 2, Some(1));
    replacement.entry.object = Some(ObjectId {
        volume: 1,
        file: 777,
    });
    commit(&mut projection, 3, &root, &[put(replacement)]);
    let change = projection
        .identity_changes()
        .into_iter()
        .find(|change| change.id == EntryId(2))
        .unwrap();
    assert!(change.disappeared && change.replaced);
    assert!(projection.verified_entry(EntryId(2)).is_none());
    assert!(!projection.acknowledge_identity_changes_at(Revision(2)));
    assert!(
        projection
            .identity_changes()
            .iter()
            .any(|change| change.id == EntryId(2) && change.disappeared && change.replaced)
    );
    assert!(projection.acknowledge_identity_changes_at(Revision(3)));
    assert!(projection.verified_entry(EntryId(2)).is_none());
}

#[test]
fn rejected_streams_roll_back_and_unrelated_roots_do_not_dirty() {
    let (_temp, root, mut projection) = setup();
    assert!(projection.begin(Revision(3)).is_err());
    {
        let mut tx = projection.begin(Revision(2)).unwrap();
        tx.begin_root(&root).unwrap();
        tx.push(&EntryDelta::Remove(EntryId(2))).unwrap();
        assert!(tx.push(&EntryDelta::Remove(EntryId(2))).is_err());
        assert!(tx.finish().is_err());
    }
    assert_eq!(projection.revision(), Revision(1));
    assert!(!projection.page_dirty());
    assert!(projection.entry(EntryId(2)).is_some());
    let other = root.with_file_name("other");
    commit(
        &mut projection,
        2,
        &other,
        &[put(indexed(&other, 300, Some(1)))],
    );
    assert_eq!(projection.revision(), Revision(2));
    assert!(!projection.page_dirty());
    {
        let mut tx = projection.begin(Revision(3)).unwrap();
        tx.begin_root(&root).unwrap();
        assert!(tx.push(&put(indexed(&other, 300, Some(1)))).is_err());
    }
    assert_eq!(projection.revision(), Revision(2));
}

#[test]
fn aborted_revision_can_replay_after_interest_change() {
    let (_temp, root, mut projection) = setup();
    {
        let mut tx = projection.begin(Revision(2)).unwrap();
        tx.begin_root(&root).unwrap();
        tx.push(&EntryDelta::Remove(EntryId(2))).unwrap();
        // Dropping an incomplete transaction is the host's cancellation path.
    }
    assert_eq!(projection.revision(), Revision(1));
    assert!(projection.entry(EntryId(2)).is_some());
    let newly_focused = indexed(&root, 299, Some(1));
    let page = (2..258).map(|id| indexed(&root, id, Some(1))).collect();
    let mut replacement = PagedProjection::new(
        root.clone(),
        Revision(1),
        EntryId(1),
        page,
        vec![indexed(&root, 1, None), newly_focused],
    )
    .unwrap();
    commit(
        &mut replacement,
        2,
        &root,
        &[
            EntryDelta::Remove(EntryId(2)),
            EntryDelta::Remove(EntryId(299)),
        ],
    );
    assert!(
        replacement
            .identity_changes()
            .iter()
            .any(|change| change.id == EntryId(299) && change.disappeared)
    );
}

#[test]
fn large_revision_is_streamed_and_rolls_back_on_invalid_end() {
    let (_temp, root, mut projection) = setup();
    let start = std::time::Instant::now();
    let mut tx = projection.begin(Revision(2)).unwrap();
    tx.begin_root(&root).unwrap();
    for id in 300..10_300 {
        tx.push(&put(indexed(&root, id, Some(1)))).unwrap();
    }
    tx.end_root().unwrap();
    tx.finish().unwrap();
    eprintln!("10,000 streamed events staged in {:?}", start.elapsed());
    assert!(projection.page_dirty());
    assert_eq!(projection.revision(), Revision(2));
    let mut tx = projection.begin(Revision(3)).unwrap();
    tx.begin_root(&root).unwrap();
    tx.push(&EntryDelta::Remove(EntryId(2))).unwrap();
    assert!(tx.finish().is_err());
    assert!(projection.entry(EntryId(2)).is_some());
    assert_eq!(projection.revision(), Revision(2));
}

#[test]
fn metadata_only_commit_requires_refresh_and_abort_is_atomic() {
    use std::{io::ErrorKind, time::UNIX_EPOCH};
    use zdirstat::{
        index::{CompletedScan, CompletedSubtreeScan, RootDelta},
        snapshot::{ScanIssue, SnapshotTimes},
    };
    let (_temp, root, mut projection) = setup();
    let scan = CompletedScan {
        times: SnapshotTimes {
            started_at: UNIX_EPOCH,
            finished_at: UNIX_EPOCH,
            reference_at: UNIX_EPOCH,
        },
        issues: vec![ScanIssue {
            path: root.join("blocked"),
            kind: ErrorKind::PermissionDenied,
            message: "unreadable".into(),
        }],
    };
    let delta = RootDelta {
        root: root.clone(),
        entries: vec![],
        reference_at: UNIX_EPOCH,
        completed_scan: Some(scan.clone()),
        subtree_scans: vec![CompletedSubtreeScan {
            entry: EntryId(1),
            path: root.clone(),
            scan,
        }],
    };
    {
        let mut transaction = projection.begin(Revision(2)).unwrap();
        transaction.begin_root(&delta.root).unwrap();
        transaction.end_root().unwrap();
        // Aborted metadata must not leak into the committed projection.
    }
    assert!(!projection.metadata_dirty());
    assert!(!projection.page_dirty());
    commit(&mut projection, 2, &delta.root, &delta.entries);
    assert_eq!(projection.revision(), Revision(2));
    assert!(projection.metadata_dirty());
    assert!(projection.page_dirty());
    assert!(projection.identity_changes().is_empty());
    let (_temp, root, mut unrelated) = setup();
    let other = root.with_file_name("other");
    commit(&mut unrelated, 2, &other, &[]);
    assert_eq!(unrelated.revision(), Revision(2));
    assert!(!unrelated.metadata_dirty());
    assert!(!unrelated.page_dirty());
}

#[test]
fn actual_writer_move_and_replacement_commits_feed_the_reducer() {
    use std::{
        collections::HashSet,
        time::{Duration, UNIX_EPOCH},
    };
    use zdirstat::{
        index::{Change, Index, Update},
        scan::Observation,
    };
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("real-root");
    std::fs::create_dir(&root).unwrap();
    let index = Index::open(temp.path().join("real-index.sqlite")).unwrap();
    let observation = |path: PathBuf, kind: EntryKind, object: u128, at: u64| Change::Put {
        observation: Observation {
            path,
            kind,
            object: Some(ObjectId {
                volume: 1,
                file: object,
            }),
            links: Some(1),
            bytes: ByteSizes {
                apparent: Bytes::Known(4),
                allocated: Bytes::Known(4),
            },
            observed_at: UNIX_EPOCH + Duration::from_secs(at),
            modified_at: None,
            created_at: None,
        },
        coverage: Coverage::Complete,
    };
    let seed = index
        .commit(&[Update::changes(
            root.clone(),
            Revision(0),
            vec![
                observation(root.clone(), EntryKind::Directory, 1, 1),
                observation(root.join("a"), EntryKind::File, 2, 2),
                observation(root.join("b"), EntryKind::File, 3, 3),
            ],
        )])
        .unwrap()
        .unwrap();
    let reader = index.read().unwrap();
    let root_entry = reader.by_path(&root, &root).unwrap().unwrap();
    let a = reader.by_path(&root, &root.join("a")).unwrap().unwrap();
    let b = reader.by_path(&root, &root.join("b")).unwrap().unwrap();
    drop(reader);
    let mut projection = PagedProjection::new(
        root.clone(),
        seed.revision,
        root_entry.entry.id,
        vec![a.clone(), b.clone()],
        vec![root_entry],
    )
    .unwrap();
    let moved = index
        .commit(&[Update::changes(
            root.clone(),
            seed.revision,
            vec![Change::Move {
                from: root.join("a"),
                to: root.join("b"),
                at: UNIX_EPOCH + Duration::from_secs(10),
            }],
        )])
        .unwrap()
        .unwrap();
    let mut tx = projection.begin(moved.revision).unwrap();
    for changes in &moved.roots {
        tx.begin_root(&changes.root).unwrap();
        let mut seen = HashSet::new();
        for change in &changes.entries {
            let id = match change {
                EntryDelta::Remove(id) => *id,
                EntryDelta::Upsert(item) => item.entry.id,
            };
            assert!(
                seen.insert(id),
                "writer emitted repeated entry ID in a root"
            );
            tx.push(change).unwrap();
        }
        tx.end_root().unwrap();
    }
    tx.finish().unwrap();
    assert!(
        projection
            .identity_changes()
            .iter()
            .any(|change| change.id == a.entry.id && change.moved)
    );
    assert!(
        projection
            .identity_changes()
            .iter()
            .any(|change| change.id == b.entry.id && change.disappeared)
    );
    assert!(projection.verified_entry(b.entry.id).is_none());
}

#[test]
fn duplicate_root_rolls_back_without_creating_a_file() {
    let (temp, root, mut projection) = setup();
    commit(&mut projection, 2, &root, &[EntryDelta::Remove(EntryId(2))]);
    {
        let mut transaction = projection.begin(Revision(3)).unwrap();
        transaction.begin_root(&root).unwrap();
        transaction.end_root().unwrap();
        assert!(transaction.begin_root(&root).is_err());
        assert!(transaction.finish().is_err());
    }
    assert_eq!(projection.revision(), Revision(2));
    assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0);
    commit(&mut projection, 3, &root, &[]);
    assert_eq!(projection.revision(), Revision(3));
}

#[test]
fn revision_entry_ids_are_deduplicated_per_root() {
    let (_temp, root, mut projection) = setup();
    let other = root.with_file_name("other");
    let mut transaction = projection.begin(Revision(2)).unwrap();
    transaction.begin_root(&root).unwrap();
    transaction.push(&EntryDelta::Remove(EntryId(2))).unwrap();
    transaction.end_root().unwrap();
    transaction.begin_root(&other).unwrap();
    transaction.push(&EntryDelta::Remove(EntryId(2))).unwrap();
    transaction.end_root().unwrap();
    transaction.finish().unwrap();
    assert_eq!(projection.revision(), Revision(2));
    assert!(projection.entry(EntryId(2)).is_none());
}

#[test]
fn changed_interest_during_staging_aborts_and_replays_from_displayed_revision() {
    use zdirstat::tui::paged_interest::InterestFence;
    let (_temp, root, mut projection) = setup();
    let fence = InterestFence::default();
    let token = fence.token();
    {
        let mut tx = projection.begin(Revision(2)).unwrap();
        tx.begin_root(&root).unwrap();
        tx.push(&EntryDelta::Remove(EntryId(299))).unwrap();
        fence.advance().unwrap(); // terminal moved focus while the worker staged
        assert!(!fence.current(token));
        // Drop rather than publish/ACK the obsolete revision.
    }
    assert_eq!(projection.revision(), Revision(1));
    let interest = indexed(&root, 299, Some(1));
    projection
        .replace_interests(Revision(1), vec![interest])
        .unwrap();
    let new_token = fence.token();
    commit(
        &mut projection,
        2,
        &root,
        &[EntryDelta::Remove(EntryId(299))],
    );
    assert!(fence.current(new_token));
    assert!(
        projection
            .identity_changes()
            .iter()
            .any(|change| change.id == EntryId(299) && change.disappeared)
    );
    projection.replace_interests(Revision(2), vec![]).unwrap();
    assert!(
        projection.tracks(EntryId(299)),
        "pending transitions must survive interest removal"
    );
}

#[test]
fn interest_update_rejects_stale_conflicting_and_oversized_evidence_atomically() {
    use zdirstat::tui::paged_projection::MAX_TRACKED;
    let (_temp, root, mut projection) = setup();
    let entry = indexed(&root, 299, Some(1));
    assert!(
        projection
            .replace_interests(Revision(2), vec![entry.clone()])
            .is_err()
    );
    assert!(!projection.tracks(entry.entry.id));
    projection
        .replace_interests(Revision(1), vec![entry.clone()])
        .unwrap();
    let mut mismatch = entry.clone();
    mismatch.entry.object = Some(ObjectId {
        volume: 1,
        file: 42,
    });
    assert!(
        projection
            .replace_interests(Revision(1), vec![mismatch])
            .is_err()
    );
    assert_eq!(projection.entry(entry.entry.id), Some(&entry));
    let many = (1000..1000 + MAX_TRACKED as u64)
        .map(|id| indexed(&root, id, Some(1)))
        .collect();
    assert!(projection.replace_interests(Revision(1), many).is_err());
    assert!(projection.tracks(entry.entry.id));
}

#[test]
fn unrelated_root_updates_do_not_consume_current_root_interest() {
    let (_temp, root, mut projection) = setup();
    let target = indexed(&root, 299, Some(1));
    projection
        .replace_interests(Revision(1), vec![target.clone()])
        .unwrap();
    let other = root.with_file_name("other-root");
    commit(
        &mut projection,
        2,
        &other,
        &[EntryDelta::Remove(target.entry.id)],
    );
    assert_eq!(projection.entry(target.entry.id), Some(&target));
    assert!(projection.identity_changes().is_empty());
    commit(
        &mut projection,
        3,
        &root,
        &[EntryDelta::Remove(target.entry.id)],
    );
    assert!(
        projection
            .identity_changes()
            .iter()
            .any(|change| change.id == target.entry.id && change.disappeared)
    );
}

#[test]
fn identity_only_interests_never_invent_indexed_metadata() {
    let (_temp, root, mut projection) = setup();
    let external = indexed(&root, 299, Some(1));
    projection
        .replace_identity_interests(Revision(1), vec![external.entry.clone()])
        .unwrap();
    assert!(projection.tracks(external.entry.id));
    assert!(projection.entry(external.entry.id).is_none());
    commit(
        &mut projection,
        2,
        &root,
        &[EntryDelta::Remove(external.entry.id)],
    );
    assert!(
        projection
            .identity_changes()
            .iter()
            .any(|change| change.id == external.entry.id && change.disappeared)
    );
}

#[test]
fn pinned_full_evidence_can_enrich_identity_only_interest() {
    let (_temp, root, mut projection) = setup();
    let external = indexed(&root, 299, Some(1));
    projection
        .replace_identity_interests(Revision(1), vec![external.entry.clone()])
        .unwrap();
    projection
        .replace_interests(Revision(1), vec![external.clone()])
        .unwrap();
    assert_eq!(projection.entry(external.entry.id), Some(&external));
}

#[tokio::test]
async fn terminal_interest_change_aborts_staged_revision_before_commit() {
    use std::path::PathBuf;
    use zdirstat::tui::paged_interest::{InterestFence, StagedRevision, stage_channel};
    let (_temp, root, mut projection) = setup();
    let fence = InterestFence::default();
    let proposal = StagedRevision {
        source: PathBuf::from(&root),
        displayed: Revision(1),
        revision: Revision(2),
        token: fence.token(),
    };
    let (sender, _receiver) = stage_channel();
    let worker_fence = fence.clone();
    let worker_root = root.clone();
    let staged = async {
        let mut transaction = projection.begin(Revision(2)).unwrap();
        transaction.begin_root(&worker_root).unwrap();
        transaction.push(&EntryDelta::Remove(EntryId(299))).unwrap();
        transaction.end_root().unwrap();
        if sender.approve(proposal, &worker_fence).await {
            transaction.finish().unwrap();
            true
        } else {
            false
        }
    };
    let terminal = async {
        tokio::task::yield_now().await;
        fence.advance().unwrap();
    };
    let (committed, ()) = tokio::join!(staged, terminal);
    assert!(!committed);
    assert_eq!(projection.revision(), Revision(1));
    projection
        .replace_identity_interests(Revision(1), vec![indexed(&root, 299, Some(1)).entry])
        .unwrap();
    commit(
        &mut projection,
        2,
        &root,
        &[EntryDelta::Remove(EntryId(299))],
    );
    assert!(
        projection
            .identity_changes()
            .iter()
            .any(|change| change.id == EntryId(299) && change.disappeared)
    );
}
