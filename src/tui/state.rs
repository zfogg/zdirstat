use std::{
    collections::{HashMap, hash_map::Entry as MapEntry},
    sync::Arc,
};

use crate::{
    map::{CellRect, TerminalFrame, TileId},
    snapshot::{EntryId, EntryKind, Snapshot},
};

// Fit, 1.5×, 2×, 3×, 4×, 6× and 8× the map pane.
const SCALES: [f64; 7] = [1.0, 1.5, 2.0, 3.0, 4.0, 6.0, 8.0];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Left,
    Right,
    Up,
    Down,
}

impl Direction {
    fn axes(self, (x, y): (f64, f64)) -> (f64, f64) {
        match self {
            Self::Left => (-x, y),
            Self::Right => (x, y),
            Self::Up => (-y, x),
            Self::Down => (y, x),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Viewport {
    step: usize,
    // Top-left point in normalized, unzoomed map coordinates.
    origin: (f64, f64),
}

impl Viewport {
    pub fn scale(self) -> f64 {
        SCALES[self.step]
    }

    pub fn origin(self) -> (f64, f64) {
        self.origin
    }

    pub fn zoom(&mut self, inward: bool, (x, y): (f64, f64)) {
        let old_scale = self.scale();
        self.step = if inward {
            (self.step + 1).min(SCALES.len() - 1)
        } else {
            self.step.saturating_sub(1)
        };
        let shift = old_scale.recip() - self.scale().recip();
        self.pan(x.clamp(0.0, 1.0) * shift, y.clamp(0.0, 1.0) * shift);
    }

    /// Move the camera by fractions of the current visible pane.
    pub fn pan_screen(&mut self, horizontal: f64, vertical: f64) {
        let scale = self.scale();
        self.pan(horizontal / scale, vertical / scale);
    }

    fn pan(&mut self, horizontal: f64, vertical: f64) {
        let limit = 1.0 - self.scale().recip();
        self.origin.0 = (self.origin.0 + horizontal).clamp(0.0, limit);
        self.origin.1 = (self.origin.1 + vertical).clamp(0.0, limit);
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct DirectoryView {
    viewport: Viewport,
    selected: Option<TileId>,
}

pub struct MapState {
    scan_root: EntryId,
    root: EntryId,
    views: HashMap<EntryId, DirectoryView>,
    promotions: Vec<BrowsePromotion>,
    group: Option<(TileId, Arc<[EntryId]>)>,
    group_view: DirectoryView,
    previous: Vec<Page>,
    next: Vec<Page>,
}

#[derive(Clone)]
struct Page {
    root: EntryId,
    group: Option<(TileId, Arc<[EntryId]>)>,
    view: DirectoryView,
    promotions: Vec<BrowsePromotion>,
}

#[derive(Clone)]
struct BrowsePromotion {
    root: EntryId,
    previous_view: EntryId,
}

impl MapState {
    pub fn new(snapshot: &Snapshot) -> Self {
        let root = snapshot.root().id;
        Self {
            scan_root: root,
            root,
            views: HashMap::from([(root, DirectoryView::default())]),
            promotions: Vec::new(),
            group: None,
            group_view: DirectoryView::default(),
            previous: Vec::new(),
            next: Vec::new(),
        }
    }

    pub fn root(&self) -> EntryId {
        self.root
    }

    /// The effective browse root survives ordinary descent within the map.
    pub fn browse_root(&self) -> EntryId {
        self.promotions
            .last()
            .map_or(self.scan_root, |promotion| promotion.root)
    }

    pub fn viewport(&self) -> Viewport {
        self.view().viewport
    }

    pub fn viewport_mut(&mut self) -> &mut Viewport {
        &mut self.current().viewport
    }

    pub fn selection(&self) -> Option<TileId> {
        self.view().selected
    }

    pub fn select(&mut self, id: TileId) {
        self.current().selected = Some(id);
    }

    pub(super) fn reconcile(&mut self, before: &Snapshot, after: &Snapshot) {
        let remap = |id| {
            let old = before.entry(id)?;
            if let Some(entry) = after.entry(id).filter(|entry| {
                entry.kind == old.kind
                    && (entry.path == old.path
                        || old.object.is_some() && entry.object == old.object)
            }) {
                return Some(entry);
            }
            // A replacement index can assign a different ID to the same native path.
            let relative = old.path.strip_prefix(&after.root().path).ok()?;
            let mut current = after.root();
            for component in relative.components() {
                current = after
                    .children(current.id)
                    .find(|child| child.path.file_name() == Some(component.as_os_str()))?;
            }
            (current.kind == old.kind).then_some(current)
        };
        let mut root = Some(self.root);
        self.root = loop {
            let Some(id) = root else {
                break after.root().id;
            };
            if let Some(directory) = remap(id).filter(|entry| entry.kind == EntryKind::Directory) {
                break directory.id;
            }
            root = before.entry(id).and_then(|entry| entry.parent);
        };
        self.views = std::mem::take(&mut self.views)
            .into_iter()
            .filter_map(|(id, mut view)| {
                let directory = remap(id).filter(|entry| entry.kind == EntryKind::Directory)?;
                if let Some(TileId::Entry(selected)) = view.selected {
                    view.selected =
                        std::iter::successors(Some(selected), |id| before.entry(*id)?.parent)
                            .filter_map(remap)
                            .find(|entry| {
                                entry.id != directory.id && entry.path.starts_with(&directory.path)
                            })
                            .or_else(|| {
                                let children = after.children(directory.id);
                                if let Some(old) = before.entry(selected) {
                                    children
                                        .min_by_key(|entry| (entry.path < old.path, &entry.path))
                                } else {
                                    children.min_by_key(|entry| &entry.path)
                                }
                            })
                            .map(|entry| TileId::Entry(entry.id));
                }
                Some((directory.id, view))
            })
            .collect();
        self.scan_root = after.root().id;
        let promotions = |saved: Vec<BrowsePromotion>| {
            let mut updated: Vec<BrowsePromotion> = Vec::new();
            for promotion in saved {
                let outer = updated.last().map_or(after.root().id, |entry| entry.root);
                let Some(root) = remap(promotion.root)
                    .filter(|root| root.id != outer && under(after, root.id, outer))
                else {
                    break;
                };
                let previous_view = remap(promotion.previous_view)
                    .filter(|view| under(after, view.id, outer))
                    .map_or(outer, |view| view.id);
                updated.push(BrowsePromotion {
                    root: root.id,
                    previous_view,
                });
            }
            updated
        };
        let group = |(id, members): (TileId, Arc<[EntryId]>)| {
            let TileId::Group(mut group) = id else {
                return None;
            };
            group.parent = remap(group.parent)?.id;
            let members: Vec<EntryId> = members
                .iter()
                .filter_map(|member| remap(*member))
                .filter(|member| under(after, member.id, group.parent))
                .map(|member| member.id)
                .collect();
            let first = *members.first()?;
            group.anchor = remap(group.anchor)
                .map(|entry| entry.id)
                .filter(|id| members.contains(id))
                .unwrap_or(first);
            Some((TileId::Group(group), members.into()))
        };
        let selection = |view: &mut DirectoryView, root| {
            if let Some(TileId::Entry(id)) = view.selected {
                view.selected = remap(id)
                    .filter(|entry| entry.id != root && under(after, entry.id, root))
                    .map(|entry| TileId::Entry(entry.id));
            }
        };
        let page = |mut page: Page| {
            page.root = remap(page.root)?.id;
            page.promotions = promotions(page.promotions);
            let browse = page
                .promotions
                .last()
                .map_or(after.root().id, |entry| entry.root);
            if !under(after, page.root, browse) {
                return None;
            }
            page.group = page.group.and_then(group);
            selection(&mut page.view, page.root);
            Some(page)
        };
        self.promotions = promotions(std::mem::take(&mut self.promotions));
        self.group = self.group.take().and_then(group);
        selection(&mut self.group_view, self.root);
        self.previous = std::mem::take(&mut self.previous)
            .into_iter()
            .filter_map(page)
            .collect();
        self.next = std::mem::take(&mut self.next)
            .into_iter()
            .filter_map(page)
            .collect();
        if !under(after, self.root, self.browse_root()) {
            self.root = self.browse_root();
        }
        self.views.entry(self.root).or_default();
    }

    pub(super) fn clear_selection(&mut self) {
        self.current().selected = None;
    }

    pub fn move_focus(&mut self, direction: Direction, visible: &VisibleTiles) {
        if let Some(next) = visible.next(self.selection(), direction) {
            self.select(next);
        }
    }

    pub fn open_directory(&mut self, snapshot: &Snapshot, id: EntryId) -> bool {
        if id == self.root
            || !snapshot
                .entry(id)
                .is_some_and(|entry| entry.kind == EntryKind::Directory)
        {
            return false;
        }
        // A frame may reveal a nested directory. Seed any intermediate
        // breadcrumb views so returning to them still focuses the way back in.
        let mut child = id;
        let mut ancestors = Vec::new();
        while let Some(parent) = snapshot.entry(child).and_then(|entry| entry.parent) {
            if parent == self.root {
                for (parent, child) in ancestors {
                    if let MapEntry::Vacant(view) = self.views.entry(parent) {
                        view.insert(DirectoryView {
                            selected: Some(TileId::Entry(child)),
                            ..DirectoryView::default()
                        });
                    }
                }
                self.select(TileId::Entry(id));
                self.record_page();
                self.views.entry(id).or_default();
                self.root = id;
                self.group = None;
                return true;
            }
            ancestors.push((parent, child));
            child = parent;
        }
        false
    }

    pub fn back(&mut self, snapshot: &Snapshot) -> bool {
        if self.group.is_some() {
            return self.history_back();
        }
        if self.root == self.browse_root() {
            let Some(previous) = self.promotions.pop() else {
                return false;
            };
            self.root = previous.previous_view;
            self.views.entry(self.root).or_default();
            return true;
        }
        snapshot
            .entry(self.root)
            .and_then(|entry| entry.parent)
            .is_some_and(|parent| self.go_to_ancestor(snapshot, parent))
    }

    pub(super) fn promote(&mut self, snapshot: &Snapshot, id: EntryId) -> bool {
        if id == self.browse_root()
            || !snapshot
                .entry(id)
                .is_some_and(|entry| entry.kind == EntryKind::Directory)
            || !under(snapshot, id, self.browse_root())
        {
            return false;
        }
        self.record_page();
        self.promotions.push(BrowsePromotion {
            root: id,
            previous_view: self.root,
        });
        self.root = id;
        self.group = None;
        self.views.entry(id).or_default();
        true
    }

    pub(super) fn jump(&mut self, snapshot: &Snapshot, id: EntryId) {
        let Some(entry) = snapshot.entry(id) else {
            return;
        };
        let previous = self.page();
        let history_len = self.previous.len();
        if !under(snapshot, id, self.browse_root()) {
            self.promotions.clear();
        }
        self.root = self.browse_root();
        self.group = None;
        if let Some(parent) = entry.parent {
            if entry.kind == EntryKind::Directory {
                self.open_directory(snapshot, id);
            } else {
                self.open_directory(snapshot, parent);
                self.select(TileId::Entry(id));
            }
        }
        self.previous.truncate(history_len);
        self.previous.push(previous);
        self.next.clear();
    }

    pub fn go_to_ancestor(&mut self, snapshot: &Snapshot, id: EntryId) -> bool {
        if !under(snapshot, id, self.browse_root()) {
            return false;
        }
        if id == self.root && self.group.is_some() {
            self.record_page();
            self.group = None;
            self.views.entry(id).or_default();
            return true;
        }
        let mut child = self.root;
        while let Some(parent) = snapshot.entry(child).and_then(|entry| entry.parent) {
            if parent == id {
                self.record_page();
                self.views.entry(parent).or_insert(DirectoryView {
                    selected: Some(TileId::Entry(child)),
                    ..DirectoryView::default()
                });
                self.root = parent;
                self.group = None;
                return true;
            }
            child = parent;
        }
        false
    }

    fn current(&mut self) -> &mut DirectoryView {
        if self.group.is_some() {
            &mut self.group_view
        } else {
            self.views
                .get_mut(&self.root)
                .expect("current directory view")
        }
    }

    fn view(&self) -> &DirectoryView {
        if self.group.is_some() {
            &self.group_view
        } else {
            &self.views[&self.root]
        }
    }

    pub(super) fn group(&self) -> Option<(TileId, &[EntryId])> {
        self.group
            .as_ref()
            .map(|(id, entries)| (*id, entries.as_ref()))
    }

    pub(super) fn open_group(&mut self, id: TileId, members: Vec<EntryId>) {
        self.record_page();
        if let TileId::Group(group) = id {
            self.root = group.parent;
        }
        self.group = Some((id, members.into()));
        self.group_view = DirectoryView::default();
    }

    fn page(&self) -> Page {
        Page {
            root: self.root,
            group: self.group.clone(),
            view: *self.view(),
            promotions: self.promotions.clone(),
        }
    }

    fn record_page(&mut self) {
        self.previous.push(self.page());
        self.next.clear();
    }

    fn restore(&mut self, page: Page) {
        self.root = page.root;
        self.group = page.group;
        self.promotions = page.promotions;
        self.views.entry(self.root).or_default();
        *self.current() = page.view;
    }

    pub(super) fn history_back(&mut self) -> bool {
        let Some(page) = self.previous.pop() else {
            return false;
        };
        self.next.push(self.page());
        self.restore(page);
        true
    }

    pub(super) fn history_forward(&mut self) -> bool {
        let Some(page) = self.next.pop() else {
            return false;
        };
        self.previous.push(self.page());
        self.restore(page);
        true
    }
}

fn under(snapshot: &Snapshot, entry: EntryId, root: EntryId) -> bool {
    snapshot
        .entry(entry)
        .zip(snapshot.entry(root))
        .is_some_and(|(entry, root)| entry.path.starts_with(&root.path))
}

/// Bounds of the frontmost cells that a viewer can actually select. A fully
/// covered ancestor has no focus target in this frame.
#[derive(Default)]
pub struct VisibleTiles {
    bounds: Vec<(TileId, CellRect)>,
    first: HashMap<TileId, (u16, u16)>,
}

impl VisibleTiles {
    pub fn new(frame: &TerminalFrame, pane: CellRect) -> Self {
        let width = usize::from(pane.right - pane.left);
        let height = usize::from(pane.bottom - pane.top);
        let mut cells = vec![None; width * height];
        for (index, tile) in frame.tiles().iter().enumerate() {
            let rect = tile.rect;
            for row in rect.top.max(pane.top)..rect.bottom.min(pane.bottom) {
                let offset = usize::from(row - pane.top) * width;
                for column in rect.left.max(pane.left)..rect.right.min(pane.right) {
                    cells[offset + usize::from(column - pane.left)] = Some(index);
                }
            }
        }
        let mut bounds: Vec<Option<CellRect>> = vec![None; frame.tiles().len()];
        let mut first = HashMap::new();
        for (offset, index) in cells.into_iter().enumerate() {
            if let Some(index) = index {
                let x = pane.left + (offset % width) as u16;
                let y = pane.top + (offset / width) as u16;
                if bounds[index].is_none() {
                    first.entry(frame.tiles()[index].id).or_insert((x, y));
                }
                let rect = bounds[index].get_or_insert(CellRect {
                    left: x,
                    top: y,
                    right: x + 1,
                    bottom: y + 1,
                });
                rect.left = rect.left.min(x);
                rect.top = rect.top.min(y);
                rect.right = rect.right.max(x + 1);
                rect.bottom = rect.bottom.max(y + 1);
            }
        }
        Self {
            first,
            bounds: frame
                .tiles()
                .iter()
                .zip(bounds)
                .filter_map(|(tile, rect)| rect.map(|rect| (tile.id, rect)))
                .collect(),
        }
    }

    pub(super) fn first_cell(&self, selected: TileId) -> Option<(u16, u16)> {
        self.first.get(&selected).copied()
    }

    pub fn anchor(&self, selected: TileId, pane: CellRect) -> Option<(f64, f64)> {
        let (x, y) = center(self.rect(selected)?);
        Some((
            (x - f64::from(pane.left)) / f64::from(pane.right - pane.left),
            (y - f64::from(pane.top)) / f64::from(pane.bottom - pane.top),
        ))
    }

    pub fn rect(&self, selected: TileId) -> Option<CellRect> {
        self.bounds
            .iter()
            .find(|(id, _)| *id == selected)
            .map(|(_, rect)| *rect)
    }

    pub fn next(&self, current: Option<TileId>, direction: Direction) -> Option<TileId> {
        let Some(origin) = current.and_then(|id| self.rect(id)) else {
            return self
                .bounds
                .iter()
                .min_by_key(|(_, rect)| (rect.top, rect.left))
                .map(|(id, _)| *id);
        };
        let (from, cross) = direction.axes(center(origin));
        self.bounds
            .iter()
            .filter_map(|(id, rect)| {
                let (to, across) = direction.axes(center(*rect));
                let advance = to - from;
                (advance > 0.0)
                    .then(|| (*id, advance.hypot(across - cross), (across - cross).abs()))
            })
            .min_by(|a, b| a.1.total_cmp(&b.1).then(a.2.total_cmp(&b.2)))
            .map(|(id, _, _)| id)
    }
}

fn center(rect: CellRect) -> (f64, f64) {
    (
        (f64::from(rect.left) + f64::from(rect.right)) * 0.5,
        (f64::from(rect.top) + f64::from(rect.bottom)) * 0.5,
    )
}
