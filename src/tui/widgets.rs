use std::{
    collections::{HashMap, HashSet},
    ffi::OsStr,
    ops::Deref,
    path::{Component, Path},
    sync::Arc,
    time::SystemTime,
};

use ratatui::{
    Frame,
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Paragraph, Widget, Wrap},
};

use super::{
    Direction, FrameError, FrameRequest, FrameSource, MapFrame, Options, Theme,
    input::{Action, Context, Input, ShortcutHelp},
    panels::{Pane, Panels},
    tree::{TreeWidget, entry_detail_fields},
    tree_host::TreeHost,
};
use crate::{
    display::{bytes, size},
    map::{
        AgeEvidence, AgeSource, CellRect, ModificationBytes, StyleRole, TerminalFrame, Tile,
        TileDetails, TileId, effective_metric, escape_label,
    },
    snapshot::{
        ARCHIVE_METRIC_LABEL, ByteMetric, ByteSizes, Bytes, Counts, Coverage, Entry, EntryId,
        EntryKind, Snapshot,
    },
    tui::{MapState, VisibleTiles},
    util::format::format_local_timestamp,
};

type DetailFields = Vec<Vec<String>>;

pub struct MapApp<'a, R> {
    pub(super) snapshot: MapSnapshot<'a>,
    roots: Vec<MapSnapshot<'a>>,
    pub(super) local_roots: bool,
    root_index: usize,
    root_views: Vec<Option<RootView>>,
    selection_summary: Option<(Counts, ByteSizes)>,
    pub(super) indexed_page: bool,
    pub(super) state: MapState,
    pub(super) options: Options,
    renderer: R,
    cached: Option<(FrameRequest, MapFrame, VisibleTiles)>,
    cached_group: Option<TileId>,
    groups: HashMap<TileId, Tile>,
    detail_cache: Option<DetailCache>,
    reconcile_group: bool,
    pub(super) painted: Painted,
    pub(super) list: Option<EntryList>,
    pub(super) overlay: Option<Overlay>,
    pub(super) input: Input,
    pub(super) help: ShortcutHelp,
    pub(super) drag: Option<super::map_input::Drag>,
    pub(super) panels: Panels,
    pub(super) tree: TreeHost,
}

#[derive(Clone)]
pub(super) enum MapSnapshot<'a> {
    Borrowed(&'a Snapshot),
    Shared(Arc<Snapshot>),
}

impl Deref for MapSnapshot<'_> {
    type Target = Snapshot;

    fn deref(&self) -> &Snapshot {
        match self {
            Self::Borrowed(snapshot) => snapshot,
            Self::Shared(snapshot) => snapshot,
        }
    }
}

struct RootView {
    state: MapState,
    groups: HashMap<TileId, Tile>,
    tree: TreeHost,
    selection_summary: Option<(Counts, ByteSizes)>,
}

struct DetailCache {
    id: TileId,
    members: Vec<EntryId>,
    entry: Option<EntryId>,
    age: AgeEvidence,
    attributed: ByteSizes,
    counts: Counts,
    source: AgeSource,
    metric: ByteMetric,
    modification: Option<ModificationBytes>,
}

#[derive(Default)]
pub(super) struct Painted {
    pub area: Option<Rect>,
    pub root: Option<EntryId>,
    pub pane: Rect,
    pub cells: Option<TerminalFrame>,
    pub groups: HashMap<TileId, Tile>,
    pub open: Option<(Rect, TileId)>,
    pub ancestors: Vec<(Rect, EntryId)>,
    pub rows: Vec<(Rect, EntryId)>,
    pub tree_rows: Vec<(Rect, EntryId)>,
}

pub(super) struct EntryList {
    pub title: &'static str,
    pub entries: Vec<EntryId>,
    pub focus: usize,
}

pub(super) enum Overlay {
    Details { scroll: u16, limit: u16 },
}

impl<'a, R: FrameSource> MapApp<'a, R> {
    pub(super) fn set_theme(&mut self, theme: crate::palette::Theme) {
        self.options.theme = theme.into();
        self.renderer.set_theme(theme);
    }

    pub fn new(snapshot: &'a Snapshot, options: Options, renderer: R) -> Self {
        Self::new_snapshot(MapSnapshot::Borrowed(snapshot), options, renderer)
    }

    pub fn shared(snapshot: Arc<Snapshot>, options: Options, renderer: R) -> Self {
        Self::new_snapshot(MapSnapshot::Shared(snapshot), options, renderer)
    }

    pub(super) fn new_snapshot(snapshot: MapSnapshot<'a>, options: Options, renderer: R) -> Self {
        Self::new_roots(vec![snapshot], options, renderer).unwrap()
    }

    pub fn from_roots(roots: &'a [Snapshot], options: Options, renderer: R) -> Option<Self> {
        Self::new_roots(
            roots.iter().map(MapSnapshot::Borrowed).collect(),
            options,
            renderer,
        )
    }

    pub(super) fn new_roots(
        roots: Vec<MapSnapshot<'a>>,
        options: Options,
        renderer: R,
    ) -> Option<Self> {
        let snapshot = roots.first()?.clone();
        let mut input = Input::default();
        input.set_multiple_roots(roots.len() > 1);
        Some(Self {
            state: MapState::new(&snapshot),
            snapshot,
            root_index: 0,
            root_views: (0..roots.len()).map(|_| None).collect(),
            roots,
            local_roots: false,
            selection_summary: None,
            indexed_page: false,
            options,
            renderer,
            cached: None,
            cached_group: None,
            groups: HashMap::new(),
            detail_cache: None,
            reconcile_group: false,
            painted: Painted::default(),
            list: None,
            overlay: None,
            input,
            help: ShortcutHelp::default(),
            drag: None,
            panels: Panels::default(),
            tree: TreeHost::default(),
        })
    }

    pub fn replace_snapshot(&mut self, snapshot: Arc<Snapshot>) {
        if matches!(&self.snapshot, MapSnapshot::Shared(current) if Arc::ptr_eq(current, &snapshot))
        {
            return;
        }
        let listed = self.listed_entry();
        let old_root = self.state.root();
        self.state.reconcile(&self.snapshot, &snapshot);
        self.tree.reconcile(&self.snapshot, &snapshot);
        self.snapshot = MapSnapshot::Shared(snapshot);
        self.roots[self.root_index] = self.snapshot.clone();
        self.cached = None;
        self.detail_cache = None;
        self.reconcile_group = matches!(self.state.selection(), Some(TileId::Group(_)));
        if old_root != self.state.root() {
            self.drag = None;
        }
        if let Some(list) = &mut self.list {
            if list.title == "Entries" {
                list.entries = self
                    .snapshot
                    .children(self.state.root())
                    .map(|entry| entry.id)
                    .collect();
                list.entries
                    .sort_unstable_by_key(|id| &self.snapshot.entry(*id).unwrap().path);
            } else {
                let directory = &self.snapshot.entry(self.state.root()).unwrap().path;
                list.entries.retain(|id| {
                    self.snapshot
                        .entry(*id)
                        .is_some_and(|entry| entry.path.starts_with(directory))
                });
            }
            list.focus = list
                .entries
                .iter()
                .position(|id| Some(*id) == listed)
                .unwrap_or_else(|| list.focus.min(list.entries.len().saturating_sub(1)));
        }
    }

    pub fn switch_root(
        &mut self,
        snapshot: Arc<Snapshot>,
        history: Option<(MapState, Arc<Snapshot>)>,
    ) -> Option<(std::path::PathBuf, MapState, Arc<Snapshot>)> {
        let (mut state, previous_snapshot) = history.map_or_else(
            || (MapState::new(&snapshot), None),
            |(state, snapshot)| (state, Some(snapshot)),
        );
        if let Some(previous) = previous_snapshot {
            state.reconcile(&previous, &snapshot);
        }
        let old_state = std::mem::replace(&mut self.state, state);
        let old_snapshot = std::mem::replace(&mut self.snapshot, MapSnapshot::Shared(snapshot));
        self.roots[self.root_index] = self.snapshot.clone();
        self.cached = None;
        self.cached_group = None;
        self.selection_summary = None;
        self.detail_cache = None;
        self.groups.clear();
        self.list = None;
        self.overlay = None;
        self.tree = TreeHost::default();
        super::tree::record_mark_state(0, 0);
        self.reconcile_group = true;
        self.reset_input();
        match old_snapshot {
            MapSnapshot::Shared(snapshot) => {
                Some((snapshot.root().path.clone(), old_state, snapshot))
            }
            MapSnapshot::Borrowed(_) => None,
        }
    }

    pub(super) fn mark_indexed_page(&mut self) {
        self.indexed_page = true;
    }

    pub(super) fn cycle_root(&mut self, forward: bool) {
        let count = self.roots.len();
        let next = (self.root_index + if forward { 1 } else { count - 1 }) % count;
        if next == self.root_index {
            return;
        }
        let snapshot = self.roots[next].clone();
        let next_view = self.root_views[next].take().unwrap_or_else(|| RootView {
            state: MapState::new(&snapshot),
            groups: HashMap::new(),
            tree: TreeHost::default(),
            selection_summary: None,
        });
        self.root_views[self.root_index] = Some(RootView {
            state: std::mem::replace(&mut self.state, next_view.state),
            groups: std::mem::replace(&mut self.groups, next_view.groups),
            tree: std::mem::replace(&mut self.tree, next_view.tree),
            selection_summary: std::mem::replace(
                &mut self.selection_summary,
                next_view.selection_summary,
            ),
        });
        self.root_index = next;
        self.snapshot = snapshot;
        self.tree.native = self.local_roots && self.snapshot.archive().is_none();
        self.tree.report_marks();
        self.cached = None;
        self.cached_group = None;
        self.detail_cache = None;
        self.list = None;
        self.overlay = None;
        self.reset_input();
    }

    fn has_breadcrumbs(&self) -> bool {
        self.state.root() != self.snapshot.root().id || self.state.group().is_some()
    }

    fn regions(&self, area: Rect) -> Regions {
        Regions::new(
            area,
            self.panels,
            self.has_breadcrumbs(),
            self.roots.len() > 1,
        )
    }

    pub(super) fn map_pane(&self, area: Rect) -> Rect {
        self.regions(area).map
    }

    pub(super) fn body_height(&self, area: Rect) -> u16 {
        self.regions(area).body.height
    }

    pub fn state(&self) -> &MapState {
        &self.state
    }

    pub fn active_entry(&self) -> Option<&Entry> {
        if self.list.is_none() && self.panels.focus() == Pane::Tree {
            return self.tree_cursor().and_then(|id| self.snapshot.entry(id));
        }
        self.listed_entry()
            .or_else(|| match self.state.selection() {
                Some(TileId::Entry(id)) => Some(id),
                _ => None,
            })
            .and_then(|id| self.snapshot.entry(id))
    }

    pub fn jump(&mut self, id: EntryId) {
        self.state.jump(&self.snapshot, id);
        self.list = None;
        self.reset_input();
    }

    /// Update the presentation of the host's explicit marks, independently of focus.
    pub fn set_selection_summary(&mut self, summary: Option<(Counts, ByteSizes)>) {
        self.selection_summary = summary;
    }

    fn selection_lines(&self) -> Option<[String; 3]> {
        let (counts, sizes) = self.selection_summary?;
        let metric = self.area_metric();
        let label = match metric {
            ByteMetric::Apparent => "App",
            ByteMetric::Allocated => "Alloc",
        };
        Some([
            "Selection".into(),
            format!("Files: {}  Dirs: {}", counts.files, counts.directories),
            format!("{label}: {}", bytes(sizes.get(metric))),
        ])
    }

    pub(super) fn show_entries(&mut self) {
        let mut children: Vec<_> = match self.state.group() {
            Some((_, entries)) => entries
                .iter()
                .filter_map(|id| self.snapshot.entry(*id))
                .collect(),
            None => self.snapshot.children(self.state.root()).collect(),
        };
        children.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        let entries: Vec<_> = children.into_iter().map(|entry| entry.id).collect();
        let focus = entries
            .iter()
            .position(|id| Some(TileId::Entry(*id)) == self.state.selection())
            .unwrap_or(0);
        self.list = Some(EntryList {
            title: "Entries",
            entries,
            focus,
        });
        self.invalidate_pointer_targets();
    }

    pub(super) fn group_members(&self, id: TileId) -> Option<Vec<EntryId>> {
        self.groups.get(&id).map(|group| group.members.clone())
    }

    pub(super) fn open_group_page(&mut self, target: TileId, entries: Vec<EntryId>) {
        if self.renderer.supports_group_pages() {
            self.select(target);
            self.state.open_group(target, entries);
            self.cached = None;
            self.list = None;
        } else {
            self.list = Some(EntryList {
                title: "Other items",
                entries,
                focus: 0,
            });
        }
    }

    pub(super) fn select(&mut self, id: TileId) {
        self.state.select(id);
        self.remember_group();
    }

    fn remember_group(&mut self) {
        if let Some(id @ TileId::Group(_)) = self.state.selection()
            && let Some(group) = self
                .cached
                .as_ref()
                .and_then(|(_, frame, _)| frame.layout.tiles.iter().find(|tile| tile.id == id))
        {
            self.groups.insert(id, group.clone());
        }
    }

    pub(super) fn pick(&mut self, id: TileId) {
        self.state.select(id);
        if let Some(group) = self.painted.groups.get(&id) {
            self.groups.insert(id, group.clone());
        }
    }

    pub(super) fn map(
        &mut self,
        area: Rect,
        aspect: f64,
    ) -> Result<Option<&VisibleTiles>, FrameError> {
        let pane = self.map_pane(area);
        if pane.is_empty() {
            return Ok(None);
        }
        let request = FrameRequest {
            root: self.state.root(),
            metric: self.options.metric,
            age_source: self.options.age_source,
            pane: cell_rect(pane),
            cell_aspect: aspect,
            viewport: self.state.viewport(),
            glyphs: self.options.glyphs,
        };
        let group = self.state.group();
        let group_id = group.map(|(id, _)| id);
        if self.cached_group != group_id
            || self
                .cached
                .as_ref()
                .is_none_or(|(previous, _, _)| *previous != request)
        {
            let frame = if let Some((_, members)) = group {
                self.renderer
                    .group_frame(&self.snapshot, request, members)?
            } else {
                self.renderer.frame(&self.snapshot, request)?
            };
            let visible = VisibleTiles::new(&frame.cells, request.pane);
            if self.reconcile_group
                && let Some(id @ TileId::Group(_)) = self.state.selection()
            {
                let members = self.groups.get(&id).map(|tile| tile.members.as_slice());
                let retained = frame
                    .layout
                    .tiles
                    .iter()
                    .any(|tile| tile.id == id && Some(tile.members.as_slice()) == members);
                if !retained {
                    let replacement = members
                        .into_iter()
                        .flatten()
                        .filter_map(|member| {
                            frame.layout.tiles.iter().find(|tile| {
                                tile.id == TileId::Entry(*member) || tile.members.contains(member)
                            })
                        })
                        .find(|tile| visible.rect(tile.id).is_some())
                        .or_else(|| {
                            frame
                                .layout
                                .tiles
                                .iter()
                                .find(|tile| visible.rect(tile.id).is_some())
                        });
                    if let Some(tile) = replacement {
                        self.state.select(tile.id);
                    } else {
                        self.state.clear_selection();
                    }
                }
                self.reconcile_group = false;
            }
            self.cached = Some((request, frame, visible));
            self.cached_group = group_id;
            self.remember_group();
        }
        Ok(self.cached.as_ref().map(|(_, _, visible)| visible))
    }

    pub(super) fn tree_pane(&self, area: Rect) -> Rect {
        self.regions(area).tree
    }

    pub fn draw(&mut self, frame: &mut Frame<'_>, cell_aspect: f64) -> Result<(), FrameError> {
        self.draw_in(frame, frame.area(), cell_aspect)
    }

    pub(super) fn draw_in(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        cell_aspect: f64,
    ) -> Result<(), FrameError> {
        if self.painted.area != Some(area) {
            self.invalidate_pointer_targets();
        }
        let regions = self.regions(area);
        let mut painted = Painted {
            area: Some(area),
            root: Some(self.state.root()),
            pane: regions.map,
            ..Painted::default()
        };
        let mut colors = Colors::new(self.options.theme);
        colors.base = self.style(StyleRole::Canvas, colors.base);
        colors.panel = self.style(StyleRole::Panel, colors.panel);
        colors.focus = self
            .style(StyleRole::Focus, colors.focus)
            .add_modifier(Modifier::BOLD | Modifier::REVERSED);
        let context = self.context();
        let buf = frame.buffer_mut();
        buf.set_style(area, colors.base);
        if area.is_empty() {
            self.painted = painted;
            return Ok(());
        }
        if self.list.is_none() && self.overlay.is_none() {
            self.map(area, cell_aspect)?;
        }
        if !regions.tree.is_empty() && self.list.is_none() {
            let page = TreeWidget::row_capacity(regions.tree);
            self.prepare_tree(page);
            if self.panels.focus() == Pane::Map {
                self.reveal_map_selection(page);
            }
        }
        self.update_details();
        let tree_focused = self.panels.focus() == Pane::Tree && self.list.is_none();
        let now = SystemTime::now();
        let (path, summary, mut info) = self.details(now);
        let selection = self.selection_lines();
        let selection = selection.as_ref().map_or(&[][..], |lines| lines.as_slice());
        let root = self.snapshot.root();
        let root_path = display_path(self.snapshot.display_path(root), self.options.glyphs);
        let multiple = self.roots.len() > 1;
        let root_label = if multiple {
            format!("[{} selected]", self.roots.len())
        } else {
            root_path.clone()
        };
        if area.height == 1 {
            let (root_area, active_area) = if area.width >= 12 {
                let half = area.width / 2;
                (
                    Rect::new(area.x, area.y, half, 1),
                    Rect::new(area.x + half, area.y, area.width - half, 1),
                )
            } else {
                (Rect::default(), area)
            };
            path_header(buf, root_area, "Root ", &root_label, colors.base);
            path_header(buf, active_area, "> ", &path, colors.focus);
            self.painted = painted;
            return Ok(());
        }
        path_header(buf, row(area, 0), "Root ", &root_label, colors.base);
        path_header(buf, row(area, 1), "> ", &path, colors.focus);
        let mut header_row = 2;
        if multiple && header_row < regions.header {
            let prefix = format!("{}/{} [ ]  ", self.root_index + 1, self.roots.len());
            path_header(buf, row(area, header_row), &prefix, &root_path, colors.base);
            header_row += 1;
        }
        if self.has_breadcrumbs() && header_row < regions.header {
            self.draw_breadcrumbs(buf, row(area, header_row), colors, &mut painted);
            header_row += 1;
        }
        if header_row < regions.header {
            let is_archive = self.snapshot.archive().is_some();
            let metric = self.area_metric();
            let fallback = metric != self.options.metric;
            let current = self.snapshot.entry(self.state.root()).unwrap();
            let coverage = current.coverage.as_str();
            let times = self.snapshot.times();
            let reference = format_local_timestamp(Some(times.reference_at), now)
                .map_or_else(|| "unavailable".into(), |stamp| stamp.date_time);
            let switched = if fallback { " (fallback)" } else { "" };
            let metric_label = if is_archive {
                ARCHIVE_METRIC_LABEL
            } else {
                metric_name(metric)
            };
            let wide =
                format!("Dir {coverage} | {metric_label}{switched} | Age reference {reference}");
            let status = if wide.len() <= usize::from(area.width) {
                wide
            } else {
                let caption = match (metric, fallback) {
                    (_, true) if is_archive => "Archive uncompressed (fallback)",
                    (_, false) if is_archive => "Archive uncompressed",
                    (ByteMetric::Allocated, _) => "Alloc",
                    (ByteMetric::Apparent, false) => "App",
                    (ByteMetric::Apparent, true) => "App (fallback)",
                };
                let summary = format!(
                    "Dir {coverage} | {caption} | {}",
                    self.options.age_source.short_label()
                );
                let with_reference = format!("{summary} | Ref {reference}");
                if with_reference.len() <= usize::from(area.width) {
                    with_reference
                } else {
                    summary
                }
            };
            let status = if self.indexed_page {
                format!("Child page | {status}")
            } else {
                status
            };
            text(buf, row(area, header_row), status, colors.base);
        }
        if area.height > 2 {
            let footer = self.footer(context, area.width);
            text(buf, row(area, area.height - 1), footer, colors.base);
        }
        if let Some(Overlay::Details { scroll, limit }) = &mut self.overlay {
            let current = self.snapshot.entry(self.state.root()).unwrap();
            let mut details = summary;
            details.push(String::new());
            if !selection.is_empty() {
                details.extend_from_slice(selection);
                details.push(String::new());
            }
            let times = self.snapshot.times();
            timestamp(&mut info, "Age reference", Some(times.reference_at), now);
            field(&mut info, "Scan root", root_path);
            field(&mut info, "Selected path", path);
            field(&mut info, "Directory coverage", current.coverage.as_str());
            timestamp(&mut info, "Scan finished", Some(times.finished_at), now);
            field(
                &mut info,
                "Scan-wide issues",
                self.snapshot.issues().len().to_string(),
            );
            details.extend(info.into_iter().flatten());
            let paragraph = Paragraph::new(details.join("\n"))
                .style(colors.panel)
                .wrap(Wrap { trim: false });
            *limit = u16::try_from(
                paragraph
                    .line_count(regions.body.width)
                    .saturating_sub(usize::from(regions.body.height)),
            )
            .unwrap_or(u16::MAX);
            *scroll = (*scroll).min(*limit);
            paragraph.scroll((*scroll, 0)).render(regions.body, buf);
        } else if let Some(list) = &self.list {
            draw_list(
                buf,
                regions.body,
                list,
                &self.snapshot,
                |entry| self.entry_name(entry),
                colors,
                &mut painted,
            );
        } else {
            self.draw_map(buf, &regions, colors, &mut painted);
            if let Some(tree) = self.tree.states.get(&self.state.root())
                && !regions.tree.is_empty()
            {
                let focused = self.panels.focus() == Pane::Tree;
                let marked = |id| self.tree.marked_ids.contains(&id);
                let highlighted = |_| false;
                let widget = TreeWidget {
                    state: tree,
                    snapshot: &self.snapshot,
                    glyphs: self.options.glyphs,
                    focused,
                    base: colors.panel,
                    focus: colors.focus,
                    marked: &marked,
                    highlighted: &highlighted,
                };
                for (index, row) in tree
                    .rows(&self.snapshot, TreeWidget::row_capacity(regions.tree))
                    .enumerate()
                {
                    painted.tree_rows.push((
                        Rect::new(
                            regions.tree.x,
                            regions.tree.y + 2 + index as u16,
                            regions.tree.width,
                            1,
                        ),
                        row.entry.id,
                    ));
                }
                widget.render_at(regions.tree, buf, now);
            }
            if !regions.details.is_empty() {
                buf.set_style(regions.details, colors.panel);
                let open = self
                    .state
                    .selection()
                    .filter(|id| !tree_focused && self.can_open(*id))
                    .filter(|_| selection.is_empty() || regions.details.height >= 5);
                let (details, height) = if let Some(id) = open {
                    let button = row(regions.details, 0);
                    text(buf, button, "[ Open ]", colors.focus);
                    painted.open =
                        Some((Rect::new(button.x, button.y, button.width.min(8), 1), id));
                    (row(regions.details, 1), regions.details.height - 1)
                } else {
                    (regions.details, regions.details.height)
                };
                let body = Rect::new(details.x, details.y, details.width, height);
                draw_details(buf, body, &summary, selection, &info, colors.panel);
            }
        }
        let accent = match self.options.theme {
            Theme::Dark => Color::Rgb(89, 242, 223),
            Theme::Light => Color::Rgb(0, 105, 93),
            Theme::Monochrome => Color::Reset,
        };
        self.help
            .set_key_style(self.style(StyleRole::Focus, Style::new().fg(accent)));
        let help_area = Rect::new(
            area.x,
            regions.body.y,
            area.width,
            area.bottom() - regions.body.y,
        );
        self.draw_tree_modal(regions.body, buf, colors.panel, colors.focus);
        self.help
            .draw(help_area, buf, colors.panel, &self.input, context);
        self.painted = painted;
        Ok(())
    }

    fn draw_breadcrumbs(
        &self,
        buf: &mut Buffer,
        area: Rect,
        colors: Colors,
        painted: &mut Painted,
    ) {
        let current = self.snapshot.entry(self.state.root()).unwrap();
        let mut trail = vec![current];
        while let Some(entry) = trail
            .last()
            .and_then(|entry| entry.parent)
            .and_then(|id| self.snapshot.entry(id))
        {
            trail.push(entry);
        }
        let mut x = area.x;
        let limit = (usize::from(area.width) / 4).max(1);
        let count = trail.len().min(limit);
        // In a deep path keep the scan root and the closest ancestors clickable.
        for entry in trail
            .iter()
            .rev()
            .take(1)
            .chain(trail[..count.saturating_sub(1)].iter().rev())
        {
            let name = self.entry_name(entry);
            let width =
                ((Line::from(name.as_str()).width() + 3) as u16).min(area.width / count as u16);
            let rect = Rect::new(x, area.y, width, 1);
            text(buf, rect, format!(" {name} "), colors.panel);
            if entry.id != current.id || self.state.group().is_some() {
                painted.ancestors.push((rect, entry.id));
            }
            x += width;
        }
    }

    fn draw_map(&self, buf: &mut Buffer, regions: &Regions, colors: Colors, painted: &mut Painted) {
        if regions.map.is_empty() {
            return;
        }
        let Some((_, map, visible)) = &self.cached else {
            return;
        };
        let selection = if self.panels.focus() == Pane::Tree {
            self.tree_cursor().and_then(|entry| {
                map.layout
                    .tiles
                    .iter()
                    .find(|tile| {
                        visible.rect(tile.id).is_some()
                            && super::tree::represented_by(&self.snapshot, entry, tile)
                    })
                    .map(|tile| tile.id)
            })
        } else {
            self.state.selection()
        };
        let styles: HashMap<_, _> = map
            .layout
            .tiles
            .iter()
            .map(|tile| {
                let style = if selection == Some(tile.id) {
                    self.style(StyleRole::Selection, colors.focus)
                        .add_modifier(Modifier::REVERSED)
                } else {
                    self.style(tile.style, colors.tile(tile.style))
                };
                (tile.id, style)
            })
            .collect();
        for cell in map.cells.tiles() {
            if let Some(style) = styles.get(&cell.id) {
                buf.set_style(rect(cell.rect).intersection(regions.map), *style);
            }
        }
        let marker = selection.and_then(|id| visible.first_cell(id));
        let marked: HashSet<_> = map
            .layout
            .tiles
            .iter()
            .filter_map(|tile| match tile.id {
                TileId::Entry(id) if self.tree.marked_ids.contains(&id) => {
                    visible.first_cell(tile.id)
                }
                _ => None,
            })
            .collect();
        for (y, row) in (regions.map.top()..regions.map.bottom()).zip(&map.symbols) {
            for (x, symbol) in (regions.map.left()..regions.map.right()).zip(row) {
                if marked.contains(&(x, y)) {
                    buf[(x, y)].set_symbol("*");
                } else if marker == Some((x, y)) {
                    buf[(x, y)].set_symbol(">");
                } else if !symbol.is_empty() {
                    buf[(x, y)].set_symbol(symbol);
                }
            }
        }
        if map.cells.tiles().is_empty() {
            let root = self.snapshot.entry(self.state.root()).unwrap();
            let message = if self.snapshot.children(root.id).len() == 0
                && root.coverage == Coverage::Complete
            {
                "Empty directory"
            } else {
                "No measurable tiles. e lists entries."
            };
            text(buf, row(regions.map, 0), message, colors.base);
        }
        if let Some(legend) = regions.legend {
            text(buf, legend, map.age_legend.clone(), colors.base);
        }
        painted.cells = Some(map.cells.clone());
        painted.groups = map
            .layout
            .tiles
            .iter()
            .filter(|tile| matches!(tile.id, TileId::Group(_)) && visible.rect(tile.id).is_some())
            .map(|tile| (tile.id, tile.clone()))
            .collect();
    }

    pub(super) fn can_open(&self, id: TileId) -> bool {
        match id {
            TileId::Entry(id) => self
                .snapshot
                .entry(id)
                .is_some_and(|e| e.kind == EntryKind::Directory),
            TileId::Group(_) => self.groups.contains_key(&id),
        }
    }

    fn style(&self, role: StyleRole, fallback: Style) -> Style {
        let style = self.renderer.style(role).unwrap_or(fallback);
        if self.options.theme == Theme::Monochrome {
            Style {
                underline_color: Some(Color::Reset),
                ..style.fg(Color::Reset).bg(Color::Reset)
            }
        } else {
            style
        }
    }

    fn footer(&self, context: Context, width: u16) -> String {
        let key = |action| self.input.key_label(context, action);
        let help = format!("{} Help", key(Action::ToggleHelp));
        let close = format!("{} Back", key(Action::Escape));
        if context == Context::Details {
            return format!("{close} | {help}");
        }
        if context == Context::Entries {
            return format!("{} Open | {close} | {help}", key(Action::Activate));
        }
        if context == Context::Tree {
            return format!(
                "{} Mark | {} Pane | {} Help",
                key(Action::ToggleMark),
                key(Action::FocusPrevious),
                key(Action::ToggleHelp)
            );
        }
        if self.indexed_page {
            return format!(
                "PgUp/PgDn Page | {} Open | Backspace Parent | {help}",
                key(Action::Activate)
            );
        }
        let age = format!("{} Age", key(Action::ToggleAge));
        let mark = format!("{} Mark", key(Action::ToggleMark));
        let panes = format!("{} Pane", key(Action::FocusPrevious));
        let zoom = format!("{}/{} Zoom", key(Action::ZoomIn), key(Action::ZoomOut));
        let pan =
            key(Action::Pan(Direction::Left)).replace(key(Action::Move(Direction::Left)), "Arrows");
        if width < 36 {
            let toggle = key(Action::ToggleHelp);
            return format!("{toggle} | {age} | {zoom}");
        }
        if width < 76 {
            let navigation = format!("{zoom} | {pan} Pan | {help}");
            let with_age = format!("{age} | {navigation}");
            return if with_age.len() <= usize::from(width) {
                with_age
            } else {
                navigation
            };
        }
        let aliases: String = [
            Direction::Left,
            Direction::Down,
            Direction::Up,
            Direction::Right,
        ]
        .into_iter()
        .map(|direction| self.input.vim_label(context, Action::Move(direction)))
        .collect();
        let select = if aliases.is_empty() {
            "Arrows".to_owned()
        } else {
            format!("Arrows/{aliases}")
        };
        let mut caption = format!(
            "{age} | {zoom} | {pan} Pan | {help} | {mark} | {panes} | {select} Select | {} Open",
            key(Action::Activate)
        );
        let parent = format!(" | {} Up", key(Action::Parent));
        if caption.len() + parent.len() <= usize::from(width) {
            caption.push_str(&parent);
        }
        let config = key(Action::Config);
        if !config.is_empty() {
            caption = format!(
                "{help} | {age} | {config} Config | {zoom} | {pan} Pan | {mark} | {panes} | {select} Select | {} Open",
                key(Action::Activate)
            );
        }
        let history = " | Ctrl+[/] History";
        if caption.len() + history.len() <= usize::from(width) {
            caption.push_str(history);
        }
        caption
    }

    fn label(&self, name: &OsStr) -> String {
        escape_label(name, self.options.glyphs)
    }

    fn entry_name(&self, entry: &Entry) -> String {
        let path = self.snapshot.display_path(entry);
        path.file_name().map_or_else(
            || display_path(path, self.options.glyphs),
            |name| self.label(name),
        )
    }

    fn listed_entry(&self) -> Option<EntryId> {
        self.list
            .as_ref()
            .and_then(|list| list.entries.get(list.focus).copied())
    }

    fn area_metric(&self) -> ByteMetric {
        self.cached
            .as_ref()
            .filter(|(request, _, _)| request.root == self.state.root())
            .map_or_else(
                || {
                    effective_metric(
                        self.snapshot.entry(self.state.root()).unwrap(),
                        self.options.metric,
                    )
                },
                |(_, frame, _)| frame.layout.metric,
            )
    }

    fn update_details(&mut self) {
        if self.tree_cursor().is_some() && self.list.is_none() {
            self.detail_cache = None;
            return;
        }
        let id = self
            .listed_entry()
            .or_else(|| self.tree_cursor())
            .map(TileId::Entry)
            .or(self.state.selection())
            .or(self.state.group().map(|(id, _)| id))
            .unwrap_or(TileId::Entry(self.state.root()));
        let group = self.groups.get(&id);
        let members = group.map_or(&[][..], |tile| tile.members.as_slice());
        let source = self.options.age_source;
        let metric = self.area_metric();
        if !self.detail_cache.as_ref().is_some_and(|cache| {
            cache.id == id
                && cache.members == members
                && cache.source == source
                && cache.metric == metric
        }) {
            let details = match id {
                TileId::Entry(id) => TileDetails::for_entry_with_age(&self.snapshot, id, source),
                TileId::Group(_) => {
                    group.and_then(|tile| tile.details_with_age(&self.snapshot, source))
                }
            };
            self.detail_cache = details.map(|details| DetailCache {
                id,
                members: members.to_vec(),
                source,
                metric,
                modification: None,
                entry: details.entry.map(|entry| entry.id),
                age: details.age,
                attributed: details.attributed,
                counts: details.counts,
            });
        }
        if self.overlay.is_some()
            && let Some(cache) = self.detail_cache.as_mut()
            && cache.modification.is_none()
            && let Some(entry) = cache.entry
        {
            cache.modification = ModificationBytes::for_directory(&self.snapshot, entry, metric);
        }
    }

    fn relative_path(&self, entry: &Entry) -> String {
        let relative = entry
            .path
            .strip_prefix(&self.snapshot.root().path)
            .unwrap_or(&entry.path);
        if relative.as_os_str().is_empty() {
            ".".into()
        } else {
            display_path(relative, self.options.glyphs)
        }
    }

    fn details(&self, now: SystemTime) -> (String, Vec<String>, DetailFields) {
        if let Some(id) = self.tree_cursor().filter(|_| self.list.is_none())
            && let Some(entry) = self.snapshot.entry(id)
        {
            let (summary, fields) = entry_detail_fields(entry, now);
            return (self.relative_path(entry), summary, fields);
        }
        let listed = self.listed_entry();
        let selection = listed
            .map(TileId::Entry)
            .or(self.state.selection())
            .or(self.state.group().map(|(id, _)| id));
        let evidence = self.detail_cache.as_ref();
        if let Some(TileId::Group(id)) = selection
            && let Some(group) = evidence
            && let Some(parent) = self.snapshot.entry(id.parent)
        {
            let relative = self.relative_path(parent);
            let mut path = format!("Other items ({})", group.members.len());
            if relative != "." {
                path = format!("{relative} / {path}");
            }
            let summary = vec![
                format!("Alloc: {}", bytes(group.attributed.allocated)),
                format!("App: {}", bytes(group.attributed.apparent)),
                format!("Members: {}", group.members.len()),
                format!("Files: {}", group.counts.files),
                format!("Dirs: {}", group.counts.directories),
            ];
            let mut info = Vec::new();
            append_age(&mut info, group.age, self.options.age_source, true, now);
            return (path, summary, info);
        }
        let entry = match selection {
            Some(TileId::Entry(id)) => self.snapshot.entry(id),
            _ => None,
        }
        .unwrap_or_else(|| self.snapshot.entry(self.state.root()).unwrap());
        let summary = vec![
            format!("Alloc: {}", bytes(entry.subtree_bytes.allocated)),
            format!("App: {}", bytes(entry.subtree_bytes.apparent)),
            format!("Files: {}", entry.descendants.files),
            format!("Dirs: {}", entry.descendants.directories),
            format!("Coverage: {}", entry.coverage.as_str()),
        ];
        let mut info = Vec::new();
        if self.overlay.is_some()
            && let Some(breakdown) = self
                .detail_cache
                .as_ref()
                .and_then(|cache| cache.modification)
        {
            append_modification_bytes(&mut info, breakdown, self.snapshot.archive().is_some());
        }
        if let Some(details) = evidence {
            append_age(
                &mut info,
                details.age,
                self.options.age_source,
                entry.kind == EntryKind::Directory,
                now,
            );
        }
        let birth_label = if entry.kind == EntryKind::Directory {
            "Directory birth time"
        } else {
            "Birth time"
        };
        timestamp(&mut info, "Modified", entry.modified_at, now);
        timestamp(&mut info, birth_label, entry.created_at, now);
        timestamp(&mut info, "Observed", entry.observed_at, now);
        if entry.observed_bytes != entry.subtree_bytes {
            field(
                &mut info,
                "Direct apparent",
                bytes(entry.observed_bytes.apparent),
            );
            field(
                &mut info,
                "Direct allocated",
                bytes(entry.observed_bytes.allocated),
            );
        }
        if let Some(archive) = self.snapshot.archive() {
            if entry.id == self.snapshot.root().id {
                field(
                    &mut info,
                    "Container file length",
                    size(archive.container_bytes().into()),
                );
            } else if let Some(length) = archive.compressed_bytes(entry.id) {
                field(&mut info, "Packed ZIP length", size(length.into()));
            }
        }
        if selection.is_some()
            && listed.is_none()
            && !self.cached.as_ref().is_some_and(|(request, _, visible)| {
                request.root == self.state.root()
                    && selection.is_some_and(|id| visible.rect(id).is_some())
            })
        {
            info.push(vec!["Selection outside visible map".into()]);
        }
        (self.relative_path(entry), summary, info)
    }
}

struct Regions {
    header: u16,
    body: Rect,
    tree: Rect,
    map: Rect,
    details: Rect,
    legend: Option<Rect>,
}

impl Regions {
    fn new(area: Rect, panels: Panels, breadcrumbs: bool, multiple: bool) -> Self {
        let header = (3 + u16::from(breadcrumbs) + u16::from(multiple))
            .max(
                if panels.visible(Pane::Tree) || panels.visible(Pane::Types) {
                    4
                } else {
                    0
                },
            )
            .min(area.height.saturating_sub(1).max(2))
            .min(area.height);
        let height = area.height.saturating_sub(header + 1);
        let body = Rect::new(area.x, area.y + header, area.width, height);
        let layout = panels.layout(body);
        let lower = layout.map;
        let side_details = lower.width >= 78 && lower.height >= if lower == body { 8 } else { 4 };
        let (mut map, details) = if side_details {
            let details_width = (area.width / 3).clamp(36, 42);
            let width = lower.width - details_width - 1;
            (
                Rect::new(lower.x, lower.y, width, lower.height),
                Rect::new(lower.x + width + 1, lower.y, details_width, lower.height),
            )
        } else if lower != body && lower.height > 0 {
            let details_height = match lower.height {
                0..=3 => 0,
                4..=8 => 1,
                _ => 3,
            };
            let map_height = lower.height - details_height;
            (
                Rect::new(lower.x, lower.y, lower.width, map_height),
                Rect::new(lower.x, lower.y + map_height, lower.width, details_height),
            )
        } else if area.width >= 16 && height >= 5 {
            let details_height = if height >= 9 { 4 } else { 3 };
            let map_height = height - details_height;
            (
                Rect::new(body.x, body.y, body.width, map_height),
                Rect::new(body.x, body.y + map_height, body.width, details_height),
            )
        } else {
            (Rect::default(), body)
        };
        let legend = (map.width >= 39 && map.height >= 4).then(|| row(map, map.height - 1));
        if legend.is_some() {
            map.height -= 1;
        }
        Self {
            header,
            body,
            tree: layout.tree,
            map,
            details,
            legend,
        }
    }
}

#[derive(Clone, Copy)]
struct Colors {
    base: Style,
    panel: Style,
    focus: Style,
    theme: Theme,
}

impl Colors {
    fn new(theme: Theme) -> Self {
        let (foreground, canvas, panel) = match theme {
            Theme::Dark => (
                Color::Rgb(237, 243, 255),
                Color::Rgb(13, 20, 32),
                Color::Rgb(24, 35, 53),
            ),
            Theme::Light => (
                Color::Rgb(19, 36, 61),
                Color::Rgb(247, 249, 253),
                Color::Rgb(231, 238, 248),
            ),
            Theme::Monochrome => (Color::Reset, Color::Reset, Color::Reset),
        };
        let base = Style::new().fg(foreground).bg(canvas);
        Self {
            base,
            panel: base.bg(panel),
            focus: base.add_modifier(Modifier::BOLD | Modifier::REVERSED),
            theme,
        }
    }

    fn tile(self, role: StyleRole) -> Style {
        match (self.theme, role) {
            (Theme::Monochrome, _) => self.panel,
            (theme, StyleRole::SiblingGroup(id)) => {
                const DARK: [(u8, u8, u8); 5] = [
                    (99, 205, 193),
                    (132, 182, 240),
                    (186, 160, 241),
                    (201, 223, 120),
                    (238, 192, 138),
                ];
                const LIGHT: [(u8, u8, u8); 5] = [
                    (0, 115, 104),
                    (32, 91, 155),
                    (104, 69, 159),
                    (83, 106, 12),
                    (132, 80, 28),
                ];
                let swatches = if theme == Theme::Dark { DARK } else { LIGHT };
                let (r, g, b) = swatches[(id.0 % swatches.len() as u64) as usize];
                self.panel.fg(Color::Rgb(r, g, b))
            }
            _ => self.panel,
        }
    }
}

fn draw_list(
    buf: &mut Buffer,
    area: Rect,
    list: &EntryList,
    snapshot: &Snapshot,
    name: impl Fn(&Entry) -> String,
    colors: Colors,
    painted: &mut Painted,
) {
    text(
        buf,
        row(area, 0),
        format!("{} ({})", list.title, list.entries.len()),
        colors.panel,
    );
    let rows = usize::from(area.height.saturating_sub(1));
    let offset = list.focus.saturating_sub(rows.saturating_sub(1));
    for (index, id) in list.entries.iter().enumerate().skip(offset).take(rows) {
        let entry = snapshot.entry(*id).unwrap();
        let rect = row(area, (index - offset + 1) as u16);
        let active = index == list.focus;
        let prefix = if active { ">" } else { " " };
        let open = if entry.kind == EntryKind::Directory {
            " [Open]"
        } else {
            ""
        };
        text(
            buf,
            rect,
            format!("{prefix} {}{open}", name(entry)),
            if active { colors.focus } else { colors.panel },
        );
        painted.rows.push((rect, *id));
        if active && entry.kind == EntryKind::Directory && rect.width >= 8 {
            let button = Rect::new(rect.right() - 8, rect.y, 8, 1);
            blank(buf, button, colors.focus);
            text(buf, button, "[ Open ]", colors.focus);
            painted.open = Some((button, TileId::Entry(*id)));
        }
    }
}

fn display_path(path: &Path, glyphs: super::Glyphs) -> String {
    let mut output = String::new();
    let mut after_name = false;
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => {
                #[cfg(windows)]
                {
                    use std::path::Prefix;
                    let safe = |part| escape_label(part, glyphs);
                    output = match prefix.kind() {
                        Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => {
                            format!("{}:", char::from(drive))
                        }
                        Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => {
                            format!(r"\\{}\{}", safe(server), safe(share))
                        }
                        Prefix::DeviceNS(device) => format!(r"\\.\{}", safe(device)),
                        Prefix::Verbatim(device) => format!(r"\\?\{}", safe(device)),
                    };
                }
                #[cfg(not(windows))]
                let _ = prefix;
            }
            Component::RootDir => {
                output.push(std::path::MAIN_SEPARATOR);
                after_name = false;
            }
            name => {
                if after_name {
                    output.push(std::path::MAIN_SEPARATOR);
                }
                output.push_str(&escape_label(name.as_os_str(), glyphs));
                after_name = true;
            }
        }
    }
    output
}

fn field(info: &mut DetailFields, label: &str, value: impl Into<String>) {
    info.push(vec![format!("{label}:"), value.into()]);
}

fn timestamp(info: &mut DetailFields, label: &str, value: Option<SystemTime>, now: SystemTime) {
    if let Some(stamp) = format_local_timestamp(value, now) {
        info.push(vec![
            format!("{label}:"),
            stamp.date_time,
            stamp.relative_age,
        ]);
    } else {
        field(info, label, "unavailable");
    }
}

fn draw_details(
    buf: &mut Buffer,
    area: Rect,
    summary: &[String],
    selection: &[String],
    info: &[Vec<String>],
    style: Style,
) {
    let height = usize::from(area.height);
    let width = usize::from(area.width);
    let compact = !selection.is_empty() && height <= summary.len() + selection.len() + 2;
    let mut lines: Vec<&str> = if compact {
        selection.iter().map(String::as_str).collect()
    } else {
        summary.iter().map(String::as_str).collect()
    };
    if !selection.is_empty() && !compact {
        lines.push("");
        lines.extend(selection.iter().map(String::as_str));
    }
    let info_len = 1 + info.iter().map(Vec::len).sum::<usize>();
    let overflow = lines.len() + info_len > height
        || lines
            .iter()
            .copied()
            .chain(info.iter().flatten().map(String::as_str))
            .any(|line| Line::from(line).width() > width);
    let show_hint = overflow && height > 1 && (!compact || height > selection.len());
    let shown = height - usize::from(show_hint);
    if let Some(first) = info.first()
        && lines.len() + 1 + first.len() <= shown
    {
        lines.push("");
        for group in info {
            if lines.len() + group.len() > shown {
                break;
            }
            lines.extend(group.iter().map(String::as_str));
        }
    }
    for (index, line) in lines.into_iter().take(shown).enumerate() {
        let target = row(area, index as u16);
        let style = if line == "Selection" {
            style.add_modifier(Modifier::BOLD)
        } else {
            style
        };
        if Line::from(line).width() > width {
            let clipped = Rect::new(target.x, target.y, target.width.saturating_sub(3), 1);
            text(buf, clipped, line.to_owned(), style);
            if target.width >= 3 {
                text(
                    buf,
                    Rect::new(target.right() - 3, target.y, 3, 1),
                    "...",
                    style,
                );
            }
        } else {
            text(buf, target, line.to_owned(), style);
        }
    }
    if show_hint {
        text(buf, row(area, area.height - 1), "d  Full details", style);
    }
}

fn append_age(
    info: &mut DetailFields,
    evidence: AgeEvidence,
    source: AgeSource,
    aggregate: bool,
    now: SystemTime,
) {
    if aggregate {
        timestamp(info, source.subtree_label(), evidence.age.timestamp, now);
        if evidence.age.coverage != Coverage::Complete {
            field(info, "Age coverage", evidence.age.coverage.as_str());
        }
    }
    let label = match source {
        AgeSource::Modification => "mtime",
        AgeSource::Birth => "birth time",
    };
    let reasons = [
        (evidence.missing_timestamp, format!("missing {label}")),
        (
            evidence.future_timestamp,
            format!("{label} after age reference"),
        ),
        (evidence.incomplete_scan, "incomplete scan".into()),
    ];
    let reasons = reasons
        .into_iter()
        .filter_map(|(present, caption)| present.then_some(caption))
        .collect::<Vec<_>>();
    if !reasons.is_empty() {
        field(info, "Age evidence", reasons.join(", "));
    }
}

fn append_modification_bytes(info: &mut DetailFields, breakdown: ModificationBytes, archive: bool) {
    let metric = if archive && breakdown.metric == ByteMetric::Apparent {
        "uncompressed"
    } else {
        match breakdown.metric {
            ByteMetric::Apparent => "apparent",
            ByteMetric::Allocated => "allocated",
        }
    };
    let mut section = vec![format!("Mtime by bytes ({metric})")];
    if breakdown.total != Bytes::Unknown {
        section.extend([
            format!("<24h {}", size(breakdown.recent.into())),
            format!("24h-30d {}", size(breakdown.middle.into())),
            format!(">30d {}", size(breakdown.old.into())),
            format!("Unknown mtime {}", size(breakdown.unknown_mtime.into())),
            format!("Overhead / non-file {}", size(breakdown.other.into())),
        ]);
        if breakdown.unattributed > 0 {
            section.push(format!(
                "Unattributed {}",
                size(breakdown.unattributed.into())
            ));
        }
    }
    section.push(format!(
        "Total {} ({})",
        match breakdown.total {
            Bytes::Known(value) | Bytes::Partial(value) => size(value.into()),
            Bytes::Unknown => "unavailable".into(),
        },
        breakdown.coverage.as_str()
    ));
    if breakdown.files_with_incomplete_sizes > 0 {
        section.push(format!(
            "Files with incomplete sizes {}",
            breakdown.files_with_incomplete_sizes,
        ));
    }
    info.push(section);
}

fn metric_name(metric: ByteMetric) -> &'static str {
    match metric {
        ByteMetric::Apparent => "Apparent bytes",
        ByteMetric::Allocated => "Allocated bytes",
    }
}

fn row(area: Rect, offset: u16) -> Rect {
    Rect::new(
        area.x,
        area.y.saturating_add(offset),
        area.width,
        u16::from(offset < area.height),
    )
}

pub(super) fn cell_rect(area: Rect) -> CellRect {
    CellRect {
        left: area.left(),
        top: area.top(),
        right: area.right(),
        bottom: area.bottom(),
    }
}

fn rect(area: CellRect) -> Rect {
    Rect::new(
        area.left,
        area.top,
        area.right - area.left,
        area.bottom - area.top,
    )
}

fn blank(buf: &mut Buffer, area: Rect, style: Style) {
    for x in area.left()..area.right() {
        buf[(x, area.y)].reset();
        buf[(x, area.y)].set_style(style);
    }
}

fn text(buf: &mut Buffer, area: Rect, value: impl Into<Line<'static>>, style: Style) {
    value.into().style(style).render(area, buf);
}

pub(super) fn path_header(buf: &mut Buffer, area: Rect, prefix: &str, path: &str, style: Style) {
    if area.is_empty() {
        return;
    }
    let label = Line::from(path);
    if prefix.len() + label.width() <= usize::from(area.width) {
        Line::from(vec![Span::raw(prefix), Span::raw(path)])
            .style(style)
            .render(area, buf);
        return;
    }
    let prefix = format!("{prefix}...");
    text(buf, area, prefix.clone(), style);
    let width = area.width.saturating_sub(prefix.len() as u16);
    if width != 0 {
        label
            .right_aligned()
            .style(style)
            .render(Rect::new(area.right() - width, area.y, width, 1), buf);
    }
}

#[cfg(test)]
mod region_tests {
    use super::*;

    #[test]
    fn wide_tree_preserves_map_and_right_details_under_the_upper_row() {
        let mut panels = Panels::default();
        let area = Rect::new(0, 0, 120, 40);
        let hidden = Regions::new(area, panels, false, false);
        panels.toggle(Pane::Tree);
        let tree_only = Regions::new(area, panels, false, false);
        assert_eq!(tree_only.tree.width, area.width);
        assert_eq!(tree_only.map.width, hidden.map.width);
        assert_eq!(tree_only.tree.bottom(), tree_only.map.top());
        assert!(hidden.map.height > tree_only.map.height);
        assert!(tree_only.details.left() > tree_only.map.right());
        assert_eq!(tree_only.details.top(), tree_only.map.top());
        assert_eq!(tree_only.details.right(), area.right());
        panels.toggle(Pane::Types);
        let both = Regions::new(area, panels, false, false);
        assert!(both.tree.width < area.width);
        assert_eq!(both.map, tree_only.map);
        assert_eq!(both.details, tree_only.details);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::map::Glyphs;

    #[test]
    fn details_render_local_times_and_ages_at_wide_and_narrow_widths() {
        use std::time::{Duration, UNIX_EPOCH};

        let now = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let modified = now - Duration::from_secs(5 * 3600);
        let created = now + Duration::from_secs(2 * 3600);
        let local = |time| {
            chrono::DateTime::<chrono::Local>::from(time)
                .format("%Y-%m-%d %H:%M:%S")
                .to_string()
        };
        let mut fields = Vec::new();
        timestamp(&mut fields, "Modified", Some(modified), now);
        timestamp(&mut fields, "Created", Some(created), now);
        timestamp(&mut fields, "Observed", None, now);
        for (width, height) in [(38, 14), (24, 10)] {
            let area = Rect::new(0, 0, width, height);
            let mut buf = Buffer::empty(area);
            draw_details(
                &mut buf,
                area,
                &["Alloc: 418.8 MiB".into(), "Coverage: complete".into()],
                &[],
                &fields,
                Style::default(),
            );
            let line = |y| (0..width).map(|x| buf[(x, y)].symbol()).collect::<String>();
            for (y, expected) in [
                (0, "Alloc: 418.8 MiB".into()),
                (1, "Coverage: complete".into()),
                (2, String::new()),
                (3, "Modified:".into()),
                (4, local(modified)),
                (5, "5 hours ago".into()),
                (6, "Created:".into()),
                (7, local(created)),
                (8, "in 2 hours".into()),
            ] {
                assert_eq!(line(y).trim_end(), expected);
            }
            if height == 10 {
                assert_eq!(line(9).trim_end(), "d  Full details");
            } else {
                assert_eq!(line(9).trim_end(), "Observed:");
                assert_eq!(line(10).trim_end(), "unavailable");
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_path_display_keeps_drive_and_unc_separators() {
        for (path, expected) in [
            (
                r"\\?\C:\Studio library\Design guide.pdf",
                r"C:\Studio library\Design guide.pdf",
            ),
            (
                r"C:\Studio library\Design guide.pdf",
                r"C:\Studio library\Design guide.pdf",
            ),
            (
                r"\\?\UNC\server\share\folder\file",
                r"\\server\share\folder\file",
            ),
            (r"\\server\share\folder\file", r"\\server\share\folder\file"),
            (r"\\?\Volume{abc}\folder", r"\\?\Volume{abc}\folder"),
            (r"docs\file", r"docs\file"),
        ] {
            assert_eq!(display_path(Path::new(path), Glyphs::Utf8), expected);
        }
        assert_eq!(
            display_path(Path::new("C:\\temp\\x\u{1b}"), Glyphs::Utf8),
            r"C:\temp\x\x1b"
        );
    }

    #[cfg(unix)]
    #[test]
    fn unix_path_display_escapes_backslashes_in_filenames() {
        assert_eq!(
            display_path(Path::new("/root/sub\\name\u{1b}"), Glyphs::Utf8),
            r"/root/sub\\name\x1b"
        );
    }
}
