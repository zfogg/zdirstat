use std::{fs, ops::ControlFlow};
use zdirstat::{
    index::{
        Change, Index, Revision, Update,
        selection::{InventoryError, SelectionMark, SelectionStage},
    },
    snapshot::Bytes,
};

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
    use zdirstat::cleanup::IndexedEvidence;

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
}
