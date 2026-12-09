use super::*;

use std::{fs, ops::ControlFlow};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::backend::TestBackend;

use crate::{
    palette::{ColorDepth, Theme},
    scan::NativeSnapshotProvider,
    tui::Glyphs,
};

fn key(code: KeyCode, modifiers: KeyModifiers) -> Event {
    Event::Key(KeyEvent::new(code, modifiers))
}

#[test]
fn tree_worker_distinguishes_changed_watermark_from_other_failures() {
    let changed: FrameError = crate::api::Error::Response {
        status: 409,
        code: "watermark_changed".into(),
        message: "changed".into(),
    }
    .into();
    assert!(matches!(tree_work_error(changed), TreeWorkError::Changed));
    let unavailable: FrameError = crate::api::Error::Timeout.into();
    assert!(matches!(
        tree_work_error(unavailable),
        TreeWorkError::Other(_)
    ));
}

#[test]
fn ranked_session_recovery_retries_once_per_scope_and_revision() {
    use crate::file_type::RemoteTypeError;

    let mut workspace = Workspace::default();
    let mut key = TypeLoadKey {
        source: PathBuf::from("root"),
        source_object: None,
        browse: crate::snapshot::EntryId(1),
        browse_object: None,
        revision: Revision(7),
    };
    assert!(workspace.retry_rank_failure(&key, &RemoteTypeError::SessionUnavailable));
    assert!(!workspace.retry_rank_failure(&key, &RemoteTypeError::RankUnavailable));
    key.revision = Revision(8);
    assert!(!workspace.retry_rank_failure(&key, &RemoteTypeError::Changed));
    assert!(workspace.retry_rank_failure(&key, &RemoteTypeError::RankUnavailable));
    assert!(!workspace.retry_rank_failure(&key, &RemoteTypeError::SessionUnavailable));
}

#[test]
fn selection_results_do_not_cross_sources_at_the_same_revision() {
    let temp = tempfile::tempdir().unwrap();
    let first = temp.path().join("first");
    let second = temp.path().join("second");
    fs::create_dir(&first).unwrap();
    fs::create_dir(&second).unwrap();
    let first = NativeSnapshotProvider
        .scan(&first, None, |_| ControlFlow::Continue(()))
        .unwrap();
    let second = NativeSnapshotProvider
        .scan(&second, None, |_| ControlFlow::Continue(()))
        .unwrap();
    let key = SelectionKey {
        generation: 4,
        revision: Revision(7),
        root: first.root().path.clone(),
        root_object: first.root().object,
    };
    assert!(key.matches(4, Some(Revision(7)), first.root()));
    assert!(!key.matches(4, Some(Revision(7)), second.root()));
    assert!(!key.matches(5, Some(Revision(7)), first.root()));
    assert!(!key.matches(4, Some(Revision(8)), first.root()));
}

async fn wait(workspace: &mut Workspace) -> Option<Arc<Snapshot>> {
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let (changed, refreshed) = workspace
                .review
                .as_mut()
                .unwrap()
                .poll(&mut workspace.selection)
                .unwrap();
            if changed {
                return refreshed;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap()
}

fn review_text(
    review: &mut Review,
    terminal: &mut Terminal<TestBackend>,
    palette: TerminalPalette,
) -> String {
    terminal
        .draw(|frame| review.draw(frame, frame.area(), palette, Glyphs::Ascii))
        .unwrap();
    terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect()
}

#[tokio::test]
async fn focused_tree_cleanup_defaults_no_and_applies_only_the_marked_targets() {
    let palette = TerminalPalette {
        theme: Theme::Dark,
        depth: ColorDepth::Monochrome,
    };
    let area = Rect::new(0, 0, 120, 40);
    let plain = KeyModifiers::NONE;
    for vim in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let focused = root.join("focused");
        let marked = root.join("marked");
        fs::write(&focused, b"focus").unwrap();
        fs::write(&marked, b"mark").unwrap();
        let source = Arc::new(
            NativeSnapshotProvider
                .scan(&root, None, |_| ControlFlow::Continue(()))
                .unwrap(),
        );
        let id = |path| {
            source
                .entries()
                .find(|entry| &entry.path == path)
                .unwrap()
                .id
        };
        let mut app = MapApp::shared(
            source.clone(),
            Options::default(),
            TerminalMapSource::new(palette),
        );
        app.input.set_workspace_available(true, false);
        app.set_vim(vim);
        app.event(key(KeyCode::F(2), plain), area, 2.0).unwrap();
        app.prepare_tree(12)
            .reveal_entries(&source, [id(&focused)], 12);
        let mut workspace = Workspace {
            local: true,
            ..Workspace::default()
        };
        assert_eq!(
            app.event(key(KeyCode::Delete, plain), area, 2.0).unwrap(),
            Outcome::Review
        );
        workspace
            .open_review(Some(&mut app), vim, Some(CleanupMode::Trash))
            .unwrap();
        wait(&mut workspace).await;
        let mut backend = Terminal::new(TestBackend::new(area.width, area.height)).unwrap();
        let review = workspace.review.as_mut().unwrap();
        let preview = review_text(review, &mut backend, palette);
        assert!(
            preview.contains("[No]") && preview.contains("focused") && !preview.contains("marked")
        );
        assert_eq!(
            review.event(&key(KeyCode::Enter, plain)).unwrap(),
            Outcome::Quit
        );
        assert!(focused.exists() && marked.exists());
        assert!(workspace.selection.filesystem().is_empty());

        toggle_path(&mut workspace.selection, &source, id(&marked), vec![]);
        assert_eq!(
            app.event(key(KeyCode::Delete, KeyModifiers::CONTROL), area, 2.0)
                .unwrap(),
            Outcome::ReviewPermanent
        );
        workspace
            .open_review(Some(&mut app), vim, Some(CleanupMode::Permanent))
            .unwrap();
        wait(&mut workspace).await;
        let review = workspace.review.as_mut().unwrap();
        let preview = review_text(review, &mut backend, palette);
        assert!(
            preview.contains("Permanent deletion")
                && preview.contains("[No]")
                && preview.contains("marked")
                && !preview.contains("focused")
        );
        review.event(&key(KeyCode::Char('y'), plain)).unwrap();
        assert!(marked.exists());
        review.event(&key(KeyCode::Enter, plain)).unwrap();
        let refreshed = wait(&mut workspace).await.unwrap();
        assert!(focused.exists() && !marked.exists());
        assert!(workspace.selection.filesystem().is_empty());
        assert!(refreshed.entries().any(|entry| entry.path == focused));
        assert!(!refreshed.entries().any(|entry| entry.path == marked));
        app.replace_snapshot(refreshed);
        assert_eq!(app.tree_cursor(), Some(id(&focused)));
    }
}

#[tokio::test]
async fn indexed_review_keeps_the_displayed_revision_when_the_map_advances() {
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    let path = root.join("reviewed");
    fs::write(&path, b"before").unwrap();
    let scan = |previous| {
        Arc::new(
            NativeSnapshotProvider
                .scan(&root, previous, |_| ControlFlow::Continue(()))
                .unwrap(),
        )
    };
    let initial = scan(None);
    let id = initial
        .entries()
        .find(|entry| entry.path == path)
        .unwrap()
        .id;
    let palette = TerminalPalette {
        theme: Theme::Dark,
        depth: ColorDepth::Monochrome,
    };
    let mut app = MapApp::shared(
        initial.clone(),
        Options::default(),
        TerminalMapSource::new(palette),
    );
    app.jump(id);
    app.revision = Some(Revision(21));
    let pending = LiveView {
        snapshot: Some(initial.clone()),
        revision: app.revision,
        catching_up: true,
        ..LiveView::default()
    };
    assert_eq!(pending.status(app.revision), "Refreshing · revision 21");
    let mut workspace = Workspace::default();
    workspace
        .open_review(Some(&mut app), false, Some(CleanupMode::Permanent))
        .unwrap();
    wait(&mut workspace).await;
    fs::write(&path, b"next revision").unwrap();
    app.replace_snapshot(scan(Some(&initial)));
    app.revision = Some(Revision(22));

    let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
    let review = workspace.review.as_mut().unwrap();
    let preview = review_text(review, &mut terminal, palette);
    assert!(preview.contains("Reviewed index revision 21"));
    assert!(!preview.contains("Reviewed index revision 22"));
    assert!(preview.contains("filesystem execution requires a local scan"));
    review
        .event(&key(KeyCode::Char('y'), KeyModifiers::NONE))
        .unwrap();
    assert_eq!(
        review
            .event(&key(KeyCode::Enter, KeyModifiers::NONE))
            .unwrap(),
        Outcome::Wait
    );
    assert!(!review.executing());
    assert_eq!(fs::read(&path).unwrap(), b"next revision");
}

#[tokio::test]
async fn file_shortcuts_keep_docker_marks_in_the_combined_review() {
    use crate::cleanup::CleanupTarget;

    let fixture = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(fixture.path()).unwrap();
    let focused = root.join("focused-file-fixture.txt");
    let marked = root.join("marked-file-fixture.txt");
    for path in [&focused, &marked] {
        fs::write(path, b"x").unwrap();
    }
    let snapshot = Arc::new(
        NativeSnapshotProvider
            .scan(&root, None, |_| ControlFlow::Continue(()))
            .unwrap(),
    );
    let id = |path: &Path| {
        snapshot
            .entries()
            .find(|entry| entry.path == path)
            .unwrap()
            .id
    };
    let palette = TerminalPalette {
        theme: Theme::Dark,
        depth: ColorDepth::Monochrome,
    };
    let mut app = MapApp::shared(
        snapshot.clone(),
        Options::default(),
        TerminalMapSource::new(palette),
    );
    app.input.set_workspace_available(true, false);
    app.jump(id(&focused));
    assert_eq!(app.active_entry().unwrap().id, id(&focused));
    let area = Rect::new(0, 0, 120, 40);
    let mut backend = Terminal::new(TestBackend::new(area.width, area.height)).unwrap();
    let mut workspace = Workspace {
        local: true,
        ..Workspace::default()
    };
    let image = "disposable-docker-fixture";
    workspace
        .selection
        .flag_docker(crate::docker::DockerObject::dangling_test_image(image));

    for mark_file in [false, true] {
        if mark_file {
            toggle_path(&mut workspace.selection, &snapshot, id(&marked), vec![]);
        }
        for (modifier, action, mode) in [
            (KeyModifiers::NONE, Outcome::Review, CleanupMode::Trash),
            (
                KeyModifiers::CONTROL,
                Outcome::ReviewPermanent,
                CleanupMode::Permanent,
            ),
        ] {
            assert_eq!(
                app.event(key(KeyCode::Delete, modifier), area, 2.0)
                    .unwrap(),
                action
            );
            workspace
                .open_review(Some(&mut app), false, Some(mode))
                .unwrap();
            wait(&mut workspace).await;
            let review = workspace.review.as_mut().unwrap();
            let preview = review_text(review, &mut backend, palette);
            assert!(preview.contains("[No]"));
            let plan = review.plan();
            assert_eq!(plan.mode(), mode);
            let [row] = plan.rows() else {
                panic!("expected one filesystem target");
            };
            let expected = if mark_file { &marked } else { &focused };
            assert_eq!(row.target, CleanupTarget::Filesystem(expected.clone()));
            assert_eq!(
                review
                    .event(&key(KeyCode::Enter, KeyModifiers::NONE))
                    .unwrap(),
                Outcome::Quit,
            );
        }
    }

    workspace.open_review(Some(&mut app), false, None).unwrap();
    wait(&mut workspace).await;
    let review = workspace.review.as_mut().unwrap();
    let [file_row, docker_row] = review.plan().rows() else {
        panic!("expected both provider targets");
    };
    assert_eq!(file_row.target, CleanupTarget::Filesystem(marked.clone()));
    assert!(matches!(&docker_row.target, CleanupTarget::Docker(object) if object.id() == image));
    assert_eq!(workspace.selection.docker().len(), 1);
    assert!(focused.exists() && marked.exists());
}
