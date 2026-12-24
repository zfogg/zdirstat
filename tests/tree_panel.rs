use std::{
    collections::BTreeSet,
    path::Path,
    time::{Duration, UNIX_EPOCH},
};

use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    Terminal,
    backend::TestBackend,
    buffer::Buffer,
    layout::Rect,
    style::{Modifier, Style},
    widgets::Widget,
};
use zdirstat::{
    map::Glyphs,
    palette::{ColorDepth, TerminalPalette, Theme as PaletteTheme},
    snapshot::{ByteMetric, ByteSizes, Bytes, Coverage, EntryId, EntryKind, ObjectId, Snapshot},
    tui::{
        MapApp, Options, Outcome, TerminalMapSource, Theme,
        panels::{CleanupMode, MarkTarget, Pane, PaneIntent, Panels},
        tree::{Expansion, TreeAction, TreeMotion, TreeQuery, TreeSort, TreeState, TreeWidget},
    },
};

#[path = "support/snapshot.rs"]
mod fixture;

#[test]
fn tree_uses_iec_sizes_and_local_dates_against_one_reference() {
    let base = fixture::snapshot(Path::new("seed"));
    let reference = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
    let modified = reference - Duration::from_secs(5 * 3600);
    let created = reference + Duration::from_secs(2 * 3600);
    let observed = reference - Duration::from_secs(60);
    let mut times = base.times();
    times.reference_at = reference;
    let snapshot = Snapshot::new(
        base.root().id,
        base.entries().map(|entry| {
            let mut entry = entry.clone();
            if entry.id == fixture::RECENT {
                entry.modified_at = Some(modified);
                entry.created_at = Some(created);
                entry.observed_at = Some(observed);
                entry.subtree_bytes = ByteSizes {
                    allocated: Bytes::Known(1024),
                    apparent: Bytes::Partial(439_143_629),
                };
            }
            entry
        }),
        times,
        base.attribution(),
        Vec::new(),
    )
    .unwrap();
    let mut state = TreeState::new(&snapshot, snapshot.root().id, ByteMetric::Allocated);
    state.reveal_entries(&snapshot, [fixture::RECENT], 8);
    let widget = TreeWidget {
        state: &state,
        snapshot: &snapshot,
        glyphs: Glyphs::Ascii,
        focused: true,
        base: Style::default(),
        focus: Style::default(),
        marked: &|_| false,
        highlighted: &|_| false,
    };
    let details = widget.details();
    let local_date = |instant| {
        chrono::DateTime::<chrono::Local>::from(instant)
            .format("%Y-%m-%d %H:%M:%S")
            .to_string()
    };
    let date_modified = local_date(modified);
    let date_created = local_date(created);
    assert_eq!(
        &details[1..7],
        [
            "Alloc: 1.0 KiB",
            "Apparent: 418.8 MiB partial",
            "",
            "Modified:",
            &date_modified,
            "5 hours ago",
        ]
    );
    assert_eq!(
        &details[7..13],
        [
            "Created:",
            &date_created,
            "in 2 hours",
            "Observed:",
            &local_date(observed),
            "1 minute ago",
        ]
    );
    for width in [120, 80, 40] {
        let area = Rect::new(0, 0, width, 10);
        let mut buf = Buffer::empty(area);
        widget.render_at(area, &mut buf, reference);
        let lines: Vec<_> = buf
            .content()
            .chunks(usize::from(width))
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
            .collect();
        let file = lines
            .iter()
            .find(|line| line.starts_with('>') && line.contains("current"))
            .unwrap();
        assert!(file.contains("1.0 KiB"));
        assert!(!file.contains("1024 B"));
        if width == 120 {
            assert!(
                file.contains(&format!("{date_modified} (5 hours ago)  ")),
                "{file}"
            );
            assert!(
                file.contains(&format!("{date_created} (in 2 hours)")),
                "{file}"
            );
        } else {
            assert!(lines[0].contains("d Dates"), "{:?}", lines[0]);
            assert!(!file.contains(&date_modified) && !file.contains(&date_created));
        }
    }
}

fn apply(tree: &mut TreeState, snapshot: &Snapshot, action: TreeAction) -> Option<PaneIntent> {
    tree.action(snapshot, action, 8).unwrap()
}

#[test]
fn tree_sort_cycle_uses_all_file_orders_without_selection_orders() {
    use zdirstat::util::sort::SortOrder;
    let mut sort = TreeSort::Size;
    for expected in [
        SortOrder::SizeLargest,
        SortOrder::SizeSmallest,
        SortOrder::ModifiedNewest,
        SortOrder::ModifiedOldest,
        SortOrder::CreatedNewest,
        SortOrder::CreatedOldest,
    ] {
        assert_eq!(sort.order(), Some(expected));
        sort = sort.next();
    }
    assert_eq!(sort, TreeSort::Size);
}

#[test]
fn panel_layout_focus_and_space_reclamation() {
    for (width, height) in [(120, 40), (80, 24), (40, 12)] {
        let body = Rect::new(3, 2, width, height);
        let mut panels = Panels::default();
        assert_eq!(panels.layout(body).map, body);
        panels.toggle(Pane::Tree);
        assert_eq!(panels.layout(body).tree.width, width);
        assert_eq!(panels.layout(body).map.width, width);
        panels.toggle(Pane::Types);
        let both = panels.layout(body);
        assert_eq!(both.map.width, width);
        assert_eq!(both.map.bottom(), body.bottom());
        if width == 120 {
            assert_eq!(both.tree.width, 80);
            assert_eq!(both.types.width, 39);
        } else {
            assert!(both.tree.is_empty());
            assert_eq!(both.types.width, width);
        }
        panels.cycle(true);
        assert_eq!(panels.focus(), Pane::Tree);
        assert!(!panels.layout(body).tree.is_empty());
        panels.toggle(Pane::Tree);
        assert_eq!(panels.focus(), Pane::Map);
        assert_eq!(panels.layout(body).types.width, width);
        panels.toggle(Pane::Types);
        assert_eq!(panels.layout(body).map, body);
    }
}

fn large_snapshot() -> Snapshot {
    let base = fixture::snapshot(Path::new("tree"));
    let mut entries = vec![base.root().clone()];
    let file = base.entry(fixture::RECENT).unwrap();
    let mut ancestor = fixture::ROOT;
    let mut path = base.root().path.clone();
    for id in 2..=130 {
        path.push("sub");
        let key = EntryId(id);
        entries.push(zdirstat::snapshot::Entry {
            id: key,
            parent: Some(ancestor),
            path: path.clone(),
            kind: EntryKind::Directory,
            ..file.clone()
        });
        ancestor = key;
    }
    for folder in 0..1024 {
        let dir = EntryId(200 + folder * 2);
        let dir_path = base.root().path.join(format!("folder-{folder:04}"));
        entries.push(zdirstat::snapshot::Entry {
            id: dir,
            parent: Some(fixture::ROOT),
            path: dir_path.clone(),
            kind: EntryKind::Directory,
            created_at: None,
            ..file.clone()
        });
        entries.push(zdirstat::snapshot::Entry {
            id: EntryId(dir.0 + 1),
            parent: Some(dir),
            path: dir_path.join(if folder % 2 == 0 {
                "needle.txt"
            } else {
                "other.txt"
            }),
            ..file.clone()
        });
    }
    Snapshot::new(
        fixture::ROOT,
        entries,
        base.times(),
        base.attribution(),
        Vec::new(),
    )
    .unwrap()
}

#[test]
fn five_noncontiguous_marks_survive_search_collapse_sort_and_paging() {
    let snapshot = large_snapshot();
    let root = snapshot.root().id;
    let mut tree = TreeState::new(&snapshot, root, ByteMetric::Apparent);
    let selected = BTreeSet::from([
        EntryId(205),
        EntryId(239),
        EntryId(243),
        EntryId(651),
        EntryId(2029),
    ]);
    let mut marks = BTreeSet::new();
    for &id in &selected {
        assert_eq!(
            apply(&mut tree, &snapshot, TreeAction::Reveal(id)),
            Some(PaneIntent::RevealEntry(id))
        );
        if let Some(PaneIntent::ToggleMark(MarkTarget::Entry(id))) =
            apply(&mut tree, &snapshot, TreeAction::ToggleMark)
        {
            assert!(marks.insert(id));
        }
    }
    let before_search = tree.cursor();
    apply(
        &mut tree,
        &snapshot,
        TreeAction::SetQuery(TreeQuery {
            text: "needle.txt".into(),
            pattern: false,
        }),
    );
    assert_eq!(tree.match_count(), 512);
    assert!(!marks.contains(&tree.cursor().unwrap()));
    let first = tree.cursor();
    let parent = first
        .and_then(|id| snapshot.entry(id))
        .and_then(|entry| entry.parent);
    apply(&mut tree, &snapshot, TreeAction::Move(TreeMotion::Left));
    assert_eq!(tree.cursor(), parent);
    apply(
        &mut tree,
        &snapshot,
        TreeAction::Move(TreeMotion::NextMatch),
    );
    assert_eq!(tree.cursor(), first);
    apply(
        &mut tree,
        &snapshot,
        TreeAction::Move(TreeMotion::PreviousMatch),
    );
    assert_ne!(tree.cursor(), first);
    apply(
        &mut tree,
        &snapshot,
        TreeAction::Move(TreeMotion::NextMatch),
    );
    assert_eq!(tree.cursor(), first);
    apply(&mut tree, &snapshot, TreeAction::SetSort(TreeSort::Created));
    assert_eq!(tree.rows(&snapshot, 8).count(), 8);
    apply(
        &mut tree,
        &snapshot,
        TreeAction::SetQuery(TreeQuery::default()),
    );
    assert_eq!(tree.cursor(), before_search);
    apply(&mut tree, &snapshot, TreeAction::Reveal(root));
    apply(
        &mut tree,
        &snapshot,
        TreeAction::SetExpanded(Expansion::CollapseRecursively),
    );
    assert_eq!(tree.rows(&snapshot, 8).count(), 1);
    apply(
        &mut tree,
        &snapshot,
        TreeAction::SetExpanded(Expansion::ExpandRecursively),
    );
    apply(&mut tree, &snapshot, TreeAction::Reveal(EntryId(130)));
    assert!(
        tree.rows(&snapshot, 8)
            .any(|row| row.entry.id == EntryId(130) && row.depth == 129)
    );
    apply(&mut tree, &snapshot, TreeAction::Move(TreeMotion::PageDown));
    assert_eq!(tree.rows(&snapshot, 8).count(), 8);
    assert_eq!(marks, selected);
    assert_eq!(
        apply(
            &mut tree,
            &snapshot,
            TreeAction::ReviewCleanup(CleanupMode::Trash)
        ),
        Some(PaneIntent::ReviewCleanup(CleanupMode::Trash))
    );
}

#[test]
fn missing_values_sort_last_and_refresh_uses_verified_identity() {
    let fixture = fixture::snapshot(Path::new("fixture"));
    let root = fixture.root().id;
    let old = Snapshot::new(
        root,
        fixture.entries().map(|entry| {
            let mut entry = entry.clone();
            entry.object = Some(ObjectId {
                volume: 4,
                file: u128::from(entry.id.0),
            });
            entry
        }),
        fixture.times(),
        fixture.attribution(),
        Vec::new(),
    )
    .unwrap();
    let mut tree = TreeState::new(&old, root, ByteMetric::Allocated);
    let order: Vec<_> = tree.rows(&old, 20).map(|row| row.entry.id).collect();
    assert_eq!(order[1], fixture::DOCS);
    assert_eq!(order.last(), Some(&fixture::UNKNOWN));
    apply(&mut tree, &old, TreeAction::Reveal(fixture::RECENT));
    let replacement = Snapshot::new(
        EntryId(root.0 + 100),
        old.entries().map(|entry| {
            let mut entry = entry.clone();
            if entry.id == fixture::RECENT {
                entry.object = Some(ObjectId {
                    volume: 4,
                    file: 999,
                });
            }
            entry.id.0 += 100;
            if let Some(parent) = &mut entry.parent {
                parent.0 += 100;
            }
            entry
        }),
        old.times(),
        old.attribution(),
        Vec::new(),
    )
    .unwrap();
    tree.reconcile(&old, &replacement);
    assert_eq!(tree.cursor(), Some(EntryId(fixture::DOCS.0 + 100)));
    assert_eq!(tree.root(), replacement.root().id);
}

#[test]
fn terminal_entry_point_draws_tree_and_captures_search_and_review_input() {
    let original = fixture::snapshot(Path::new("seed"));
    let snapshot = Snapshot::new(
        original.root().id,
        original.entries().map(|entry| {
            let mut entry = entry.clone();
            if entry.id == fixture::RECENT {
                entry.path.set_file_name("control-\u{1b}-界.txt");
                entry.modified_at = Some(UNIX_EPOCH);
                entry.created_at = None;
                entry.coverage = Coverage::Partial;
                entry.subtree_bytes = ByteSizes {
                    apparent: Bytes::Partial(32),
                    allocated: Bytes::Unknown,
                };
            }
            entry
        }),
        original.times(),
        original.attribution(),
        Vec::new(),
    )
    .unwrap();
    for (width, height, vim) in [(120, 40, true), (80, 24, false), (40, 12, true)] {
        let area = Rect::new(0, 0, width, height);
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        let options = Options {
            theme: Theme::Monochrome,
            glyphs: Glyphs::Ascii,
            ..Options::default()
        };
        let renderer = TerminalMapSource::new(TerminalPalette {
            theme: PaletteTheme::Dark,
            depth: ColorDepth::Monochrome,
        });
        let mut app = MapApp::new(&snapshot, options, renderer);
        app.set_vim(vim);
        let key = |app: &mut MapApp<'_, TerminalMapSource>, code| {
            app.event(
                Event::Key(KeyEvent::new(code, KeyModifiers::NONE)),
                area,
                2.0,
            )
            .unwrap()
        };
        let screen = |app: &mut MapApp<'_, TerminalMapSource>,
                      terminal: &mut Terminal<TestBackend>| {
            terminal
                .draw(|frame| app.draw(frame, 2.0).unwrap())
                .unwrap();
            terminal
                .backend()
                .buffer()
                .content()
                .chunks(usize::from(width))
                .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
                .collect::<Vec<_>>()
                .join("\n")
        };
        assert!(!screen(&mut app, &mut terminal).contains("> Tree"));
        assert_eq!(key(&mut app, KeyCode::F(2)), Outcome::Redraw);
        assert!(screen(&mut app, &mut terminal).contains("> Tree"));
        key(&mut app, KeyCode::Char('/'));
        app.event(Event::Paste("control".into()), area, 2.0)
            .unwrap();
        key(&mut app, KeyCode::Enter);
        let matched = screen(&mut app, &mut terminal);
        assert!(matched.contains("1 matches"));
        assert!(!matched.contains('\u{1b}'));
        // Keep the matching tree entry selected for review when focus returns
        // to the map, whose current selection may be the unmarkable root.
        key(&mut app, KeyCode::Char(' '));
        key(&mut app, KeyCode::Tab);
        key(
            &mut app,
            if vim {
                KeyCode::Char('D')
            } else {
                KeyCode::Delete
            },
        );
        key(&mut app, KeyCode::F(2));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !app.poll_tree_cleanup() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let trash = if cfg!(windows) {
            "Recycle Bin"
        } else {
            "Trash"
        };
        let review = screen(&mut app, &mut terminal);
        assert!(
            review.contains(&format!("{trash}  |  1 target")),
            "{review}"
        );
        assert!(review.contains("[No]"));
        key(&mut app, KeyCode::Esc);
        key(&mut app, KeyCode::Tab);
        assert!(screen(&mut app, &mut terminal).contains("> Tree"));
        key(&mut app, KeyCode::BackTab);
        let viewport = app.state().viewport();
        key(&mut app, KeyCode::Char('+'));
        assert_ne!(app.state().viewport(), viewport);
        key(&mut app, KeyCode::F(2));
        assert!(!screen(&mut app, &mut terminal).contains("Tree |"));
        key(&mut app, KeyCode::Char('e'));
        assert!(screen(&mut app, &mut terminal).contains("Entries ("));
    }
}

#[test]
fn folder_icons_and_marked_row_style_are_independent_of_cursor_and_glyph_mode() {
    let snapshot = fixture::snapshot(Path::new("seed"));
    let mut tree = TreeState::new(&snapshot, snapshot.root().id, ByteMetric::Allocated);
    tree.reveal_entries(&snapshot, [fixture::DOCS], 8);
    for (glyphs, icon) in [(Glyphs::Ascii, "[D]"), (Glyphs::Utf8, "📁")] {
        let area = Rect::new(0, 0, 90, 10);
        let mut buf = Buffer::empty(area);
        TreeWidget {
            state: &tree,
            snapshot: &snapshot,
            glyphs,
            focused: true,
            base: Style::default(),
            focus: Style::new().add_modifier(Modifier::REVERSED),
            marked: &|id| id == fixture::DOCS || id == fixture::ARCHIVE,
            highlighted: &|_| false,
        }
        .render(area, &mut buf);
        let lines: Vec<_> = buf
            .content()
            .chunks(usize::from(area.width))
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
            .collect();
        let folder = lines.iter().position(|line| line.contains("docs")).unwrap() as u16;
        let file = lines
            .iter()
            .position(|line| line.contains("archive"))
            .unwrap() as u16;
        assert!(lines[usize::from(folder)].contains(icon));
        assert_eq!(buf[(0, folder)].symbol(), ">");
        assert_eq!(buf[(0, file)].symbol(), " ");
        for x in 0..area.width {
            assert!(
                buf[(x, folder)]
                    .modifier
                    .contains(Modifier::REVERSED | Modifier::UNDERLINED)
            );
            assert!(buf[(x, file)].modifier.contains(Modifier::REVERSED));
            assert!(!buf[(x, file)].modifier.contains(Modifier::UNDERLINED));
            assert!(!buf[(x, 2)].modifier.contains(Modifier::REVERSED));
        }
    }
}

#[test]
fn physical_tree_keys_page_the_current_viewport_and_keep_navigation_local() {
    let snapshot = large_snapshot();
    let root = snapshot.root().id;
    let initial = TreeState::new(&snapshot, root, ByteMetric::Allocated);
    let rows: Vec<_> = initial
        .rows(&snapshot, 2048)
        .map(|row| row.entry.id)
        .collect();
    for vim in [false, true] {
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        let mut app = MapApp::new(
            &snapshot,
            Options::default(),
            TerminalMapSource::new(TerminalPalette {
                theme: PaletteTheme::Dark,
                depth: ColorDepth::Monochrome,
            }),
        );
        app.set_vim(vim);
        let wide = Rect::new(0, 0, 80, 24);
        let narrow = Rect::new(0, 0, 40, 12);
        let key = |app: &mut MapApp<'_, TerminalMapSource>, code, area| {
            app.event(
                Event::Key(KeyEvent::new(code, KeyModifiers::NONE)),
                area,
                2.0,
            )
            .unwrap()
        };
        let assert_cursor = |app: &mut MapApp<'_, TerminalMapSource>,
                             terminal: &mut Terminal<TestBackend>,
                             expected| {
            assert_eq!(app.active_entry().map(|entry| entry.id), Some(expected));
            assert_eq!(app.state().root(), root);
            terminal
                .draw(|frame| app.draw(frame, 2.0).unwrap())
                .unwrap();
            let buf = terminal.backend().buffer();
            // This scan-root view has three header lines. The tree's
            // row cursor uses an independent marker at the left edge.
            let height = buf.area.height.saturating_sub(4) / 2;
            assert_eq!(buf[(0, 3)].symbol(), ">");
            assert!((5..3 + height).any(|y| buf[(0, y)].symbol() == ">"));
        };
        key(&mut app, KeyCode::F(2), wide);
        key(&mut app, KeyCode::Home, wide);
        key(&mut app, KeyCode::Backspace, wide);
        assert_cursor(&mut app, &mut terminal, root);
        key(&mut app, KeyCode::PageDown, wide);
        // Upper height is ten rows, with a title and column header.
        assert_cursor(&mut app, &mut terminal, rows[8]);
        key(&mut app, KeyCode::PageUp, wide);
        assert_cursor(&mut app, &mut terminal, root);
        key(&mut app, KeyCode::End, wide);
        key(&mut app, KeyCode::PageDown, wide);
        assert_cursor(&mut app, &mut terminal, *rows.last().unwrap());

        terminal.backend_mut().resize(40, 12);
        app.event(Event::Resize(40, 12), narrow, 2.0).unwrap();
        assert_cursor(&mut app, &mut terminal, *rows.last().unwrap());
        key(&mut app, KeyCode::PageUp, narrow);
        assert_cursor(&mut app, &mut terminal, rows[rows.len() - 3]);

        key(&mut app, KeyCode::Char('/'), narrow);
        app.event(Event::Paste("folder-0000".into()), narrow, 2.0)
            .unwrap();
        key(&mut app, KeyCode::Enter, narrow);
        key(&mut app, KeyCode::End, narrow);
        assert_cursor(&mut app, &mut terminal, EntryId(201));
        key(&mut app, KeyCode::Backspace, narrow);
        assert_cursor(&mut app, &mut terminal, EntryId(200));
        key(&mut app, KeyCode::Enter, narrow); // collapse the searched directory
        key(&mut app, KeyCode::End, narrow);
        key(&mut app, KeyCode::PageDown, narrow);
        assert_cursor(&mut app, &mut terminal, EntryId(200));
        key(&mut app, KeyCode::Right, narrow); // expand in place
        key(&mut app, KeyCode::Right, narrow); // select its child
        assert_cursor(&mut app, &mut terminal, EntryId(201));
        key(&mut app, KeyCode::Left, narrow);
        assert_cursor(&mut app, &mut terminal, EntryId(200));
    }
}
