//! Read-only snapshot navigation and terminal presentation.

mod input;
mod state;
mod terminal;
mod widgets;

pub use input::Outcome;
pub use state::{Direction, MapState, Viewport, VisibleTiles};
pub use terminal::run;
pub use widgets::MapApp;

use std::{borrow::Cow, ffi::OsStr};

use ratatui::style::Style;

use crate::{
    map::{CellRect, Layout, LayoutRect, StyleRole, TerminalFrame},
    snapshot::{ByteMetric, EntryId, Snapshot},
};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Glyphs {
    Ascii,
    #[default]
    Utf8,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Theme {
    #[default]
    Dark,
    Light,
    Monochrome,
}

#[derive(Debug, Clone, Copy)]
pub struct Options {
    pub metric: ByteMetric,
    pub glyphs: Glyphs,
    pub theme: Theme,
    pub mouse: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            metric: ByteMetric::Allocated,
            glyphs: Glyphs::default(),
            theme: Theme::default(),
            mouse: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FrameRequest {
    pub root: EntryId,
    pub metric: ByteMetric,
    /// Absolute terminal cells, including the map pane's screen offset.
    pub pane: CellRect,
    /// Physical height of one cell in units of its width.
    pub cell_aspect: f64,
    pub viewport: Viewport,
    pub glyphs: Glyphs,
}

impl FrameRequest {
    pub fn layout_bounds(self) -> LayoutRect {
        let (width, height) = self.zoomed_size();
        LayoutRect {
            left: 0.0,
            top: 0.0,
            right: width,
            bottom: height * self.cell_aspect,
        }
    }

    /// Absolute terminal position of the unclipped layout's top-left edge.
    pub fn origin_in_cells(self) -> (f64, f64) {
        let (x, y) = self.viewport.origin();
        let (width, height) = self.zoomed_size();
        (
            f64::from(self.pane.left) - x * width,
            f64::from(self.pane.top) - y * height,
        )
    }

    fn zoomed_size(self) -> (f64, f64) {
        let scale = self.viewport.scale();
        (
            f64::from(self.pane.right.saturating_sub(self.pane.left)) * scale,
            f64::from(self.pane.bottom.saturating_sub(self.pane.top)) * scale,
        )
    }
}

pub struct MapFrame {
    pub layout: Layout,
    /// Final clipped absolute terminal cells, in paint order.
    pub cells: TerminalFrame,
    /// Map-local glyphs from these same cells. An empty symbol marks the
    /// continuation of a wide grapheme.
    pub symbols: Vec<Vec<Cow<'static, str>>>,
    pub age_legend: String,
}

pub type FrameError = Box<dyn std::error::Error + Send + Sync>;

/// Renderer boundary used by both the terminal application and fixture tests.
/// Lay out at the requested zoom and aspect, then clip with the viewport origin.
/// Keep grouping stable as the origin moves at an unchanged zoom.
pub trait FrameSource {
    fn frame(&mut self, snapshot: &Snapshot, request: FrameRequest)
    -> Result<MapFrame, FrameError>;

    fn style(&self, _role: StyleRole) -> Option<Style> {
        None
    }

    fn escape_label(&self, _name: &OsStr, _glyphs: Glyphs) -> Option<String> {
        None
    }
}

impl<F> FrameSource for F
where
    F: FnMut(&Snapshot, FrameRequest) -> Result<MapFrame, FrameError>,
{
    fn frame(
        &mut self,
        snapshot: &Snapshot,
        request: FrameRequest,
    ) -> Result<MapFrame, FrameError> {
        self(snapshot, request)
    }
}
