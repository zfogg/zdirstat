use std::{fs, ops::ControlFlow};
use zdirstat::{
    index::{
        Change, Index, Revision, Update,
        selection::{InventoryError, SelectionMark, SelectionStage},
    },
    snapshot::Bytes,
};

fn commit_file_observation(
    index: &Index,
    root: &std::path::Path,
    path: &std::path::Path,
) -> zdirstat::index::Commit {
    use zdirstat::{
        scan::{NativeSnapshotProvider, ScanEvent},
        snapshot::Coverage,
    };
    let mut found = None;
    NativeSnapshotProvider
        .scan(root, None, |event| {
            if let ScanEvent::Observed(observation) = event
                && observation.path == path
            {
                found = Some(observation.clone());
            }
            ControlFlow::Continue(())
        })
        .unwrap();
    let revision = index.read().unwrap().watermark();
    index
        .commit(&[Update::changes(
            root.to_path_buf(),
            revision,
            vec![Change::Put {
                observation: found.expect("fixture file was observed"),
                coverage: Coverage::Complete,
            }],
        )])
        .unwrap()
        .unwrap()
}

#[test]
fn frozen_inventory_comparison_is_bounded_and_rejects_selected_changes() {
    use std::path::Path;
    use zdirstat::{
        api::SemanticReplayPage,
        cleanup::{FrozenRevisionReplay, IndexedEvidence},
        index::{Commit, EntryDelta, SemanticEvent, SemanticSubtree},
        snapshot::{EntryId, EntryKind},
    };

    fn replay_pages(commit: &Commit) -> [SemanticReplayPage; 2] {
        assert_eq!(commit.roots.len(), 1);
        let root = &commit.roots[0];
        let mut events = vec![SemanticEvent::Root {
            path: root.root.clone(),
        }];
        events.extend(root.entries.iter().cloned().map(SemanticEvent::Entry));
        events.push(SemanticEvent::Reference {
            time: root.reference_at,
        });
        if let Some(scan) = &root.completed_scan {
            events.push(SemanticEvent::ScanBegin {
                subtree: None,
                times: scan.times,
            });
            events.extend(scan.issues.iter().cloned().map(SemanticEvent::ScanIssue));
            events.push(SemanticEvent::ScanEnd);
        }
        for scan in &root.subtree_scans {
            events.push(SemanticEvent::ScanBegin {
                subtree: Some(SemanticSubtree {
                    entry: scan.entry,
                    path: scan.path.clone(),
                }),
                times: scan.scan.times,
            });
            events.extend(
                scan.scan
                    .issues
                    .iter()
                    .cloned()
                    .map(SemanticEvent::ScanIssue),
            );
            events.push(SemanticEvent::ScanEnd);
        }
        events.push(SemanticEvent::RootEnd);
        events.push(SemanticEvent::End);
        let rest = events.split_off(events.len() / 2);
        [
            SemanticReplayPage {
                revision: commit.revision,
                ordinal: 0,
                events,
                next: Some("next-page".into()),
            },
            SemanticReplayPage {
                revision: commit.revision,
                ordinal: 1,
                events: rest,
                next: None,
            },
        ]
    }

    fn capture(
        index: &Index,
        directory: &Path,
        root: &Path,
        marks: &[SelectionMark],
        changed_identity: Option<&Path>,
    ) -> IndexedEvidence {
        let read = index.read().unwrap();
        let identity = read.by_path(root, root).unwrap().unwrap().entry.object;
        let mut stage =
            SelectionStage::new(directory, root.to_path_buf(), identity, read.watermark()).unwrap();
        stage.append(0, marks).unwrap();
        let summary = stage.resolve(&read).unwrap();
        let mut evidence = IndexedEvidence::new(directory, &summary).unwrap();
        assert!(evidence.has_matching_frozen_inventory(&evidence).is_err());
        evidence
            .append_marks(0, &stage.page(&read, 0, 512).unwrap())
            .unwrap();
        let mut cursor = None;
        let mut changed = false;
        loop {
            let mut page = stage.inventory(&read, cursor, 64).unwrap();
            for entry in &mut page.entries {
                if changed_identity == Some(entry.indexed.entry.path.as_path()) {
                    entry.indexed.entry.object.as_mut().unwrap().file ^= 1;
                    changed = true;
                }
            }
            evidence.append_inventory(cursor, &page).unwrap();
            if page.complete {
                break;
            }
            cursor = page.next;
        }
        assert_eq!(changed, changed_identity.is_some());
        evidence
    }

    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap().join("disk");
    let folder = root.join("folder");
    let other = root.join("other");
    fs::create_dir_all(&folder).unwrap();
    fs::create_dir_all(&other).unwrap();
    fs::write(folder.join("original.aaa"), b"original").unwrap();
    for number in 0..513 {
        fs::write(folder.join(format!("member-{number:03}.aaa")), b"member").unwrap();
    }
    fs::write(other.join("selected.bbb"), b"selected").unwrap();
    let index = Index::open(temp.path().join("frozen-index.sqlite")).unwrap();
    let refresh = || {
        let update = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        index.commit(&[update]).unwrap().unwrap()
    };
    refresh();
    let read = index.read().unwrap();
    let marks: Vec<_> = [folder.clone(), other.join("selected.bbb")]
        .into_iter()
        .map(|path| {
            let entry = read.by_path(&root, &path).unwrap().unwrap().entry;
            SelectionMark {
                path,
                object: entry.object,
                kind: entry.kind,
                created: entry.created_at,
            }
        })
        .collect();
    drop(read);
    let original = capture(&index, temp.path(), &root, &marks, None);
    assert_eq!(
        FrozenRevisionReplay::new(temp.path(), &original, &|| true)
            .err()
            .unwrap()
            .kind(),
        std::io::ErrorKind::Interrupted
    );
    let mut replay = FrozenRevisionReplay::new(temp.path(), &original, &|| false).unwrap();
    let mut gap = FrozenRevisionReplay::new(temp.path(), &original, &|| false).unwrap();

    fs::write(other.join("late.aaa"), b"late outside").unwrap();
    let unrelated_commit = commit_file_observation(&index, &root, &other.join("late.aaa"));
    let unrelated = capture(&index, temp.path(), &root, &marks, None);
    assert!(original.has_matching_frozen_inventory(&unrelated).unwrap());
    assert!(!unrelated.has_matching_frozen_inventory(&original).unwrap());
    let polls = std::cell::Cell::new(0);
    let interrupted = original
        .has_matching_frozen_inventory_cancellable(&unrelated, &|| {
            let next = polls.get() + 1;
            polls.set(next);
            next == 30
        })
        .unwrap_err();
    assert_eq!(interrupted.kind(), std::io::ErrorKind::Interrupted);
    assert_eq!(polls.get(), 30);
    let [first_page, second_page] = replay_pages(&unrelated_commit);
    let mut skipped = first_page.clone();
    skipped.revision = Revision(skipped.revision.0 + 1);
    assert!(gap.apply_page(None, skipped, &|| false).is_err());
    assert!(gap.revision().is_none());
    assert!(gap.apply_page(None, first_page.clone(), &|| false).is_err());
    let mut disconnected = FrozenRevisionReplay::new(temp.path(), &original, &|| false).unwrap();
    disconnected.invalidate();
    assert!(disconnected.revision().is_none());
    assert!(
        disconnected
            .apply_page(None, first_page.clone(), &|| false)
            .is_err()
    );

    let mut removal = FrozenRevisionReplay::new(temp.path(), &original, &|| false).unwrap();
    let removal_page = SemanticReplayPage {
        revision: unrelated_commit.revision,
        ordinal: 0,
        next: None,
        events: vec![
            SemanticEvent::Root { path: root.clone() },
            SemanticEvent::Entry(EntryDelta::Remove(EntryId(u64::MAX))),
            SemanticEvent::Reference {
                time: std::time::SystemTime::now(),
            },
            SemanticEvent::RootEnd,
            SemanticEvent::End,
        ],
    };
    assert_eq!(
        removal
            .apply_page(None, removal_page, &|| false)
            .unwrap_err()
            .to_string(),
        "frozen replay contains a removal"
    );
    assert!(removal.revision().is_none());
    assert!(!replay.apply_page(None, first_page, &|| false).unwrap());
    assert!(replay.revision().is_none());
    assert!(
        replay
            .apply_page(Some("next-page"), second_page, &|| false)
            .unwrap()
    );
    assert_eq!(replay.revision(), Some(unrelated_commit.revision));

    let mut wrong_cursor = FrozenRevisionReplay::new(temp.path(), &original, &|| false).unwrap();
    let [first_page, second_page] = replay_pages(&unrelated_commit);
    assert!(
        !wrong_cursor
            .apply_page(None, first_page, &|| false)
            .unwrap()
    );
    assert!(
        wrong_cursor
            .apply_page(None, second_page, &|| false)
            .is_err()
    );
    assert!(wrong_cursor.revision().is_none());

    let mut cancelled = FrozenRevisionReplay::new(temp.path(), &original, &|| false).unwrap();
    let [first_page, second_page] = replay_pages(&unrelated_commit);
    assert!(!cancelled.apply_page(None, first_page, &|| false).unwrap());
    assert_eq!(
        cancelled
            .apply_page(Some("next-page"), second_page, &|| true)
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::Interrupted
    );
    assert!(cancelled.revision().is_none());

    let mut hardlink = FrozenRevisionReplay::new(temp.path(), &original, &|| false).unwrap();
    let [first_page, second_page] = replay_pages(&unrelated_commit);
    assert!(!hardlink.apply_page(None, first_page, &|| false).unwrap());
    assert!(
        hardlink
            .apply_page(Some("next-page"), second_page, &|| false)
            .unwrap()
    );
    let mut linked = original
        .inventory_page(None, 128)
        .unwrap()
        .into_iter()
        .find(|item| item.indexed.entry.kind == EntryKind::File)
        .unwrap()
        .indexed;
    let read = index.read().unwrap();
    linked.entry.id = EntryId(u64::MAX);
    linked.entry.parent = Some(read.by_path(&root, &other).unwrap().unwrap().entry.id);
    linked.entry.path = other.join("additional-hardlink.aaa");
    drop(read);
    let hardlink_page = SemanticReplayPage {
        revision: Revision(unrelated_commit.revision.0 + 1),
        ordinal: 0,
        next: None,
        events: vec![
            SemanticEvent::Root { path: root.clone() },
            SemanticEvent::Entry(EntryDelta::Upsert(Box::new(linked))),
            SemanticEvent::Reference {
                time: std::time::SystemTime::now(),
            },
            SemanticEvent::RootEnd,
            SemanticEvent::End,
        ],
    };
    assert_eq!(
        hardlink
            .apply_page(None, hardlink_page, &|| false)
            .unwrap_err()
            .to_string(),
        "frozen object gained another path"
    );
    assert!(hardlink.revision().is_none());

    let mut selected_update = FrozenRevisionReplay::new(temp.path(), &original, &|| false).unwrap();
    let [first_page, second_page] = replay_pages(&unrelated_commit);
    assert!(
        !selected_update
            .apply_page(None, first_page, &|| false)
            .unwrap()
    );
    assert!(
        selected_update
            .apply_page(Some("next-page"), second_page, &|| false)
            .unwrap()
    );
    let unchanged_selected = original
        .inventory_page(None, 128)
        .unwrap()
        .into_iter()
        .find(|item| item.indexed.entry.kind == EntryKind::File)
        .unwrap()
        .indexed;
    let selected_page = SemanticReplayPage {
        revision: Revision(unrelated_commit.revision.0 + 1),
        ordinal: 0,
        next: None,
        events: vec![
            SemanticEvent::Root { path: root.clone() },
            SemanticEvent::Entry(EntryDelta::Upsert(Box::new(unchanged_selected))),
            SemanticEvent::Reference {
                time: std::time::SystemTime::now(),
            },
            SemanticEvent::RootEnd,
            SemanticEvent::End,
        ],
    };
    assert_eq!(
        selected_update
            .apply_page(None, selected_page, &|| false)
            .unwrap_err()
            .to_string(),
        "frozen selected member was updated"
    );
    assert!(selected_update.revision().is_none());

    let mut wrong_parent = FrozenRevisionReplay::new(temp.path(), &original, &|| false).unwrap();
    let [first_page, second_page] = replay_pages(&unrelated_commit);
    assert!(
        !wrong_parent
            .apply_page(None, first_page, &|| false)
            .unwrap()
    );
    assert!(
        wrong_parent
            .apply_page(Some("next-page"), second_page, &|| false)
            .unwrap()
    );
    let mut forged = original
        .inventory_page(None, 128)
        .unwrap()
        .into_iter()
        .find(|item| item.indexed.entry.kind == EntryKind::File)
        .unwrap()
        .indexed;
    let read = index.read().unwrap();
    forged.entry.id = EntryId(u64::MAX - 1);
    forged.entry.parent = Some(read.by_path(&root, &folder).unwrap().unwrap().entry.id);
    forged.entry.path = other.join("wrong-parent.aaa");
    drop(read);
    let forged_page = SemanticReplayPage {
        revision: Revision(unrelated_commit.revision.0 + 1),
        ordinal: 0,
        next: None,
        events: vec![
            SemanticEvent::Root { path: root.clone() },
            SemanticEvent::Entry(EntryDelta::Upsert(Box::new(forged))),
            SemanticEvent::Reference {
                time: std::time::SystemTime::now(),
            },
            SemanticEvent::RootEnd,
            SemanticEvent::End,
        ],
    };
    assert_eq!(
        wrong_parent
            .apply_page(None, forged_page, &|| false)
            .unwrap_err()
            .to_string(),
        "frozen parent or selected directory changed"
    );
    assert!(wrong_parent.revision().is_none());
    let different_identity = capture(
        &index,
        temp.path(),
        &root,
        &marks,
        Some(&folder.join("original.aaa")),
    );
    assert!(
        !original
            .has_matching_frozen_inventory(&different_identity)
            .unwrap()
    );

    fs::write(folder.join("late.aaa"), b"late inside").unwrap();
    let inside_commit = commit_file_observation(&index, &root, &folder.join("late.aaa"));
    let [first_page, second_page] = replay_pages(&inside_commit);
    let rejected = match replay.apply_page(None, first_page, &|| false) {
        Ok(false) => replay.apply_page(Some("next-page"), second_page, &|| false),
        other => other,
    };
    assert!(rejected.is_err());
    assert!(replay.revision().is_none());
    let changed_folder = capture(&index, temp.path(), &root, &marks, None);
    assert!(
        !original
            .has_matching_frozen_inventory(&changed_folder)
            .unwrap()
    );

    fs::remove_file(folder.join("late.aaa")).unwrap();
    refresh();
    let before_rescan = capture(&index, temp.path(), &root, &marks, None);
    let mut full_rescan =
        FrozenRevisionReplay::new(temp.path(), &before_rescan, &|| false).unwrap();
    let rescan = refresh();
    let [first_page, second_page] = replay_pages(&rescan);
    let rejected = match full_rescan.apply_page(None, first_page, &|| false) {
        Ok(false) => full_rescan.apply_page(Some("next-page"), second_page, &|| false),
        other => other,
    };
    assert!(
        rejected.is_err(),
        "selected-member upserts must not be assumed harmless"
    );
    assert!(full_rescan.revision().is_none());
    let before_replacement = capture(&index, temp.path(), &root, &marks, None);
    fs::rename(folder.join("original.aaa"), temp.path().join("saved.aaa")).unwrap();
    fs::write(folder.join("original.aaa"), b"replaced").unwrap();
    refresh();
    let replaced = capture(&index, temp.path(), &root, &marks, None);
    assert!(
        !before_replacement
            .has_matching_frozen_inventory(&replaced)
            .unwrap()
    );
}

#[tokio::test]
async fn frozen_replay_checks_real_api_pages_without_authorizing_cleanup() {
    use std::{
        path::{Path, PathBuf},
        sync::Arc,
    };
    use zdirstat::{
        api::{Api, Client, ListenerConfig, Refresh, RefreshReply, SemanticReplayRequest},
        cleanup::{FrozenRevisionReplay, IndexedEvidence},
    };

    struct FixtureRefresh(PathBuf);
    impl Refresh for FixtureRefresh {
        fn roots(&self) -> Vec<PathBuf> {
            vec![self.0.clone()]
        }
        fn request(&self, _: &Path) -> RefreshReply {
            RefreshReply::Fresh
        }
    }

    async fn replay(
        client: &Client,
        proof: &mut FrozenRevisionReplay,
        revision: Revision,
    ) -> std::io::Result<()> {
        let mut ordinal = 0;
        let mut cursor = None;
        loop {
            let page = client
                .semantic_replay_v2(&SemanticReplayRequest {
                    revision,
                    ordinal,
                    cursor: cursor.clone(),
                })
                .await
                .map_err(std::io::Error::other)?;
            let next = page.next.clone();
            let complete = proof.apply_page(cursor.as_deref(), page, &|| false)?;
            match next {
                Some(next) if !complete => {
                    cursor = Some(next);
                    ordinal += 1;
                }
                None if complete => return Ok(()),
                _ => return Err(std::io::Error::other("inconsistent replay completion")),
            }
        }
    }

    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path())
        .unwrap()
        .join("live-replay-root");
    let folder = root.join("selected");
    let other = root.join("other");
    fs::create_dir_all(&folder).unwrap();
    fs::create_dir_all(&other).unwrap();
    fs::write(folder.join("original.aaa"), b"original").unwrap();
    fs::write(other.join("selected.bbb"), b"selected").unwrap();
    let index = Index::open(temp.path().join("live-replay-index.sqlite")).unwrap();
    let refresh = || {
        index
            .commit(&[index.scan(&root, |_| ControlFlow::Continue(())).unwrap()])
            .unwrap()
            .unwrap()
    };
    refresh();
    let read = index.read().unwrap();
    let root_identity = read.by_path(&root, &root).unwrap().unwrap().entry.object;
    let marks: Vec<_> = [folder.clone(), other.join("selected.bbb")]
        .into_iter()
        .map(|path| {
            let entry = read.by_path(&root, &path).unwrap().unwrap().entry;
            SelectionMark {
                path,
                object: entry.object,
                kind: entry.kind,
                created: entry.created_at,
            }
        })
        .collect();
    let mut stage =
        SelectionStage::new(temp.path(), root.clone(), root_identity, read.watermark()).unwrap();
    stage.append(0, &marks).unwrap();
    let summary = stage.resolve(&read).unwrap();
    let mut evidence = IndexedEvidence::new(temp.path(), &summary).unwrap();
    evidence
        .append_marks(0, &stage.page(&read, 0, 512).unwrap())
        .unwrap();
    let mut cursor = None;
    loop {
        let page = stage.inventory(&read, cursor, 2).unwrap();
        evidence.append_inventory(cursor, &page).unwrap();
        if page.complete {
            break;
        }
        cursor = page.next;
    }
    drop(read);
    let mut proof = FrozenRevisionReplay::new(temp.path(), &evidence, &|| false).unwrap();
    let api = Api::new(index.clone(), Arc::new(FixtureRefresh(root.clone()))).unwrap();
    let bound = ListenerConfig {
        port: 0,
        ..Default::default()
    }
    .bind(api)
    .await
    .unwrap();
    let client = Client::new(&format!("http://{}", bound.addresses()[0]), None, None).unwrap();
    let server = tokio::spawn(bound.serve(std::future::pending()));

    fs::write(other.join("late.aaa"), b"late outside").unwrap();
    let unrelated = commit_file_observation(&index, &root, &other.join("late.aaa"));
    replay(&client, &mut proof, unrelated.revision)
        .await
        .unwrap();
    assert_eq!(proof.revision(), Some(unrelated.revision));

    fs::write(folder.join("late.aaa"), b"late inside").unwrap();
    let inside = commit_file_observation(&index, &root, &folder.join("late.aaa"));
    assert!(replay(&client, &mut proof, inside.revision).await.is_err());
    assert!(proof.revision().is_none());
    assert!(folder.join("original.aaa").is_file());
    assert!(folder.join("late.aaa").is_file());
    server.abort();
}

#[test]
fn staged_selection_deduplicates_ancestors_and_blocks_changed_identities() {
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap().join("root");
    let dir = root.join("directory");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("a"), b"12345").unwrap();
    fs::hard_link(dir.join("a"), dir.join("b")).unwrap();
    let index = Index::open(temp.path().join("index.sqlite")).unwrap();
    let observe = || index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
    index.commit(&[observe()]).unwrap();
    let read = index.read().unwrap();
    let root_identity = read.by_path(&root, &root).unwrap().unwrap().entry.object;
    let mk = |path: &std::path::Path| {
        let entry = read.by_path(&root, path).unwrap().unwrap().entry;
        SelectionMark {
            path: path.into(),
            object: entry.object,
            kind: entry.kind,
            created: entry.created_at,
        }
    };
    let directory = mk(&dir);
    let child = mk(&dir.join("a"));
    let mut stage =
        SelectionStage::new(temp.path(), root.clone(), root_identity, Revision(1)).unwrap();
    stage.append(0, std::slice::from_ref(&child)).unwrap();
    stage.append(1, std::slice::from_ref(&directory)).unwrap();
    assert!(stage.append(0, std::slice::from_ref(&child)).is_err());
    assert!(stage.append(2, std::slice::from_ref(&child)).is_err());
    assert_eq!(stage.count(), 2);
    assert!(stage.resolve_page(&read, 0, 1, &|| true).is_err());
    let progress = stage.resolve_page(&read, 0, 1, &|| false).unwrap();
    assert!(progress.result.is_none());
    assert_eq!(progress.next, Some(1));
    assert_eq!(
        stage.resolve_page(&read, 0, 1, &|| false).unwrap().next,
        Some(1)
    );
    assert!(stage.append(2, std::slice::from_ref(&child)).is_err());
    let summary = stage.resolve(&read).unwrap();
    assert!(summary.identities_resolved);
    assert_eq!(summary.sizes.apparent, Bytes::Known(5));
    assert!(matches!(
        stage.inventory_with(&read, None, 2, &|| true),
        Err(InventoryError::Cancelled)
    ));
    let first_inventory = stage.inventory(&read, None, 2).unwrap();
    assert_eq!(first_inventory.entries.len(), 2);
    assert!(!first_inventory.complete);
    let replay = stage.inventory(&read, None, 2).unwrap();
    assert_eq!(first_inventory.next, replay.next);
    let last_inventory = stage.inventory(&read, first_inventory.next, 2).unwrap();
    assert!(last_inventory.complete);
    let members: Vec<_> = first_inventory
        .entries
        .iter()
        .chain(last_inventory.entries.iter())
        .collect();
    assert_eq!(members.len(), 3);
    let owner = read.by_path(&root, &dir).unwrap().unwrap().entry.id;
    assert!(members.iter().all(|member| member.owner == owner));
    let mut linked =
        SelectionStage::new(temp.path(), root.clone(), root_identity, Revision(1)).unwrap();
    linked
        .append(0, &[child.clone(), mk(&dir.join("b"))])
        .unwrap();
    let linked_summary = linked.resolve(&read).unwrap();
    assert_eq!(linked_summary.sizes.apparent, Bytes::Known(5));
    assert_eq!(linked_summary.files, 2);
    let mut invalid = child;
    invalid.object = None;
    let mut bad =
        SelectionStage::new(temp.path(), root.clone(), root_identity, Revision(1)).unwrap();
    bad.append(0, &[directory, invalid]).unwrap();
    let summary = bad.resolve(&read).unwrap();
    assert!(!summary.identities_resolved);
    assert_eq!(summary.unresolved, 1);
    assert_eq!(summary.sizes.apparent, Bytes::Partial(5));
    drop(read);
    fs::write(root.join("new"), b"changed").unwrap();
    index.commit(&[observe()]).unwrap();
    assert!(stage.resolve(&index.read().unwrap()).is_err());
    index
        .commit(&[Update::changes(
            root.clone(),
            Revision(2),
            vec![Change::MarkStale {
                path: dir.join("a"),
                at: std::time::SystemTime::now(),
            }],
        )])
        .unwrap();
    let stale_read = index.read().unwrap();
    let entry = stale_read.by_path(&root, &dir).unwrap().unwrap().entry;
    let mut stale = SelectionStage::new(
        temp.path(),
        root.clone(),
        root_identity,
        stale_read.watermark(),
    )
    .unwrap();
    stale
        .append(
            0,
            &[SelectionMark {
                path: dir,
                object: entry.object,
                kind: entry.kind,
                created: entry.created_at,
            }],
        )
        .unwrap();
    assert!(stale.resolve(&stale_read).unwrap().identities_resolved);
    assert!(matches!(
        stale.inventory(&stale_read, None, 2),
        Err(InventoryError::Incomplete(_))
    ));
}

#[test]
fn sparse_inventory_advances_without_materializing_unselected_rows() {
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap().join("root");
    fs::create_dir(&root).unwrap();
    for i in 0..700 {
        fs::write(root.join(format!("file-{i:04}")), b"x").unwrap();
    }
    let index = Index::open(temp.path().join("db")).unwrap();
    index
        .commit(&[index.scan(&root, |_| ControlFlow::Continue(())).unwrap()])
        .unwrap();
    let read = index.read().unwrap();
    let root_identity = read.by_path(&root, &root).unwrap().unwrap().entry.object;
    let first = read.entries_after(&root, None, 512).unwrap();
    let last = read
        .entries_after(&root, Some(first.last().unwrap().entry.id), 512)
        .unwrap()
        .pop()
        .unwrap()
        .entry;
    let mut stage =
        SelectionStage::new(temp.path(), root, root_identity, read.watermark()).unwrap();
    stage
        .append(
            0,
            &[SelectionMark {
                path: last.path,
                object: last.object,
                kind: last.kind,
                created: last.created_at,
            }],
        )
        .unwrap();
    stage.resolve(&read).unwrap();
    let progress = stage.inventory(&read, None, 64).unwrap();
    assert!(progress.entries.is_empty());
    assert!(!progress.complete);
    let final_page = stage.inventory(&read, progress.next, 64).unwrap();
    assert_eq!(final_page.entries.len(), 1);
    assert!(final_page.complete);
}

#[test]
fn inventory_rejects_unsupported_member_kind() {
    use zdirstat::{
        scan::Observation,
        snapshot::{ByteSizes, Coverage, EntryKind},
    };
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap().join("root");
    let dir = root.join("directory");
    fs::create_dir_all(&dir).unwrap();
    let index = Index::open(temp.path().join("db")).unwrap();
    index
        .commit(&[index.scan(&root, |_| ControlFlow::Continue(())).unwrap()])
        .unwrap();
    let read = index.read().unwrap();
    let root_identity = read.by_path(&root, &root).unwrap().unwrap().entry.object;
    let entry = read.by_path(&root, &dir).unwrap().unwrap().entry;
    drop(read);
    let observation = Observation {
        path: dir.join("link"),
        kind: EntryKind::Symlink,
        object: entry.object,
        links: None,
        bytes: ByteSizes {
            apparent: Bytes::Known(0),
            allocated: Bytes::Known(0),
        },
        observed_at: std::time::SystemTime::now(),
        modified_at: None,
        created_at: None,
    };
    index
        .commit(&[Update::changes(
            root.clone(),
            Revision(1),
            vec![Change::Put {
                observation,
                coverage: Coverage::Complete,
            }],
        )])
        .unwrap();
    let read = index.read().unwrap();
    let mut stage =
        SelectionStage::new(temp.path(), root, root_identity, read.watermark()).unwrap();
    stage
        .append(
            0,
            &[SelectionMark {
                path: dir,
                object: entry.object,
                kind: entry.kind,
                created: entry.created_at,
            }],
        )
        .unwrap();
    assert!(stage.resolve(&read).unwrap().identities_resolved);
    let first = stage.inventory(&read, None, 1).unwrap();
    assert!(!first.complete);
    assert!(matches!(
        stage.inventory(&read, first.next, 1),
        Err(InventoryError::Incomplete(_))
    ));
}

#[test]
fn indexed_cleanup_evidence_is_paged_and_fails_closed() {
    use zdirstat::cleanup::{CleanupMode, IndexedEvidence, IndexedReview};

    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap().join("review-root");
    let folder = root.join("folder");
    fs::create_dir_all(&folder).unwrap();
    fs::write(folder.join("a"), b"hello").unwrap();
    fs::hard_link(folder.join("a"), folder.join("b")).unwrap();

    let index = Index::open(temp.path().join("review-index")).unwrap();
    index
        .commit(&[index.scan(&root, |_| ControlFlow::Continue(())).unwrap()])
        .unwrap();
    let read = index.read().unwrap();
    let root_entry = read.by_path(&root, &root).unwrap().unwrap().entry;
    let mark = |path: &std::path::Path| {
        let entry = read.by_path(&root, path).unwrap().unwrap().entry;
        SelectionMark {
            path: entry.path,
            object: entry.object,
            kind: entry.kind,
            created: entry.created_at,
        }
    };
    let mut stage = SelectionStage::new(
        temp.path(),
        root.clone(),
        root_entry.object,
        read.watermark(),
    )
    .unwrap();
    stage
        .append(0, &[mark(&folder), mark(&folder.join("a"))])
        .unwrap();
    let result = stage.resolve(&read).unwrap();
    let mut evidence = IndexedEvidence::new(temp.path(), &result).unwrap();
    let mut first = stage.page(&read, 0, 1).unwrap();
    first.watermark = Revision(9);
    assert!(evidence.append_marks(0, &first).is_err());
    first.watermark = result.watermark;
    let root_evidence = first.members[0].ancestry.pop().unwrap();
    assert!(evidence.append_marks(0, &first).is_err());
    first.members[0].ancestry.push(root_evidence);
    evidence.append_marks(0, &first).unwrap();
    assert!(evidence.marks_page(0, 1).is_err());
    assert!(evidence.append_marks(0, &first).is_err());
    evidence
        .append_marks(1, &stage.page(&read, 1, 1).unwrap())
        .unwrap();

    let first_inventory = stage.inventory(&read, None, 1).unwrap();
    evidence.append_inventory(None, &first_inventory).unwrap();
    assert!(!evidence.complete());
    let mut cursor = first_inventory.next;
    while !evidence.complete() {
        let page = stage.inventory(&read, cursor, 1).unwrap();
        if page.complete && !page.entries.is_empty() {
            let mut truncated = page.clone();
            truncated.entries.clear();
            assert!(evidence.append_inventory(cursor, &truncated).is_err());
            assert!(!evidence.complete());
        }
        evidence.append_inventory(cursor, &page).unwrap();
        cursor = page.next;
    }
    evidence.require_revision(result.watermark).unwrap();
    assert!(
        evidence
            .require_revision(Revision(result.watermark.0 + 1))
            .is_err()
    );
    assert_eq!(evidence.marks_page(0, 1).unwrap().len(), 1);
    let targets = evidence.targets_page(None, 1).unwrap();
    assert_eq!(targets.len(), 1);
    assert_eq!(targets[0].indexed.entry.path, folder);
    assert!(
        evidence
            .targets_page(Some(targets[0].owner), 1)
            .unwrap()
            .is_empty()
    );
    let mut member_cursor = None;
    let mut target_count = 0;
    loop {
        let page = evidence
            .target_members_page(targets[0].owner, member_cursor, 1)
            .unwrap();
        if page.is_empty() {
            break;
        }
        member_cursor = Some(page[0].indexed.entry.id);
        target_count += 1;
    }
    assert_eq!(target_count, 3);
    let mut after = None;
    let mut names = Vec::new();
    loop {
        let page = evidence.inventory_page(after, 1).unwrap();
        if page.is_empty() {
            break;
        }
        after = Some(page[0].indexed.entry.id);
        names.push(page[0].indexed.entry.path.clone());
    }
    assert_eq!(names.len(), 3);
    assert!(names.contains(&folder));
    assert!(names.contains(&folder.join("a")));
    assert!(names.contains(&folder.join("b")));
    let remote = IndexedReview::new(evidence, result.watermark, None).unwrap();
    assert!(remote.blocked_reason().is_some());
    let remote = match remote.confirm("TRASH") {
        Ok(_) => panic!("an indexed-only review must not authorize cleanup"),
        Err(review) => review,
    };
    let evidence = remote.into_evidence();
    let local = zdirstat::cleanup::NativeCleanupRoot::capture(&root).unwrap();
    let review = IndexedReview::new(evidence, result.watermark, Some(&local)).unwrap();
    assert_eq!(review.mode(), CleanupMode::Trash);
    review.revalidate(result.watermark).unwrap();
    assert!(review.revalidate(Revision(result.watermark.0 + 1)).is_err());
    let review = match review.confirm("") {
        Ok(_) => panic!("empty confirmation must not authorize cleanup"),
        Err(review) => review,
    };
    let review = review.with_mode(CleanupMode::Permanent);
    let review = match review.confirm("TRASH") {
        Ok(_) => panic!("confirmation must match the selected mode"),
        Err(review) => review,
    };
    let review = match review.confirm("DELETE PERMANENTLY") {
        Ok(_) => panic!("an active indexed session must be required"),
        Err(review) => review,
    };
    fs::write(folder.join("new-child"), b"unreviewed").unwrap();
    assert!(review.revalidate(result.watermark).is_err());
    assert!(folder.join("a").exists());
}

#[tokio::test]
async fn indexed_cleanup_executes_the_frozen_union_and_pages_results() {
    use std::{path::PathBuf, sync::Arc};
    use zdirstat::{
        api::{
            Api, Client, ListenerConfig, Refresh, RefreshReply, SelectionAppend, SelectionStart,
            TypeKey, TypeMembersRequest,
        },
        cleanup::{
            CleanupMode, CleanupOutcome, IndexedEvidence, IndexedMarks, IndexedNameState,
            IndexedReview,
        },
    };

    struct FixtureRefresh(PathBuf);
    impl Refresh for FixtureRefresh {
        fn roots(&self) -> Vec<PathBuf> {
            vec![self.0.clone()]
        }
        fn request(&self, _: &std::path::Path) -> RefreshReply {
            RefreshReply::Fresh
        }
    }

    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap().join("cleanup-root");
    let folder = root.join("folder");
    fs::create_dir_all(&folder).unwrap();
    fs::write(folder.join("a"), b"disposable").unwrap();
    fs::hard_link(folder.join("a"), folder.join("b")).unwrap();
    let index = Index::open(temp.path().join("cleanup-index")).unwrap();
    index
        .commit(&[index.scan(&root, |_| ControlFlow::Continue(())).unwrap()])
        .unwrap();
    let read = index.read().unwrap();
    let root_entry = read.by_path(&root, &root).unwrap().unwrap().entry;
    let allocated = read
        .by_path(&root, &folder.join("a"))
        .unwrap()
        .unwrap()
        .entry
        .observed_bytes
        .allocated;
    let mark = |path: &std::path::Path| {
        let entry = read.by_path(&root, path).unwrap().unwrap().entry;
        SelectionMark {
            path: entry.path,
            object: entry.object,
            kind: entry.kind,
            created: entry.created_at,
        }
    };
    let folder_mark = mark(&folder);
    let a_mark = mark(&folder.join("a"));
    let b_mark = mark(&folder.join("b"));
    let mut union = IndexedMarks::new(temp.path(), &root, Revision(1)).unwrap();
    union
        .append(&root, Revision(1), &[folder_mark, a_mark.clone()])
        .unwrap();
    assert!(
        union
            .append(&root, Revision(2), std::slice::from_ref(&b_mark))
            .is_err()
    );
    assert!(
        union
            .append(temp.path(), Revision(1), std::slice::from_ref(&b_mark))
            .is_err()
    );
    let mut outside = b_mark.clone();
    outside.path = root.join("..").join("outside");
    assert!(union.append(&root, Revision(1), &[outside]).is_err());
    let mut conflict = a_mark.clone();
    conflict.kind = zdirstat::snapshot::EntryKind::Directory;
    assert!(
        union
            .append(&root, Revision(1), &[b_mark.clone(), conflict])
            .is_err()
    );
    assert_eq!(union.len(), 2, "a rejected batch leaves no partial marks");
    assert!(union.page(0, 513).is_err());
    drop(read);
    let api = Api::new(index, Arc::new(FixtureRefresh(root.clone()))).unwrap();
    let bound = ListenerConfig {
        port: 0,
        ..Default::default()
    }
    .bind(api)
    .await
    .unwrap();
    let client = Client::new(&format!("http://{}", bound.addresses()[0]), None, None).unwrap();
    let server = tokio::spawn(bound.serve(std::future::pending()));
    let mut types = TypeMembersRequest {
        root: root.clone(),
        browse_id: root_entry.id,
        watermark: Revision(1),
        keys: vec![TypeKey::NoExtension],
        after: None,
        limit: 1,
    };
    let mut identity_tested = false;
    loop {
        let page = client.type_members(&types).await.unwrap();
        assert!(page.entries.len() <= 1);
        let mut stale = page.clone();
        stale.watermark = Revision(2);
        let before = union.len();
        assert!(union.append_type_members(&root, &stale).is_err());
        assert!(union.append_type_members(temp.path(), &page).is_err());
        assert_eq!(union.len(), before);
        union.append_type_members(&root, &page).unwrap();
        union
            .append_type_members_with_reason(&root, &page, "Selected type")
            .unwrap();
        let per_member: Vec<_> = page
            .entries
            .iter()
            .map(|_| vec!["Typed member".to_owned()])
            .collect();
        union
            .append_type_members_with_reasons(&root, &page, &per_member)
            .unwrap();
        if let Some(member) = page.entries.first() {
            assert!(
                union
                    .reasons(&member.indexed.entry.path)
                    .unwrap()
                    .contains(&"Selected type".to_owned())
            );
        }
        if !page.entries.is_empty() {
            let before = union.len();
            let mut wrong_path = page.clone();
            wrong_path.entries[0].indexed.entry.path = root.join("different-path");
            assert!(union.append_type_members(&root, &wrong_path).is_err());
            let mut wrong_id = page.clone();
            wrong_id.entries[0].indexed.entry.id = zdirstat::snapshot::EntryId(u64::MAX);
            assert!(union.append_type_members(&root, &wrong_id).is_err());
            assert!(
                union
                    .append_type_members_with_reasons(&root, &wrong_id, &per_member)
                    .is_err()
            );
            assert_eq!(union.len(), before);
            union.append_type_members(&root, &page).unwrap();
            if !identity_tested {
                let mut probe = IndexedMarks::new(temp.path(), &root, Revision(1)).unwrap();
                probe.append_type_members(&root, &page).unwrap();
                let mut fresh = page.entries[0].clone();
                fresh.indexed.entry.id = zdirstat::snapshot::EntryId(u64::MAX - 1);
                fresh.indexed.entry.path = root.join("new-path");
                let mut mixed = page.clone();
                mixed.entries = vec![fresh.clone(), wrong_path.entries[0].clone()];
                assert!(probe.append_type_members(&root, &mixed).is_err());
                assert_eq!(probe.len(), 1);
                fresh.indexed.entry.path = root.join("other-new-path");
                mixed.entries = vec![fresh];
                probe.append_type_members(&root, &mixed).unwrap();
                identity_tested = true;
            }
        }
        match page.next {
            Some(next) => types.after = Some(next),
            None => break,
        }
    }
    assert_eq!(
        union.len(),
        3,
        "same path deduplicates and hard-link names remain distinct"
    );
    let session = client
        .selection_start(&SelectionStart {
            root: root.clone(),
            root_identity: root_entry.object,
            watermark: Revision(1),
        })
        .await
        .unwrap();
    let mut offset = 0;
    while offset < union.len() {
        let marks = union.page(offset, 1).unwrap();
        client
            .selection_append(&SelectionAppend {
                session: session.session.clone(),
                offset,
                marks,
            })
            .await
            .unwrap();
        offset += 1;
    }
    let summary = client.selection_finish(&session).await.unwrap();
    let evidence = IndexedEvidence::from_session(temp.path(), &client, &session, &summary)
        .await
        .unwrap();
    let last_target = evidence.targets_before(None, 1).unwrap();
    assert_eq!(last_target.len(), 1);
    assert_eq!(last_target[0].indexed.entry.path, folder);
    let local = zdirstat::cleanup::NativeCleanupRoot::capture(&root).unwrap();
    let review = IndexedReview::new(evidence, summary.watermark, Some(&local))
        .unwrap()
        .with_mode(CleanupMode::Permanent);
    let all_links = review.reclaim_estimate().unwrap();
    let external = root.join("external-hard-link");
    fs::hard_link(folder.join("a"), &external).unwrap();
    let retained_link = review.reclaim_estimate().unwrap();
    use zdirstat::snapshot::Bytes;
    if let Bytes::Known(file) = allocated {
        match (all_links, retained_link) {
            (Bytes::Known(all), Bytes::Known(retained))
            | (Bytes::Partial(all), Bytes::Partial(retained)) => assert_eq!(all - retained, file),
            other => panic!("inconsistent reclaim estimates: {other:?}"),
        }
    }
    fs::remove_file(external).unwrap();
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
    use zdirstat::tui::{
        cleanup_review::{
            IndexedCleanupReview, IndexedPage, IndexedPageDirection, IndexedPageKind,
            IndexedReviewEvent, IndexedReviewRow,
        },
        input::Input,
    };
    let mut view = IndexedCleanupReview::from_plan(&review, all_links, 0).unwrap();
    let review_id = view.review_id();
    let mut reviewed = review.evidence().inventory_page(None, 128).unwrap();
    reviewed.retain(|item| item.indexed.entry.kind != zdirstat::snapshot::EntryKind::Directory);
    reviewed.sort_by(|a, b| a.indexed.entry.path.cmp(&b.indexed.entry.path));
    assert_eq!(reviewed.len(), 2);
    view.set_page(IndexedPage {
        review_id,
        request_id: 0,
        revision: summary.watermark,
        kind: IndexedPageKind::Targets,
        offset: 0,
        total: 2,
        rows: reviewed
            .into_iter()
            .map(|item| IndexedReviewRow::reviewed_member(item, 0))
            .collect(),
        has_previous: false,
        has_next: false,
    })
    .unwrap();
    let mut input = Input::new(false);
    let key = |code| Event::Key(KeyEvent::new(code, KeyModifiers::NONE));
    assert_eq!(
        view.event(&mut input, &key(KeyCode::Enter)),
        IndexedReviewEvent::Redraw
    );
    assert_eq!(
        view.event(&mut input, &key(KeyCode::Enter)),
        IndexedReviewEvent::Redraw
    );
    assert!(
        folder.exists(),
        "the default No choice must not execute cleanup"
    );
    view.event(&mut input, &key(KeyCode::Enter));
    view.event(&mut input, &key(KeyCode::Char('y')));
    view.event(&mut input, &key(KeyCode::Enter));
    view.event(&mut input, &Event::Paste("DELETE PERMANENTLY".into()));
    assert_eq!(
        view.event(&mut input, &key(KeyCode::Enter)),
        IndexedReviewEvent::Confirm {
            review_id,
            request_id: 1,
            mode: CleanupMode::Permanent,
        }
    );
    let review = match review.confirm("") {
        Ok(_) => panic!("empty confirmation must not authorize cleanup"),
        Err(review) => review,
    };
    let confirmed = match review.confirm("DELETE PERMANENTLY") {
        Ok(confirmed) => confirmed,
        Err(_) => panic!("local reviewed plan was blocked"),
    };
    let mut refreshed = Vec::new();
    let results = confirmed
        .execute(|path| {
            refreshed.push(path.to_owned());
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(refreshed, vec![root]);
    assert!(results.refresh_error.is_none());
    assert!(results.execution_error.is_none());
    assert_eq!(
        view.show_results(
            review_id,
            1,
            results.execution_error.clone(),
            results.refresh_error.clone()
        )
        .unwrap(),
        IndexedReviewEvent::Page {
            review_id,
            request_id: 2,
            kind: IndexedPageKind::Results,
            direction: IndexedPageDirection::First,
        }
    );
    view.set_page(IndexedPage {
        review_id,
        request_id: 2,
        revision: summary.watermark,
        kind: IndexedPageKind::Results,
        offset: 0,
        total: results.target_count().unwrap(),
        rows: results
            .items_page(None, 1)
            .unwrap()
            .into_iter()
            .map(IndexedReviewRow::result)
            .collect::<std::io::Result<_>>()
            .unwrap(),
        has_previous: false,
        has_next: false,
    })
    .unwrap();
    let items = results.items_page(None, 1).unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].outcome, Some(CleanupOutcome::Removed));
    let owner = items[0].target.owner;
    assert_eq!(results.target_count().unwrap(), 1);
    assert_eq!(results.target_member_count(owner).unwrap(), 3);
    assert_eq!(
        view.event(&mut input, &key(KeyCode::Char('i'))),
        IndexedReviewEvent::Page {
            review_id,
            request_id: 3,
            kind: IndexedPageKind::Names(owner),
            direction: IndexedPageDirection::First,
        }
    );
    view.set_page(IndexedPage {
        review_id,
        request_id: 3,
        revision: summary.watermark,
        kind: IndexedPageKind::Names(owner),
        offset: 0,
        total: results.target_member_count(owner).unwrap(),
        rows: results
            .names_page(owner, None, 3)
            .unwrap()
            .into_iter()
            .map(IndexedReviewRow::name)
            .collect(),
        has_previous: false,
        has_next: false,
    })
    .unwrap();
    let outcome_row = zdirstat::tui::cleanup_review::IndexedReviewRow::result(
        results.items_page(None, 1).unwrap().remove(0),
    )
    .unwrap();
    assert_eq!(outcome_row.id(), owner);
    assert_eq!(
        results.items_before(None, 1).unwrap()[0].target.owner,
        owner
    );
    let mut after = None;
    let mut names = Vec::new();
    let mut name_ids = Vec::new();
    loop {
        let page = results.names_page(owner, after, 1).unwrap();
        if page.is_empty() {
            break;
        }
        assert_eq!(page[0].state, IndexedNameState::Changed);
        let rendered = zdirstat::tui::cleanup_review::IndexedReviewRow::name(
            results.names_page(owner, after, 1).unwrap().remove(0),
        );
        assert_eq!(rendered.id(), page[0].member.indexed.entry.id);
        after = Some(page[0].member.indexed.entry.id);
        name_ids.push(page[0].member.indexed.entry.id);
        names.push(page[0].member.indexed.entry.path.clone());
    }
    assert_eq!(names.len(), 3);
    let mut before = None;
    let mut reverse_ids = Vec::new();
    loop {
        let page = results.names_before(owner, before, 1).unwrap();
        if page.is_empty() {
            break;
        }
        assert_eq!(page[0].state, IndexedNameState::Changed);
        before = Some(page[0].member.indexed.entry.id);
        reverse_ids.push(page[0].member.indexed.entry.id);
    }
    name_ids.reverse();
    assert_eq!(reverse_ids, name_ids);
    assert!(!folder.exists());
    assert!(client.selection_close(&session).await.unwrap());
    server.abort();
}

#[tokio::test]
#[ignore = "extensive"]
async fn indexed_cleanup_moves_a_disposable_file_to_native_trash() {
    use std::{path::PathBuf, sync::Arc};
    use zdirstat::{
        api::{
            Api, Client, ListenerConfig, Refresh, RefreshReply, SelectionAppend, SelectionStart,
        },
        cleanup::{
            CleanupOutcome, IndexedEvidence, IndexedNameState, IndexedReview, NativeCleanupRoot,
        },
    };
    struct FixtureRefresh(PathBuf);
    impl Refresh for FixtureRefresh {
        fn roots(&self) -> Vec<PathBuf> {
            vec![self.0.clone()]
        }
        fn request(&self, _: &std::path::Path) -> RefreshReply {
            RefreshReply::Fresh
        }
    }
    let temp = tempfile::Builder::new()
        .prefix("zdirstat-indexed-trash-")
        .tempdir()
        .unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    let name = temp.path().file_name().unwrap().to_owned();
    let file = root.join(&name);
    fs::write(&file, b"disposable trash fixture").unwrap();
    let index_dir = tempfile::tempdir().unwrap();
    let index = Index::open(index_dir.path().join("index")).unwrap();
    index
        .commit(&[index.scan(&root, |_| ControlFlow::Continue(())).unwrap()])
        .unwrap();
    let read = index.read().unwrap();
    let root_entry = read.by_path(&root, &root).unwrap().unwrap().entry;
    let entry = read.by_path(&root, &file).unwrap().unwrap().entry;
    drop(read);
    let api = Api::new(index, Arc::new(FixtureRefresh(root.clone()))).unwrap();
    let bound = ListenerConfig {
        port: 0,
        ..Default::default()
    }
    .bind(api)
    .await
    .unwrap();
    let client = Client::new(&format!("http://{}", bound.addresses()[0]), None, None).unwrap();
    let server = tokio::spawn(bound.serve(std::future::pending()));
    let session = client
        .selection_start(&SelectionStart {
            root: root.clone(),
            root_identity: root_entry.object,
            watermark: Revision(1),
        })
        .await
        .unwrap();
    client
        .selection_append(&SelectionAppend {
            session: session.session.clone(),
            offset: 0,
            marks: vec![SelectionMark {
                path: file.clone(),
                object: entry.object,
                kind: entry.kind,
                created: entry.created_at,
            }],
        })
        .await
        .unwrap();
    let summary = client.selection_finish(&session).await.unwrap();
    let evidence = IndexedEvidence::from_session(index_dir.path(), &client, &session, &summary)
        .await
        .unwrap();
    let local = NativeCleanupRoot::capture(&root).unwrap();
    let review = IndexedReview::new(evidence, summary.watermark, Some(&local)).unwrap();
    let confirmed = match review.confirm("TRASH") {
        Ok(value) => value,
        Err(_) => panic!("local Trash review was blocked"),
    };
    let mut refreshed = false;
    let results = confirmed
        .execute(|_| {
            refreshed = true;
            Ok(())
        })
        .await
        .unwrap();
    assert!(refreshed);
    assert!(results.execution_error.is_none());
    let items = results.items_page(None, 1).unwrap();
    assert_eq!(items[0].outcome, Some(CleanupOutcome::Trashed));
    assert_eq!(
        results.names_page(items[0].target.owner, None, 1).unwrap()[0].state,
        IndexedNameState::Changed
    );
    assert!(!file.exists());
    #[cfg(windows)]
    {
        let items: Vec<_> = trash::os_limited::list()
            .unwrap()
            .into_iter()
            .filter(|item| {
                item.name == name
                    && dunce::simplified(&item.original_parent) == dunce::simplified(&root)
            })
            .collect();
        assert_eq!(items.len(), 1);
        trash::os_limited::restore_all(items).unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"disposable trash fixture");
    }
    #[cfg(target_os = "macos")]
    {
        let trashed = std::env::home_dir().unwrap().join(".Trash").join(&name);
        assert_eq!(fs::read(&trashed).unwrap(), b"disposable trash fixture");
        fs::rename(trashed, &file).unwrap();
    }
    assert!(client.selection_close(&session).await.unwrap());
    server.abort();
}

#[test]
#[ignore = "extensive"]
fn indexed_review_pages_a_large_disposable_directory() {
    use zdirstat::cleanup::{IndexedEvidence, IndexedMarks, IndexedReview, NativeCleanupRoot};

    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap().join("root");
    let folder = root.join("large-folder");
    fs::create_dir_all(&folder).unwrap();
    for i in 0..3000 {
        fs::write(folder.join(format!("file-{i:05}")), b"x").unwrap();
    }
    let index = Index::open(temp.path().join("index")).unwrap();
    index
        .commit(&[index.scan(&root, |_| ControlFlow::Continue(())).unwrap()])
        .unwrap();
    let read = index.read().unwrap();
    let root_entry = read.by_path(&root, &root).unwrap().unwrap().entry;
    let selected = read.by_path(&root, &folder).unwrap().unwrap().entry;
    let mut marks = IndexedMarks::new(temp.path(), &root, read.watermark()).unwrap();
    for start in (0..3000).step_by(100) {
        let page: Vec<_> = (start..start + 100)
            .map(|i| {
                let entry = read
                    .by_path(&root, &folder.join(format!("file-{i:05}")))
                    .unwrap()
                    .unwrap()
                    .entry;
                SelectionMark {
                    path: entry.path,
                    object: entry.object,
                    kind: entry.kind,
                    created: entry.created_at,
                }
            })
            .collect();
        marks.append(&root, read.watermark(), &page).unwrap();
        marks.append(&root, read.watermark(), &page).unwrap();
    }
    assert_eq!(marks.len(), 3000);
    let mut offset = 0;
    while offset < marks.len() {
        let page = marks.page(offset, 17).unwrap();
        assert!(!page.is_empty() && page.len() <= 17);
        offset += page.len() as u64;
    }
    let mut stage = SelectionStage::new(
        temp.path(),
        root.clone(),
        root_entry.object,
        read.watermark(),
    )
    .unwrap();
    stage
        .append(
            0,
            &[SelectionMark {
                path: selected.path,
                object: selected.object,
                kind: selected.kind,
                created: selected.created_at,
            }],
        )
        .unwrap();
    let summary = stage.resolve(&read).unwrap();
    let mut evidence = IndexedEvidence::new(temp.path(), &summary).unwrap();
    evidence
        .append_marks(0, &stage.page(&read, 0, 1).unwrap())
        .unwrap();
    let mut cursor = None;
    loop {
        let page = stage.inventory(&read, cursor, 31).unwrap();
        assert!(page.entries.len() <= 31);
        evidence.append_inventory(cursor, &page).unwrap();
        if page.complete {
            break;
        }
        cursor = page.next;
    }
    let target = evidence.targets_page(None, 1).unwrap().remove(0);
    assert_eq!(evidence.target_count().unwrap(), 1);
    assert_eq!(evidence.target_member_count(target.owner).unwrap(), 3001);
    assert!(
        evidence
            .target_members_page(target.owner, None, 513)
            .is_err()
    );
    let mut after = None;
    let mut count = 0;
    loop {
        let page = evidence
            .target_members_page(target.owner, after, 17)
            .unwrap();
        assert!(page.len() <= 17);
        if page.is_empty() {
            break;
        }
        count += page.len();
        after = page.last().map(|item| item.indexed.entry.id);
    }
    assert_eq!(count, 3001);
    let mut before = None;
    let mut reverse_count = 0;
    loop {
        let page = evidence
            .target_members_before(target.owner, before, 17)
            .unwrap();
        assert!(page.len() <= 17);
        if page.is_empty() {
            break;
        }
        reverse_count += page.len();
        before = page.first().map(|item| item.indexed.entry.id);
    }
    assert_eq!(reverse_count, count);
    let local = NativeCleanupRoot::capture(&root).unwrap();
    let review = IndexedReview::new(evidence, summary.watermark, Some(&local)).unwrap();
    assert!(matches!(
        review.reclaim_estimate().unwrap(),
        zdirstat::snapshot::Bytes::Known(_) | zdirstat::snapshot::Bytes::Partial(_)
    ));
}
