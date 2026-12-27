#[path = "support/map.rs"]
mod map;
#[path = "support/snapshot.rs"]
mod snapshot;

use std::{borrow::Cow, path::Path, time::Duration};

use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::{
    Terminal,
    backend::TestBackend,
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier},
};
use zdirstat::{
    map::{AgeBand, CellRect, CellTile, TerminalFrame, TileId},
    palette::{ColorDepth, TerminalPalette, Theme as PaletteTheme},
    snapshot::{ByteMetric, ByteSizes, Bytes, Counts, Coverage, Snapshot, SnapshotTimes},
    tui::{
        FrameError, FrameRequest, FrameSource, Glyphs, MapApp, MapFrame, Options, Outcome,
        TerminalMapSource, Theme, run,
    },
    util::format::format_local_timestamp,
};

fn fixture(_: &Snapshot, request: FrameRequest) -> Result<MapFrame, FrameError> {
    let mut layout = map::layout();
    layout.root = request.root;
    layout.metric = request.metric;
    if request.root == snapshot::DOCS {
        layout
            .tiles
            .retain(|tile| matches!(tile.id, TileId::Entry(snapshot::OLD | snapshot::RECENT)));
        layout.bounds.right = 48.0;
    }
    if request.viewport.scale() >= 2.0
        && let Some(group) = layout
            .tiles
            .iter_mut()
            .find(|tile| tile.id == map::SMALL_ITEMS)
    {
        // A zoom-dependent layout from the fixture double exposes the member.
        group.id = TileId::Entry(snapshot::TINY);
        group.members.clear();
        group.member_count = 0;
    }
    let pane = request.pane;
    let columns = pane.right - pane.left;
    let rows = pane.bottom - pane.top;
    let scale = request.viewport.scale();
    let (left, top) = request.viewport.origin();
    let x = |edge: f64| {
        (f64::from(pane.left) + (edge / layout.bounds.right - left) * scale * f64::from(columns))
            .round()
            .clamp(f64::from(pane.left), f64::from(pane.right)) as u16
    };
    let y = |edge: f64| {
        (f64::from(pane.top) + (edge / layout.bounds.bottom - top) * scale * f64::from(rows))
            .round()
            .clamp(f64::from(pane.top), f64::from(pane.bottom)) as u16
    };
    let mut cells = Vec::new();
    let mut symbols = vec![vec![Cow::Borrowed(" "); usize::from(columns)]; usize::from(rows)];
    for tile in &layout.tiles {
        let rect = CellRect {
            left: x(tile.rect.left),
            right: x(tile.rect.right),
            top: y(tile.rect.top),
            bottom: y(tile.rect.bottom),
        };
        if rect.left >= rect.right || rect.top >= rect.bottom {
            continue;
        }
        cells.push(CellTile { id: tile.id, rect });
        let glyphs = match request.glyphs {
            Glyphs::Ascii => ["#", ":", ".", "?"],
            Glyphs::Utf8 => ["▓", "▒", "░", "·"],
        };
        let glyph = match tile.age.band {
            AgeBand::Recent => glyphs[0],
            AgeBand::Middle => glyphs[1],
            AgeBand::Old => glyphs[2],
            AgeBand::Unknown => glyphs[3],
        };
        for row in rect.top..rect.bottom {
            for col in rect.left..rect.right {
                symbols[usize::from(row - pane.top)][usize::from(col - pane.left)] =
                    Cow::Borrowed(glyph);
            }
        }
        if rect.right - rect.left >= 14 && rect.bottom - rect.top >= 5 {
            let label = match tile.id {
                TileId::Group(_) => "Other items",
                TileId::Entry(snapshot::OLD) => "old.dat",
                _ => "fixture tile",
            };
            let row = &mut symbols[usize::from(rect.top + 1 - pane.top)];
            for (offset, byte) in label.bytes().enumerate() {
                row[usize::from(rect.left + 1 - pane.left) + offset] =
                    Cow::Owned(char::from(byte).to_string());
            }
        }
    }
    Ok(MapFrame {
        layout,
        cells: TerminalFrame::new(cells),
        symbols,
        size_colors: vec![],
        age_legend: "Mtime <1d | 1-30d | >30d | unknown".into(),
    })
}

type App<'a> = MapApp<'a, fn(&Snapshot, FrameRequest) -> Result<MapFrame, FrameError>>;

fn paged_group_fixture(snapshot: &Snapshot, request: FrameRequest) -> Result<MapFrame, FrameError> {
    let mut frame = fixture(snapshot, request)?;
    if let Some(group) = frame
        .layout
        .tiles
        .iter_mut()
        .find(|tile| tile.id == map::SMALL_ITEMS)
    {
        group.member_count += 1;
    }
    Ok(frame)
}

#[test]
fn incomplete_group_does_not_open_as_a_complete_list() {
    let seed = snapshot::snapshot(Path::new("seed"));
    let area = Rect::new(0, 0, 40, 12);
    let mut terminal = Terminal::new(TestBackend::new(40, 12)).unwrap();
    let mut app: App<'_> = MapApp::new(&seed, Options::default(), paged_group_fixture);
    draw(&mut app, &mut terminal);
    app.event(
        mouse(MouseEventKind::Down(MouseButton::Left), 38, 5),
        area,
        2.0,
    )
    .unwrap();
    app.event(
        mouse(MouseEventKind::Up(MouseButton::Left), 38, 5),
        area,
        2.0,
    )
    .unwrap();
    assert_eq!(app.state().selection(), Some(map::SMALL_ITEMS));
    assert_eq!(
        app.event(key(KeyCode::Enter), area, 2.0).unwrap(),
        Outcome::Wait
    );
}

fn draw(app: &mut MapApp<'_, impl FrameSource>, terminal: &mut Terminal<TestBackend>) {
    terminal
        .draw(|frame| app.draw(frame, 2.0).unwrap())
        .unwrap();
}

fn line(buf: &Buffer, row: u16) -> String {
    (0..buf.area.width)
        .map(|x| buf[(x, row)].symbol())
        .collect()
}

fn key(code: KeyCode) -> Event {
    Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
}

fn mouse(kind: MouseEventKind, column: u16, row: u16) -> Event {
    Event::Mouse(MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    })
}

#[test]
fn windows_reflow_details_and_keep_root_and_selection() {
    let seed = snapshot::snapshot(Path::new("seed"));
    let area = Rect::new(0, 0, 120, 40);
    let mut app: App<'_> = MapApp::new(&seed, Options::default(), fixture);
    app.event(key(KeyCode::Down), area, 2.0).unwrap();
    for (width, height, details_row) in [(120, 40, 3), (80, 24, 3), (40, 12, 8), (22, 7, 3)] {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        draw(&mut app, &mut terminal);
        let buf = terminal.backend().buffer();
        assert!(line(buf, 0).contains("Root seed"));
        assert!(line(buf, 1).contains("old.dat"));
        assert!(line(buf, 2).contains("partial"));
        assert!(
            line(buf, details_row).contains("Alloc: 40 B"),
            "{width}x{height} {}",
            line(buf, details_row)
        );
        if width >= 80 {
            assert!((0..height).any(|y| line(buf, y).contains("Items: 1 file")));
        }
    }
    assert_eq!(app.state().selection(), Some(TileId::Entry(snapshot::OLD)));
}

#[test]
fn directory_details_label_descendant_counts_as_contents() {
    let seed = snapshot::snapshot(Path::new("seed"));
    let mut app: App<'_> = MapApp::new(&seed, Options::default(), fixture);
    let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
    draw(&mut app, &mut terminal);
    assert!(
        (0..40).any(|y| line(terminal.backend().buffer(), y).contains("Contents: 6 files, 1 dirs"))
    );
}

#[test]
fn glyph_and_theme_choices_preserve_geometry_and_monochrome_focus() {
    let seed = snapshot::snapshot(Path::new("tree-é"));
    let area = Rect::new(0, 0, 80, 24);
    for glyphs in [Glyphs::Ascii, Glyphs::Utf8] {
        for theme in [Theme::Dark, Theme::Light, Theme::Monochrome] {
            let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
            let mut app: App<'_> = MapApp::new(
                &seed,
                Options {
                    glyphs,
                    theme,
                    ..Options::default()
                },
                fixture,
            );
            app.event(key(KeyCode::Down), area, 2.0).unwrap();
            draw(&mut app, &mut terminal);
            let buf = terminal.backend().buffer();
            assert_eq!(buf[(0, 3)].symbol(), ">");
            assert_eq!(
                buf[(1, 3)].symbol(),
                if glyphs == Glyphs::Ascii { "." } else { "░" }
            );
            assert_eq!(
                buf[(0, 0)].bg,
                match theme {
                    Theme::Dark => Color::Rgb(13, 20, 32),
                    Theme::Light => Color::Rgb(247, 249, 253),
                    Theme::Monochrome => Color::Reset,
                }
            );
            if glyphs == Glyphs::Ascii {
                assert!(buf.content().iter().all(|cell| cell.symbol().is_ascii()));
                assert!(line(buf, 0).contains("\\u{e9}"));
            }
        }
    }
}

#[test]
fn shortcut_help_highlights_keys_in_each_theme() {
    let seed = snapshot::snapshot(Path::new("seed"));
    let area = Rect::new(0, 0, 80, 24);
    for theme in [Theme::Dark, Theme::Light, Theme::Monochrome] {
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        let mut app: App<'_> = MapApp::new(
            &seed,
            Options {
                theme,
                ..Options::default()
            },
            fixture,
        );
        app.event(key(KeyCode::Char('?')), area, 2.0).unwrap();
        draw(&mut app, &mut terminal);
        let buf = terminal.backend().buffer();
        let row_number = (0..24)
            .find(|y| line(buf, *y).contains("Toggle this shortcut"))
            .unwrap();
        let row = line(buf, row_number);
        let key_column = row.find('?').unwrap() as u16;
        let label_column = row.find("Toggle").unwrap() as u16;
        let accent = match theme {
            Theme::Dark => Color::Rgb(89, 242, 223),
            Theme::Light => Color::Rgb(0, 105, 93),
            Theme::Monochrome => Color::Reset,
        };
        let key = &buf[(key_column, row_number)];
        let label = &buf[(label_column, row_number)];
        assert_eq!(key.fg, accent);
        assert!(key.modifier.contains(Modifier::BOLD));
        assert_eq!(key.bg, label.bg);
        assert!(!label.modifier.contains(Modifier::BOLD));
        assert_eq!(label.fg == accent, theme == Theme::Monochrome);
    }
}

#[test]
fn map_help_captures_keys_and_pointer_and_restores_the_view_after_resize() {
    let seed = snapshot::snapshot(Path::new("seed"));
    let wide = Rect::new(0, 0, 120, 40);
    let narrow = Rect::new(0, 0, 40, 12);
    let mut terminal = Terminal::new(TestBackend::new(wide.width, wide.height)).unwrap();
    let mut app: App<'_> = MapApp::new(&seed, Options::default(), fixture);
    app.set_vim(true);
    app.set_config_available(true);
    draw(&mut app, &mut terminal);
    app.event(key(KeyCode::Char('+')), wide, 2.0).unwrap();
    let viewport = app.state().viewport();
    let root = app.state().root();
    let selection = app.state().selection();
    for close in [KeyCode::Char('?'), KeyCode::Esc] {
        app.event(key(KeyCode::Char('?')), wide, 2.0).unwrap();
        let events = [
            key(KeyCode::Char('+')),
            key(KeyCode::Char('h')),
            key(KeyCode::Backspace),
            key(KeyCode::Enter),
            key(KeyCode::F(2)),
            key(KeyCode::Char('q')),
            mouse(MouseEventKind::ScrollUp, 4, 5),
            mouse(MouseEventKind::Down(MouseButton::Left), 4, 5),
            mouse(MouseEventKind::Drag(MouseButton::Left), 8, 5),
            mouse(MouseEventKind::Up(MouseButton::Left), 8, 5),
            Event::Paste("?+-q".to_owned()),
        ];
        for event in events {
            assert_ne!(app.event(event, wide, 2.0).unwrap(), Outcome::Quit);
            assert_eq!(app.state().viewport(), viewport);
            assert_eq!(app.state().root(), root);
            assert_eq!(app.state().selection(), selection);
        }
        let repeat = Event::Key(KeyEvent::new_with_kind(
            KeyCode::Esc,
            KeyModifiers::NONE,
            KeyEventKind::Repeat,
        ));
        assert_eq!(app.event(repeat, wide, 2.0).unwrap(), Outcome::Wait);
        terminal.backend_mut().resize(narrow.width, narrow.height);
        app.event(Event::Resize(narrow.width, narrow.height), narrow, 2.0)
            .unwrap();
        draw(&mut app, &mut terminal);
        assert!(line(terminal.backend().buffer(), 11).contains("? / Esc Close help"));
        assert_eq!(app.event(key(close), narrow, 2.0).unwrap(), Outcome::Redraw);
        assert_eq!(app.state().viewport(), viewport);
        assert_eq!(app.state().root(), root);
        assert_eq!(app.state().selection(), selection);
        draw(&mut app, &mut terminal);
        let footer = line(terminal.backend().buffer(), 11);
        for hint in ["+/-: Zoom", "Shift+Arrows: Pan", "?: Help"] {
            assert!(footer.contains(hint), "{footer}");
        }
        terminal.backend_mut().resize(wide.width, wide.height);
        app.event(Event::Resize(wide.width, wide.height), wide, 2.0)
            .unwrap();
    }
    assert_eq!(
        app.event(key(KeyCode::F(4)), wide, 2.0).unwrap(),
        Outcome::Config
    );
    assert_eq!(
        app.event(key(KeyCode::Esc), wide, 2.0).unwrap(),
        Outcome::Quit
    );
}

#[test]
fn mouse_uses_painted_cells_and_distinguishes_drag_from_click() {
    let seed = snapshot::snapshot(Path::new("seed"));
    let area = Rect::new(0, 0, 40, 12);
    let mut terminal = Terminal::new(TestBackend::new(40, 12)).unwrap();
    let mut app: App<'_> = MapApp::new(&seed, Options::default(), fixture);
    draw(&mut app, &mut terminal);
    let down = MouseEventKind::Down(MouseButton::Left);
    let up = MouseEventKind::Up(MouseButton::Left);
    let drag = MouseEventKind::Drag(MouseButton::Left);
    assert_eq!(terminal.backend().buffer()[(38, 5)].symbol(), "░");
    app.event(mouse(down, 38, 5), area, 2.0).unwrap();
    app.event(mouse(drag, 39, 5), area, 2.0).unwrap();
    app.event(mouse(up, 39, 5), area, 2.0).unwrap();
    assert_eq!(app.state().selection(), Some(map::SMALL_ITEMS));
    draw(&mut app, &mut terminal);
    app.event(mouse(down, 3, 8), area, 2.0).unwrap();
    app.event(mouse(up, 3, 8), area, 2.0).unwrap();
    draw(&mut app, &mut terminal);
    assert!(line(terminal.backend().buffer(), 3).contains("Other items (2)"));
    app.event(key(KeyCode::Backspace), area, 2.0).unwrap();
    draw(&mut app, &mut terminal);
    app.event(mouse(MouseEventKind::ScrollUp, 38, 5), area, 2.0)
        .unwrap();
    let view = app.state().viewport();
    assert!((view.origin().0 + (38.5 / 40.0) / view.scale() - 38.5 / 40.0).abs() < 1e-12);
    app.event(mouse(MouseEventKind::ScrollUp, 38, 5), area, 2.0)
        .unwrap();
    draw(&mut app, &mut terminal);
    // The group disappeared from the painted frame, but the previous identity
    // is still available in details and the exposed member is pickable.
    assert!(line(terminal.backend().buffer(), 1).contains("Other items"));
    app.event(mouse(down, 38, 5), area, 2.0).unwrap();
    app.event(mouse(drag, 29, 5), area, 2.0).unwrap();
    app.event(mouse(up, 29, 5), area, 2.0).unwrap();
    assert_eq!(app.state().selection(), Some(map::SMALL_ITEMS));
    assert!(app.state().viewport().origin().0 > view.origin().0);
    draw(&mut app, &mut terminal);
    app.event(mouse(down, 38, 5), area, 2.0).unwrap();
    app.event(mouse(up, 38, 5), area, 2.0).unwrap();
    assert_eq!(app.state().selection(), Some(TileId::Entry(snapshot::TINY)));
}

#[test]
fn keyboard_opens_directory_and_restores_view_without_mouse() {
    let seed = snapshot::snapshot(Path::new("seed"));
    let area = Rect::new(0, 0, 80, 24);
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    let mut app: App<'_> = MapApp::new(
        &seed,
        Options {
            mouse: false,
            ..Options::default()
        },
        fixture,
    );
    app.event(key(KeyCode::Char('+')), area, 2.0).unwrap();
    app.event(
        Event::Key(KeyEvent::new(KeyCode::Right, KeyModifiers::SHIFT)),
        area,
        2.0,
    )
    .unwrap();
    let parent = app.state().viewport();
    assert!(parent.origin().0 > 0.0);
    app.event(key(KeyCode::Char('e')), area, 2.0).unwrap();
    app.event(key(KeyCode::Down), area, 2.0).unwrap();
    app.event(key(KeyCode::Down), area, 2.0).unwrap();
    app.event(key(KeyCode::Enter), area, 2.0).unwrap();
    assert_eq!(app.state().root(), snapshot::DOCS);
    draw(&mut app, &mut terminal);
    app.event(key(KeyCode::Backspace), area, 2.0).unwrap();
    assert_eq!(app.state().selection(), Some(TileId::Entry(snapshot::DOCS)));
    assert_eq!(app.state().viewport(), parent);
    app.event(Event::Resize(40, 12), Rect::new(0, 0, 40, 12), 1.0)
        .unwrap();
    assert_eq!(app.state().viewport(), parent);
    assert_eq!(
        app.event(
            Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            area,
            2.0
        )
        .unwrap(),
        Outcome::Quit
    );
}

#[test]
fn aggregate_leaves_open_details_with_enter_and_click() {
    let seed = snapshot::snapshot(Path::new("seed"));
    let area = Rect::new(0, 0, 80, 24);
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    let mut app: App<'_> = MapApp::new(&seed, Options::default(), fixture);
    let down = MouseEventKind::Down(MouseButton::Left);
    let up = MouseEventKind::Up(MouseButton::Left);
    draw(&mut app, &mut terminal);
    app.event(mouse(down, 42, 5), area, 2.0).unwrap();
    app.event(mouse(up, 42, 5), area, 2.0).unwrap();
    assert_eq!(app.state().selection(), Some(map::SMALL_ITEMS));
    app.event(key(KeyCode::Enter), area, 2.0).unwrap();
    draw(&mut app, &mut terminal);
    assert!(line(terminal.backend().buffer(), 3).contains("Other items (2)"));
    app.event(key(KeyCode::Enter), area, 2.0).unwrap();
    draw(&mut app, &mut terminal);
    assert_eq!(app.state().selection(), Some(TileId::Entry(snapshot::TINY)));
    assert!(line(terminal.backend().buffer(), 1).contains("tiny"));
    assert!(line(terminal.backend().buffer(), 3).contains("Alloc: 8 B"));

    app.event(key(KeyCode::Backspace), area, 2.0).unwrap();
    draw(&mut app, &mut terminal);
    app.event(mouse(down, 2, 5), area, 2.0).unwrap();
    app.event(mouse(up, 2, 5), area, 2.0).unwrap();
    draw(&mut app, &mut terminal);
    assert_eq!(
        app.state().selection(),
        Some(TileId::Entry(snapshot::ALIAS))
    );
    assert!(line(terminal.backend().buffer(), 1).contains("alias.dat"));
    assert!(line(terminal.backend().buffer(), 3).contains("Alloc: 40 B"));
    let buf = terminal.backend().buffer();
    assert!((3..23).any(|y| line(buf, y).contains("Items: 1 file")));
    assert!((3..23).any(|y| line(buf, y).contains("Attributed alloc: 0 B")));
    app.event(key(KeyCode::Backspace), area, 2.0).unwrap();
    app.event(key(KeyCode::Backspace), area, 2.0).unwrap();
    draw(&mut app, &mut terminal);
    assert!(line(terminal.backend().buffer(), 1).contains("alias.dat"));
}

#[test]
fn compact_lists_open_unmeasured_leaves_and_details_keep_breadcrumbs() {
    let seed = snapshot::snapshot(Path::new("path-with-a-long-prefix/seed"));
    let area = Rect::new(0, 0, 22, 7);
    let mut terminal = Terminal::new(TestBackend::new(22, 7)).unwrap();
    let mut app: App<'_> = MapApp::new(&seed, Options::default(), fixture);
    let down = MouseEventKind::Down(MouseButton::Left);
    let up = MouseEventKind::Up(MouseButton::Left);
    for use_mouse in [false, true] {
        app.event(key(KeyCode::Char('e')), area, 2.0).unwrap();
        app.event(key(KeyCode::End), area, 2.0).unwrap();
        draw(&mut app, &mut terminal);
        assert!(line(terminal.backend().buffer(), 5).contains("unknown"));
        if use_mouse {
            app.event(mouse(down, 2, 5), area, 2.0).unwrap();
            app.event(mouse(up, 2, 5), area, 2.0).unwrap();
        } else {
            app.event(key(KeyCode::Enter), area, 2.0).unwrap();
        }
        draw(&mut app, &mut terminal);
        assert_eq!(
            app.state().selection(),
            Some(TileId::Entry(snapshot::UNKNOWN))
        );
        assert!(line(terminal.backend().buffer(), 1).contains("unknown"));
        assert!(line(terminal.backend().buffer(), 2).starts_with("Dir partial"));
        assert!(line(terminal.backend().buffer(), 3).contains("Alloc: unavailable"));
        assert!(line(terminal.backend().buffer(), 4).contains("App: 12 B"));
        app.event(key(KeyCode::Backspace), area, 2.0).unwrap();
        app.event(key(KeyCode::Backspace), area, 2.0).unwrap();
        draw(&mut app, &mut terminal);
        assert!(line(terminal.backend().buffer(), 1).contains("unknown"));
    }
    app.event(key(KeyCode::Char('e')), area, 2.0).unwrap();
    app.event(key(KeyCode::Home), area, 2.0).unwrap();
    app.event(key(KeyCode::Down), area, 2.0).unwrap();
    app.event(key(KeyCode::Down), area, 2.0).unwrap();
    app.event(key(KeyCode::Enter), area, 2.0).unwrap();
    assert_eq!(app.state().root(), snapshot::DOCS);
    app.event(key(KeyCode::Char('e')), area, 2.0).unwrap();
    app.event(key(KeyCode::Enter), area, 2.0).unwrap();
    draw(&mut app, &mut terminal);
    assert_eq!(
        app.state().selection(),
        Some(TileId::Entry(snapshot::RECENT))
    );
    assert!(line(terminal.backend().buffer(), 3).starts_with("Dir complete"));
    app.event(mouse(down, 2, 2), area, 2.0).unwrap();
    app.event(mouse(up, 2, 2), area, 2.0).unwrap();
    draw(&mut app, &mut terminal);
    assert_eq!(app.state().root(), snapshot::ROOT);
    assert_eq!(app.state().selection(), Some(TileId::Entry(snapshot::DOCS)));
    assert!(line(terminal.backend().buffer(), 2).starts_with("Dir partial"));
}

#[test]
fn queued_wheel_drag_and_resize_pick_only_painted_targets() {
    let seed = snapshot::snapshot(Path::new("seed"));
    let wide = Rect::new(0, 0, 80, 24);
    let split = Rect::new(0, 0, 40, 12);
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    let mut app: App<'_> = MapApp::new(&seed, Options::default(), fixture);
    let down = MouseEventKind::Down(MouseButton::Left);
    let up = MouseEventKind::Up(MouseButton::Left);
    let drag = MouseEventKind::Drag(MouseButton::Left);
    let wheel = MouseEventKind::ScrollUp;
    draw(&mut app, &mut terminal);
    assert_eq!(terminal.backend().buffer()[(42, 5)].symbol(), "░");
    for event in [
        mouse(wheel, 42, 5),
        mouse(wheel, 42, 5),
        mouse(down, 42, 5),
        mouse(up, 42, 5),
    ] {
        app.event(event, wide, 2.0).unwrap();
    }
    // The camera has advanced, but the click still hits the group the user saw.
    assert_eq!(app.state().viewport().scale(), 2.0);
    assert_eq!(app.state().selection(), Some(map::SMALL_ITEMS));
    app.event(mouse(down, 42, 5), wide, 2.0).unwrap();
    draw(&mut app, &mut terminal);
    // A redraw between press and release replaces the group at this cell.
    assert_eq!(
        app.event(mouse(up, 42, 5), wide, 2.0).unwrap(),
        Outcome::Wait
    );
    assert_eq!(app.state().selection(), Some(map::SMALL_ITEMS));
    app.event(mouse(down, 40, 5), wide, 2.0).unwrap();
    app.event(mouse(drag, 30, 5), wide, 2.0).unwrap();
    app.event(Event::Resize(40, 12), split, 2.0).unwrap();
    for event in [
        mouse(up, 30, 5),
        mouse(down, 38, 5),
        mouse(up, 38, 5),
        mouse(wheel, 38, 5),
    ] {
        assert_eq!(app.event(event, split, 2.0).unwrap(), Outcome::Wait);
    }
    assert_eq!(app.state().viewport().scale(), 2.0);
    assert_eq!(app.state().selection(), Some(map::SMALL_ITEMS));
    terminal.backend_mut().resize(40, 12);
    draw(&mut app, &mut terminal);
    assert!(line(terminal.backend().buffer(), 1).contains("Other items"));
    app.event(mouse(down, 38, 5), split, 2.0).unwrap();
    app.event(mouse(up, 38, 5), split, 2.0).unwrap();
    draw(&mut app, &mut terminal);
    assert_eq!(app.state().selection(), Some(TileId::Entry(snapshot::TINY)));
    assert!(line(terminal.backend().buffer(), 1).contains("tiny"));
}

#[test]
fn alternating_input_keeps_identity_and_ignores_pre_resize_hit_targets() {
    let seed = snapshot::snapshot(Path::new("seed"));
    let wide = Rect::new(0, 0, 80, 24);
    let split = Rect::new(0, 0, 40, 12);
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    let mut app: App<'_> = MapApp::new(&seed, Options::default(), fixture);
    app.event(key(KeyCode::Down), wide, 2.0).unwrap();
    draw(&mut app, &mut terminal);
    for _ in 0..16 {
        app.event(key(KeyCode::Char('+')), wide, 2.0).unwrap();
        let pan = Event::Key(KeyEvent::new(KeyCode::Right, KeyModifiers::SHIFT));
        app.event(pan, wide, 2.0).unwrap();
        app.event(Event::Resize(40, 12), split, 1.0).unwrap();
        app.event(
            mouse(MouseEventKind::Down(MouseButton::Left), 38, 5),
            split,
            1.0,
        )
        .unwrap();
        app.event(
            mouse(MouseEventKind::Up(MouseButton::Left), 38, 5),
            split,
            1.0,
        )
        .unwrap();
        app.event(key(KeyCode::Char('-')), split, 1.0).unwrap();
        app.event(Event::Resize(80, 24), wide, 2.0).unwrap();
    }
    draw(&mut app, &mut terminal);
    assert_eq!(app.state().selection(), Some(TileId::Entry(snapshot::OLD)));
    assert_eq!(app.state().viewport().scale(), 1.0);
    assert_eq!(app.state().viewport().origin(), (0.0, 0.0));
    assert!(line(terminal.backend().buffer(), 1).contains("old.dat"));
}

#[test]
fn empty_snapshot_identifies_root_and_measured_zero() {
    let seed = snapshot::snapshot(Path::new("empty"));
    let mut root = seed.root().clone();
    root.coverage = Coverage::Complete;
    root.descendants = Counts::default();
    root.subtree_bytes = ByteSizes {
        apparent: Bytes::Known(0),
        allocated: Bytes::Known(0),
    };
    let empty = Snapshot::new(root.id, [root], seed.times(), seed.attribution(), vec![]).unwrap();
    let mut app = MapApp::new(
        &empty,
        Options::default(),
        |_: &Snapshot, request: FrameRequest| {
            let mut layout = map::layout();
            layout.root = request.root;
            layout.metric = request.metric;
            layout.bounds = request.layout_bounds();
            layout.tiles.clear();
            Ok(MapFrame {
                layout,
                cells: TerminalFrame::new(vec![]),
                symbols: vec![],
                size_colors: vec![],
                age_legend: String::new(),
            })
        },
    );
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    terminal
        .draw(|frame| app.draw(frame, 2.0).unwrap())
        .unwrap();
    let buf = terminal.backend().buffer();
    assert!(line(buf, 0).contains("Root empty"));
    assert!(line(buf, 3).contains("Empty directory"));
    assert!(line(buf, 3).contains("Alloc: 0 B"));
}

#[test]
fn production_frame_and_palette_drive_picking_details_and_resize() {
    let seed = snapshot::snapshot(Path::new("seed"));
    let times = SnapshotTimes {
        finished_at: seed.times().reference_at + Duration::from_secs(60),
        ..seed.times()
    };
    let snapshot = Snapshot::new(
        seed.root().id,
        seed.entries().cloned(),
        times,
        seed.attribution(),
        seed.issues().to_vec(),
    )
    .unwrap();
    let reference = format_local_timestamp(Some(times.reference_at), times.reference_at)
        .unwrap()
        .date_time;
    let area = Rect::new(0, 0, 120, 40);
    let pane = CellRect {
        left: 0,
        top: 3,
        right: 79,
        bottom: 38,
    };
    let leaf = TileId::Entry(snapshot::ARCHIVE);
    for (palette_theme, depth, theme, glyphs) in [
        (
            PaletteTheme::Light,
            ColorDepth::TrueColor,
            Theme::Dark,
            Glyphs::Utf8,
        ),
        (
            PaletteTheme::Dark,
            ColorDepth::TrueColor,
            Theme::Dark,
            Glyphs::Ascii,
        ),
        (
            PaletteTheme::Light,
            ColorDepth::Monochrome,
            Theme::Dark,
            Glyphs::Ascii,
        ),
        (
            PaletteTheme::Light,
            ColorDepth::TrueColor,
            Theme::Monochrome,
            Glyphs::Utf8,
        ),
    ] {
        let color_off = depth == ColorDepth::Monochrome || theme == Theme::Monochrome;
        let palette = TerminalPalette {
            theme: palette_theme,
            depth,
        };
        let mut source = TerminalMapSource::new(palette);
        let mut app = MapApp::new(
            &snapshot,
            Options {
                theme,
                glyphs,
                ..Options::default()
            },
            TerminalMapSource::new(palette),
        );
        let expected = source
            .frame(
                &snapshot,
                FrameRequest {
                    root: snapshot.root().id,
                    metric: ByteMetric::Allocated,
                    age_source: Default::default(),
                    pane,
                    cell_aspect: 2.0,
                    viewport: app.state().viewport(),
                    glyphs,
                },
            )
            .unwrap();
        let (x, y) = (pane.top..pane.bottom)
            .flat_map(|y| (pane.left..pane.right).map(move |x| (x, y)))
            .find(|&(x, y)| expected.cells.hit_test(x, y) == Some(leaf))
            .expect("archive has a selectable cell in the real treemap");
        let role = expected
            .layout
            .tiles
            .iter()
            .find(|tile| tile.id == leaf)
            .unwrap()
            .style;
        let style = palette.ratatui(role);
        let mut terminal = Terminal::new(TestBackend::new(area.width, area.height)).unwrap();
        draw(&mut app, &mut terminal);
        let buffer = terminal.backend().buffer();
        assert_eq!(
            buffer[(x, y)].symbol(),
            expected.symbols[usize::from(y - pane.top)][usize::from(x - pane.left)]
        );
        assert_eq!(
            buffer[(x, y)].fg,
            if color_off {
                Color::Reset
            } else {
                style.fg.unwrap()
            }
        );
        assert_eq!(
            buffer[(x, y)].bg,
            if color_off {
                Color::Reset
            } else {
                style.bg.unwrap()
            }
        );
        assert!(line(buffer, 2).contains(&format!("Age reference {reference}")));
        assert!(line(buffer, 38).contains(&zdirstat::map::TerminalText { glyphs }.age_legend()));
        if glyphs == Glyphs::Ascii {
            assert!(buffer.content().iter().all(|cell| cell.symbol().is_ascii()));
        }

        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            app.event(mouse(kind, x, y), area, 2.0).unwrap();
        }
        draw(&mut app, &mut terminal);
        assert_eq!(app.state().selection(), Some(leaf));
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(x, y)].symbol(), ">");
        assert!(line(buffer, 1).contains("archive"));
        assert!(line(buffer, 3).contains("Alloc: 24 B"));

        app.event(key(KeyCode::Char('+')), area, 2.0).unwrap();
        app.event(
            Event::Key(KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT)),
            area,
            2.0,
        )
        .unwrap();
        let split = Rect::new(0, 0, 40, 12);
        app.event(Event::Resize(40, 12), split, 2.0).unwrap();
        terminal.backend_mut().resize(40, 12);
        draw(&mut app, &mut terminal);
        let buffer = terminal.backend().buffer();
        assert_eq!(app.state().viewport().scale(), 1.5);
        assert_eq!(app.state().selection(), Some(leaf));
        assert!(line(buffer, 1).contains("archive"));
        assert!(line(buffer, 8).contains("Alloc: 24 B"));
        if color_off {
            assert!(
                buffer
                    .content()
                    .iter()
                    .all(|cell| cell.fg == Color::Reset && cell.bg == Color::Reset)
            );
        }

        let tall = Rect::new(0, 0, 80, 24);
        app.event(Event::Resize(80, 24), tall, 2.0).unwrap();
        terminal.backend_mut().resize(80, 24);
        app.event(key(KeyCode::Char('d')), tall, 2.0).unwrap();
        draw(&mut app, &mut terminal);
        let details = (3..23)
            .map(|row| line(terminal.backend().buffer(), row))
            .collect::<Vec<_>>();
        assert!(details.iter().any(|row| row.trim_end() == "Alloc: 24 B"));
        app.event(key(KeyCode::PageDown), tall, 2.0).unwrap();
        draw(&mut app, &mut terminal);
        let scrolled = (3..23)
            .map(|row| line(terminal.backend().buffer(), row))
            .collect::<Vec<_>>();
        assert_ne!(details, scrolled);
        for label in ["Age reference:", "Scan finished:"] {
            assert!(scrolled.iter().any(|row| row.trim_end() == label));
        }
    }
}

#[test]
fn selection_summary_survives_focus_changes_and_fits_the_narrow_details() {
    let seed = snapshot::snapshot(Path::new("seed"));
    let mut app: App<'_> = MapApp::new(&seed, Options::default(), fixture);
    let area = Rect::new(0, 0, 120, 40);
    let mut terminal = Terminal::new(TestBackend::new(area.width, area.height)).unwrap();
    let summary = |files, directories, allocated| {
        Some((
            Counts { files, directories },
            ByteSizes {
                apparent: Bytes::Known(96),
                allocated,
            },
        ))
    };
    app.set_selection_summary(summary(2, 1, Bytes::Partial(48)));
    for code in [KeyCode::Down, KeyCode::Right] {
        app.event(key(code), area, 2.0).unwrap();
        draw(&mut app, &mut terminal);
        let buf = terminal.backend().buffer();
        let heading = (3..39)
            .find(|&y| line(buf, y).trim_end().ends_with("Selection"))
            .unwrap();
        assert!(line(buf, heading + 1).contains("2 files | 1 directory"));
        assert!(line(buf, heading + 2).contains("Allocated: 48 B (partial)"));
    }
    terminal.backend_mut().resize(40, 12);
    app.set_selection_summary(summary(1, 0, Bytes::Unknown));
    draw(&mut app, &mut terminal);
    let buf = terminal.backend().buffer();
    assert!((0..12).any(|y| line(buf, y).contains("Selection 1f 0d | Alloc unavailable")));
    app.set_selection_summary(None);
    draw(&mut app, &mut terminal);
    assert!((0..12).all(|y| !line(terminal.backend().buffer(), y).contains("Selection")));
}

#[test]
fn multiple_roots_show_selected_path_and_keep_independent_navigation() {
    let roots = [
        snapshot::snapshot(Path::new("First")),
        snapshot::snapshot(Path::new("Second")),
        snapshot::snapshot(Path::new("Third")),
    ];
    let area = Rect::new(0, 0, 80, 24);
    let mut terminal = Terminal::new(TestBackend::new(area.width, area.height)).unwrap();
    let mut app = MapApp::from_roots(&roots, Options::default(), fixture).unwrap();
    let expected_root = if zdirstat::util::elevation::is_elevated().unwrap_or(false) {
        "Root [3 selected] (elevated privileges)"
    } else {
        "Root [3 selected]"
    };
    for (index, root) in roots.iter().enumerate() {
        draw(&mut app, &mut terminal);
        let buf = terminal.backend().buffer();
        assert_eq!(line(buf, 0).trim_end(), expected_root);
        assert_eq!(
            line(buf, 1).trim_end(),
            format!("> {}", root.root().path.display())
        );
        assert_eq!(
            line(buf, 2).trim_end(),
            format!("{}/3 [ ]  {}", index + 1, root.root().path.display())
        );
        for code in [
            KeyCode::Char('e'),
            KeyCode::Down,
            KeyCode::Down,
            KeyCode::Enter,
            KeyCode::Char('e'),
            KeyCode::Enter,
        ] {
            app.event(key(code), area, 2.0).unwrap();
        }
        draw(&mut app, &mut terminal);
        let buf = terminal.backend().buffer();
        let recent = root.entry(snapshot::RECENT).unwrap();
        assert_eq!(
            line(buf, 1).trim_end(),
            format!("> {}", recent.path.display())
        );
        assert!(line(buf, 3).contains("docs"));
        app.event(key(KeyCode::Esc), area, 2.0).unwrap();
        app.event(key(KeyCode::Char(']')), area, 2.0).unwrap();
    }
    assert_eq!(app.state().root(), snapshot::DOCS);
    assert_eq!(
        app.state().selection(),
        Some(TileId::Entry(snapshot::RECENT))
    );
    app.event(key(KeyCode::Char('[')), area, 2.0).unwrap();
    draw(&mut app, &mut terminal);
    assert!(line(terminal.backend().buffer(), 2).contains("3/3 [ ]  Third"));
    assert_eq!(
        app.state().selection(),
        Some(TileId::Entry(snapshot::RECENT))
    );
}

#[test]
fn shared_age_evidence_explains_directory_group_and_offscreen_leaf_details() {
    let seed = snapshot::snapshot(Path::new("seed"));
    let future = seed.times().reference_at + Duration::from_secs(60);
    let entries = seed.entries().cloned().map(|mut entry| {
        match entry.id {
            snapshot::OLD | snapshot::ALIAS => {
                entry.modified_at = Some(future);
                entry.coverage = Coverage::Partial;
            }
            snapshot::TINY => entry.modified_at = None,
            _ => {}
        }
        entry
    });
    let seed = Snapshot::new(
        seed.root().id,
        entries,
        seed.times(),
        seed.attribution(),
        seed.issues().to_vec(),
    )
    .unwrap();
    let area = Rect::new(0, 0, 80, 24);
    let mut terminal = Terminal::new(TestBackend::new(area.width, area.height)).unwrap();
    let palette = TerminalPalette {
        theme: PaletteTheme::Dark,
        depth: ColorDepth::Monochrome,
    };
    let mut production = MapApp::new(&seed, Options::default(), TerminalMapSource::new(palette));
    for code in [
        KeyCode::Char('e'),
        KeyCode::Down,
        KeyCode::Down,
        KeyCode::Char('d'),
    ] {
        production.event(key(code), area, 2.0).unwrap();
    }
    draw(&mut production, &mut terminal);
    let screen = |terminal: &Terminal<TestBackend>| {
        (0..area.height)
            .map(|y| line(terminal.backend().buffer(), y).trim_end().to_owned())
            .collect::<Vec<_>>()
            .join("\n")
    };
    let directory = screen(&terminal);
    assert!(directory.contains("Newest indexed file modification"));
    assert!(
        directory.contains(
            &chrono::DateTime::<chrono::Local>::from(seed.times().reference_at)
                .format("%Y-%m-%d %H:%M:%S")
                .to_string()
        )
    );
    assert!(directory.contains("Age coverage:\npartial"));
    assert!(directory.contains("Age evidence:\nmtime after age reference, incomplete scan"));
    for code in [KeyCode::Backspace, KeyCode::End, KeyCode::Enter] {
        production.event(key(code), area, 2.0).unwrap();
    }
    draw(&mut production, &mut terminal);
    assert_eq!(
        production.state().selection(),
        Some(TileId::Entry(snapshot::UNKNOWN))
    );
    let offscreen = screen(&terminal);
    assert!(offscreen.contains("missing mtime, incomplete scan"));
    assert!(offscreen.contains("Alloc: unavailable"));
    assert!(offscreen.contains("App: 12 B"));
    for code in [KeyCode::Backspace, KeyCode::Backspace, KeyCode::Char('d')] {
        production.event(key(code), area, 2.0).unwrap();
    }
    draw(&mut production, &mut terminal);
    assert!(screen(&terminal).contains("Selection outside visible map"));
    assert!(screen(&terminal).contains("missing mtime, incomplete scan"));

    let mut sample: App<'_> = MapApp::new(&seed, Options::default(), fixture);
    draw(&mut sample, &mut terminal);
    for kind in [
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::Up(MouseButton::Left),
    ] {
        sample.event(mouse(kind, 42, 5), area, 2.0).unwrap();
    }
    assert_eq!(sample.state().selection(), Some(map::SMALL_ITEMS));
    sample.event(key(KeyCode::Char('d')), area, 2.0).unwrap();
    draw(&mut sample, &mut terminal);
    let group = screen(&terminal);
    assert!(group.contains("Newest indexed file modification"));
    assert!(group.contains("Age coverage:"));
    assert!(group.contains("unobserved"));
    assert!(group.contains("missing mtime, mtime after age reference, incomplete scan"));
}

#[test]
#[ignore = "requires an interactive terminal"]
fn interactive_fixture() {
    let seed = snapshot::snapshot(Path::new("seed"));
    let options = Options {
        mouse: std::env::var_os("ZDIRSTAT_FIXTURE_NO_MOUSE").is_none(),
        ..Options::default()
    };
    if std::env::var_os("ZDIRSTAT_FIXTURE_FAIL").is_some() {
        let result = run(&seed, options, |_: &Snapshot, _: FrameRequest| {
            Err(std::io::Error::other("fixture frame error").into())
        });
        assert_eq!(result.unwrap_err().to_string(), "fixture frame error");
    } else {
        let palette = TerminalPalette {
            theme: PaletteTheme::Dark,
            depth: ColorDepth::TrueColor,
        };
        run(&seed, options, TerminalMapSource::new(palette)).unwrap();
    }
}

#[test]
fn successive_mouse_selections_fill_only_the_current_tile_without_underlines() {
    let snapshot = snapshot::snapshot(Path::new("seed"));
    let area = Rect::new(0, 0, 120, 40);
    let pane = CellRect {
        left: 0,
        top: 3,
        right: 79,
        bottom: 38,
    };
    let palette = TerminalPalette {
        theme: PaletteTheme::Dark,
        depth: ColorDepth::Monochrome,
    };
    let mut source = TerminalMapSource::new(palette);
    let mut app = MapApp::new(
        &snapshot,
        Options::default(),
        TerminalMapSource::new(palette),
    );
    let map = source
        .frame(
            &snapshot,
            FrameRequest {
                root: snapshot.root().id,
                metric: ByteMetric::Allocated,
                age_source: Default::default(),
                pane,
                cell_aspect: 2.0,
                viewport: app.state().viewport(),
                glyphs: Glyphs::Utf8,
            },
        )
        .unwrap();
    let tiles: Vec<_> = map
        .cells
        .tiles()
        .iter()
        .filter(|tile| {
            tile.rect.width() >= 4
                && tile.rect.height() >= 6
                && map.cells.hit_test(tile.rect.left + 1, tile.rect.top + 3) == Some(tile.id)
        })
        .take(2)
        .collect();
    assert_eq!(tiles.len(), 2);
    let mut terminal = Terminal::new(TestBackend::new(area.width, area.height)).unwrap();
    draw(&mut app, &mut terminal);
    for index in [0, 1, 0, 1] {
        let tile = tiles[index];
        let x = tile.rect.left + 1;
        let y = tile.rect.top + 3;
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            app.event(mouse(kind, x, y), area, 2.0).unwrap();
        }
        draw(&mut app, &mut terminal);
        assert_eq!(
            app.state().selection(),
            Some(tile.id),
            "tile {:?} at {x},{y}, actual hit {:?}, tiles {:?}",
            tile,
            map.cells.hit_test(x, y),
            map.cells.tiles()
        );
        let buffer = terminal.backend().buffer();
        let selected = &buffer[(x, y)];
        assert!(selected.modifier.contains(Modifier::REVERSED));
        assert!(!selected.modifier.contains(Modifier::UNDERLINED));
        assert_eq!(selected.symbol(), " ");
        let other = tiles[1 - index];
        let unselected = &buffer[(other.rect.left + 1, other.rect.top + 3)];
        assert!(!unselected.modifier.contains(Modifier::REVERSED));
    }
}
