use std::{cell::RefCell, rc::Rc};

use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::{Terminal, backend::TestBackend, buffer::Buffer, layout::Rect, style::Modifier};
use zdirstat::tui::{self, FrameError, FrameRequest, MapApp, MapFrame, Options};

use super::*;

#[derive(Clone)]
struct Painted {
    request: FrameRequest,
    cells: TerminalFrame,
    rows: Vec<Vec<TerminalCell>>,
}

fn renderer(
    painted: Rc<RefCell<Option<Painted>>>,
) -> impl FnMut(&Snapshot, FrameRequest) -> Result<MapFrame, FrameError> {
    move |snapshot, request| {
        let metrics = TerminalMetrics::default();
        let text = TerminalText {
            glyphs: match request.glyphs {
                tui::Glyphs::Ascii => Glyphs::Ascii,
                tui::Glyphs::Utf8 => Glyphs::Utf8,
            },
        };
        let layout = metrics.treemap().layout(
            snapshot,
            LayoutRequest {
                root: request.root,
                metric: request.metric,
                bounds: request.layout_bounds(),
            },
        )?;
        let (origin_column, origin_row) = request.origin_in_cells();
        let cells = TerminalFrame::quantize(
            &layout,
            metrics,
            TerminalViewport {
                clip: request.pane,
                origin_column,
                origin_row,
            },
        );
        let rows = checked_paint(text, snapshot, &layout, &cells, request.pane);
        let symbols = rows
            .iter()
            .map(|row| row.iter().map(|cell| cell.symbol.clone()).collect())
            .collect();
        let age_legend = text.legend(request.metric, layout.metric);
        painted.replace(Some(Painted {
            request,
            cells: cells.clone(),
            rows,
        }));
        Ok(MapFrame {
            layout,
            cells,
            symbols,
            age_legend,
        })
    }
}

fn screen(app: &mut MapApp<'_, impl tui::FrameSource>, (width, height): (u16, u16)) -> Buffer {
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

fn painted_point(painted: &Painted, matches: impl Fn(TileId) -> bool) -> ((u16, u16), TileId) {
    let pane = painted.request.pane;
    for (y, row) in (pane.top..pane.bottom).zip(&painted.rows) {
        for (x, cell) in (pane.left..pane.right).zip(row) {
            if let Some(tile) = cell.tile.filter(|id| matches(*id)) {
                assert_eq!(painted.cells.hit_test(x, y), Some(tile));
                return ((x, y), tile);
            }
        }
    }
    panic!("no visible matching target in {pane:?}");
}

#[test]
fn navigation_uses_the_painted_targets_after_viewport_changes() {
    let seed = scenarios::crowded_snapshot(Path::new("crowded-fixture"));
    let painted = Rc::new(RefCell::new(None));
    let mut app = MapApp::new(
        &seed,
        Options {
            theme: tui::Theme::Monochrome,
            mouse: true,
            ..Options::default()
        },
        renderer(painted.clone()),
    );
    let wide = screen(&mut app, WIDE);
    let target = painted.borrow().clone().unwrap();
    let ((x, y), group) = painted_point(&target, |id| matches!(id, TileId::Group(_)));
    assert_eq!(
        wide[(x, y)].symbol(),
        target.rows[usize::from(y - target.request.pane.top)]
            [usize::from(x - target.request.pane.left)]
        .symbol
    );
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
    let list = screen(&mut app, WIDE);
    assert!((0..list.area.height).any(|y| row(&list, y).contains("tiny-")));
    app.event(key(KeyCode::Backspace, KeyModifiers::NONE), wide.area, 2.0)
        .unwrap();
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
        assert_eq!(app.state().root(), seed.root().id);
        assert_eq!(app.state().selection(), selection);
    }

    let standard = screen(&mut app, STANDARD);
    let repainted = painted.borrow().clone().unwrap();
    let (point, hit) = painted_point(&repainted, |id| Some(id) != selection);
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
    let painted = Rc::new(RefCell::new(None));
    let mut app = MapApp::new(
        &seed,
        Options {
            metric: ByteMetric::Allocated,
            mouse: true,
            ..Options::default()
        },
        renderer(painted),
    );
    let wide = screen(&mut app, WIDE);
    let status = row(&wide, 3);
    assert!(
        status.contains("Allocated bytes")
            && status.contains("partial")
            && status.contains("1800000000")
    );
    app.event(key(KeyCode::Tab, KeyModifiers::NONE), wide.area, 2.0)
        .unwrap();
    // The entry list provides access to a directory even if child tiles cover it.
    let list = screen(&mut app, WIDE);
    let position = (4..list.area.height)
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
