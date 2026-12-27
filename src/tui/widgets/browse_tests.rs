use super::*;

use std::{
    fs,
    ops::ControlFlow,
    path::Path,
    time::{Duration, UNIX_EPOCH},
};

use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use ratatui::{Terminal, backend::TestBackend};

use crate::{
    cleanup::CleanupSelection,
    palette::{ColorDepth, TerminalPalette, Theme as PaletteTheme},
    scan::NativeSnapshotProvider,
    tui::{Outcome, TerminalMapSource, cleanup::toggle_path},
};

const WIDE: Rect = Rect::new(0, 0, 120, 40);

fn key(app: &mut MapApp<'_, TerminalMapSource>, code: KeyCode, modifiers: KeyModifiers) -> Outcome {
    key_in(app, WIDE, code, modifiers)
}

fn key_in(
    app: &mut MapApp<'_, TerminalMapSource>,
    area: Rect,
    code: KeyCode,
    modifiers: KeyModifiers,
) -> Outcome {
    app.event(Event::Key(KeyEvent::new(code, modifiers)), area, 2.0)
        .unwrap()
}

fn id(snapshot: &Snapshot, path: &Path) -> EntryId {
    snapshot
        .entries()
        .find(|entry| entry.path == path)
        .unwrap()
        .id
}

fn screen(app: &mut MapApp<'_, TerminalMapSource>) -> Vec<String> {
    let mut terminal = Terminal::new(TestBackend::new(WIDE.width, WIDE.height)).unwrap();
    terminal
        .draw(|frame| app.draw(frame, 2.0).unwrap())
        .unwrap();
    terminal
        .backend()
        .buffer()
        .content()
        .chunks(usize::from(WIDE.width))
        .map(|line| line.iter().map(|cell| cell.symbol()).collect())
        .collect()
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
    assert_eq!(app.panels.focus(), Pane::Tree);
    key(&mut app, KeyCode::Tab, KeyModifiers::NONE);
    assert_eq!(app.panels.focus(), Pane::Map);
    key(&mut app, KeyCode::BackTab, KeyModifiers::SHIFT);
    assert_eq!(app.panels.focus(), Pane::Tree);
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
    assert_eq!(app.state().browse_root(), nested_id);
    assert_eq!(app.panels.focus(), Pane::Tree);
    assert_eq!(
        key(&mut app, KeyCode::Enter, KeyModifiers::SHIFT),
        Outcome::Wait
    );

    key(&mut app, KeyCode::BackTab, KeyModifiers::SHIFT);
    assert_eq!(app.panels.focus(), Pane::Map);
    app.select(TileId::Entry(child_id));
    key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(app.state().root(), child_id);
    assert_eq!(app.state().browse_root(), nested_id);
    let rendering = screen(&mut app);
    assert!(rendering[0].starts_with(&format!("Root {}", tui_path(&nested, app.options.glyphs))));
    assert_eq!(rendering[1].trim_end(), "> next");
    assert!(!rendering[2].contains("middle"));
    let updated = scanner
        .scan(&root, Some(&source), |_| ControlFlow::Continue(()))
        .unwrap();
    app.replace_snapshot(Arc::new(updated));
    assert_eq!(app.state().browse_root(), nested_id);
    let rendering_after = screen(&mut app);
    assert_eq!(rendering[0], rendering_after[0]);
    assert_eq!(rendering[1], rendering_after[1]);
    key(&mut app, KeyCode::Backspace, KeyModifiers::NONE);
    assert_eq!(app.state().root(), nested_id);
    app.select(TileId::Entry(child_id));
    key(&mut app, KeyCode::Enter, KeyModifiers::SHIFT);
    assert_eq!(app.state().root(), child_id);
    assert!(
        screen(&mut app)[0].starts_with(&format!("Root {}", tui_path(&child, app.options.glyphs)))
    );
    let (_, first_history) = app.switch_root(second.clone(), None).unwrap();
    app.select(TileId::Entry(id(&second, &other.join("folder"))));
    key(&mut app, KeyCode::Enter, KeyModifiers::SHIFT);
    assert_eq!(app.snapshot.root().path, other);
    assert_ne!(app.state().root(), second.root().id);
    assert!(screen(&mut app)[0].starts_with(&format!(
        "Root {}",
        tui_path(&other.join("folder"), app.options.glyphs)
    )));
    app.switch_root(source.clone(), Some(first_history))
        .unwrap();
    app.sync_selection(&marks);
    assert_eq!(app.state().root(), child_id);
    key(&mut app, KeyCode::Backspace, KeyModifiers::NONE);
    assert_eq!(app.state().root(), nested_id);
    key(&mut app, KeyCode::Char('['), KeyModifiers::CONTROL);
    assert_eq!(app.state().root(), source.root().id);
    assert_eq!(app.state().browse_root(), source.root().id);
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
fn open_group_details_follow_surviving_members_after_refresh() {
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    let child = root.join("directory");
    fs::create_dir(&child).unwrap();
    let anchor = root.join("anchor");
    let moving = root.join("moving");
    let survivor = root.join("survivor");
    fs::write(&anchor, b"four").unwrap();
    fs::write(&moving, b"moving").unwrap();
    fs::write(&survivor, b"ten-bytes!").unwrap();
    let scanner = NativeSnapshotProvider;
    let before = Arc::new(
        scanner
            .scan(&root, None, |_| ControlFlow::Continue(()))
            .unwrap(),
    );
    let anchor_id = id(&before, &anchor);
    let mut app = MapApp::shared(
        before.clone(),
        Options::default(),
        TerminalMapSource::new(TerminalPalette {
            theme: PaletteTheme::Dark,
            depth: ColorDepth::Monochrome,
        }),
    );
    app.open_group_page(
        TileId::Group(crate::map::GroupId {
            parent: before.root().id,
            anchor: anchor_id,
        }),
        vec![anchor_id, id(&before, &moving), id(&before, &survivor)],
    );
    let original = screen(&mut app);
    assert!(original[1].contains("Other items"));
    assert!(original.iter().any(|row| row.contains("App: 20 B")));

    fs::remove_file(anchor).unwrap();
    fs::rename(moving, child.join("moving")).unwrap();
    let after = Arc::new(
        scanner
            .scan(&root, Some(&before), |_| ControlFlow::Continue(()))
            .unwrap(),
    );
    app.replace_snapshot(after);
    let refreshed = screen(&mut app);
    assert!(refreshed[1].contains("Other items"));
    assert!(refreshed.iter().any(|row| row.contains("Members: 1")));
    assert!(refreshed.iter().any(|row| row.contains("App: 10 B")));
}

#[test]
fn upper_panes_leave_right_details_and_map_aligned_at_wide_sizes() {
    let mut panels = Panels::default();
    let without = Regions::new(WIDE, panels, false, false);
    panels.toggle(Pane::Tree);
    let tree_only = Regions::new(WIDE, panels, false, false);
    assert_eq!(tree_only.tree.width, WIDE.width);
    panels.toggle(Pane::Types);
    let wide = Regions::new(WIDE, panels, false, false);
    assert!(wide.tree.width > wide.types.width);
    assert_eq!(wide.tree.bottom(), wide.map.top());
    assert_eq!(wide.types.bottom(), wide.details.top());
    assert_eq!(wide.map.top(), wide.details.top());
    assert!(wide.map.right() < wide.details.left());
    panels.toggle(Pane::Tree);
    panels.toggle(Pane::Types);
    let hidden = Regions::new(WIDE, panels, false, false);
    assert_eq!(hidden.map, without.map);
    assert_eq!(hidden.details, without.details);

    panels.toggle(Pane::Tree);
    panels.toggle(Pane::Types);
    let narrow = Regions::new(Rect::new(0, 0, 40, 12), panels, false, false);
    assert_eq!(narrow.types.width, 40);
    assert!(narrow.tree.is_empty());
    assert_eq!(narrow.map.top(), narrow.types.bottom());
    assert!(narrow.details.top() >= narrow.map.bottom());
}

#[test]
fn tree_physical_page_and_parent_keys_follow_the_visible_rows_in_both_modes() {
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    let directory = root.join("directory");
    fs::create_dir(&directory).unwrap();
    fs::write(directory.join("needle"), b"inside").unwrap();
    for index in 0..48 {
        fs::write(root.join(format!("row-{index:02}")), b"fixture").unwrap();
    }
    let snapshot = Arc::new(
        NativeSnapshotProvider
            .scan(&root, None, |_| ControlFlow::Continue(()))
            .unwrap(),
    );
    let nested = id(&snapshot, &directory.join("needle"));
    let parent = id(&snapshot, &directory);
    let palette = TerminalPalette {
        theme: PaletteTheme::Dark,
        depth: ColorDepth::Monochrome,
    };
    for vim in [false, true] {
        let mut app = MapApp::shared(
            snapshot.clone(),
            Options::default(),
            TerminalMapSource::new(palette),
        );
        app.input.set_workspace_available(true, true);
        app.set_vim(vim);
        key(&mut app, KeyCode::F(2), KeyModifiers::NONE);
        let page = TreeWidget::row_capacity(app.tree_pane(WIDE));
        let visible: Vec<_> = app
            .prepare_tree(page)
            .rows(&snapshot, usize::MAX)
            .map(|row| row.entry.id)
            .collect();
        assert!(visible.len() > page * 2);
        assert_eq!(app.tree_cursor(), visible.first().copied());
        key(&mut app, KeyCode::PageDown, KeyModifiers::NONE);
        assert_eq!(app.tree_cursor(), Some(visible[page]));
        key(&mut app, KeyCode::PageUp, KeyModifiers::NONE);
        assert_eq!(app.tree_cursor(), visible.first().copied());
        key(&mut app, KeyCode::PageUp, KeyModifiers::NONE);
        assert_eq!(app.tree_cursor(), visible.first().copied());
        key(&mut app, KeyCode::End, KeyModifiers::NONE);
        assert_eq!(app.tree_cursor(), visible.last().copied());
        key(&mut app, KeyCode::PageDown, KeyModifiers::NONE);
        assert_eq!(app.tree_cursor(), visible.last().copied());
        let narrow = Rect::new(0, 0, 40, 12);
        let mut terminal = Terminal::new(TestBackend::new(narrow.width, narrow.height)).unwrap();
        app.event(Event::Resize(narrow.width, narrow.height), narrow, 2.0)
            .unwrap();
        terminal
            .draw(|frame| app.draw(frame, 2.0).unwrap())
            .unwrap();
        assert!(
            app.painted
                .tree_rows
                .iter()
                .any(|(_, id)| Some(*id) == app.tree_cursor())
        );
        key_in(&mut app, narrow, KeyCode::Home, KeyModifiers::NONE);
        assert_eq!(app.tree_cursor(), visible.first().copied());
        key_in(&mut app, narrow, KeyCode::Backspace, KeyModifiers::NONE);
        assert_eq!(app.tree_cursor(), visible.first().copied());

        app.prepare_tree(page)
            .reveal_entries(&snapshot, [nested], page);
        key(&mut app, KeyCode::Char('?'), KeyModifiers::NONE);
        key(&mut app, KeyCode::Backspace, KeyModifiers::NONE);
        key(&mut app, KeyCode::Delete, KeyModifiers::NONE);
        assert_eq!(app.tree_cursor(), Some(nested));
        key(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        key(&mut app, KeyCode::Backspace, KeyModifiers::NONE);
        assert_eq!(app.tree_cursor(), Some(parent));
        assert_eq!(app.panels.focus(), Pane::Tree);
        assert_eq!(app.state().root(), snapshot.root().id);

        key(&mut app, KeyCode::Char('/'), KeyModifiers::NONE);
        app.event(Event::Paste("needlex".into()), WIDE, 2.0)
            .unwrap();
        if vim {
            key(&mut app, KeyCode::Char('a'), KeyModifiers::NONE);
        }
        key(&mut app, KeyCode::Backspace, KeyModifiers::NONE);
        key(&mut app, KeyCode::Delete, KeyModifiers::NONE);
        key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(app.tree_cursor(), Some(nested));
        assert_eq!(app.state().root(), snapshot.root().id);
        let short: Vec<_> = app
            .prepare_tree(page)
            .rows(&snapshot, page)
            .map(|row| row.entry.id)
            .collect();
        assert!(short.len() < page);
        key(&mut app, KeyCode::Home, KeyModifiers::NONE);
        key(&mut app, KeyCode::PageDown, KeyModifiers::NONE);
        assert_eq!(app.tree_cursor(), short.last().copied());
        key(&mut app, KeyCode::PageUp, KeyModifiers::NONE);
        assert_eq!(app.tree_cursor(), short.first().copied());
    }
}

#[test]
fn details_keep_a_section_gap_and_local_timestamp_blocks_at_both_widths() {
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    let path = root.join("report.txt");
    fs::write(&path, vec![b'a'; 2048]).unwrap();
    fs::write(root.join("smaller.txt"), b"smaller").unwrap();
    let source = NativeSnapshotProvider
        .scan(&root, None, |_| ControlFlow::Continue(()))
        .unwrap();
    let file = id(&source, &path);
    let reference = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
    let modified = reference - Duration::from_secs(5 * 3600);
    let created = reference + Duration::from_secs(2 * 3600);
    let snapshot = Snapshot::new(
        source.root().id,
        source.entries().cloned().map(|mut entry| {
            if entry.id == file {
                entry.modified_at = Some(modified);
                entry.created_at = Some(created);
                entry.observed_at = None;
            }
            entry
        }),
        crate::snapshot::SnapshotTimes {
            reference_at: reference,
            ..source.times()
        },
        source.attribution(),
        source.issues().to_vec(),
    )
    .unwrap();
    let mut app = MapApp::new(
        &snapshot,
        Options {
            metric: ByteMetric::Apparent,
            ..Options::default()
        },
        TerminalMapSource::new(TerminalPalette {
            theme: PaletteTheme::Dark,
            depth: ColorDepth::Monochrome,
        }),
    );
    key(&mut app, KeyCode::Char('d'), KeyModifiers::NONE);
    let directory = screen(&mut app);
    let mut details = directory.clone();
    key(&mut app, KeyCode::PageDown, KeyModifiers::NONE);
    details.extend(screen(&mut app));
    let age = details
        .iter()
        .position(|line| line.trim_end() == "Age reference:")
        .unwrap();
    let scan_root = details
        .iter()
        .position(|line| line.trim_end() == "Scan root:")
        .unwrap();
    assert!(age < scan_root);
    let child = directory
        .iter()
        .position(|line| line.trim_end() == "Largest child:")
        .unwrap();
    assert_eq!(directory[child + 1].trim_end(), "report.txt  2.0 KiB");
    key(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    app.select(TileId::Entry(file));
    let dates = [modified, created].map(|t| {
        chrono::DateTime::<chrono::Local>::from(t)
            .format("%Y-%m-%d %H:%M:%S")
            .to_string()
    });
    for (area, inspect) in [(WIDE, false), (Rect::new(0, 0, 40, 24), true)] {
        if inspect {
            key_in(&mut app, area, KeyCode::Char('d'), KeyModifiers::NONE);
        }
        let regions = app.regions(area);
        let column = if inspect { 0 } else { regions.details.x };
        let mut terminal = Terminal::new(TestBackend::new(area.width, area.height)).unwrap();
        terminal
            .draw(|frame| app.draw_at(frame, area, 2.0, reference).unwrap())
            .unwrap();
        let buffer = terminal.backend().buffer();
        let rows: Vec<String> = (regions.details.y.min(regions.body.y)..area.bottom() - 1)
            .map(|y| {
                (column..area.right())
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect();
        assert!(rows[0].starts_with("Alloc: "));
        assert_eq!(rows[1], "App: 2.0 KiB");
        assert_eq!(
            &rows[3..13],
            [
                "Coverage: complete",
                "",
                "Modified:",
                dates[0].as_str(),
                "5 hours ago",
                "Created:",
                dates[1].as_str(),
                "in 2 hours",
                "Observed:",
                "unavailable",
            ],
        );
    }
}

#[test]
fn an_edit_refresh_updates_an_inactive_root_without_losing_its_cursor() {
    let temp = tempfile::tempdir().unwrap();
    let parent = fs::canonicalize(temp.path()).unwrap();
    let roots = [parent.join("first"), parent.join("second")];
    for directory in &roots {
        fs::create_dir(directory).unwrap();
        fs::write(directory.join("same.txt"), b"old").unwrap();
    }
    let scan = |root: &Path, previous: Option<&Snapshot>| {
        NativeSnapshotProvider
            .scan(root, previous, |_| ControlFlow::Continue(()))
            .unwrap()
    };
    let snapshots = roots.each_ref().map(|root| scan(root, None));
    let mut app = MapApp::from_roots(
        &snapshots,
        Options::default(),
        TerminalMapSource::new(TerminalPalette {
            theme: PaletteTheme::Dark,
            depth: ColorDepth::Monochrome,
        }),
    )
    .unwrap();
    let previous = app.shared_snapshot();
    let first = id(&previous, &roots[0].join("same.txt"));
    app.select(TileId::Entry(first));
    app.switch_local_root(true);
    assert_eq!(app.snapshot.root().path, roots[1]);
    fs::write(roots[0].join("same.txt"), b"updated while inactive").unwrap();
    let refreshed = Arc::new(scan(&roots[0], Some(&previous)));
    app.apply_local_refresh(&previous, refreshed);
    assert_eq!(app.snapshot.root().path, roots[1]);
    app.switch_local_root(false);
    assert_eq!(app.state().selection(), Some(TileId::Entry(first)));
    assert_eq!(
        app.snapshot.entry(first).unwrap().observed_bytes.apparent,
        Bytes::Known(22)
    );
    assert_eq!(app.snapshot.root().path, roots[0]);
}

#[test]
fn title_tracks_scanned_selection_and_elevation() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("file");
    fs::write(&file, [0u8; 32]).unwrap();
    let snapshot = NativeSnapshotProvider
        .scan(temp.path(), None, |_| ControlFlow::Continue(()))
        .unwrap();
    let palette = TerminalPalette {
        theme: PaletteTheme::Dark,
        depth: ColorDepth::Monochrome,
    };
    let mut app = MapApp::new(
        &snapshot,
        Options::default(),
        TerminalMapSource::new(palette),
    );
    app.elevated = false;
    assert!(app.terminal_title().starts_with("zdirstat ("));
    assert!(app.terminal_title().ends_with("0 B selected)"));
    let mut marks = CleanupSelection::default();
    toggle_path(&mut marks, &snapshot, id(&snapshot, &file), vec![]);
    app.sync_selection(&marks);
    assert!(!app.terminal_title().ends_with("0 B selected)"));
    toggle_path(&mut marks, &snapshot, id(&snapshot, &file), vec![]);
    app.sync_selection(&marks);
    assert!(app.terminal_title().ends_with("0 B selected)"));
    app.set_selection_summary(Some((
        Counts {
            files: 1,
            directories: 0,
        },
        ByteSizes {
            apparent: Bytes::Known(32),
            allocated: Bytes::Known(32),
        },
    )));
    assert!(app.terminal_title().ends_with("32 B selected)"));
    app.elevated = true;
    assert!(app.terminal_title().starts_with("(!) zdirstat ("));
    assert!(screen(&mut app)[0].contains(" (elevated privileges)"));
    assert_eq!(screen(&mut app)[1].trim_end(), "> .");
}

#[test]
fn elevated_root_header_preserves_root_label_across_narrow_viewports() {
    let now = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
    let root = Entry {
        id: EntryId(1),
        parent: None,
        path: Path::new("crowded-fixture").to_path_buf(),
        kind: EntryKind::Directory,
        object: None,
        observed_bytes: ByteSizes {
            apparent: Bytes::Known(0),
            allocated: Bytes::Known(0),
        },
        subtree_bytes: ByteSizes {
            apparent: Bytes::Known(0),
            allocated: Bytes::Known(0),
        },
        descendants: Counts {
            files: 0,
            directories: 0,
        },
        observed_at: Some(now),
        modified_at: None,
        created_at: None,
        coverage: Coverage::Complete,
        stale: false,
    };
    let snapshot = Snapshot::new(
        EntryId(1),
        [root],
        crate::snapshot::SnapshotTimes {
            started_at: now,
            finished_at: now,
            reference_at: now,
        },
        crate::snapshot::ByteAttribution::OncePerObject,
        Vec::new(),
    )
    .unwrap();
    let palette = TerminalPalette {
        theme: PaletteTheme::Dark,
        depth: ColorDepth::Monochrome,
    };
    let mut app = MapApp::new(
        &snapshot,
        Options::default(),
        TerminalMapSource::new(palette),
    );
    app.elevated = true;

    let render_row0 = |app: &mut MapApp<'_, TerminalMapSource>, width: u16, height: u16| {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| app.draw(frame, 2.0).unwrap())
            .unwrap();
        let buf = terminal.backend().buffer();
        (0..width).map(|x| buf[(x, 0)].symbol()).collect::<String>()
    };

    // Wide and standard viewports show both the root label and the full elevation notice.
    let wide = render_row0(&mut app, 120, 40);
    assert_eq!(
        wide.trim_end(),
        "Root crowded-fixture (elevated privileges)"
    );
    let standard = render_row0(&mut app, 80, 24);
    assert_eq!(
        standard.trim_end(),
        "Root crowded-fixture (elevated privileges)"
    );

    // Narrow 40-col split viewport keeps the root basename intact and abbreviates the suffix.
    let small_split = render_row0(&mut app, 40, 12);
    assert!(small_split.contains("crowded-fixture"), "{small_split:?}");
    assert_eq!(small_split.trim_end(), "Root crowded-fixture (!)");

    // Tiny viewport drops the elevation suffix so the root path tail remains visible.
    let too_small = render_row0(&mut app, 12, 4);
    assert_eq!(too_small, "Root ...ture");

    // Single-row viewport splits width in half (20 cols for root): fits root without crowding it.
    let one_row = render_row0(&mut app, 40, 1);
    assert!(one_row.starts_with("Root crowded-fixture"), "{one_row:?}");
}
