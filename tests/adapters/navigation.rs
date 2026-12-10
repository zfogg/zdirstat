use std::{borrow::Cow, cell::RefCell, rc::Rc};

use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::{
    Terminal,
    backend::TestBackend,
    buffer::Buffer,
    layout::Rect,
    style::{Modifier, Style},
};
use zdirstat::snapshot::EntryId;
use zdirstat::tui::{
    FrameError, FrameRequest, FrameSource, MapApp, MapFrame, Options, TerminalMapSource,
};

use super::*;

#[derive(Clone)]
struct Painted {
    request: FrameRequest,
    cells: TerminalFrame,
    symbols: Vec<Vec<Cow<'static, str>>>,
}

struct RecordingSource {
    source: TerminalMapSource,
    painted: Rc<RefCell<Option<Painted>>>,
}

impl FrameSource for RecordingSource {
    fn frame(
        &mut self,
        snapshot: &Snapshot,
        request: FrameRequest,
    ) -> Result<MapFrame, FrameError> {
        let frame = self.source.frame(snapshot, request)?;
        Ok(self.record(request, frame))
    }

    fn supports_group_pages(&self) -> bool {
        true
    }

    fn group_frame(
        &mut self,
        snapshot: &Snapshot,
        request: FrameRequest,
        members: &[EntryId],
    ) -> Result<MapFrame, FrameError> {
        let frame = self.source.group_frame(snapshot, request, members)?;
        Ok(self.record(request, frame))
    }

    fn style(&self, role: StyleRole) -> Option<Style> {
        self.source.style(role)
    }

    fn size_style(&self, color: zdirstat::tui::colors::SizeColor) -> Option<Style> {
        self.source.size_style(color)
    }
}

impl RecordingSource {
    fn record(&self, request: FrameRequest, frame: MapFrame) -> MapFrame {
        self.painted.replace(Some(Painted {
            request,
            cells: frame.cells.clone(),
            symbols: frame.symbols.clone(),
        }));
        frame
    }
}

fn screen(app: &mut MapApp<'_, impl FrameSource>, (width, height): (u16, u16)) -> Buffer {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal
        .draw(|frame| app.draw(frame, 2.0).unwrap())
        .unwrap();
    terminal.backend().buffer().clone()
}

fn row(buf: &Buffer, y: u16) -> String {
    (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect()
}

fn key(code: KeyCode, modifiers: KeyModifiers) -> Event {
    Event::Key(KeyEvent::new(code, modifiers))
}

fn mouse(kind: MouseEventKind, (column, row): (u16, u16)) -> Event {
    Event::Mouse(MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    })
}

fn painted_point(
    painted: &Painted,
    buffer: &Buffer,
    matches: impl Fn(TileId) -> bool,
) -> ((u16, u16), TileId) {
    let pane = painted.request.pane;
    assert_eq!(painted.symbols.len(), usize::from(pane.height()));
    for (y, row) in (pane.top..pane.bottom).zip(&painted.symbols) {
        assert_eq!(row.len(), usize::from(pane.width()));
        for (x, symbol) in (pane.left..pane.right).zip(row) {
            if let Some(tile) = painted.cells.hit_test(x, y).filter(|id| matches(*id))
                && !symbol.is_empty()
            {
                assert_eq!(buffer[(x, y)].symbol(), symbol, "paint/pick at ({x}, {y})");
                return ((x, y), tile);
            }
        }
    }
    panic!("no visible matching target in {pane:?}");
}

fn open_crowd(app: &mut MapApp<'_, impl FrameSource>, dimensions: (u16, u16)) -> Buffer {
    let overview = screen(app, dimensions);
    for code in [KeyCode::Down, KeyCode::Enter] {
        app.event(key(code, KeyModifiers::NONE), overview.area, 2.0)
            .unwrap();
    }
    assert_eq!(app.state().root(), scenarios::CROWDED_BRANCH);
    screen(app, dimensions)
}

#[test]
fn navigation_uses_the_painted_targets_after_viewport_changes() {
    let seed = scenarios::crowded_snapshot(Path::new("crowded-fixture"));
    let painted = Rc::new(RefCell::new(None));
    let mut app = MapApp::new(
        &seed,
        Options {
            mouse: true,
            ..Options::default()
        },
        RecordingSource {
            source: TerminalMapSource::new(TerminalPalette {
                theme: Theme::Dark,
                depth: ColorDepth::Monochrome,
            }),
            painted: painted.clone(),
        },
    );
    let wide = open_crowd(&mut app, WIDE);
    let target = painted.borrow().clone().unwrap();
    let ((x, y), group) = painted_point(&target, &wide, |id| matches!(id, TileId::Group(_)));
    let button = MouseButton::Left;
    for event in [
        mouse(MouseEventKind::Down(button), (x, y)),
        mouse(MouseEventKind::Up(button), (x, y)),
    ] {
        app.event(event, wide.area, 2.0).unwrap();
    }
    assert_eq!(app.state().selection(), Some(group));
    let selected = screen(&mut app, WIDE);
    assert!(selected[(x, y)].modifier.contains(Modifier::REVERSED));

    app.event(key(KeyCode::Enter, KeyModifiers::NONE), wide.area, 2.0)
        .unwrap();
    let focused = screen(&mut app, WIDE);
    assert!(row(&focused, 1).contains("Other items"));
    assert!(painted.borrow().as_ref().unwrap().cells.tiles().len() <= 20);
    let history = |code| key(KeyCode::Char(code), KeyModifiers::CONTROL);
    app.event(history('['), wide.area, 2.0).unwrap();
    assert_eq!(app.state().selection(), Some(group));
    app.event(history(']'), wide.area, 2.0).unwrap();
    assert!(row(&screen(&mut app, WIDE), 1).contains("Other items"));
    app.event(history('['), wide.area, 2.0).unwrap();
    screen(&mut app, WIDE);

    app.event(mouse(MouseEventKind::ScrollUp, (x, y)), wide.area, 2.0)
        .unwrap();
    let viewport = app.state().viewport();
    let zoom = viewport.scale();
    assert!(zoom > 1.0);
    let pane = target.request.pane;
    let anchor_x = (f64::from(x - pane.left) + 0.5) / f64::from(pane.width());
    let anchor_y = (f64::from(y - pane.top) + 0.5) / f64::from(pane.height());
    let (origin_x, origin_y) = viewport.origin();
    assert!((origin_x + anchor_x / zoom - anchor_x).abs() < 1e-9);
    assert!((origin_y + anchor_y / zoom - anchor_y).abs() < 1e-9);
    screen(&mut app, WIDE);
    let selection = app.state().selection();
    for event in [
        mouse(MouseEventKind::Down(button), (x, y)),
        mouse(MouseEventKind::Drag(button), (x + 4, y + 4)),
        mouse(MouseEventKind::Up(button), (x + 4, y + 4)),
    ] {
        app.event(event, wide.area, 2.0).unwrap();
    }
    assert_eq!(app.state().selection(), selection);

    for (width, height) in [STANDARD, SMALL_SPLIT, TOO_SMALL, STANDARD] {
        let rect = Rect::new(0, 0, width, height);
        app.event(Event::Resize(width, height), rect, 2.0).unwrap();
        painted.replace(None);
        for event in [
            key(KeyCode::Char('+'), KeyModifiers::NONE),
            key(KeyCode::Right, KeyModifiers::SHIFT),
            key(KeyCode::Char('-'), KeyModifiers::NONE),
        ] {
            app.event(event, rect, 2.0).unwrap();
        }
        let buf = screen(&mut app, (width, height));
        if (width, height) == TOO_SMALL {
            assert_eq!(row(&buf, 0), "Root ...ture");
            assert!(row(&buf, 1).starts_with("> "));
            assert!(painted.borrow().is_none(), "tiny summary requested a map");
        } else {
            assert!(row(&buf, 0).contains("crowded-fixture"));
        }
        assert_eq!(app.state().root(), scenarios::CROWDED_BRANCH);
        assert_eq!(app.state().selection(), selection);
    }

    let standard = screen(&mut app, STANDARD);
    let repainted = painted.borrow().clone().unwrap();
    let (point, hit) = painted_point(&repainted, &standard, |id| Some(id) != selection);
    for kind in [MouseEventKind::Down(button), MouseEventKind::Up(button)] {
        app.event(mouse(kind, point), standard.area, 2.0).unwrap();
    }
    assert_eq!(app.state().selection(), Some(hit));
    app.event(
        key(KeyCode::Char('?'), KeyModifiers::NONE),
        standard.area,
        2.0,
    )
    .unwrap();
    let modal = screen(&mut app, STANDARD);
    let viewport = app.state().viewport();
    app.event(key(KeyCode::Char('+'), KeyModifiers::NONE), modal.area, 2.0)
        .unwrap();
    app.event(key(KeyCode::Down, KeyModifiers::NONE), modal.area, 2.0)
        .unwrap();
    assert_eq!(app.state().viewport(), viewport);
    assert_eq!(app.state().selection(), Some(hit));
}

#[test]
fn tui_reports_the_same_snapshot_and_restores_breadcrumb_context() {
    let seed = mixed(MixedRevision::Initial);
    let mut app = MapApp::new(
        &seed,
        Options {
            metric: ByteMetric::Allocated,
            mouse: true,
            ..Options::default()
        },
        TerminalMapSource::new(TerminalPalette {
            theme: Theme::Dark,
            depth: ColorDepth::TrueColor,
        }),
    );
    let wide = screen(&mut app, WIDE);
    let status = row(&wide, 2);
    let reference_at = seed.times().reference_at;
    let reference =
        zdirstat::util::format::format_local_timestamp(Some(reference_at), reference_at)
            .unwrap()
            .date_time;
    assert_eq!(
        status.trim_end(),
        format!("Dir partial | Allocated bytes | Age reference {reference}")
    );
    app.event(key(KeyCode::Char('e'), KeyModifiers::NONE), wide.area, 2.0)
        .unwrap();
    // The entry list provides access to a directory even if child tiles cover it.
    let list = screen(&mut app, WIDE);
    let position = (3..list.area.height)
        .find(|y| row(&list, *y).contains("mixed"))
        .unwrap();
    for kind in [
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::Up(MouseButton::Left),
    ] {
        app.event(mouse(kind, (2, position)), list.area, 2.0)
            .unwrap();
    }
    app.event(key(KeyCode::Enter, KeyModifiers::NONE), list.area, 2.0)
        .unwrap();
    assert_eq!(app.state().root(), scenarios::MIXED);
    let nested = screen(&mut app, WIDE);
    let breadcrumb = (0..4)
        .find(|y| {
            row(&nested, *y).contains("mixed-fixture") && row(&nested, *y).contains(" mixed ")
        })
        .unwrap();
    for kind in [
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::Up(MouseButton::Left),
    ] {
        app.event(mouse(kind, (2, breadcrumb)), nested.area, 2.0)
            .unwrap();
    }
    assert_eq!(app.state().root(), scenarios::ROOT);
}

#[test]
fn split_map_keyboard_opens_a_group() {
    let snapshot = scenarios::crowded_snapshot(Path::new("crowded-fixture"));
    let painted = Rc::new(RefCell::new(None));
    let mut app = MapApp::new(
        &snapshot,
        Options {
            mouse: false,
            ..Options::default()
        },
        RecordingSource {
            source: TerminalMapSource::new(TerminalPalette {
                theme: Theme::Dark,
                depth: ColorDepth::Monochrome,
            }),
            painted: painted.clone(),
        },
    );
    let split = open_crowd(&mut app, SMALL_SPLIT);
    for arrow in [
        KeyCode::Down,
        KeyCode::Right,
        KeyCode::Down,
        KeyCode::Left,
        KeyCode::Up,
        KeyCode::Right,
    ] {
        app.event(key(arrow, KeyModifiers::NONE), split.area, 2.0)
            .unwrap();
        if matches!(app.state().selection(), Some(TileId::Group(_))) {
            break;
        }
    }
    let selected = app.state().selection().expect("keyboard selected a tile");
    assert!(matches!(selected, TileId::Group(_)), "{selected:?}");
    let (x, y) = {
        let painted = painted.borrow();
        let map = painted.as_ref().unwrap();
        let ((x, y), _) = painted_point(map, &split, |id| id == selected);
        (x, y)
    };
    let highlighted = screen(&mut app, SMALL_SPLIT);
    assert!(highlighted[(x, y)].modifier.contains(Modifier::REVERSED));
    app.event(key(KeyCode::Enter, KeyModifiers::NONE), split.area, 2.0)
        .unwrap();
    let focused = screen(&mut app, SMALL_SPLIT);
    assert!(row(&focused, 1).contains("Other items"));
    app.event(key(KeyCode::Char('e'), KeyModifiers::NONE), split.area, 2.0)
        .unwrap();
    let list = screen(&mut app, SMALL_SPLIT);
    assert!((0..list.area.height).any(|y| row(&list, y).contains("tiny-")));
}
