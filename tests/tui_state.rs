#[path = "support/map.rs"]
mod map;
#[path = "support/snapshot.rs"]
mod snapshot;

use std::path::Path;
use zdirstat::{
    map::{CellRect, CellTile, TerminalFrame, TileId},
    tui::{Direction, MapState, Viewport, VisibleTiles},
};

fn pane() -> CellRect {
    CellRect {
        left: 0,
        top: 0,
        right: 40,
        bottom: 15,
    }
}

fn fixture_frame() -> TerminalFrame {
    TerminalFrame::new(
        map::layout()
            .tiles
            .iter()
            .map(|tile| CellTile {
                id: tile.id,
                rect: CellRect {
                    left: (tile.rect.left / 2.0) as u16,
                    top: (tile.rect.top / 4.0) as u16,
                    right: (tile.rect.right / 2.0) as u16,
                    bottom: (tile.rect.bottom / 4.0) as u16,
                },
            })
            .collect(),
    )
}

#[test]
fn zoom_preserves_pointer_anchor_and_pan_stops_at_edges() {
    let mut view = Viewport::default();
    let anchor = (0.875, 0.25);
    view.zoom(true, anchor);
    let (x, y) = view.origin();
    assert!((x + anchor.0 / view.scale() - anchor.0).abs() < 1e-12);
    assert!((y + anchor.1 / view.scale() - anchor.1).abs() < 1e-12);
    for _ in 0..30 {
        view.zoom(true, anchor);
        view.pan_screen(200.0, -200.0);
    }
    assert_eq!(view.scale(), 8.0);
    assert_eq!(view.origin(), (0.875, 0.0));
    for _ in 0..30 {
        view.zoom(false, anchor);
        view.pan_screen(-200.0, 200.0);
    }
    assert_eq!(view, Viewport::default());
}

#[test]
fn focus_follows_frontmost_geometry_even_without_labels() {
    let seed = snapshot::snapshot(Path::new("seed"));
    let frame = fixture_frame();
    let visible = VisibleTiles::new(&frame, pane());
    let mut state = MapState::new(&seed);
    state.move_focus(Direction::Down, &visible);
    assert_eq!(state.selection(), Some(TileId::Entry(snapshot::OLD)));
    state.move_focus(Direction::Down, &visible);
    assert_eq!(state.selection(), Some(TileId::Entry(snapshot::RECENT)));
    state.select(frame.hit_test(25, 4).unwrap());
    state.move_focus(Direction::Right, &visible);
    assert_eq!(state.selection(), Some(map::SMALL_ITEMS));
    assert!(
        visible
            .anchor(TileId::Entry(snapshot::DOCS), pane())
            .is_none()
    );
}

#[test]
fn restoring_a_directory_recovers_camera_and_identity() {
    let seed = snapshot::snapshot(Path::new("seed"));
    let mut state = MapState::new(&seed);
    state.select(TileId::Entry(snapshot::DOCS));
    state.viewport_mut().zoom(true, (0.25, 0.5));
    let parent = state.viewport();
    assert!(state.open_directory(&seed, snapshot::DOCS));
    state.select(TileId::Entry(snapshot::RECENT));
    assert!(state.go_to_ancestor(&seed, snapshot::ROOT));
    assert_eq!(state.viewport(), parent);
    assert_eq!(state.selection(), Some(TileId::Entry(snapshot::DOCS)));
    assert!(state.open_directory(&seed, snapshot::DOCS));
    assert_eq!(state.selection(), Some(TileId::Entry(snapshot::RECENT)));
    assert!(!state.open_directory(&seed, snapshot::RECENT));
    assert!(state.back(&seed));
    assert!(!state.back(&seed));
}
