//! Read-only snapshot navigation and terminal presentation.

pub mod candidates;
mod cleanup;
pub mod cleanup_job;
pub mod cleanup_review;
pub mod colors;
mod config;
#[cfg(windows)]
mod console_modes;
mod direct_map;
pub use direct_map::{
    DirectMapOptions, FreshPreviewFrame, layout_direct_existing, layout_direct_fresh,
    layout_direct_fresh_with_preview,
};
mod direct_totals;
mod direct_tree;
pub use direct_tree::{build_direct_mft_tree, build_direct_mft_tree_streamed};
mod file_editor;
mod file_target;
pub mod input;
mod live;
mod local_scan;
pub use local_scan::{PREVIEW_PAGE_LIMIT_MESSAGE, provisional_page_snapshot};
mod map_input;
mod native_open;
pub mod paged_interest;
mod paged_live;
pub mod paged_projection;
mod paged_proof;
pub mod paged_refresh;
pub mod panels;
#[path = "../tui-widgets/popup_box.rs"]
mod popup_box;
mod protected_paths;
mod renderer;
mod search;
mod selection;
mod selection_union;
mod state;
mod terminal;
#[cfg(unix)]
mod terminal_input;
mod terminal_metrics;
pub mod tree;
mod tree_host;
pub mod types;
mod types_evidence;
mod volumes;
mod widgets;

/// Managed interactive search with bounded map-jump hydration.
pub fn managed_paged_search(
    client: crate::api::Client,
) -> Result<Box<dyn crate::query::Backend>, crate::query::Error> {
    Ok(Box::new(paged_live::GlobalPagedSearchBackend::new(
        client, false,
    )?))
}

/// Search a managed index without requesting a refresh.
pub fn managed_existing_paged_search(
    client: crate::api::Client,
) -> Result<Box<dyn crate::query::Backend>, crate::query::Error> {
    Ok(Box::new(paged_live::GlobalPagedSearchBackend::new(
        client, true,
    )?))
}

pub use renderer::TerminalMapSource;
pub use search::{run_search, run_search_at};
pub use state::{
    Direction, HistoryCursor, HistoryDirection, HistoryError, HistoryTarget, MapState,
    PagedHistory, Viewport, VisibleTiles,
};
pub use terminal::{
    INDEXED_MAP_PAGE_SIZE, IndexedMapLimit, LocalIndexAccess, run, run_configured,
    run_configured_at, run_direct_appearance, run_existing_appearance, run_indexed,
    run_indexed_appearance, run_indexed_appearance_with_cleanup_roots,
    run_indexed_appearance_with_local_cleanup, run_indexed_directory,
    run_indexed_directory_appearance, run_indexed_with_local_files,
    run_indexed_with_local_files_appearance, run_local_appearance, run_local_configured,
    run_local_configured_at, run_local_existing, run_local_indexed_paged_appearance,
    run_local_roots_configured, run_local_scanning, run_map_configured, run_map_configured_at,
    run_remote_existing, run_remote_live, run_remote_refresh, run_roots_configured,
    run_roots_configured_at, run_with_vim,
};
pub use volumes::{run_volumes, run_volumes_at};
pub use widgets::MapApp;

use std::borrow::Cow;

use ratatui::style::Style;

use crate::{
    map::{AgeSource, CellRect, Layout, LayoutRect, StyleRole, TerminalFrame, TerminalMetrics},
    snapshot::{ByteMetric, EntryId, Snapshot},
};

pub use crate::map::Glyphs;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Wait,
    Redraw,
    Quit,
    Config,
    ConfigDeleteFile,
    Search,
    Candidates,
    Flag,
    ClearUnresolvedTypeMarks,
    Review,
    ReviewPermanent,
    EditSelectedFile,
    OpenNative,
    Volumes,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Theme {
    #[default]
    Dark,
    Light,
    Monochrome,
}

impl From<crate::palette::Theme> for Theme {
    fn from(theme: crate::palette::Theme) -> Self {
        match theme {
            crate::palette::Theme::Light => Self::Light,
            crate::palette::Theme::Dark => Self::Dark,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Options {
    pub metric: ByteMetric,
    pub age_source: AgeSource,
    pub glyphs: Glyphs,
    /// Optional explicit icon style. When `None`, `MapApp` defaults to
    /// `IconStyle::Emoji` in tests while live terminal entrypoints resolve
    /// `ZDIRSTAT_ICONS` / terminal Nerd Font preference.
    pub icon_style: Option<crate::file_type::IconStyle>,
    /// Theme for frame sources that do not provide semantic styles.
    pub theme: Theme,
    pub mouse: bool,
    /// Prevent filesystem cleanup from this interactive session.
    pub read_only: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            metric: ByteMetric::Allocated,
            age_source: AgeSource::default(),
            glyphs: Glyphs::Utf8,
            icon_style: None,
            theme: Theme::default(),
            mouse: true,
            read_only: false,
        }
    }
}

impl Options {
    pub fn resolved_icon_style(&self) -> crate::file_type::IconStyle {
        self.icon_style
            .unwrap_or(crate::file_type::IconStyle::Emoji)
    }

    pub(crate) fn resolve_for_terminal(&mut self) {
        if self.icon_style.is_none() {
            self.icon_style = Some(
                crate::util::terminal::configured_icon_style_env().unwrap_or_else(|| {
                    if crate::util::terminal::prefers_nerd_font(true) {
                        crate::file_type::IconStyle::Nerd
                    } else {
                        crate::file_type::IconStyle::Emoji
                    }
                }),
            );
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FrameRequest {
    pub root: EntryId,
    pub metric: ByteMetric,
    pub age_source: AgeSource,
    /// Absolute terminal cells, including the map pane's screen offset.
    pub pane: CellRect,
    /// Physical height of one cell in units of its width.
    pub cell_aspect: f64,
    pub viewport: Viewport,
    pub glyphs: Glyphs,
}

impl FrameRequest {
    pub fn layout_bounds(self) -> LayoutRect {
        let mut bounds = self.metrics().bounds(self.pane.width(), self.pane.height());
        let scale = self.viewport.scale();
        bounds.right *= scale;
        bounds.bottom *= scale;
        bounds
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

    fn metrics(self) -> TerminalMetrics {
        TerminalMetrics::from_cell_aspect(self.cell_aspect)
    }
}

pub struct MapFrame {
    pub layout: Layout,
    /// Final clipped absolute terminal cells, in paint order.
    pub cells: TerminalFrame,
    /// Map-local glyphs from these same cells. An empty symbol marks the
    /// continuation of a wide grapheme.
    pub symbols: Vec<Vec<Cow<'static, str>>>,
    /// Size bands for numeric cells in `symbols`.
    pub size_colors: Vec<Vec<Option<crate::util::format::SizeColor>>>,
    pub age_legend: String,
}

/// Recolor only the numeric portion of a rendered size, respecting clipping and wide labels.
fn paint_size_number(
    buf: &mut ratatui::buffer::Buffer,
    area: ratatui::layout::Rect,
    line: &str,
    formatted: &str,
    style: ratatui::style::Style,
) {
    use unicode_width::UnicodeWidthStr;
    let Some(start) = line.rfind(formatted) else {
        return;
    };
    let digits = formatted
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .count();
    let column = line[..start].width();
    for offset in 0..digits {
        let x = usize::from(area.x) + column + offset;
        if x >= usize::from(area.right()) {
            break;
        }
        let cell = &mut buf[(x as u16, area.y)];
        if cell
            .symbol()
            .chars()
            .all(|c| c.is_ascii_digit() || c == '.')
        {
            cell.set_style(style);
        }
    }
}

pub type FrameError = Box<dyn std::error::Error + Send + Sync>;

/// Renderer boundary used by both the terminal application and fixture tests.
/// Lay out at the requested zoom and aspect, then clip with the viewport origin.
/// Keep grouping stable as the origin moves at an unchanged zoom.
pub trait FrameSource {
    fn frame(&mut self, snapshot: &Snapshot, request: FrameRequest)
    -> Result<MapFrame, FrameError>;

    fn supports_group_pages(&self) -> bool {
        false
    }

    fn group_frame(
        &mut self,
        snapshot: &Snapshot,
        request: FrameRequest,
        _members: &[EntryId],
    ) -> Result<MapFrame, FrameError> {
        self.frame(snapshot, request)
    }

    fn set_theme(&mut self, _theme: crate::palette::Theme) {}

    fn style(&self, _role: StyleRole) -> Option<Style> {
        None
    }

    fn size_style(&self, _color: colors::SizeColor) -> Option<Style> {
        None
    }

    fn palette(&self) -> Option<crate::palette::TerminalPalette> {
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
