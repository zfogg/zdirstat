#![cfg(windows)]

use std::{fs, ops::ControlFlow};
use zdirstat::{cleanup::NativeCleanupRoot, index::Index};

#[test]
fn verbatim_authority_matches_only_the_same_indexed_root_identity() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    fs::create_dir(&root).unwrap();
    let ordinary = dunce::canonicalize(&root).unwrap();
    let verbatim = fs::canonicalize(&root).unwrap();
    assert_ne!(ordinary, verbatim);
    let authority = NativeCleanupRoot::capture(&verbatim).unwrap();
    let index = Index::open(temp.path().join("index.sqlite")).unwrap();
    index
        .commit(&[index
            .scan(&ordinary, |_| ControlFlow::Continue(()))
            .unwrap()])
        .unwrap();
    let original = index
        .read()
        .unwrap()
        .by_path(&ordinary, &ordinary)
        .unwrap()
        .unwrap()
        .entry;
    assert!(authority.matches_indexed(&original));
    let mut unrelated = original.clone();
    unrelated.path = temp.path().join("unrelated");
    assert!(!authority.matches_indexed(&unrelated));
    fs::rename(&root, temp.path().join("old-root")).unwrap();
    fs::create_dir(&root).unwrap();
    index
        .commit(&[index
            .scan(&ordinary, |_| ControlFlow::Continue(()))
            .unwrap()])
        .unwrap();
    let replacement = index
        .read()
        .unwrap()
        .by_path(&ordinary, &ordinary)
        .unwrap()
        .unwrap()
        .entry;
    assert!(!authority.matches_indexed(&replacement));
}
