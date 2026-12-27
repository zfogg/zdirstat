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
    colors::Colors,
    input::{Action, Context, Input, ShortcutHelp},
    panels::{Pane, Panels},
    selection::SelectionSummary,
    tree::{TreeSort, TreeWidget, entry_detail_fields},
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
    util::format::{
        ByteUnits, SizeColor, abbreviate_home_path, display_home, display_path,
        format_byte_measure, format_local_timestamp, format_pretty_bytes, size_color,
    },
};

type DetailFields = Vec<Vec<String>>;

struct Details {
    summary: Vec<String>,
    fields: DetailFields,
    sizes: HashMap<String, (String, SizeColor)>,
}

impl Details {
    fn lines(self) -> Vec<String> {
        let Self {
            mut summary,
            fields,
            ..
        } = self;
        if !fields.is_empty() {
            summary.push(String::new());
            summary.extend(fields.into_iter().flatten());
        }
        summary
    }
}

pub struct MapApp<'a, R> {
    pub(super) snapshot: MapSnapshot<'a>,
    local_roots: Vec<Arc<Snapshot>>,
    indexed_roots: Option<(usize, usize)>,
    root_index: usize,
    local_root_history: Vec<Option<RootHistory>>,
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
    pub(super) remote_tree: Option<super::tree::remote::RemoteTree>,
    pub(super) indexed_page: bool,
    remote_selection: CleanupSelection,
    pub(super) types: Option<TypePanel>,
    pub(super) revision: Option<Revision>,
    types_dirty: bool,
    pub(super) remote_types: bool,
    pub(super) remote_types_ready: bool,
    pub(super) remote_types_message: Option<String>,
    pub(super) ranked_navigation: Option<super::types::RankedTypeNavigation>,
    pub(super) type_recovery: super::types::TypeRecovery,
    pub(super) flags: HashSet<EntryId>,
    pub(super) flags_dirty: bool,
    selection_summary: Option<SelectionSummary>,
    elevated: bool,
}

pub(super) struct RootHistory {
    state: MapState,
    snapshot: Arc<Snapshot>,
    tree: TreeHost,
    groups: HashMap<TileId, Tile>,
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
    pub sort: TreeSort,
}

pub(super) fn sort_entry_ids(
    snapshot: &Snapshot,
    entries: &mut [EntryId],
    sort: TreeSort,
    metric: ByteMetric,
) {
    entries.sort_unstable_by(|left, right| {
        let left = snapshot.entry(*left).unwrap();
        let right = snapshot.entry(*right).unwrap();
        sort.order()
            .map_or_else(
                || left.path.cmp(&right.path),
                |order| crate::util::sort::compare(left, right, order, metric),
            )
            .then_with(|| left.id.cmp(&right.id))
    });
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

    pub(super) fn shared(snapshot: Arc<Snapshot>, options: Options, renderer: R) -> Self {
        Self::new_snapshot(MapSnapshot::Shared(snapshot), options, renderer)
    }

    fn new_snapshot(snapshot: MapSnapshot<'a>, options: Options, renderer: R) -> Self {
        Self {
            state: MapState::new(&snapshot),
            snapshot,
            local_roots: Vec::new(),
            indexed_roots: None,
            root_index: 0,
            local_root_history: Vec::new(),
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
            input: Input::default(),
            help: ShortcutHelp::default(),
            drag: None,
            panels: Panels::default(),
            tree: TreeHost::default(),
            remote_tree: None,
            indexed_page: false,
            remote_selection: CleanupSelection::default(),
            types: None,
            revision: None,
            types_dirty: true,
            remote_types: false,
            remote_types_ready: false,
            remote_types_message: None,
            ranked_navigation: None,
            type_recovery: Default::default(),
            flags: HashSet::new(),
            flags_dirty: true,
            selection_summary: None,
            elevated: crate::util::elevation::is_elevated().unwrap_or(false),
        }
    }

    pub fn from_roots(roots: &[Snapshot], options: Options, renderer: R) -> Option<Self> {
        Self::from_shared_roots(
            roots.iter().cloned().map(Arc::new).collect(),
            options,
            renderer,
        )
    }

    pub(super) fn from_shared_roots(
        roots: Vec<Arc<Snapshot>>,
        options: Options,
        renderer: R,
    ) -> Option<Self> {
        let first = Arc::clone(roots.first()?);
        let mut app = Self::shared(first, options, renderer);
        app.input.set_multiple_roots(roots.len() > 1);
        app.local_root_history.resize_with(roots.len(), || None);
        app.local_roots = roots;
        Some(app)
    }

    pub(super) fn switch_local_root(&mut self, forward: bool) {
        let len = self.local_roots.len();
        if len < 2 {
            return;
        }
        self.local_roots[self.root_index] = self.shared_snapshot();
        let next = (self.root_index + if forward { 1 } else { len - 1 }) % len;
        let history = self.local_root_history[next].take();
        let snapshot = Arc::clone(&self.local_roots[next]);
        if let Some((_, history)) = self.switch_root(snapshot, history) {
            self.local_root_history[self.root_index] = Some(history);
        }
        self.root_index = next;
    }

    pub(super) fn set_indexed_roots(&mut self, index: usize, count: usize) -> bool {
        let next = (count > 1).then_some((index, count));
        let changed = self.indexed_roots != next;
        self.indexed_roots = next;
        self.input.set_multiple_roots(count > 1);
        changed
    }

    fn has_breadcrumbs(&self) -> bool {
        self.state.root() != self.state.browse_root() || self.state.group().is_some()
    }

    fn regions(&self, area: Rect) -> Regions {
        Regions::new(
            area,
            self.panels,
            self.has_breadcrumbs(),
            self.local_roots.len() > 1 || self.indexed_roots.is_some(),
        )
    }

    pub(super) fn body_height(&self, area: Rect) -> u16 {
        self.regions(area).body.height
    }

    pub(super) fn apply_local_refresh(
        &mut self,
        previous: &Arc<Snapshot>,
        snapshot: Arc<Snapshot>,
    ) {
        if matches!(&self.snapshot, MapSnapshot::Shared(active) if Arc::ptr_eq(active, previous)) {
            self.replace_snapshot(snapshot);
        } else if let Some(source) =
            self.local_roots
                .iter_mut()
                .enumerate()
                .find_map(|(index, source)| {
                    (index != self.root_index && Arc::ptr_eq(source, previous)).then_some(source)
                })
        {
            *source = snapshot;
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
        self.cached_group = None;
        self.detail_cache = None;
        self.reconcile_group = matches!(self.state.selection(), Some(TileId::Group(_)));
        self.types_dirty = true;
        self.flags_dirty = true;
        self.reconcile_pointer(old_root != self.state.root());
        let metric = self.area_metric();
        if let Some(list) = &mut self.list {
            if list.title == "Entries" {
                list.entries = self.state.group().map_or_else(
                    || {
                        self.snapshot
                            .children(self.state.root())
                            .map(|entry| entry.id)
                            .collect()
                    },
                    |(_, members)| members.to_vec(),
                );
            } else {
                let directory = &self.snapshot.entry(self.state.root()).unwrap().path;
                list.entries.retain(|id| {
                    self.snapshot
                        .entry(*id)
                        .is_some_and(|entry| entry.path.starts_with(directory))
                });
            }
            sort_entry_ids(&self.snapshot, &mut list.entries, list.sort, metric);
            list.focus = list
                .entries
                .iter()
                .position(|id| Some(*id) == listed)
                .unwrap_or_else(|| list.focus.min(list.entries.len().saturating_sub(1)));
        }
    }

    pub(super) fn replace_paged_snapshot(&mut self, snapshot: Arc<Snapshot>) {
        let state = self.state.clone();
        self.replace_snapshot(snapshot);
        self.state = state;
    }

    pub(super) fn restore_pending_state(&mut self, state: MapState) {
        self.state = state;
        self.cached = None;
        self.cached_group = None;
        self.detail_cache = None;
    }

    pub(super) fn switch_root(
        &mut self,
        snapshot: Arc<Snapshot>,
        history: Option<RootHistory>,
    ) -> Option<(std::path::PathBuf, RootHistory)> {
        let (state, tree, groups) = if let Some(mut history) = history {
            if !Arc::ptr_eq(&history.snapshot, &snapshot) {
                history.state.reconcile(&history.snapshot, &snapshot);
                history.tree.reconcile(&history.snapshot, &snapshot);
            }
            (history.state, history.tree, history.groups)
        } else {
            (
                MapState::new(&snapshot),
                TreeHost::default(),
                HashMap::new(),
            )
        };
        let old_state = std::mem::replace(&mut self.state, state);
        let tree = std::mem::replace(&mut self.tree, tree);
        let old_snapshot = std::mem::replace(&mut self.snapshot, MapSnapshot::Shared(snapshot));
        self.cached = None;
        self.cached_group = None;
        self.detail_cache = None;
        let groups = std::mem::replace(&mut self.groups, groups);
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
                    groups,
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
        if self.panels.focus() == Pane::Tree {
            if let Some(tree) = &self.remote_tree {
                return tree.trusted_focused_entry();
            }
            if self.indexed_page {
                return None;
            }
        }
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

    pub(super) fn terminal_title(&self) -> String {
        let root = self.snapshot.entry(self.state.browse_root()).unwrap();
        let metric = effective_metric(root, self.options.metric);
        let scanned = format_byte_measure(root.subtree_bytes.get(metric), ByteUnits::Iec);
        let summary = self.selection_summary.or_else(|| {
            if self.input.workspace_available() {
                return None;
            }
            let selection = self.tree.selection();
            let resolved: HashSet<_> = self.tree.marked_ids.iter().copied().collect();
            SelectionSummary::new(&self.snapshot, selection, &resolved)
        });
        let selected = summary.map_or_else(
            || "0 B".to_owned(),
            |summary| format_byte_measure(summary.bytes(metric), ByteUnits::Iec),
        );
        let prefix = if self.elevated { "(!) " } else { "" };
        format!("{prefix}zdirstat ({scanned} scanned, {selected} selected)")
    }

    /// Supply a Selection summary from a host with its own selection accounting.
    pub fn set_selection_summary(&mut self, summary: Option<(Counts, ByteSizes)>) {
        self.selection_summary =
            summary.map(|(counts, sizes)| SelectionSummary::from_counts(counts, sizes));
    }

    pub(super) fn sync_selection(&mut self, selection: &CleanupSelection) {
        self.remote_selection = selection.clone();
        self.flags = super::cleanup::flagged_ids(selection, &self.snapshot);
        super::tree::record_mark_state(
            self.flags.len(),
            selection
                .filesystem()
                .len()
                .saturating_sub(self.flags.len()),
        );
        self.selection_summary = if self.remote_tree.is_some() {
            SelectionSummary::pending(selection, 0)
        } else {
            SelectionSummary::new(&self.snapshot, selection, &self.flags)
        };
        self.flags_dirty = false;
    }

    pub(super) fn pending_remote_selection(
        &mut self,
        selection: &CleanupSelection,
        type_groups: usize,
    ) {
        self.sync_selection(selection);
        if self.remote_tree.is_some() {
            self.selection_summary = SelectionSummary::pending(selection, type_groups);
        }
    }

    pub(super) fn untrusted_selection(
        &mut self,
        selection: &CleanupSelection,
        type_groups: usize,
        unresolved: usize,
        quarantined: &std::collections::HashSet<std::path::PathBuf>,
        quarantine_all: bool,
    ) {
        self.sync_selection(selection);
        self.flags.retain(|id| {
            !quarantine_all
                && self
                    .snapshot
                    .entry(*id)
                    .is_some_and(|entry| !quarantined.contains(&entry.path))
        });
        self.selection_summary = SelectionSummary::untrusted(selection, type_groups, unresolved);
    }

    #[cfg(test)]
    pub(super) fn selection_test_counts(&self) -> Option<String> {
        self.selection_summary.map(SelectionSummary::counts)
    }

    #[cfg(test)]
    pub(super) fn selection_test_apparent(&self) -> Option<String> {
        self.selection_summary
            .map(|summary| summary.size(ByteMetric::Apparent, false))
    }

    pub(super) fn install_remote_selection(
        &mut self,
        result: &crate::index::selection::SelectionResult,
    ) {
        self.selection_summary = Some(SelectionSummary::indexed(result));
    }

    pub(super) fn prepare_types(&mut self) {
        // A page is not a whole-scope index. Remote summaries are supplied by
        // the host only after the pinned request and scope have been checked.
        if self.remote_types {
            return;
        }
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

    pub(super) fn enable_remote_types(&mut self) {
        self.remote_types = true;
        self.remote_types_ready = false;
        self.remote_types_message = None;
        self.types = None;
        self.types_dirty = false;
    }

    pub(super) fn invalidate_types_history(&mut self) {
        if let Some(panel) = self.types.take() {
            self.type_recovery.suspend(panel);
        }
        self.remote_types_ready = false;
        self.ranked_navigation = None;
    }

    pub(super) fn mark_indexed_page(&mut self) {
        self.indexed_page = true;
    }

    pub(super) fn install_remote_types_for_navigation(
        &mut self,
        index: FileTypeIndex,
        navigation: Option<&super::types::RankedTypeNavigation>,
    ) -> bool {
        let scope = index.scope();
        let root = self.state.browse_root();
        let Some(browse) = self.snapshot.entry(root) else {
            return false;
        };
        let source = self.snapshot.root();
        if !index.is_remote()
            || scope.revision != self.revision
            || scope.root != root
            || scope.source != source.path
            || scope.source_object != source.object
            || scope.browse_path != browse.path
            || scope.browse_object != browse.object
        {
            return false;
        }
        let metric = effective_metric(browse, self.options.metric);
        if let Some(panel) = &mut self.types {
            if let Some(navigation) = navigation.filter(|_| index.is_ranked()) {
                panel.replace_ranked_index(index, metric, navigation);
            } else {
                panel.replace_index(index, metric);
            }
        } else {
            let mut panel = TypePanel::new(index, metric);
            self.type_recovery.restore_draft(&mut panel);
            self.types = Some(panel);
        }
        self.remote_types = true;
        self.remote_types_ready = true;
        self.remote_types_message = None;
        self.types_dirty = false;
        true
    }

    pub(super) fn shared_snapshot(&self) -> Arc<Snapshot> {
        match &self.snapshot {
            MapSnapshot::Borrowed(snapshot) => Arc::new((*snapshot).clone()),
            MapSnapshot::Shared(snapshot) => Arc::clone(snapshot),
        }
    }

    pub(super) fn type_pane(&self, area: Rect) -> Rect {
        self.regions(area).types
    }

    pub(super) fn jump(&mut self, id: EntryId) {
        self.state.jump(&self.snapshot, id);
        self.list = None;
        self.reset_input();
    }

    pub(super) fn show_entries(&mut self) {
        let children: Vec<_> = match self.state.group() {
            Some((_, entries)) => entries
                .iter()
                .filter_map(|id| self.snapshot.entry(*id))
                .collect(),
            None => self.snapshot.children(self.state.root()).collect(),
        };
        let mut entries: Vec<_> = children.into_iter().map(|entry| entry.id).collect();
        let sort = TreeSort::Name;
        sort_entry_ids(&self.snapshot, &mut entries, sort, self.area_metric());
        let focus = entries
            .iter()
            .position(|id| Some(TileId::Entry(*id)) == self.state.selection())
            .unwrap_or(0);
        self.list = Some(EntryList {
            title: "Entries",
            entries,
            focus,
            sort,
        });
        self.invalidate_pointer_targets();
    }

    pub(super) fn group_members(&self, id: TileId) -> Option<Vec<EntryId>> {
        self.groups
            .get(&id)
            .filter(|group| group.member_count == group.members.len())
            .map(|group| group.members.clone())
    }

    pub(super) fn open_group_page(&mut self, target: TileId, entries: Vec<EntryId>) {
        if self.renderer.supports_group_pages() {
            self.select(target);
            self.state.open_group(target, entries);
            self.cached = None;
            self.cached_group = None;
            self.list = None;
        } else {
            let sort = TreeSort::Name;
            self.list = Some(EntryList {
                title: "Other items",
                entries,
                focus: 0,
                sort,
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

    #[cfg(test)]
    pub(super) fn visible_tiles_diagnostic(&self) -> String {
        format!(
            "{:?}",
            self.cached.as_ref().map(|(_, frame, visible)| {
                frame
                    .cells
                    .tiles()
                    .iter()
                    .map(|tile| (tile.id, tile.rect, visible.rect(tile.id)))
                    .collect::<Vec<_>>()
            })
        )
    }

    pub(super) fn map_pane(&self, area: Rect) -> Rect {
        self.regions(area).map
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
        let regions = self.regions(area);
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
        if colors.panel.fg == Some(Color::Reset) && colors.panel.bg == Some(Color::Reset) {
            colors.theme = Theme::Monochrome;
        } else if let Some(palette) = self.renderer.palette() {
            colors.theme = palette.theme.into();
        }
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
            if !self.indexed_page {
                self.prepare_tree(page);
            }
            if self.panels.focus() == Pane::Map {
                self.reveal_map_selection(page);
            }
        }
        self.update_details();
        let (path, mut info) = self.details(reference);
        let summary = self.selection_summary.or_else(|| {
            if self.input.workspace_available() {
                return None;
            }
            let selection = self.tree.selection();
            let resolved: HashSet<_> = self.tree.marked_ids.iter().copied().collect();
            SelectionSummary::new(&self.snapshot, selection, &resolved)
        });
        let selected = if self
            .active_entry()
            .is_some_and(|entry| self.flags.contains(&entry.id))
        {
            "> * "
        } else {
            "> "
        };
        let root = self.snapshot.entry(self.state.browse_root()).unwrap();
        let root_path = tui_path(self.snapshot.display_path(root), self.options.glyphs);
        let (root_index, root_count) = self
            .indexed_roots
            .unwrap_or((self.root_index, self.local_roots.len()));
        let multiple = root_count > 1;
        let root_label = if multiple && root.id == self.snapshot.root().id {
            format!("[{} selected]", root_count)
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
            root_header(
                buf,
                root_area,
                "Root ",
                &root_label,
                self.elevated,
                colors.base,
            );
            path_header(buf, active_area, selected, &path, colors.focus);
            self.painted = painted;
            return Ok(());
        }
        root_header(
            buf,
            row(area, 0),
            "Root ",
            &root_label,
            self.elevated,
            colors.base,
        );
        path_header(buf, row(area, 1), selected, &path, colors.focus);
        let mut header_row = 2;
        if multiple && header_row < regions.header {
            let prefix = format!("{}/{} [ ]  ", root_index + 1, root_count);
            path_header(
                buf,
                row(area, header_row),
                &prefix,
                &tui_path(
                    self.snapshot.display_path(self.snapshot.root()),
                    self.options.glyphs,
                ),
                colors.base,
            );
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
            text(buf, row(area, header_row), status, colors.base);
        }
        if area.height > 2 {
            let footer = self.footer(context, area.width);
            footer
                .footer_hints(colors.base, colors.theme, area.width)
                .render(row(area, area.height - 1), buf);
        }
        let metric = self.area_metric();
        let size_inks = [
            SizeColor::Blue,
            SizeColor::Green,
            SizeColor::Yellow,
            SizeColor::Red,
        ]
        .map(|color| self.size_style(color));
        if let Some(Overlay::Details { scroll, limit }) = &mut self.overlay {
            let current = self.snapshot.entry(self.state.root()).unwrap();
            let times = self.snapshot.times();
            timestamp(
                &mut info.fields,
                "Age reference",
                Some(times.reference_at),
                reference,
            );
            field(&mut info.fields, "Scan root", root_path);
            field(&mut info.fields, "Selected path", path);
            field(
                &mut info.fields,
                "Directory coverage",
                current.coverage.as_str(),
            );
            timestamp(
                &mut info.fields,
                "Scan finished",
                Some(times.finished_at),
                reference,
            );
            field(
                &mut info.fields,
                "Scan-wide issues",
                self.snapshot.issues().len(),
            );
            if let Some(summary) = summary {
                info.fields.push(vec![
                    "Selection".into(),
                    summary.counts(),
                    summary.size(metric, false),
                ]);
            }
            let sizes = info.sizes.clone();
            let details = info.lines();
            let mut previous_label = "";
            let lines = details
                .iter()
                .map(|line| {
                    let label = line
                        .split_once(": ")
                        .map(|(label, _)| label)
                        .filter(|label| sizes.contains_key(*label))
                        .unwrap_or(previous_label);
                    let result =
                        detail_size_line(line, sizes.get(label), |color| size_inks[color as usize]);
                    previous_label = line.strip_suffix(':').unwrap_or("");
                    result
                })
                .collect::<Vec<_>>();
            let paragraph = Paragraph::new(lines)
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
            let icon_style = self.options.resolved_icon_style();
            let icon_palette = if colors.theme == Theme::Monochrome {
                palette_for_colors(colors)
            } else {
                self.renderer
                    .palette()
                    .unwrap_or_else(|| palette_for_colors(colors))
            };
            self.draw_map(buf, &regions, colors, &mut painted);
            if let Some(tree) = &self.remote_tree
                && !regions.tree.is_empty()
            {
                use super::tree::remote::{RemoteRow, RemoteTreeWidget};
                let marked = |entry: &Entry| {
                    self.remote_selection
                        .filesystem()
                        .iter()
                        .any(|mark| mark.matches_hit(&self.snapshot.root().path, entry))
                };
                let highlighted = |_entry: &Entry| false;
                let widget = RemoteTreeWidget {
                    state: tree,
                    glyphs: self.options.glyphs,
                    focused: self.panels.focus() == Pane::Tree,
                    base: colors.panel,
                    focus: colors.focus,
                    marked: &marked,
                    highlighted: &highlighted,
                };
                for (index, row) in tree
                    .rows(TreeWidget::row_capacity(regions.tree))
                    .into_iter()
                    .enumerate()
                {
                    if let RemoteRow::Entry { entry, .. } = row {
                        painted.tree_rows.push((
                            Rect::new(
                                regions.tree.x,
                                regions.tree.y + 2 + index as u16,
                                regions.tree.width,
                                1,
                            ),
                            entry.id,
                        ));
                    }
                }
                widget.render_with_icons(
                    regions.tree,
                    buf,
                    reference,
                    icon_style,
                    Some(icon_palette),
                );
            } else if !self.indexed_page
                && let Some(tree) = self.tree.states.get(&self.state.browse_root())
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
                widget.render_with_icons(
                    regions.tree,
                    buf,
                    reference,
                    icon_style,
                    Some(icon_palette),
                );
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
                        |color| size_inks[color as usize],
                    )
                } else {
                    body.height
                };
                draw_details(
                    buf,
                    Rect { height, ..body },
                    &info.summary,
                    &[],
                    &info.fields,
                    (colors.panel, colors.theme),
                    (&info.sizes, |color| self.size_style(color)),
                );
            } else if let Some(summary) = summary
                && area.height >= 5
            {
                // Leave the map cells and pointer regions intact when narrow
                // upper panels consume the space available for map details.
                let line = summary.compact(self.area_metric());
                let target = row(area, 3);
                text(buf, target, line.clone(), colors.panel);
                paint_selection_size(
                    buf,
                    target,
                    &line,
                    summary.bytes(self.area_metric()),
                    |color| size_inks[color as usize],
                );
            }
        }
        let key_style = if colors.theme == Theme::Monochrome {
            Style::new()
        } else {
            Style::new().fg(super::colors::help_accent(colors.theme))
        };
        self.help.set_key_style(key_style);
        let help_area = Rect::new(
            area.x,
            regions.body.y,
            area.width,
            area.bottom() - regions.body.y,
        );
        if self.list.is_none()
            && self.overlay.is_none()
            && (!self.remote_types || self.remote_types_ready)
            && let Some(panel) = &mut self.types
        {
            let nerd_font = self.options.resolved_icon_style() == crate::file_type::IconStyle::Nerd;
            panel.draw(
                frame,
                regions.types,
                TypePaint {
                    focused: self.panels.focus() == Pane::Types,
                    glyphs: self.options.glyphs,
                    nerd_font,
                    panel: colors.panel,
                    focus: colors.focus,
                },
            );
        } else if self.remote_types && !self.remote_types_ready && !regions.types.is_empty() {
            frame.render_widget(
                Paragraph::new(
                    self.remote_types_message
                        .as_deref()
                        .unwrap_or("Loading file types…"),
                ),
                regions.types,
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
        size_ink: impl Fn(SizeColor) -> Style,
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
            let target = row(details, offset + 2);
            let line = summary.size(metric, false).replacen(' ', ": ", 1);
            text(buf, target, line.clone(), colors.panel);
            paint_selection_size(buf, target, &line, summary.bytes(metric), &size_ink);
            if let Some((label, _)) = line.split_once(':') {
                buf.set_style(
                    Rect::new(
                        target.x,
                        target.y,
                        (label.len() + 1).min(target.width as usize) as u16,
                        1,
                    ),
                    accent_style(colors.panel, colors.theme),
                );
            }
            if let Some(unresolved) = unresolved {
                text(buf, row(details, offset + 3), unresolved, colors.panel);
            }
            offset
        } else {
            let offset = details.height - 1;
            let target = row(details, offset);
            let line = summary.compact(metric);
            text(buf, target, line.clone(), colors.panel);
            paint_selection_size(buf, target, &line, summary.bytes(metric), &size_ink);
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
                let type_match = self.panels.focus() == Pane::Types
                    && self.types.as_ref().is_some_and(|types| match tile.id {
                        TileId::Entry(id) => types.highlighted(id),
                        TileId::Group(_) => tile.members.iter().any(|id| types.highlighted(*id)),
                    });
                let style = if selection == Some(tile.id) || type_match {
                    self.style(StyleRole::Selection, colors.focus)
                        .remove_modifier(Modifier::UNDERLINED)
                        .add_modifier(Modifier::REVERSED)
                } else {
                    self.style(tile.style, colors.tile(tile.style))
                        .remove_modifier(Modifier::REVERSED | Modifier::UNDERLINED)
                };
                (tile.id, style)
            })
            .collect();
        let map_width = usize::from(regions.map.width);
        let mut selected_cells = vec![false; map_width * usize::from(regions.map.height)];
        for cell in map.cells.tiles() {
            let tile = rect(cell.rect).intersection(regions.map);
            if let Some(style) = styles.get(&cell.id) {
                buf.set_style(tile, *style);
            }
            for y in tile.top()..tile.bottom() {
                let offset = usize::from(y - regions.map.top()) * map_width;
                for x in tile.left()..tile.right() {
                    selected_cells[offset + usize::from(x - regions.map.left())] =
                        selection == Some(cell.id);
                }
            }
        }
        let marker = selection.and_then(|id| visible.first_cell(id));
        let selected_rect = selection.and_then(|id| visible.rect(id));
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
                    // Keep the age swatch at the bottom, but leave the selected
                    // tile's interior solid so its fill is legible in monochrome.
                    let selected_cell = selected_cells[usize::from(y - regions.map.top())
                        * map_width
                        + usize::from(x - regions.map.left())];
                    let interior = selected_cell
                        && selected_rect.is_some_and(|rect| {
                            x > rect.left
                                && x + 1 < rect.right
                                && y > rect.top + 1
                                && y + 2 < rect.bottom
                        });
                    let age = ["#", ":", ".", "?", "▓", "▒", "░", "·"].contains(&symbol.as_ref());
                    buf[(x, y)].set_symbol(if interior && age { " " } else { symbol });
                    if let Some(color) = map
                        .size_colors
                        .get(usize::from(y - regions.map.top()))
                        .and_then(|row| row.get(usize::from(x - regions.map.left())))
                        .copied()
                        .flatten()
                    {
                        let number_style = self.size_style(color);
                        if number_style.fg != Some(Color::Reset) {
                            let cell = &mut buf[(x, y)];
                            if cell.modifier.contains(Modifier::REVERSED) {
                                cell.set_style(Style::new().remove_modifier(Modifier::REVERSED));
                            }
                            cell.set_style(number_style);
                        }
                    }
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
            let (label, rest) = map
                .age_legend
                .split_once(':')
                .unwrap_or((&map.age_legend, ""));
            Line::from(vec![
                Span::styled(format!("{label}:"), accent_style(colors.base, colors.theme)),
                Span::raw(rest),
            ])
            .style(colors.base)
            .render(legend, buf);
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

    fn size_style(&self, color: SizeColor) -> Style {
        if self.options.theme == Theme::Monochrome {
            return Style::new().fg(Color::Reset).bg(Color::Reset);
        }
        self.renderer.size_style(color).unwrap_or_else(|| {
            super::colors::fallback_palette(self.options.theme).size_ratatui(color)
        })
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

    fn selection_path(&self, entry: &Entry) -> String {
        let path = self.snapshot.display_path(entry);
        if self
            .indexed_roots
            .map_or(self.local_roots.len(), |(_, count)| count)
            > 1
        {
            return tui_path(path, self.options.glyphs);
        }
        let scope = self.snapshot.entry(self.state.browse_root()).unwrap();
        match path.strip_prefix(self.snapshot.display_path(scope)) {
            Ok(relative) if relative.as_os_str().is_empty() => ".".into(),
            Ok(relative) => display_path(relative, self.options.glyphs),
            Err(_) => tui_path(path, self.options.glyphs),
        }
    }

    fn listed_entry(&self) -> Option<EntryId> {
        self.list
            .as_ref()
            .and_then(|list| list.entries.get(list.focus).copied())
    }

    pub(super) fn area_metric(&self) -> ByteMetric {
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
            .or(self.state.group().map(|(id, _)| id))
            .unwrap_or(TileId::Entry(self.state.root()));
        let members = self
            .state
            .group()
            .filter(|(group, _)| *group == id)
            .map(|(_, members)| members)
            .or_else(|| {
                self.groups
                    .get(&id)
                    .filter(|tile| tile.member_count == tile.members.len())
                    .map(|tile| tile.members.as_slice())
            })
            .unwrap_or_default();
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
                TileId::Group(group) => {
                    TileDetails::for_group_with_age(&self.snapshot, group.parent, members, source)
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
        if self.list.is_none()
            && self.panels.focus() == Pane::Tree
            && let Some(tree) = &self.remote_tree
        {
            let entry = tree.focused_entry();
            let (summary, fields) = entry_detail_fields(entry, reference);
            let mut sizes = HashMap::new();
            record_size(&mut sizes, "Alloc", entry.subtree_bytes.allocated);
            record_size(&mut sizes, "Apparent", entry.subtree_bytes.apparent);
            return (
                self.selection_path(entry),
                Details {
                    summary,
                    fields,
                    sizes,
                },
            );
        }
        if let Some(id) = self.tree_cursor().filter(|_| self.list.is_none())
            && let Some(entry) = self.snapshot.entry(id)
        {
            let (summary, fields) = entry_detail_fields(entry, reference);
            let mut sizes = HashMap::new();
            record_size(&mut sizes, "Alloc", entry.subtree_bytes.allocated);
            record_size(&mut sizes, "Apparent", entry.subtree_bytes.apparent);
            return (
                self.selection_path(entry),
                Details {
                    summary,
                    fields,
                    sizes,
                },
            );
        }
        let listed = self.listed_entry();
        let selection = listed
            .map(TileId::Entry)
            .or(self.state.selection())
            .or_else(|| self.state.group().map(|(id, _)| id));
        let evidence = self.detail_cache.as_ref();
        if let Some(TileId::Group(id)) = selection
            && let Some(group) = evidence
            && let Some(parent) = self.snapshot.entry(id.parent)
        {
            let relative = self.selection_path(parent);
            let path = if relative == "." {
                "Other items".into()
            } else {
                format!("{relative} / Other items")
            };
            let mut info = Details {
                summary: vec![
                    format!("Alloc: {}", bytes(group.attributed.allocated)),
                    format!("App: {}", bytes(group.attributed.apparent)),
                    format!("Members: {}", group.members.len()),
                    format!(
                        "Items: {} files, {} dirs",
                        group.counts.files, group.counts.directories
                    ),
                ],
                fields: Vec::new(),
                sizes: HashMap::new(),
            };
            record_size(&mut info.sizes, "Alloc", group.attributed.allocated);
            record_size(&mut info.sizes, "App", group.attributed.apparent);
            append_age(
                &mut info.fields,
                group.age,
                self.options.age_source,
                true,
                reference,
            );
            self.append_largest_child(&mut info.fields, group);
            if let Some(child) = group.largest_child.and_then(|id| self.snapshot.entry(id)) {
                record_size(
                    &mut info.sizes,
                    "Largest child",
                    child.subtree_bytes.get(self.area_metric()),
                );
            }
            return (path, info);
        }
        let entry = match selection {
            Some(TileId::Entry(id)) => self.snapshot.entry(id),
            _ => None,
        }
        .unwrap_or_else(|| self.snapshot.entry(self.state.root()).unwrap());
        let is_directory = entry.kind == EntryKind::Directory;
        let shown = if is_directory {
            entry.subtree_bytes
        } else {
            entry.observed_bytes
        };
        let counts = if is_directory {
            format!(
                "Contents: {} files, {} dirs",
                entry.descendants.files, entry.descendants.directories
            )
        } else {
            format!(
                "Items: {} file, 0 dirs",
                u8::from(entry.kind == EntryKind::File)
            )
        };
        let mut summary = vec![
            format!("Alloc: {}", bytes(shown.allocated)),
            format!("App: {}", bytes(shown.apparent)),
            counts,
            format!("Coverage: {}", entry.coverage.as_str()),
        ];
        let mut fields = Vec::new();
        let mut sizes = HashMap::new();
        record_size(&mut sizes, "Alloc", shown.allocated);
        record_size(&mut sizes, "App", shown.apparent);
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
        if !is_directory && entry.observed_bytes != entry.subtree_bytes {
            record_size(&mut sizes, "Attributed app", entry.subtree_bytes.apparent);
            record_size(
                &mut sizes,
                "Attributed alloc",
                entry.subtree_bytes.allocated,
            );
            summary.push(format!(
                "Attributed app: {}",
                bytes(entry.subtree_bytes.apparent)
            ));
            summary.push(format!(
                "Attributed alloc: {}",
                bytes(entry.subtree_bytes.allocated)
            ));
        } else if entry.observed_bytes != entry.subtree_bytes {
            record_size(&mut sizes, "Direct app", entry.observed_bytes.apparent);
            record_size(&mut sizes, "Direct alloc", entry.observed_bytes.allocated);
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
                record_size(
                    &mut sizes,
                    "Container file length",
                    Bytes::Known(archive.container_bytes()),
                );
                field(
                    &mut fields,
                    "Container file length",
                    pretty(archive.container_bytes()),
                );
            } else if let Some(length) = archive.compressed_bytes(entry.id) {
                record_size(&mut sizes, "Packed ZIP length", Bytes::Known(length));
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
            for (label, value) in [
                ("<24h", breakdown.recent),
                ("24h-30d", breakdown.middle),
                (">30d", breakdown.old),
                ("Unknown mtime", breakdown.unknown_mtime),
                ("Overhead / non-file", breakdown.other),
                ("Unattributed", breakdown.unattributed),
            ] {
                record_size(&mut sizes, label, Bytes::Known(value));
            }
            record_size(&mut sizes, "Total", breakdown.total);
        }
        if let Some(child) = evidence
            .and_then(|details| details.largest_child)
            .and_then(|id| self.snapshot.entry(id))
        {
            record_size(
                &mut sizes,
                "Largest child",
                child.subtree_bytes.get(self.area_metric()),
            );
        }
        (
            self.selection_path(entry),
            Details {
                summary,
                fields,
                sizes,
            },
        )
    }

    fn append_largest_child(&self, fields: &mut DetailFields, details: &DetailCache) {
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

fn palette_for_colors(colors: Colors) -> crate::palette::TerminalPalette {
    let mut palette = super::colors::fallback_palette(colors.theme);
    if palette.depth != crate::palette::ColorDepth::Monochrome {
        palette.depth = match colors.panel.fg {
            Some(Color::Rgb(..)) => crate::palette::ColorDepth::TrueColor,
            Some(Color::Indexed(_)) => crate::palette::ColorDepth::Ansi256,
            Some(Color::Reset) => crate::palette::ColorDepth::Monochrome,
            Some(_) => crate::palette::ColorDepth::Ansi16,
            None => palette.depth,
        };
    }
    palette
}

fn accent_style(base: Style, theme: Theme) -> Style {
    match theme {
        Theme::Monochrome => base,
        Theme::Dark => base.fg(Color::Yellow),
        Theme::Light => base.fg(Color::Rgb(132, 80, 28)),
    }
}

trait FooterHints {
    fn footer_hints(&self, base: Style, theme: Theme, width: u16) -> Line<'static>;
}

impl FooterHints for str {
    fn footer_hints(&self, base: Style, theme: Theme, width: u16) -> Line<'static> {
        let mut spans = Vec::new();
        let mut used = 0;
        for (index, item) in self.split(" | ").enumerate() {
            let needed = item.chars().count()
                + usize::from(item.contains(' '))
                + if index == 0 { 0 } else { 3 };
            if used + needed > usize::from(width) {
                break;
            }
            used += needed;
            if index != 0 {
                spans.push(Span::styled(" | ", base));
            }
            if let Some((key, action)) = item.rsplit_once(' ') {
                spans.push(Span::styled(format!("{key}: "), base));
                spans.push(Span::styled(action.to_owned(), accent_style(base, theme)));
            } else {
                spans.push(Span::styled(item.to_owned(), base));
            }
        }
        Line::from(spans)
    }
}

fn paint_selection_size(
    buf: &mut Buffer,
    area: Rect,
    line: &str,
    value: Bytes,
    ink: impl Fn(SizeColor) -> Style,
) {
    if let (Some(color), Bytes::Known(value) | Bytes::Partial(value)) = (size_color(value), value) {
        super::paint_size_number(buf, area, line, &pretty(value), ink(color));
    }
}

struct Regions {
    header: u16,
    body: Rect,
    tree: Rect,
    types: Rect,
    map: Rect,
    details: Rect,
    legend: Option<Rect>,
}

impl Regions {
    fn new(area: Rect, panels: Panels, breadcrumbs: bool, multiple: bool) -> Self {
        let header = (3 + u16::from(breadcrumbs) + u16::from(multiple))
            .min(area.height.saturating_sub(1).max(2))
            .min(area.height);
        let height = area.height.saturating_sub(header + 1);
        let body = Rect::new(area.x, area.y + header, area.width, height);
        let layout = panels.layout(body);
        let lower = layout.map;
        let (mut map, details) =
            if lower.width >= 78 && lower.height >= if lower == body { 8 } else { 4 } {
                let details_width = (lower.width / 3).clamp(36, 42);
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
            types: layout.types,
            map,
            details,
            legend,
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
        format!(
            "{} ({})  |  s: {}",
            list.title,
            list.entries.len(),
            list.sort.label()
        ),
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

fn tui_path(path: &std::path::Path, glyphs: super::Glyphs) -> String {
    let path = abbreviate_home_path(path, display_home().as_deref());
    display_path(&path, glyphs)
}

fn draw_details(
    buf: &mut Buffer,
    area: Rect,
    summary: &[String],
    selection: &[String],
    info: &[Vec<String>],
    appearance: (Style, Theme),
    size_styles: (
        &HashMap<String, (String, SizeColor)>,
        impl Fn(SizeColor) -> Style,
    ),
) {
    let (style, theme) = appearance;
    let (sizes, size_ink) = size_styles;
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
    let mut previous_label = "";
    for (index, line) in lines.into_iter().take(shown).enumerate() {
        let target = row(area, index as u16);
        let style = if line == "Selection" {
            style.add_modifier(Modifier::BOLD)
        } else {
            style
        };
        let key_end = line.find(':').filter(|&end| {
            end > 0
                && line[..end].chars().next().is_some_and(char::is_alphabetic)
                && (end + 1 == line.len() || line[end + 1..].starts_with(' '))
        });
        let styled = if let Some(end) = key_end {
            let key_style = super::colors::detail_key_style(style, theme);
            Line::from(vec![
                Span::styled(line[..=end].to_owned(), key_style),
                Span::styled(line[end + 1..].to_owned(), style),
            ])
        } else if line.ends_with(" ago") {
            Line::styled(line.to_owned(), style.add_modifier(Modifier::ITALIC))
        } else {
            Line::styled(line.to_owned(), style)
        };
        if Line::from(line).width() > width {
            let clipped = Rect::new(target.x, target.y, target.width.saturating_sub(3), 1);
            styled.render(clipped, buf);
            if target.width >= 3 {
                text(
                    buf,
                    Rect::new(target.right() - 3, target.y, 3, 1),
                    "...",
                    style,
                );
            }
        } else {
            styled.render(target, buf);
        }
        let label = line
            .split_once(": ")
            .map(|(label, _)| label)
            .filter(|label| sizes.contains_key(*label))
            .unwrap_or(previous_label);
        if let Some((formatted, color)) = sizes.get(label) {
            super::paint_size_number(buf, target, line, formatted, size_ink(*color));
        }
        previous_label = line.strip_suffix(':').unwrap_or("");
    }
    if show_hint {
        text(buf, row(area, area.height - 1), "d  Full details", style);
    }
}

fn record_size(sizes: &mut HashMap<String, (String, SizeColor)>, label: &str, value: Bytes) {
    if let Some(color) = size_color(value) {
        sizes.insert(label.into(), (bytes(value), color));
    }
}

fn detail_size_line<'a>(
    line: &'a str,
    size: Option<&(String, SizeColor)>,
    ink: impl Fn(SizeColor) -> Style,
) -> Line<'a> {
    if let Some((formatted, color)) = size
        && let Some(start) = line.rfind(formatted)
    {
        let digits = formatted
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '.')
            .count();
        return Line::from(vec![
            Span::raw(&line[..start]),
            Span::styled(&line[start..start + digits], ink(*color)),
            Span::raw(&line[start + digits..]),
        ]);
    }
    Line::raw(line)
}

fn append_age(
    info: &mut DetailFields,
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

fn append_modification_bytes(info: &mut DetailFields, breakdown: ModificationBytes, archive: bool) {
    let metric = if archive && breakdown.metric == ByteMetric::Apparent {
        "uncompressed"
    } else {
        match breakdown.metric {
            ByteMetric::Apparent => "apparent",
            ByteMetric::Allocated => "allocated",
        }
    };
    info.push(vec![format!("Mtime by bytes ({metric}):")]);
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

fn field(lines: &mut DetailFields, label: &str, value: impl ToString) {
    lines.push(vec![format!("{label}:"), value.to_string()]);
}

fn timestamp(
    lines: &mut DetailFields,
    label: &str,
    value: Option<SystemTime>,
    reference: SystemTime,
) {
    if let Some(stamp) = format_local_timestamp(value, reference) {
        lines.push(vec![
            format!("{label}:"),
            stamp.date_time,
            stamp.relative_age,
        ]);
    } else {
        field(lines, label, "unavailable");
    }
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

fn blank(buf: &mut Buffer, area: Rect, style: Style) {
    for x in area.left()..area.right() {
        buf[(x, area.y)].reset();
        buf[(x, area.y)].set_style(style);
    }
}

fn text(buf: &mut Buffer, area: Rect, value: impl Into<Line<'static>>, style: Style) {
    value.into().style(style).render(area, buf);
}

const ELEVATED_PRIVILEGES_SUFFIX: &str = " (elevated privileges)";
const COMPACT_ELEVATED_SUFFIX: &str = " (!)";

fn root_header(
    buf: &mut Buffer,
    area: Rect,
    prefix: &str,
    root_label: &str,
    elevated: bool,
    style: Style,
) {
    if area.is_empty() {
        return;
    }
    if elevated {
        let available = usize::from(area.width);
        let base_width = prefix.len() + Line::from(root_label).width();
        for suffix in [ELEVATED_PRIVILEGES_SUFFIX, COMPACT_ELEVATED_SUFFIX] {
            if base_width + suffix.len() <= available {
                Line::from(vec![
                    Span::raw(prefix),
                    Span::raw(root_label),
                    Span::raw(suffix),
                ])
                .style(style)
                .render(area, buf);
                return;
            }
        }
    }
    path_header(buf, area, prefix, root_label, style);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::map::Glyphs;
    use std::path::Path;

    #[test]
    fn details_color_exact_size_without_coloring_unit() {
        let area = Rect::new(0, 0, 30, 4);
        let mut buf = Buffer::empty(area);
        let mut sizes = HashMap::new();
        record_size(&mut sizes, "Alloc", Bytes::Known((4 << 20) + 1));
        draw_details(
            &mut buf,
            area,
            &["Alloc: 4.0 MiB".into()],
            &[],
            &[],
            (Style::default(), Theme::Dark),
            (&sizes, |_| Style::new().fg(Color::Green).bg(Color::White)),
        );
        for x in 7..10 {
            assert_eq!(buf[(x, 0)].fg, Color::Green);
            assert_eq!(buf[(x, 0)].bg, Color::White);
        }
        for x in 10..14 {
            assert_ne!(buf[(x, 0)].fg, Color::Green);
        }
    }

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
                (Style::default(), Theme::Dark),
                (&HashMap::new(), |_| Style::default()),
            );
            assert_eq!(buf[(0, 0)].bg, Color::Rgb(91, 58, 132));
            assert!(buf[(0, 0)].modifier.contains(Modifier::BOLD));
            assert_eq!(buf[(6, 0)].bg, Color::Reset);
            assert_eq!(buf[(0, 3)].bg, Color::Rgb(91, 58, 132));
            assert!(buf[(0, 5)].modifier.contains(Modifier::ITALIC));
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

    #[test]
    fn root_header_uses_display_width_for_elevated_suffix() {
        let render = |width: u16, label: &str, elevated: bool| {
            let area = Rect::new(0, 0, width, 1);
            let mut buf = Buffer::empty(area);
            root_header(&mut buf, area, "Root ", label, elevated, Style::default());
            let mut rendered = String::new();
            let mut x = 0;
            while x < width {
                let symbol = buf[(x, 0)].symbol();
                rendered.push_str(symbol);
                x += unicode_width::UnicodeWidthStr::width(symbol).max(1) as u16;
            }
            rendered
        };
        // "日本語フォルダ" is 7 chars / 14 display columns (+ 5 for "Root " = 19 cols).
        // 41 cols fits full suffix (19 + 22 = 41); 40 cols switches to compact " (!)".
        assert_eq!(
            render(41, "日本語フォルダ", true).trim_end(),
            "Root 日本語フォルダ (elevated privileges)"
        );
        assert_eq!(
            render(40, "日本語フォルダ", true).trim_end(),
            "Root 日本語フォルダ (!)"
        );
        // 22 cols cannot fit " (!)" (19 + 4 = 23), so it keeps the full label without suffix.
        assert_eq!(
            render(22, "日本語フォルダ", true).trim_end(),
            "Root 日本語フォルダ"
        );
        assert_eq!(
            render(41, "日本語フォルダ", false).trim_end(),
            "Root 日本語フォルダ"
        );
    }
}
