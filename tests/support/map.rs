use zdirstat::{
    map::{AgeBand, GroupId, Layout, LayoutRect, StyleRole, Tile, TileAge, TileId},
    snapshot::{ByteMetric, Bytes, Coverage, EntryId},
};

use super::snapshot::{ALIAS, ARCHIVE, DOCS, OLD, RECENT, ROOT, TINY, days_ago};

pub const SMALL_ITEMS: TileId = TileId::Group(GroupId {
    parent: ROOT,
    anchor: TINY,
});

fn rect(left: f64, top: f64, right: f64, bottom: f64) -> LayoutRect {
    LayoutRect {
        left,
        top,
        right,
        bottom,
    }
}

fn tile(
    id: EntryId,
    sibling_group: EntryId,
    weight: u64,
    band: AgeBand,
    age_days: u64,
    rect: LayoutRect,
) -> Tile {
    Tile {
        id: TileId::Entry(id),
        age: TileAge {
            band,
            source: Default::default(),
            timestamp: Some(days_ago(age_days)),
            coverage: Coverage::Complete,
        },
        style: StyleRole::SiblingGroup(sibling_group),
        weight: Bytes::Known(weight),
        rect,
        members: Vec::new(),
    }
}

/// Hand-authored geometry on a fixed 80 × 60 physical canvas.
/// The fixture's unknown allocation has no area in this allocated-byte layout.
pub fn layout() -> Layout {
    Layout {
        age_source: Default::default(),
        root: ROOT,
        metric: ByteMetric::Allocated,
        group_counts: Default::default(),
        unknown_count: None,
        bounds: rect(0.0, 0.0, 80.0, 60.0),
        tiles: vec![
            tile(
                DOCS,
                DOCS,
                48,
                AgeBand::Recent,
                0,
                rect(0.0, 0.0, 48.0, 60.0),
            ),
            tile(OLD, DOCS, 40, AgeBand::Old, 45, rect(0.0, 0.0, 48.0, 50.0)),
            tile(
                RECENT,
                DOCS,
                8,
                AgeBand::Recent,
                0,
                rect(0.0, 50.0, 48.0, 60.0),
            ),
            tile(
                ARCHIVE,
                ARCHIVE,
                24,
                AgeBand::Middle,
                10,
                rect(48.0, 0.0, 72.0, 60.0),
            ),
            Tile {
                id: SMALL_ITEMS,
                weight: Bytes::Known(8),
                age: TileAge {
                    band: AgeBand::Old,
                    source: Default::default(),
                    timestamp: Some(days_ago(31)),
                    coverage: Coverage::Complete,
                },
                style: StyleRole::SiblingGroup(TINY),
                rect: rect(72.0, 0.0, 80.0, 60.0),
                members: vec![TINY, ALIAS],
            },
        ],
    }
}
