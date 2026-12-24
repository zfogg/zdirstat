#[path = "support/snapshot.rs"]
mod fixture;

use std::{io::ErrorKind, path::Path};

use zdirstat::snapshot::{ByteAttribution, ByteMetric, Bytes, Coverage, InvalidSnapshot, Snapshot};

#[test]
fn a_producer_can_freeze_native_entries_using_only_the_snapshot_contract() {
    let root_path = Path::new("seed");
    let snapshot = fixture::snapshot(root_path);
    let root = snapshot.root();
    let docs = snapshot.entry(fixture::DOCS).unwrap();
    let recent = snapshot.entry(fixture::RECENT).unwrap();
    let old = snapshot.entry(fixture::OLD).unwrap();
    let alias = snapshot.entry(fixture::ALIAS).unwrap();
    let unknown = snapshot.entry(fixture::UNKNOWN).unwrap();

    assert_eq!(snapshot.entries().len(), 8);
    assert_eq!(root.id, fixture::ROOT);
    assert_eq!(root.path, root_path);
    assert_eq!(docs.parent, Some(root.id));
    assert_eq!(recent.parent, Some(docs.id));
    assert_eq!(recent.path, root_path.join("docs").join("current.txt"));
    assert_ne!(recent.created_at, recent.modified_at);
    assert_ne!(recent.observed_at, recent.modified_at);
    assert_eq!(snapshot.times().reference_at, fixture::reference_time());
    assert_eq!(snapshot.times().finished_at, fixture::reference_time());
    assert!(snapshot.times().started_at < recent.observed_at.unwrap());

    assert_eq!(snapshot.attribution(), ByteAttribution::OncePerObject);
    assert!(old.object.is_some());
    assert_eq!(old.object, alias.object);
    assert_ne!(old.id, alias.id);
    assert_ne!(old.path, alias.path);
    assert_eq!(alias.observed_bytes.allocated, Bytes::Known(40));
    assert_eq!(alias.subtree_bytes.allocated, Bytes::Known(0));
    assert_eq!(
        root.subtree_bytes.get(ByteMetric::Apparent),
        Bytes::Partial(156)
    );
    assert_eq!(
        root.subtree_bytes.get(ByteMetric::Allocated),
        Bytes::Partial(80)
    );
    assert_eq!(root.descendants.files, 6);
    assert_eq!(root.descendants.directories, 1);
    assert_eq!(root.coverage, Coverage::Partial);
    assert_eq!(unknown.subtree_bytes.allocated, Bytes::Unknown);
    assert_eq!(unknown.modified_at, None);
    assert_eq!(snapshot.issues().len(), 1);
    assert_eq!(snapshot.issues()[0].path, root_path.join("blocked"));
    assert_eq!(snapshot.issues()[0].kind, ErrorKind::PermissionDenied);
}

#[test]
fn removing_a_parent_cannot_publish_a_disconnected_snapshot() {
    let snapshot = fixture::snapshot(Path::new("seed"));
    let without_docs = snapshot
        .entries()
        .filter(|entry| entry.id != fixture::DOCS)
        .cloned();
    let invalid = Snapshot::new(
        snapshot.root().id,
        without_docs,
        snapshot.times(),
        snapshot.attribution(),
        snapshot.issues().to_vec(),
    );
    assert_eq!(
        invalid,
        Err(InvalidSnapshot::InvalidParent(fixture::RECENT))
    );
}

#[test]
fn snapshot_rejects_duplicate_ids_in_unsorted_input() {
    let snapshot = fixture::snapshot(Path::new("seed"));
    let mut entries: Vec<_> = snapshot.entries().cloned().collect();
    entries.reverse();
    entries.push(snapshot.entry(fixture::DOCS).unwrap().clone());
    assert_eq!(
        Snapshot::new(
            snapshot.root().id,
            entries,
            snapshot.times(),
            snapshot.attribution(),
            vec![]
        ),
        Err(InvalidSnapshot::DuplicateId(fixture::DOCS)),
    );
}

#[test]
fn snapshot_rejects_duplicate_paths_and_non_directory_parents() {
    let snapshot = fixture::snapshot(Path::new("seed"));
    let mut entries: Vec<_> = snapshot.entries().cloned().collect();
    let duplicate = snapshot.entry(fixture::RECENT).unwrap().path.clone();
    entries
        .iter_mut()
        .find(|entry| entry.id == fixture::OLD)
        .unwrap()
        .path = duplicate.clone();
    assert_eq!(
        Snapshot::new(
            snapshot.root().id,
            entries,
            snapshot.times(),
            snapshot.attribution(),
            vec![]
        ),
        Err(InvalidSnapshot::DuplicatePath(duplicate)),
    );

    let mut entries: Vec<_> = snapshot.entries().cloned().collect();
    entries
        .iter_mut()
        .find(|entry| entry.id == fixture::DOCS)
        .unwrap()
        .kind = zdirstat::snapshot::EntryKind::File;
    assert_eq!(
        Snapshot::new(
            snapshot.root().id,
            entries,
            snapshot.times(),
            snapshot.attribution(),
            vec![]
        ),
        Err(InvalidSnapshot::InvalidParent(fixture::RECENT)),
    );
}
