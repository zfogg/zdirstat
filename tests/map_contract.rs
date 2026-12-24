#[path = "support/map.rs"]
mod map;
#[path = "support/snapshot.rs"]
mod snapshot;

use std::path::Path;

use zdirstat::{
    map::{
        AgeBand, CellRect, CellTile, Glyphs, LayoutRect, StyleRole, TerminalFrame, TerminalText,
        TileId,
    },
    snapshot::{ByteMetric, Bytes, Coverage},
};

#[test]
fn consumers_can_resolve_fixture_layout_and_metadata_without_scanning() {
    let snapshot = snapshot::snapshot(Path::new("seed"));
    let layout = map::layout();
    assert_eq!(layout.root, snapshot.root().id);
    assert_eq!(layout.metric, ByteMetric::Allocated);
    assert_eq!(snapshot.times().reference_at, snapshot::reference_time());
    assert_eq!(snapshot.root().coverage, Coverage::Partial);
    assert_eq!(
        snapshot.root().subtree_bytes.get(layout.metric),
        Bytes::Partial(80)
    );
    assert_eq!(
        snapshot
            .entry(snapshot::UNKNOWN)
            .unwrap()
            .subtree_bytes
            .get(layout.metric),
        Bytes::Unknown,
    );

    let tiles = layout.tiles.as_slice();
    assert_eq!(
        tiles
            .iter()
            .map(|tile| (tile.id, tile.weight))
            .collect::<Vec<_>>(),
        [
            (TileId::Entry(snapshot::DOCS), Bytes::Known(48)),
            (TileId::Entry(snapshot::OLD), Bytes::Known(40)),
            (TileId::Entry(snapshot::RECENT), Bytes::Known(8)),
            (TileId::Entry(snapshot::ARCHIVE), Bytes::Known(24)),
            (map::SMALL_ITEMS, Bytes::Known(8)),
        ],
    );
    assert_eq!(
        tiles[0].rect,
        LayoutRect {
            left: 0.0,
            top: 0.0,
            right: 48.0,
            bottom: 60.0
        },
    );
    assert_eq!(
        tiles[0].age.timestamp,
        snapshot.entry(snapshot::RECENT).unwrap().modified_at,
    );
    assert_eq!(tiles[0].age.band, AgeBand::Recent);
    assert_eq!(tiles[2].style, StyleRole::SiblingGroup(snapshot::DOCS));
    assert_eq!(tiles[3].age.band, AgeBand::Middle);
    assert_eq!(tiles[4].members, [snapshot::TINY, snapshot::ALIAS]);
    assert!(
        tiles
            .iter()
            .all(|tile| tile.id != TileId::Entry(snapshot::UNKNOWN))
    );
}

#[test]
fn paged_group_shows_total_but_does_not_claim_complete_details() {
    let snapshot = snapshot::snapshot(Path::new("seed"));
    let mut layout = map::layout();
    let group = layout
        .tiles
        .iter_mut()
        .find(|tile| tile.id == map::SMALL_ITEMS)
        .unwrap();
    group.member_count = 123;
    assert!(group.details(&snapshot).is_none());
    let clip = CellRect {
        left: 0,
        top: 0,
        right: 40,
        bottom: 6,
    };
    let frame = TerminalFrame::new(vec![CellTile {
        id: map::SMALL_ITEMS,
        rect: clip,
    }]);
    let output = TerminalText {
        glyphs: Glyphs::Ascii,
    }
    .render(&snapshot, &layout, &frame, clip, ByteMetric::Allocated);
    assert!(output.contains("Other items (123)"), "{output}");
}

#[test]
fn terminal_pick_uses_the_same_clipped_cells_as_paint() {
    // This consumer test double snaps fixture units to 2 × 4 cells, clipped at column 37.
    let frame = TerminalFrame::new(
        map::layout()
            .tiles
            .iter()
            .map(|tile| CellTile {
                id: tile.id,
                rect: CellRect {
                    left: (tile.rect.left / 2.0) as u16,
                    top: (tile.rect.top / 4.0) as u16,
                    right: ((tile.rect.right / 2.0) as u16).min(37),
                    bottom: (tile.rect.bottom / 4.0) as u16,
                },
            })
            .collect(),
    );

    // Use the drawing order to paint IDs into the same final cells a renderer would draw.
    let mut painted = [[None; 38]; 16];
    for tile in frame.tiles() {
        for row in tile.rect.top..tile.rect.bottom {
            for column in tile.rect.left..tile.rect.right {
                painted[usize::from(row)][usize::from(column)] = Some(tile.id);
            }
        }
    }
    assert_eq!(painted[0][23], Some(TileId::Entry(snapshot::OLD)));
    assert_eq!(painted[0][24], Some(TileId::Entry(snapshot::ARCHIVE)));
    assert_eq!(painted[12][23], Some(TileId::Entry(snapshot::RECENT)));
    assert_eq!(painted[0][36], Some(map::SMALL_ITEMS));
    assert_eq!(painted[0][37], None);
    for (row, cells) in painted.iter().enumerate() {
        for (column, expected) in cells.iter().enumerate() {
            assert_eq!(frame.hit_test(column as u16, row as u16), *expected);
        }
    }
}
