//! Output-independent layout and the final cells shared by terminal drawing and picking.

use std::time::SystemTime;

use crate::snapshot::{ByteMetric, Bytes, Coverage, EntryId, Snapshot};

mod age;
mod terminal;
mod treemap;

pub use age::{AgeEvidence, AgeSource, ModificationBytes};
pub use terminal::{
    Glyphs, MapView, TerminalCell, TerminalMetrics, TerminalText, TerminalViewport, escape_label,
};
pub(crate) use treemap::effective_metric;
pub use treemap::{
    LayoutError, MapDirectorySource, PagedDirectoryLayout, PagedTreeLayout, SourceDirectory,
    StagedTreeLimits, TileDetails, Treemap,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct GroupId {
    pub parent: EntryId,
    /// First member in the layout's stable sibling ordering.
    pub anchor: EntryId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum TileId {
    Entry(EntryId),
    Group(GroupId),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum AgeBand {
    Recent,
    Middle,
    Old,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TileAge {
    pub band: AgeBand,
    pub source: AgeSource,
    /// Usable timestamp selected by the layout age source.
    #[serde(with = "crate::api::codec::optional_time")]
    pub timestamp: Option<SystemTime>,
    pub coverage: Coverage,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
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
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct LayoutRect {
    pub left: f64,
    pub top: f64,
    pub right: f64,
    pub bottom: f64,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Tile {
    pub id: TileId,
    pub weight: Bytes,
    pub age: TileAge,
    pub style: StyleRole,
    pub rect: LayoutRect,
    /// Children represented by a group, in stable sibling order. Empty for entry tiles.
    pub members: Vec<EntryId>,
    /// Total children represented by this group, even when IDs are paged.
    pub member_count: usize,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Layout {
    pub root: EntryId,
    pub metric: ByteMetric,
    pub age_source: AgeSource,
    pub bounds: LayoutRect,
    /// Paint order, with any nested foreground tile after its containing tile.
    pub tiles: Vec<Tile>,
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
