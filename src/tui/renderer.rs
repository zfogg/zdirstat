use crate::{
    map::{LayoutRequest, StyleRole, TerminalFrame, TerminalText, TerminalViewport},
    palette::{ColorDepth, TerminalPalette},
    snapshot::{EntryId, Snapshot},
};
use ratatui::style::Style;

use super::{FrameError, FrameRequest, FrameSource, MapFrame};

/// Renders the shared treemap into the exact cells the TUI paints and picks.
pub struct TerminalMapSource {
    palette: TerminalPalette,
}

impl TerminalMapSource {
    pub fn new(palette: TerminalPalette) -> Self {
        Self { palette }
    }
    fn render(
        &self,
        snapshot: &Snapshot,
        request: FrameRequest,
        members: Option<&[EntryId]>,
    ) -> Result<MapFrame, FrameError> {
        let metrics = request.metrics();
        let layout = metrics
            .focused_treemap()
            .with_age_source(request.age_source)
            .layout_members(
                snapshot,
                LayoutRequest {
                    root: request.root,
                    metric: request.metric,
                    bounds: request.layout_bounds(),
                },
                members,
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
        let painter = TerminalText {
            glyphs: request.glyphs,
        };
        let painted = painter.paint_tile_cells(
            snapshot,
            &layout,
            &cells,
            request.pane,
            self.palette.depth == ColorDepth::Monochrome,
            true,
        );
        let size_colors = painted
            .iter()
            .map(|row| row.iter().map(|cell| cell.size_color).collect())
            .collect();
        let symbols = painted
            .into_iter()
            .map(|row| row.into_iter().map(|cell| cell.symbol).collect())
            .collect();
        let age_legend = painter.age_legend_for(layout.age_source);
        Ok(MapFrame {
            layout,
            cells,
            symbols,
            size_colors,
            age_legend,
        })
    }
}

impl FrameSource for TerminalMapSource {
    fn frame(
        &mut self,
        snapshot: &Snapshot,
        request: FrameRequest,
    ) -> Result<MapFrame, FrameError> {
        self.render(snapshot, request, None)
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
        self.render(snapshot, request, Some(members))
    }

    fn set_theme(&mut self, theme: crate::palette::Theme) {
        self.palette.theme = theme;
    }

    fn style(&self, role: StyleRole) -> Option<Style> {
        Some(self.palette.ratatui(role))
    }

    fn size_style(&self, color: super::colors::SizeColor) -> Option<Style> {
        Some(self.palette.size_ratatui(color))
    }

    fn palette(&self) -> Option<TerminalPalette> {
        Some(self.palette)
    }
}
