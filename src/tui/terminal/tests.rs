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
        backend
            .draw(|frame| review.draw(frame, area, palette, Glyphs::Ascii))
            .unwrap();
        let preview = backend
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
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
        backend
            .draw(|frame| review.draw(frame, area, palette, Glyphs::Ascii))
            .unwrap();
        let preview = backend
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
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
