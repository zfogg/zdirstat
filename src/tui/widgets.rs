use std::{
    collections::{HashMap, HashSet},
    ffi::OsStr,
    ops::Deref,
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
    selection::SelectionSummary,
    tree::{TreeWidget, append_timestamp, entry_details},
    tree_host::TreeHost,
    types::{TypePaint, TypePanel},
};
use crate::{
    cleanup::CleanupSelection,
    file_type::{FileTypeIndex, SuffixRules},
    index::Revision,
    map::{
        AgeEvidence, AgeSource, CellRect, ModificationBytes, StyleRole, TerminalFrame, Tile,
        TileDetails, TileId, effective_metric, escape_label,
    },
    snapshot::{
        ARCHIVE_METRIC_LABEL, ByteMetric, ByteSizes, Bytes, Counts, Coverage, Entry, EntryId,
        EntryKind, Snapshot,
    },
    tui::{MapState, VisibleTiles},
    util::format::{ByteUnits, format_byte_measure, format_local_timestamp, format_pretty_bytes},
};

struct Details {
    summary: Vec<String>,
    fields: Vec<String>,
}

impl Details {
    fn lines(self) -> Vec<String> {
        let Self {
            mut summary,
            fields,
        } = self;
        if !fields.is_empty() {
            summary.push(String::new());
            summary.extend(fields);
        }
        summary
    }
}

pub struct MapApp<'a, R> {
    pub(super) snapshot: MapSnapshot<'a>,
    pub(super) state: MapState,
    pub(super) options: Options,
    renderer: R,
    cached: Option<(FrameRequest, MapFrame, VisibleTiles)>,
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
    pub(super) types: Option<TypePanel>,
    pub(super) revision: Option<Revision>,
    types_dirty: bool,
    pub(super) flags: HashSet<EntryId>,
    pub(super) flags_dirty: bool,
    selection_summary: Option<SelectionSummary>,
}

pub(super) struct RootHistory {
    state: MapState,
    snapshot: Arc<Snapshot>,
    tree: TreeHost,
}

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

struct DetailCache {
    id: TileId,
    members: Vec<EntryId>,
    entry: Option<EntryId>,
    age: AgeEvidence,
    attributed: ByteSizes,
    counts: Counts,
    largest_child: Option<EntryId>,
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
    pub types: Rect,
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
    pub fn new(snapshot: &'a Snapshot, options: Options, renderer: R) -> Self {
        Self::new_snapshot(MapSnapshot::Borrowed(snapshot), options, renderer)
    }

    pub(super) fn shared(snapshot: Arc<Snapshot>, options: Options, renderer: R) -> Self {
        Self::new_snapshot(MapSnapshot::Shared(snapshot), options, renderer)
    }

    fn new_snapshot(snapshot: MapSnapshot<'a>, options: Options, renderer: R) -> Self {
        Self {
            state: MapState::new(&snapshot),
            snapshot,
            options,
            renderer,
            cached: None,
            groups: HashMap::new(),
            detail_cache: None,
            reconcile_group: false,
            painted: Painted::default(),
            list: None,
            overlay: None,
            input: Input::default(),
            help: ShortcutHelp::default(),
            drag: None,
            panels: Panels::default(),
            tree: TreeHost::default(),
            types: None,
            revision: None,
            types_dirty: true,
            flags: HashSet::new(),
            flags_dirty: true,
            selection_summary: None,
        }
    }

    pub(super) fn replace_snapshot(&mut self, snapshot: Arc<Snapshot>) {
        if matches!(&self.snapshot, MapSnapshot::Shared(current) if Arc::ptr_eq(current, &snapshot))
        {
            return;
        }
        let listed = self.listed_entry();
        let old_root = self.state.root();
        self.state.reconcile(&self.snapshot, &snapshot);
        self.tree.reconcile(&self.snapshot, &snapshot);
        self.snapshot = MapSnapshot::Shared(snapshot);
        self.cached = None;
        self.detail_cache = None;
        self.reconcile_group = matches!(self.state.selection(), Some(TileId::Group(_)));
        self.types_dirty = true;
        self.flags_dirty = true;
        self.reconcile_pointer(old_root != self.state.root());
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

    pub(super) fn switch_root(
        &mut self,
        snapshot: Arc<Snapshot>,
        history: Option<RootHistory>,
    ) -> Option<(std::path::PathBuf, RootHistory)> {
        let (state, tree) = if let Some(mut history) = history {
            if !Arc::ptr_eq(&history.snapshot, &snapshot) {
                history.state.reconcile(&history.snapshot, &snapshot);
                history.tree.reconcile(&history.snapshot, &snapshot);
            }
            (history.state, history.tree)
        } else {
            (MapState::new(&snapshot), TreeHost::default())
        };
        let old_state = std::mem::replace(&mut self.state, state);
        let tree = std::mem::replace(&mut self.tree, tree);
        let old_snapshot = std::mem::replace(&mut self.snapshot, MapSnapshot::Shared(snapshot));
        self.cached = None;
        self.detail_cache = None;
        self.groups.clear();
        self.types_dirty = true;
        self.flags_dirty = true;
        self.list = None;
        self.overlay = None;
        self.reconcile_group = true;
        self.reset_input();
        match old_snapshot {
            MapSnapshot::Shared(snapshot) => Some((
                snapshot.root().path.clone(),
                RootHistory {
                    state: old_state,
                    snapshot,
                    tree,
                },
            )),
            MapSnapshot::Borrowed(_) => None,
        }
    }

    pub fn state(&self) -> &MapState {
        &self.state
    }

    /// Return the concrete entry under the cursor of the active pane or list.
    pub fn active_entry(&self) -> Option<&Entry> {
        let id = if self.list.is_some() {
            self.listed_entry()
        } else {
            match (self.panels.focus(), self.state.selection()) {
                (Pane::Tree, _) => self.tree_cursor(),
                (Pane::Map, Some(TileId::Entry(id))) => Some(id),
                _ => None,
            }
        }?;
        self.snapshot.entry(id)
    }

    pub(super) fn sync_selection(&mut self, selection: &CleanupSelection) {
        self.flags = super::cleanup::flagged_ids(selection, &self.snapshot);
        super::tree::record_mark_state(
            self.flags.len(),
            selection
                .filesystem()
                .len()
                .saturating_sub(self.flags.len()),
        );
        self.selection_summary = SelectionSummary::new(&self.snapshot, selection, &self.flags);
        self.flags_dirty = false;
    }

    pub(super) fn prepare_types(&mut self) {
        let root = self.state.browse_root();
        if !self.types_dirty
            && let Some(types) = &mut self.types
            && types.index().scope().root == root
        {
            types.set_revision(self.revision);
            return;
        }
        let Some(index) =
            FileTypeIndex::from_snapshot(&self.snapshot, root, self.revision, SuffixRules)
        else {
            return;
        };
        let metric = effective_metric(self.snapshot.entry(root).unwrap(), self.options.metric);
        if let Some(panel) = &mut self.types {
            panel.replace_index(index, metric);
        } else {
            self.types = Some(TypePanel::new(index, metric));
        }
        self.types_dirty = false;
    }

    pub(super) fn shared_snapshot(&self) -> Arc<Snapshot> {
        match &self.snapshot {
            MapSnapshot::Borrowed(snapshot) => Arc::new((*snapshot).clone()),
            MapSnapshot::Shared(snapshot) => Arc::clone(snapshot),
        }
    }

    pub(super) fn type_pane(&self, area: Rect) -> Rect {
        Regions::new(area, self.panels).types
    }

    pub(super) fn jump(&mut self, id: EntryId) {
        self.state.jump(&self.snapshot, id);
        self.list = None;
        self.reset_input();
    }

    pub(super) fn show_entries(&mut self) {
        let mut children: Vec<_> = self.snapshot.children(self.state.root()).collect();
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
        if self
            .cached
            .as_ref()
            .is_none_or(|(previous, _, _)| *previous != request)
        {
            let frame = self.renderer.frame(&self.snapshot, request)?;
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
            self.remember_group();
        }
        Ok(self.cached.as_ref().map(|(_, _, visible)| visible))
    }

    pub(super) fn map_pane(&self, area: Rect) -> Rect {
        Regions::new(area, self.panels).map
    }

    pub(super) fn tree_pane(&self, area: Rect) -> Rect {
        Regions::new(area, self.panels).tree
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
        self.draw_at(frame, area, cell_aspect, SystemTime::now())
    }

    fn draw_at(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        cell_aspect: f64,
        reference: SystemTime,
    ) -> Result<(), FrameError> {
        if self.painted.area != Some(area) {
            self.invalidate_pointer_targets();
        }
        let regions = Regions::new(area, self.panels);
        let mut painted = Painted {
            area: Some(area),
            root: Some(self.state.root()),
            pane: regions.map,
            types: regions.types,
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
        if !regions.types.is_empty() && self.list.is_none() {
            self.prepare_types();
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
        let (path, info) = self.details(reference);
        let summary = if self.input.workspace_available() {
            self.selection_summary
        } else {
            let selection = self.tree.selection();
            let resolved: HashSet<_> = self.tree.marked_ids.iter().copied().collect();
            SelectionSummary::new(&self.snapshot, selection, &resolved)
        };
        let selected = if self
            .active_entry()
            .is_some_and(|entry| self.flags.contains(&entry.id))
        {
            "> * "
        } else {
            "> "
        };
        let root = self.snapshot.entry(self.state.browse_root()).unwrap();
        let root_path = self.label(self.snapshot.display_path(root).as_os_str());
        if area.height == 1 {
            let (root_area, active_area) = if area.width >= 12 && root_path != path {
                let half = area.width / 2;
                (
                    Rect::new(area.x, area.y, half, 1),
                    Rect::new(area.x + half, area.y, area.width - half, 1),
                )
            } else {
                (Rect::default(), area)
            };
            path_header(buf, root_area, "", &root_path, colors.base);
            path_header(buf, active_area, selected, &path, colors.focus);
            self.painted = painted;
            return Ok(());
        }
        path_header(buf, row(area, 0), "Root ", &root_path, colors.base);
        path_header(buf, row(area, 1), selected, &path, colors.focus);
        if area.height >= 4 {
            self.draw_breadcrumbs(buf, row(area, 2), colors, &mut painted);
        }
        if area.height >= 5 {
            let is_archive = self.snapshot.archive().is_some();
            let metric = self.area_metric();
            let fallback = metric != self.options.metric;
            let current = self.snapshot.entry(self.state.root()).unwrap();
            let coverage = current.coverage.as_str();
            let times = self.snapshot.times();
            let reference = local_date(Some(times.reference_at), reference);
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
            text(buf, row(area, 3), status, colors.base);
        }
        if area.height > 2 {
            let footer = self.footer(context, area.width);
            text(buf, row(area, area.height - 1), footer, colors.base);
        }
        if let Some(Overlay::Details { scroll, limit }) = &mut self.overlay {
            let current = self.snapshot.entry(self.state.root()).unwrap();
            let mut details = info.lines();
            if Line::from(path.as_str()).width() + 2 > usize::from(area.width) {
                field(&mut details, "Path", path);
            }
            field(
                &mut details,
                "Directory coverage",
                current.coverage.as_str(),
            );
            let times = self.snapshot.times();
            timestamp(
                &mut details,
                "Age reference",
                Some(times.reference_at),
                reference,
            );
            timestamp(
                &mut details,
                "Scan finished",
                Some(times.finished_at),
                reference,
            );
            field(
                &mut details,
                "Scan-wide issues",
                self.snapshot.issues().len(),
            );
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
                |entry| {
                    let name = self.entry_name(entry);
                    if self.flags.contains(&entry.id) {
                        format!("* {name}")
                    } else {
                        name
                    }
                },
                colors,
                &mut painted,
            );
        } else {
            self.draw_map(buf, &regions, colors, &mut painted);
            if let Some(tree) = self.tree.states.get(&self.state.browse_root())
                && !regions.tree.is_empty()
            {
                let focused = self.panels.focus() == Pane::Tree;
                let marked = |id| self.tree.marked_ids.contains(&id) || self.flags.contains(&id);
                let highlighted = |id| {
                    self.panels.focus() == Pane::Types
                        && self
                            .types
                            .as_ref()
                            .is_some_and(|types| types.highlighted(id))
                };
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
                widget.render_at(regions.tree, buf, reference);
            }
            if !regions.details.is_empty() {
                buf.set_style(regions.details, colors.panel);
                let open = self
                    .state
                    .selection()
                    .filter(|id| self.panels.focus() != Pane::Tree && self.can_open(*id));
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
                let height = if let Some(summary) = summary {
                    Self::draw_selection(
                        buf,
                        body,
                        regions.body,
                        summary,
                        self.area_metric(),
                        colors,
                    )
                } else {
                    body.height
                };
                Paragraph::new(info.lines().join("\n"))
                    .style(colors.panel)
                    .wrap(Wrap { trim: false })
                    .render(Rect { height, ..body }, buf);
            } else if let Some(summary) = summary
                && area.height >= 5
            {
                // Leave the map cells and pointer regions intact when narrow
                // upper panels consume the space available for map details.
                text(
                    buf,
                    row(area, 3),
                    summary.compact(self.area_metric()),
                    colors.panel,
                );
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
        if self.list.is_none()
            && self.overlay.is_none()
            && let Some(panel) = &mut self.types
        {
            panel.draw(
                frame,
                regions.types,
                TypePaint {
                    focused: self.panels.focus() == Pane::Types,
                    glyphs: self.options.glyphs,
                    nerd_font: false,
                    panel: colors.panel,
                    focus: colors.focus,
                },
            );
        }
        let buf = frame.buffer_mut();
        self.draw_tree_modal(regions.body, buf, colors.panel, colors.focus);
        self.help
            .draw(help_area, buf, colors.panel, &self.input, context);
        self.painted = painted;
        Ok(())
    }

    fn draw_selection(
        buf: &mut Buffer,
        details: Rect,
        body: Rect,
        summary: SelectionSummary,
        metric: ByteMetric,
        colors: Colors,
    ) -> u16 {
        if details.height == 0 {
            return 0;
        }
        if details.x > body.x && details.height >= 5 {
            let unresolved = summary.unresolved();
            let offset = details.height - 3 - u16::from(unresolved.is_some());
            text(
                buf,
                row(details, offset),
                "Selection",
                colors.panel.add_modifier(Modifier::BOLD),
            );
            text(
                buf,
                row(details, offset + 1),
                summary.counts(),
                colors.panel,
            );
            text(
                buf,
                row(details, offset + 2),
                summary.size(metric, false),
                colors.panel,
            );
            if let Some(unresolved) = unresolved {
                text(buf, row(details, offset + 3), unresolved, colors.panel);
            }
            offset
        } else {
            let offset = details.height - 1;
            text(
                buf,
                row(details, offset),
                summary.compact(metric),
                colors.panel,
            );
            offset
        }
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
            .filter(|entry| entry.id != self.state.browse_root())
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
            if entry.id != current.id {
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
                let type_match = self.panels.focus() == Pane::Types
                    && self.types.as_ref().is_some_and(|types| match tile.id {
                        TileId::Entry(id) => types.highlighted(id),
                        TileId::Group(_) => tile.members.iter().any(|id| types.highlighted(*id)),
                    });
                let style = if selection == Some(tile.id) || type_match {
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
        let marks = self
            .flags
            .iter()
            .chain(&self.tree.marked_ids)
            .filter_map(|id| visible.first_cell(TileId::Entry(*id)))
            .collect::<HashSet<_>>();
        for (y, row) in (regions.map.top()..regions.map.bottom()).zip(&map.symbols) {
            for (x, symbol) in (regions.map.left()..regions.map.right()).zip(row) {
                if marks.contains(&(x, y)) {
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
        if context == Context::Types {
            let controls = format!(
                "{} Mark | {} Review | {} Search | {help}",
                key(Action::ToggleMark),
                key(Action::ReviewCleanup),
                key(Action::Filter)
            );
            let pane = key(Action::FocusPrevious);
            let with_pane = format!("{pane} Pane | {controls}");
            return if with_pane.len() <= usize::from(width) {
                with_pane
            } else {
                controls
            };
        }
        if context == Context::Tree {
            return format!(
                "{} Mark | {} Pane | {} Help",
                key(Action::ToggleMark),
                key(Action::FocusPrevious),
                key(Action::ToggleHelp)
            );
        }
        let age = format!("{} Age", key(Action::ToggleAge));
        let mark = format!("{} Mark", key(Action::ToggleMark));
        let panes = format!("{} Pane", key(Action::FocusPrevious));
        let zoom = format!("{}/{} Zoom", key(Action::ZoomIn), key(Action::ZoomOut));
        let pan =
            key(Action::Pan(Direction::Left)).replace(key(Action::Move(Direction::Left)), "Arrows");
        let search = key(Action::OpenSearch);
        if !search.is_empty() {
            let navigation = format!("{zoom} | {pan} Pan | {help}");
            let mut footer = navigation;
            for control in [
                &mark,
                &panes,
                &format!("{search} Search"),
                &format!("{} Cleanup", key(Action::OpenCandidates)),
            ] {
                if footer.len() + control.len() + 3 <= usize::from(width) {
                    footer.push_str(" | ");
                    footer.push_str(control);
                }
            }
            if footer.len() <= usize::from(width) {
                return footer;
            }
        }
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
        caption
    }

    fn label(&self, name: &OsStr) -> String {
        escape_label(name, self.options.glyphs)
    }

    fn entry_name(&self, entry: &Entry) -> String {
        let path = self.snapshot.display_path(entry);
        self.label(path.file_name().unwrap_or(path.as_os_str()))
    }

    fn selection_path(&self, entry: &Entry) -> String {
        let scope = self.state.browse_root();
        if scope != self.snapshot.root().id
            && let Some(root) = self.snapshot.entry(scope)
            && let Ok(relative) = entry.path.strip_prefix(&root.path)
        {
            if relative.as_os_str().is_empty() {
                return ".".into();
            }
            return self.label(relative.as_os_str());
        }
        self.label(self.snapshot.display_path(entry).as_os_str())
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
        let id = self
            .listed_entry()
            .or_else(|| self.tree_cursor())
            .map(TileId::Entry)
            .or(self.state.selection())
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
            let by_size = |entry: &&Entry| match entry.subtree_bytes.get(metric) {
                Bytes::Known(value) | Bytes::Partial(value) => Some(value),
                Bytes::Unknown => None,
            };
            let choose = |left: &&Entry, right: &&Entry| {
                by_size(left)
                    .cmp(&by_size(right))
                    .then_with(|| right.path.cmp(&left.path))
            };
            let largest_child = match id {
                TileId::Entry(id) => self.snapshot.children(id).max_by(choose),
                TileId::Group(_) => members
                    .iter()
                    .filter_map(|id| self.snapshot.entry(*id))
                    .max_by(choose),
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
                largest_child: largest_child
                    .filter(|child| by_size(child).is_some())
                    .map(|child| child.id),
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

    fn details(&self, reference: SystemTime) -> (String, Details) {
        if let Some(id) = self.tree_cursor().filter(|_| self.list.is_none())
            && let Some(entry) = self.snapshot.entry(id)
        {
            let (summary, fields) = entry_details(entry, reference);
            return (self.selection_path(entry), Details { summary, fields });
        }
        let listed = self.listed_entry();
        let selection = listed.map(TileId::Entry).or(self.state.selection());
        let evidence = self.detail_cache.as_ref();
        if let Some(TileId::Group(id)) = selection
            && let Some(group) = evidence
            && let Some(parent) = self.snapshot.entry(id.parent)
        {
            let path = format!("{} / Other items", self.selection_path(parent));
            let mut info = Details {
                summary: vec![
                    format!("App: {}", bytes(group.attributed.apparent)),
                    format!("Alloc: {}", bytes(group.attributed.allocated)),
                    format!("Members: {}", group.members.len()),
                    format!(
                        "Items: {} files, {} dirs",
                        group.counts.files, group.counts.directories
                    ),
                ],
                fields: Vec::new(),
            };
            append_age(
                &mut info.fields,
                group.age,
                self.options.age_source,
                true,
                reference,
            );
            self.append_largest_child(&mut info.fields, group);
            return (path, info);
        }
        let entry = match selection {
            Some(TileId::Entry(id)) => self.snapshot.entry(id),
            _ => None,
        }
        .unwrap_or_else(|| self.snapshot.entry(self.state.root()).unwrap());
        let summary = vec![
            format!("App: {}", bytes(entry.subtree_bytes.apparent)),
            format!("Alloc: {}", bytes(entry.subtree_bytes.allocated)),
            format!(
                "Items: {} files, {} dirs",
                entry.descendants.files, entry.descendants.directories,
            ),
            format!("Coverage: {}", entry.coverage.as_str()),
        ];
        let mut fields = Vec::new();
        if selection.is_some()
            && listed.is_none()
            && !self.cached.as_ref().is_some_and(|(request, _, visible)| {
                request.root == self.state.root()
                    && selection.is_some_and(|id| visible.rect(id).is_some())
            })
        {
            field(&mut fields, "Visibility", "Selection outside visible map");
        }
        if let Some(details) = evidence {
            append_age(
                &mut fields,
                details.age,
                self.options.age_source,
                entry.kind == EntryKind::Directory,
                reference,
            );
        }
        timestamp(&mut fields, "Modified", entry.modified_at, reference);
        timestamp(&mut fields, "Created", entry.created_at, reference);
        timestamp(&mut fields, "Observed", entry.observed_at, reference);
        if let Some(details) = evidence {
            self.append_largest_child(&mut fields, details);
        }
        if entry.observed_bytes != entry.subtree_bytes {
            field(
                &mut fields,
                "Direct app",
                bytes(entry.observed_bytes.apparent),
            );
            field(
                &mut fields,
                "Direct alloc",
                bytes(entry.observed_bytes.allocated),
            );
        }
        if let Some(archive) = self.snapshot.archive() {
            if entry.id == self.snapshot.root().id {
                field(
                    &mut fields,
                    "Container file length",
                    pretty(archive.container_bytes()),
                );
            } else if let Some(length) = archive.compressed_bytes(entry.id) {
                field(&mut fields, "Packed ZIP length", pretty(length));
            }
        }
        if self.overlay.is_some()
            && let Some(breakdown) = self
                .detail_cache
                .as_ref()
                .and_then(|cache| cache.modification)
        {
            append_modification_bytes(&mut fields, breakdown, self.snapshot.archive().is_some());
        }
        (self.selection_path(entry), Details { summary, fields })
    }

    fn append_largest_child(&self, fields: &mut Vec<String>, details: &DetailCache) {
        if let Some(entry) = details.largest_child.and_then(|id| self.snapshot.entry(id)) {
            field(
                fields,
                "Largest child",
                format!(
                    "{}  {}",
                    self.entry_name(entry),
                    bytes(entry.subtree_bytes.get(details.metric))
                ),
            );
        }
    }
}

struct Regions {
    body: Rect,
    tree: Rect,
    types: Rect,
    map: Rect,
    details: Rect,
    legend: Option<Rect>,
}

impl Regions {
    fn new(area: Rect, panels: Panels) -> Self {
        let header = if area.height >= 5 {
            4
        } else if area.height == 4 {
            3
        } else {
            2.min(area.height)
        };
        let height = area.height.saturating_sub(header + 1);
        let body = Rect::new(area.x, area.y + header, area.width, height);
        let layout = panels.layout(body);
        let lower = layout.map;
        let (mut map, details) = if lower.width >= 78 && lower.height >= 5 {
            let width = lower.width - 34;
            (
                Rect::new(lower.x, lower.y, width, lower.height),
                Rect::new(lower.x + width + 1, lower.y, 33, lower.height),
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
            body,
            tree: layout.tree,
            types: layout.types,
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

fn append_age(
    info: &mut Vec<String>,
    evidence: AgeEvidence,
    source: AgeSource,
    aggregate: bool,
    reference: SystemTime,
) {
    if aggregate {
        timestamp(
            info,
            source.subtree_label(),
            evidence.age.timestamp,
            reference,
        );
        field(info, "Age coverage", evidence.age.coverage.as_str());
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

fn append_modification_bytes(info: &mut Vec<String>, breakdown: ModificationBytes, archive: bool) {
    let metric = if archive && breakdown.metric == ByteMetric::Apparent {
        "uncompressed"
    } else {
        match breakdown.metric {
            ByteMetric::Apparent => "apparent",
            ByteMetric::Allocated => "allocated",
        }
    };
    info.push(format!("Mtime by bytes ({metric}):"));
    if breakdown.total != Bytes::Unknown {
        for (label, value) in [
            ("<24h", breakdown.recent),
            ("24h-30d", breakdown.middle),
            (">30d", breakdown.old),
            ("Unknown mtime", breakdown.unknown_mtime),
            ("Overhead / non-file", breakdown.other),
        ] {
            field(info, label, pretty(value));
        }
        if breakdown.unattributed > 0 {
            field(info, "Unattributed", pretty(breakdown.unattributed));
        }
    }
    field(info, "Total", bytes(breakdown.total));
    field(info, "Mtime bytes coverage", breakdown.coverage.as_str());
    if breakdown.files_with_incomplete_sizes > 0 {
        field(
            info,
            "Files with incomplete sizes",
            breakdown.files_with_incomplete_sizes,
        );
    }
}

fn bytes(bytes: Bytes) -> String {
    format_byte_measure(bytes, ByteUnits::Iec)
}

fn pretty(bytes: impl Into<u128>) -> String {
    format_pretty_bytes(bytes.into(), ByteUnits::Iec)
}

fn field(lines: &mut Vec<String>, label: &str, value: impl ToString) {
    lines.push(format!("{label}:"));
    lines.push(value.to_string());
}

fn timestamp(
    lines: &mut Vec<String>,
    label: &str,
    value: Option<SystemTime>,
    reference: SystemTime,
) {
    append_timestamp(lines, &format!("{label}:"), value, reference);
}

fn local_date(value: Option<SystemTime>, reference: SystemTime) -> String {
    format_local_timestamp(value, reference)
        .map_or_else(|| "unavailable".into(), |stamp| stamp.date_time)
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

pub(super) fn body_height(area: Rect) -> u16 {
    Regions::new(area, Panels::default()).body.height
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
mod browse_tests;
