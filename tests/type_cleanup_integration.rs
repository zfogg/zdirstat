use std::{collections::BTreeSet, fs, ops::ControlFlow, path::Path};

use ratatui::layout::Rect;
use zdirstat::{
    cleanup::{CleanupMode, CleanupOutcome, CleanupSelection, CleanupTarget, FilesystemMark},
    docker::DockerEngine,
    file_type::{FileTypeIndex, SuffixRules},
    scan::NativeSnapshotProvider,
    snapshot::{ByteMetric, Bytes, LocalSnapshotProvider},
    tui::{input::Action, types::TypePanel},
};

#[test]
fn combined_cohorts_and_tree_marks_share_one_frozen_cleanup_plan() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("disk");
    for dir in ["inside", "elsewhere", "another"] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    let files = [
        "inside/one.aaa",
        "inside/unique.ccc",
        "inside/unmarked.bbb",
        "elsewhere/two.aaa",
        "elsewhere/stale.ccc",
        "another/three.eee",
        "another/keep.ddd",
        "another/standalone.zzz",
    ];
    for path in files {
        fs::write(root.join(path), path).unwrap();
    }

    let provider = NativeSnapshotProvider;
    let snapshot = provider.open(&root).unwrap();
    let entry = |name: &str| {
        snapshot
            .entries()
            .find(|entry| entry.path.ends_with(name))
            .unwrap()
    };
    let mut panel = TypePanel::new(
        FileTypeIndex::new(&snapshot, snapshot.root().id, SuffixRules).unwrap(),
        ByteMetric::Apparent,
    );
    let area = Rect::new(0, 0, 40, 8);
    for extension in [".aaa", ".ccc", ".eee"] {
        panel.action(Action::Filter, false, area);
        panel.paste(extension);
        panel.action(Action::Activate, false, area);
        panel.action(Action::ToggleMark, false, area);
        panel.action(Action::ClearQuery, false, area);
    }
    let tree = ["inside", "inside/one.aaa", "another/standalone.zzz"].map(|name| entry(name).id);
    let review = panel.review_selection(tree).unwrap();
    let mut choices = CleanupSelection::default();
    for id in review.entries {
        choices.flag_filesystem(
            FilesystemMark::from_snapshot(&snapshot, id, vec!["User mark".into()]).unwrap(),
        );
    }

    let trash = choices.plan(Some(&snapshot), CleanupMode::default());
    assert_eq!(trash.mode(), CleanupMode::Trash);
    let expected = [
        "inside",
        "elsewhere/two.aaa",
        "elsewhere/stale.ccc",
        "another/three.eee",
        "another/standalone.zzz",
    ]
    .map(|name| entry(name).path.as_path())
    .into_iter()
    .collect::<BTreeSet<_>>();
    let paths = trash
        .rows()
        .iter()
        .map(|row| {
            assert_eq!(row.blocked, None);
            match &row.target {
                CleanupTarget::Filesystem(path) => path.as_path(),
                CleanupTarget::Docker(_) => panic!("unexpected Docker target"),
            }
        })
        .collect::<BTreeSet<_>>();
    assert_eq!(paths, expected);
    let folder = trash
        .rows()
        .iter()
        .find(|row| row.target == CleanupTarget::Filesystem(entry("inside").path.clone()))
        .unwrap();
    assert_eq!(
        folder
            .members
            .iter()
            .filter(|path| path.as_path() != entry("inside").path)
            .map(|path| path.as_path())
            .collect::<BTreeSet<_>>(),
        ["inside/one.aaa", "inside/unique.ccc", "inside/unmarked.bbb"]
            .map(|name| entry(name).path.as_path())
            .into_iter()
            .collect(),
    );
    let trash = trash.confirm("DELETE PERMANENTLY").unwrap_err();
    assert!(files.into_iter().all(|path| root.join(path).is_file()));

    let plan = trash.with_mode(CleanupMode::Permanent);
    let plan = plan
        .confirm("TRASH")
        .expect_err("permanent mode requires explicit confirmation");
    let late = root.join("elsewhere/late.aaa");
    let stale = root.join("elsewhere/stale.ccc");
    fs::write(&late, b"late").unwrap();
    fs::rename(&stale, temp.path().join("original.ccc")).unwrap();
    fs::write(&stale, b"replacement").unwrap();
    let mut refreshed = None;
    let confirmed = plan.confirm("DELETE PERMANENTLY").unwrap();
    let results = confirmed.execute(&DockerEngine::default(), |path| {
        refreshed = Some(
            provider
                .scan(path, Some(&snapshot), |_| ControlFlow::Continue(()))
                .unwrap(),
        );
        Ok(())
    });
    assert_eq!(results.refresh.len(), 1);
    assert!(results.refresh[0].error.is_none());
    assert_eq!(
        results
            .items
            .iter()
            .filter(|item| item.outcome == CleanupOutcome::Removed)
            .count(),
        4,
        "{:?}",
        results.items
    );
    assert_eq!(
        results
            .items
            .iter()
            .filter(|item| matches!(item.outcome, CleanupOutcome::Changed(_)))
            .count(),
        1
    );
    assert!(late.is_file());
    assert_eq!(fs::read(&stale).unwrap(), b"replacement");
    assert!(root.join("another/keep.ddd").is_file());
    assert!(!root.join("inside").exists());
    let refreshed = refreshed.unwrap();
    panel.replace_index(
        FileTypeIndex::new(&refreshed, refreshed.root().id, SuffixRules).unwrap(),
        ByteMetric::Apparent,
    );
    let key = |name: &str| SuffixRules.classify(Path::new(name));
    let aaa = panel.index().row(&key("late.aaa")).unwrap();
    let ccc = panel.index().row(&key("stale.ccc")).unwrap();
    assert_eq!((aaa.files, aaa.sizes.apparent), (1, Bytes::Known(4)));
    assert_eq!((ccc.files, ccc.sizes.apparent), (1, Bytes::Known(11)));
    assert!(panel.index().row(&key("three.eee")).is_none());
}

#[test]
fn frozen_folder_plan_refuses_a_new_child() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("disk");
    let folder = root.join("selected");
    fs::create_dir_all(&folder).unwrap();
    let original = folder.join("original.aaa");
    fs::write(&original, b"original").unwrap();

    let snapshot = NativeSnapshotProvider.open(&root).unwrap();
    let entry = snapshot
        .entries()
        .find(|entry| entry.path == folder)
        .unwrap();
    let mut selection = CleanupSelection::default();
    selection.flag_filesystem(
        FilesystemMark::from_snapshot(&snapshot, entry.id, vec!["User mark".into()]).unwrap(),
    );
    let plan = selection.plan(Some(&snapshot), CleanupMode::Permanent);

    let late = folder.join("late.aaa");
    fs::write(&late, b"late").unwrap();
    let results = plan
        .confirm("DELETE PERMANENTLY")
        .unwrap()
        .execute(&DockerEngine::default(), |_| Ok(()));

    assert!(matches!(
        results.items[0].outcome,
        CleanupOutcome::Changed(_)
    ));
    assert_eq!(fs::read(original).unwrap(), b"original");
    assert_eq!(fs::read(late).unwrap(), b"late");
}
