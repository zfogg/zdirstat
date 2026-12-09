use crate::{
    map::{LayoutRequest, MapLayout, StyleRole, TerminalFrame, TerminalText, TerminalViewport},
    palette::TerminalPalette,
    snapshot::Snapshot,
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
}

impl FrameSource for TerminalMapSource {
    fn frame(
        &mut self,
        snapshot: &Snapshot,
        request: FrameRequest,
    ) -> Result<MapFrame, FrameError> {
        let metrics = request.metrics();
        let layout = metrics
            .treemap()
            .with_age_source(request.age_source)
            .layout(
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
        let painter = TerminalText {
            glyphs: request.glyphs,
        };
        let symbols = painter
            .paint(snapshot, &layout, &cells, request.pane)
            .into_iter()
            .map(|row| row.into_iter().map(|cell| cell.symbol).collect())
            .collect();
        let age_legend = painter.age_legend_for(layout.age_source);
        Ok(MapFrame {
            layout,
            cells,
            symbols,
            age_legend,
        })
    }

    fn set_theme(&mut self, theme: crate::palette::Theme) {
        self.palette.theme = theme;
    }

    fn style(&self, role: StyleRole) -> Option<Style> {
        Some(self.palette.ratatui(role))
    }
}
