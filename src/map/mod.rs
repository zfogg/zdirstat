//! Output-independent layout and the final cells shared by terminal drawing and picking.

use std::time::SystemTime;

use crate::snapshot::{ByteMetric, Bytes, Coverage, EntryId, Snapshot};

mod age;
#[allow(
    dead_code,
    reason = "Bounded indexed layout is being connected to output"
)]
mod bounded;
#[allow(
    dead_code,
    reason = "Disk-backed indexed output is being connected to rendering"
)]
mod indexed_stage;
pub use indexed_stage::{IndexedLayout, indexed_layout};
mod terminal;
mod treemap;

pub use age::{AgeEvidence, AgeSource, ModificationBytes};
pub use terminal::{
    Glyphs, TerminalCell, TerminalMetrics, TerminalText, TerminalViewport, escape_label,
};
pub(crate) use treemap::effective_metric;
pub use treemap::{LayoutError, TileDetails, Treemap};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct GroupId {
    pub parent: EntryId,
    /// First member in the layout's stable sibling ordering.
    pub anchor: EntryId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TileId {
    Entry(EntryId),
    Group(GroupId),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgeBand {
    Recent,
    Middle,
    Old,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TileAge {
    pub band: AgeBand,
    pub source: AgeSource,
    /// Usable timestamp selected by the layout age source.
    pub timestamp: Option<SystemTime>,
    pub coverage: Coverage,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StyleRole {
    Canvas,
    Panel,
    Text,
    Muted,
    Rule,
    Focus,
    Success,
    Warning,
    Error,
    Selection,
    SiblingGroup(EntryId),
}

/// Finite, ordered edges in physical layout units, measured from the top left.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LayoutRect {
    pub left: f64,
    pub top: f64,
    pub right: f64,
    pub bottom: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Tile {
    pub id: TileId,
    pub weight: Bytes,
    pub age: TileAge,
    pub style: StyleRole,
    pub rect: LayoutRect,
    /// Children represented by a group, in stable sibling order. Empty for entry tiles.
    pub members: Vec<EntryId>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Layout {
    pub root: EntryId,
    pub metric: ByteMetric,
    pub age_source: AgeSource,
    pub bounds: LayoutRect,
    /// Paint order, with any nested foreground tile after its containing tile.
    pub tiles: Vec<Tile>,
    /// Counts for groups whose members remain in a disk-backed source.
    pub group_counts: std::collections::HashMap<GroupId, u64>,
    /// Exact unknown-size count when the supplied snapshot is a projection.
    pub unknown_count: Option<u64>,
}

impl Layout {
    pub fn group_count(&self, tile: &Tile) -> u64 {
        match tile.id {
            TileId::Group(group) => self
                .group_counts
                .get(&group)
                .copied()
                .unwrap_or(tile.members.len() as u64),
            TileId::Entry(_) => 0,
        }
    }

    pub fn unknown_count(&self, snapshot: &Snapshot) -> u64 {
        self.unknown_count
            .unwrap_or_else(|| self.entries_without_bytes(snapshot).count() as u64)
    }
}

/// The terminal adapter supplies aspect-corrected physical bounds. The PNG adapter
/// supplies physical bounds based on its pixel canvas. Each adapter snaps its own edges.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LayoutRequest {
    pub root: EntryId,
    pub metric: ByteMetric,
    pub bounds: LayoutRect,
}

pub trait MapLayout {
    type Error: std::error::Error;

    fn layout(&self, snapshot: &Snapshot, request: LayoutRequest) -> Result<Layout, Self::Error>;
}

/// Final clipped cell edges, with the right and bottom edges excluded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CellRect {
    pub left: u16,
    pub top: u16,
    pub right: u16,
    pub bottom: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CellTile {
    pub id: TileId,
    pub rect: CellRect,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalFrame {
    tiles: Vec<CellTile>,
}

impl TerminalFrame {
    pub fn new(tiles_in_paint_order: Vec<CellTile>) -> Self {
        Self {
            tiles: tiles_in_paint_order,
        }
    }

    pub fn tiles(&self) -> &[CellTile] {
        &self.tiles
    }

    pub fn hit_test(&self, column: u16, row: u16) -> Option<TileId> {
        self.tiles
            .iter()
            .rev()
            .find(|tile| {
                let rect = tile.rect;
                (rect.left..rect.right).contains(&column) && (rect.top..rect.bottom).contains(&row)
            })
            .map(|tile| tile.id)
    }
}
