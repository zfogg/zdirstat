use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};

use zdirstat::{
    cleanup::{CleanupMode, CleanupOutcome, CleanupSelection, CleanupTarget, FilesystemMark},
    docker::DockerEngine,
    scan::NativeSnapshotProvider,
    snapshot::{Bytes, LocalSnapshotProvider, Snapshot},
};

fn mark(snapshot: &Snapshot, relative: &str) -> FilesystemMark {
    let path = snapshot.root().path.join(relative);
    let entry = snapshot.entries().find(|entry| entry.path == path).unwrap();
    FilesystemMark::from_snapshot(snapshot, entry.id, vec![format!("fixture {relative}")]).unwrap()
}

#[test]
fn preserves_marks_across_rescans_and_refuses_to_rebind_replacements() {
    let temp = tempfile::tempdir().unwrap();
    fs::write(temp.path().join("old"), "original").unwrap();
    let before = NativeSnapshotProvider.open(temp.path()).unwrap();
    let old = mark(&before, "old");
    let mut selection = CleanupSelection::default();
    selection.flag_filesystem(old.clone());
    assert!(
        old.resolve(&NativeSnapshotProvider.open(temp.path()).unwrap())
            .is_some()
    );
    assert!(
        selection.plan(None, CleanupMode::Trash).rows()[0]
            .blocked
            .is_some()
    );
    fs::rename(temp.path().join("old"), temp.path().join("moved")).unwrap();
    fs::write(temp.path().join("old"), "replacement").unwrap();
    let after = NativeSnapshotProvider.open(temp.path()).unwrap();
    selection.flag_filesystem(mark(&after, "old"));
    let plan = selection.plan(Some(&after), CleanupMode::Permanent);
    assert!(old.resolve(&after).is_none());
    assert!(plan.rows()[0].blocked.is_some());
    assert!(plan.confirm("DELETE PERMANENTLY").is_err());
    selection.unflag(&CleanupTarget::Filesystem(old.path().to_owned()));
    assert!(selection.filesystem().is_empty());
    assert!(FilesystemMark::from_snapshot(&after, after.root().id, Vec::new()).is_none());
}

#[test]
fn confirms_exact_union_and_reclaims_only_all_selected_hard_links() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::create_dir_all(root.join("a/nested")).unwrap();
    fs::create_dir(root.join("elsewhere")).unwrap();
    fs::write(root.join("a/nested/file"), vec![b'x'; 16_384]).unwrap();
    fs::hard_link(root.join("a/nested/file"), root.join("elsewhere/alias")).unwrap();
    fs::write(root.join("unselected"), "keep").unwrap();
    let snapshot = NativeSnapshotProvider.open(root).unwrap();
    let mut selection = CleanupSelection::default();
    for path in ["a", "a/nested/file", "elsewhere/alias", "elsewhere/alias"] {
        selection.flag_filesystem(mark(&snapshot, path));
    }
    let plan = selection.plan(Some(&snapshot), CleanupMode::Permanent);
    assert_eq!(plan.rows().len(), 2);
    assert_eq!(plan.rows()[0].members.len(), 2);
    assert_eq!(
        plan.rows()[0].reasons,
        ["fixture a", "fixture a/nested/file"]
    );
    assert_eq!(plan.rows()[1].estimate, Bytes::Known(0));
    let allocated = snapshot
        .entries()
        .find(|entry| entry.path.ends_with("a/nested/file"))
        .unwrap()
        .observed_bytes
        .allocated;
    assert_eq!(plan.rows()[1].allocated, allocated);
    assert!(plan.rows()[1].unselected_links);
    let Bytes::Known(allocated) = allocated else {
        panic!("fixture file allocation is unavailable")
    };
    assert!(
        matches!(plan.filesystem_estimate(), Bytes::Known(bytes) | Bytes::Partial(bytes) if bytes >= allocated)
    );
    let plan = plan.confirm("TRASH").unwrap_err();
    assert!(root.join("a/nested/file").exists());
    let results =
        plan.confirm("DELETE PERMANENTLY")
            .unwrap()
            .execute(&DockerEngine::default(), |root| {
                assert!(!root.join("a").exists());
                assert!(!root.join("elsewhere/alias").exists());
                assert_eq!(
                    NativeSnapshotProvider.open(root).unwrap().entries().len(),
                    3
                );
                Ok(())
            });
    assert_eq!(results.refresh.len(), 1);
    assert!(
        results
            .items
            .iter()
            .all(|item| item.outcome == CleanupOutcome::Removed)
    );
    assert_eq!(results.items[0].changed_paths.len(), 3);
    assert_eq!(fs::read(root.join("unselected")).unwrap(), b"keep");
}

#[test]
fn refuses_a_new_member_and_reports_gone_and_removed_individually() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::create_dir(root.join("directory")).unwrap();
    fs::write(root.join("directory/first"), "keep").unwrap();
    fs::write(root.join("gone"), "gone").unwrap();
    fs::write(root.join("remove"), "remove").unwrap();
    let snapshot = NativeSnapshotProvider.open(root).unwrap();
    let mut selection = CleanupSelection::default();
    for path in ["directory", "gone", "remove"] {
        selection.flag_filesystem(mark(&snapshot, path));
    }
    let plan = selection.plan(Some(&snapshot), CleanupMode::Trash);
    fs::write(root.join("directory/new"), "later").unwrap();
    fs::remove_file(root.join("gone")).unwrap();
    let plan = plan.with_mode(CleanupMode::Permanent);
    assert!(
        plan.rows()[0]
            .members
            .iter()
            .all(|member| !member.ends_with("new"))
    );
    let results = plan
        .confirm("DELETE PERMANENTLY")
        .unwrap()
        .execute(&DockerEngine::default(), |_| {
            Err("fixture refresh failure".into())
        });
    assert!(matches!(
        results.items[0].outcome,
        CleanupOutcome::Changed(_)
    ));
    assert_eq!(results.items[1].outcome, CleanupOutcome::Gone);
    assert_eq!(results.items[2].outcome, CleanupOutcome::Removed);
    assert_eq!(
        results.refresh[0].error.as_deref(),
        Some("fixture refresh failure")
    );
    assert!(root.join("directory/first").exists());
    assert!(root.join("directory/new").exists());
    assert!(!root.join("remove").exists());
}

#[cfg(unix)]
#[test]
fn a_native_root_with_an_alias_above_it_is_pinned_at_review() {
    let temp = tempfile::tempdir().unwrap();
    let real = temp.path().join("real");
    let replacement = temp.path().join("replacement");
    for tree in [&real, &replacement] {
        fs::create_dir_all(tree.join("scope")).unwrap();
        fs::write(tree.join("scope/item"), b"keep").unwrap();
    }
    let alias = temp.path().join("alias");
    std::os::unix::fs::symlink(&real, &alias).unwrap();
    let snapshot = NativeSnapshotProvider.open(&alias.join("scope")).unwrap();
    let mut selection = CleanupSelection::default();
    selection.flag_filesystem(mark(&snapshot, "item"));
    let plan = selection.plan(Some(&snapshot), CleanupMode::Permanent);
    assert!(plan.rows()[0].blocked.is_none());
    fs::remove_file(&alias).unwrap();
    std::os::unix::fs::symlink(&replacement, &alias).unwrap();

    let results = plan
        .confirm("DELETE PERMANENTLY")
        .unwrap()
        .execute(&DockerEngine::default(), |_| {
            panic!("refresh scope was redirected")
        });
    assert!(matches!(
        results.items[0].outcome,
        CleanupOutcome::Changed(_)
    ));
    assert!(results.refresh[0].error.is_some());
    assert!(real.join("scope/item").exists());
    assert!(replacement.join("scope/item").exists());
}

#[cfg(unix)]
#[test]
fn refuses_a_symlink_and_its_parent_group_without_following_it() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("scan");
    let group = root.join("group");
    fs::create_dir_all(&group).unwrap();
    let external = temp.path().join("outside");
    fs::write(&external, "keep").unwrap();
    std::os::unix::fs::symlink(&external, group.join("link")).unwrap();
    let snapshot = NativeSnapshotProvider.open(&root).unwrap();
    let mut selection = CleanupSelection::default();
    selection.flag_filesystem(mark(&snapshot, "group"));
    selection.flag_filesystem(mark(&snapshot, "group/link"));
    let plan = selection.plan(Some(&snapshot), CleanupMode::Permanent);
    assert!(plan.rows().iter().all(|row| row.blocked.is_some()));
    assert_eq!(fs::read(external).unwrap(), b"keep");
}

fn cleanup(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_zdirstat"));
    command.args(["cleanup", "--root"]).arg(root);
    command
}

fn respond(command: &mut Command, confirmation: &[u8]) -> Output {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(confirmation).unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn cli_previews_cancels_and_executes_only_with_the_matching_phrase() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::create_dir(root.join("group")).unwrap();
    fs::write(root.join("group/child"), "discard").unwrap();
    let preview = cleanup(root)
        .args(["--path", "group", "--path", "group/child"])
        .output()
        .unwrap();
    assert!(preview.status.success(), "{preview:?}");
    let text = String::from_utf8_lossy(&preview.stdout);
    for expected in [
        "Trash | 1 targets",
        "1 member(s)",
        "child",
        "coverage complete",
    ] {
        assert!(text.contains(expected), "{text}");
    }
    let wrong = respond(
        cleanup(root).args(["--path", "group", "--execute", "--permanent"]),
        b"TRASH\n",
    );
    assert!(wrong.status.success(), "{wrong:?}");
    assert!(String::from_utf8_lossy(&wrong.stdout).contains("Cleanup cancelled."));
    assert!(root.join("group/child").is_file());
    let executed = respond(
        cleanup(root).args(["--path", "group", "--execute", "--permanent"]),
        b"DELETE PERMANENTLY\n",
    );
    assert!(executed.status.success(), "{executed:?}");
    assert!(String::from_utf8_lossy(&executed.stdout).contains("Rescanned"));
    assert!(!root.join("group").exists());
    assert!(
        !cleanup(root)
            .args(["--path", "."])
            .output()
            .unwrap()
            .status
            .success()
    );
}

mod extensive {
    use super::*;

    #[test]
    #[ignore = "extensive"]
    fn cli_moves_disposable_file_to_native_trash() {
        let temp = tempfile::Builder::new()
            .prefix("zdirstat-trash-12-")
            .tempdir()
            .unwrap();
        let name = temp.path().file_name().unwrap().to_str().unwrap();
        let original = temp.path().join(name);
        fs::write(&original, "recycle only this fixture").unwrap();
        #[allow(unused_mut)]
        let mut command = cleanup(temp.path());
        #[cfg(target_os = "linux")]
        command.env("XDG_DATA_HOME", temp.path().join("data"));
        let output = respond(command.args(["--path", name, "--execute"]), b"TRASH\n");
        assert!(output.status.success(), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stdout).contains("Trashed"));
        assert!(!original.exists());
        #[cfg(windows)]
        {
            let items: Vec<_> = trash::os_limited::list()
                .unwrap()
                .into_iter()
                .filter(|item| item.name == name && item.original_parent == temp.path())
                .collect();
            assert_eq!(items.len(), 1);
            trash::os_limited::restore_all(items).unwrap();
            assert_eq!(fs::read(&original).unwrap(), b"recycle only this fixture");
        }
        #[cfg(target_os = "linux")]
        assert_eq!(
            fs::read(temp.path().join("data/Trash/files").join(name)).unwrap(),
            b"recycle only this fixture"
        );
        #[cfg(target_os = "macos")]
        {
            let trashed = std::env::home_dir().unwrap().join(".Trash").join(name);
            assert_eq!(fs::read(&trashed).unwrap(), b"recycle only this fixture");
            fs::rename(trashed, original).unwrap();
        }
    }
}
