use super::*;

use std::{fs, ops::ControlFlow, path::Path};

use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};

use crate::{
    cleanup::CleanupSelection,
    palette::{ColorDepth, TerminalPalette, Theme as PaletteTheme},
    scan::NativeSnapshotProvider,
    tui::{Outcome, TerminalMapSource, cleanup::toggle_path},
};

const WIDE: Rect = Rect::new(0, 0, 120, 40);

fn key(app: &mut MapApp<'_, TerminalMapSource>, code: KeyCode, modifiers: KeyModifiers) -> Outcome {
    app.event(Event::Key(KeyEvent::new(code, modifiers)), WIDE, 2.0)
        .unwrap()
}

fn id(snapshot: &Snapshot, path: &Path) -> EntryId {
    snapshot
        .entries()
        .find(|entry| entry.path == path)
        .unwrap()
        .id
}

#[test]
fn tree_enter_is_local_and_promotion_preserves_scope_history_marks_and_focus() {
    let temp = tempfile::tempdir().unwrap();
    let parent = fs::canonicalize(temp.path()).unwrap();
    let root = parent.join("scope-one");
    let nested = root.join("branch/middle/current");
    let child = nested.join("next");
    let other = parent.join("scope-two");
    fs::create_dir_all(&child).unwrap();
    fs::create_dir_all(other.join("folder")).unwrap();
    let keep = root.join("saved");
    fs::write(&keep, b"Keep").unwrap();
    let scanner = NativeSnapshotProvider;
    let scan = |path: &Path| {
        Arc::new(
            scanner
                .scan(path, None, |_| ControlFlow::Continue(()))
                .unwrap(),
        )
    };
    let source = scan(&root);
    let second = scan(&other);
    let nested_id = id(&source, &nested);
    let child_id = id(&source, &child);
    let keep_id = id(&source, &keep);
    let palette = TerminalPalette {
        theme: PaletteTheme::Dark,
        depth: ColorDepth::Monochrome,
    };
    let mut app = MapApp::shared(
        source.clone(),
        Options::default(),
        TerminalMapSource::new(palette),
    );
    app.input.set_workspace_available(true, true);
    app.select(TileId::Entry(keep_id));
    key(&mut app, KeyCode::Char('+'), KeyModifiers::NONE);
    let original = app.state().viewport();
    let mut marks = CleanupSelection::default();
    toggle_path(&mut marks, &source, keep_id, vec![]);
    app.sync_selection(&marks);

    key(&mut app, KeyCode::F(2), KeyModifiers::NONE);
    app.prepare_tree(12)
        .reveal_entries(&source, [nested_id], 12);
    key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    key(&mut app, KeyCode::Right, KeyModifiers::NONE);
    key(&mut app, KeyCode::Left, KeyModifiers::NONE);
    assert_eq!(app.panels.focus(), Pane::Tree);
    assert_eq!(app.state().root(), source.root().id);

    app.prepare_tree(12)
        .reveal_entries(&source, [nested_id], 12);
    key(&mut app, KeyCode::Char('?'), KeyModifiers::NONE);
    key(&mut app, KeyCode::Enter, KeyModifiers::SHIFT);
    assert_eq!(app.state().root(), source.root().id);
    key(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert_eq!(
        key(&mut app, KeyCode::Enter, KeyModifiers::SHIFT),
        Outcome::Redraw
    );
    assert_eq!(app.state().root(), nested_id);
    assert_eq!(app.panels.focus(), Pane::Tree);
    assert_eq!(
        key(&mut app, KeyCode::Enter, KeyModifiers::SHIFT),
        Outcome::Wait
    );

    key(&mut app, KeyCode::BackTab, KeyModifiers::SHIFT);
    assert_eq!(app.panels.focus(), Pane::Map);
    app.select(TileId::Entry(child_id));
    key(&mut app, KeyCode::Enter, KeyModifiers::SHIFT);
    assert_eq!(app.state().root(), child_id);
    let (_, first_history, first_snapshot) = app.switch_root(second.clone(), None).unwrap();
    app.select(TileId::Entry(id(&second, &other.join("folder"))));
    key(&mut app, KeyCode::Enter, KeyModifiers::SHIFT);
    assert_eq!(app.snapshot.root().path, other);
    assert_ne!(app.state().root(), second.root().id);
    app.switch_root(source.clone(), Some((first_history, first_snapshot)))
        .unwrap();
    app.sync_selection(&marks);
    assert_eq!(app.state().root(), child_id);
    key(&mut app, KeyCode::Backspace, KeyModifiers::NONE);
    assert_eq!(app.state().root(), nested_id);
    key(&mut app, KeyCode::Char('['), KeyModifiers::CONTROL);
    assert_eq!(app.state().root(), source.root().id);
    assert_eq!(app.state().viewport(), original);
    assert_eq!(app.state().selection(), Some(TileId::Entry(keep_id)));
    assert!(app.flags.contains(&keep_id));

    app.input.set_types_available(true);
    key(&mut app, KeyCode::F(3), KeyModifiers::NONE);
    key(&mut app, KeyCode::Char('/'), KeyModifiers::NONE);
    assert!(matches!(app.context(), Context::Editor(_)));
    key(&mut app, KeyCode::BackTab, KeyModifiers::SHIFT);
    assert_eq!(app.panels.focus(), Pane::Types);
    assert!(matches!(app.context(), Context::Editor(_)));
    key(&mut app, KeyCode::Enter, KeyModifiers::SHIFT);
    assert_eq!(app.state().root(), source.root().id);
}

#[test]
fn upper_panes_leave_right_details_and_map_aligned_at_wide_sizes() {
    let mut panels = Panels::default();
    let without = Regions::new(WIDE, panels);
    panels.toggle(Pane::Tree);
    let tree_only = Regions::new(WIDE, panels);
    assert_eq!(tree_only.tree.width, WIDE.width);
    panels.toggle(Pane::Types);
    let wide = Regions::new(WIDE, panels);
    assert!(wide.tree.width > wide.types.width);
    assert_eq!(wide.tree.bottom(), wide.map.top());
    assert_eq!(wide.types.bottom(), wide.details.top());
    assert_eq!(wide.map.top(), wide.details.top());
    assert!(wide.map.right() < wide.details.left());
    panels.toggle(Pane::Tree);
    panels.toggle(Pane::Types);
    let hidden = Regions::new(WIDE, panels);
    assert_eq!(hidden.map, without.map);
    assert_eq!(hidden.details, without.details);

    panels.toggle(Pane::Tree);
    panels.toggle(Pane::Types);
    let narrow = Regions::new(Rect::new(0, 0, 40, 12), panels);
    assert_eq!(narrow.types.width, 40);
    assert!(narrow.tree.is_empty());
    assert_eq!(narrow.map.top(), narrow.types.bottom());
    assert!(narrow.details.top() >= narrow.map.bottom());
}
