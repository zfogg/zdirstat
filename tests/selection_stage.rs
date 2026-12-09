use std::{fs, ops::ControlFlow};
use zdirstat::{
    index::{
        Index, Revision,
        selection::{SelectionMark, SelectionStage},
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
    let summary = stage.resolve(&read).unwrap();
    assert!(summary.identities_resolved);
    assert_eq!(summary.sizes.apparent, Bytes::Known(5));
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
}
