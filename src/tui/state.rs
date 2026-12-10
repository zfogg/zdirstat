use std::{
    collections::{HashMap, hash_map::Entry as MapEntry},
    sync::Arc,
};

use crate::{
    index::Revision,
    map::{CellRect, TerminalFrame, TileId},
    snapshot::{Entry, EntryId, EntryKind, ObjectId, Snapshot},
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

#[derive(Clone)]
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

/// A page to fetch before changing the map's visible history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryTarget {
    pub directory: EntryId,
    pub selection: Option<EntryId>,
    pub revision: Revision,
    pub cursor: HistoryCursor,
}

/// The cursor identifying the displayed page within a directory.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HistoryCursor {
    pub after: Option<EntryId>,
    pub before: Option<EntryId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryDirection {
    Back,
    Forward,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HistoryError {
    Empty,
    StaleRevision,
    MissingEntry(EntryId),
    UnresolvedEntry(EntryId),
    ReplacedEntry(EntryId),
    InvalidFallback,
    TooManyInterests,
}

#[derive(Clone)]
struct PageIdentity {
    entry: Entry,
    id: EntryId,
    path: std::path::PathBuf,
    kind: EntryKind,
    object: Option<ObjectId>,
    created_at: Option<std::time::SystemTime>,
}

impl PageIdentity {
    fn from_entry(entry: &Entry) -> Self {
        Self {
            entry: entry.clone(),
            id: entry.id,
            path: entry.path.clone(),
            kind: entry.kind,
            object: entry.object,
            created_at: entry.created_at,
        }
    }

    fn validate(&self, snapshot: &Snapshot) -> Result<(), HistoryError> {
        let entry = snapshot
            .entry(self.id)
            .ok_or(HistoryError::MissingEntry(self.id))?;
        if self.object.is_none() || entry.object.is_none() {
            return Err(HistoryError::UnresolvedEntry(self.id));
        }
        if entry.path != self.path
            || entry.kind != self.kind
            || entry.object != self.object
            || self
                .created_at
                .zip(entry.created_at)
                .is_some_and(|(before, after)| before != after)
        {
            return Err(HistoryError::ReplacedEntry(self.id));
        }
        Ok(())
    }
}

#[derive(Clone)]
struct SavedPage {
    revision: Revision,
    page: Page,
    identities: Vec<PageIdentity>,
    cursor: HistoryCursor,
}

/// Bounded history for snapshots that contain only one indexed directory page.
///
/// Capture the old visible page before requesting a different one. For history
/// navigation, fetch the target at the requested revision and call `restore`
/// only after the page and its ancestry have arrived.
#[derive(Default)]
pub struct PagedHistory {
    previous: Vec<SavedPage>,
    next: Vec<SavedPage>,
    cursor: HistoryCursor,
}

impl PagedHistory {
    const LIMIT: usize = 64;

    fn capture(
        state: &MapState,
        snapshot: &Snapshot,
        cursor: HistoryCursor,
        revision: Revision,
    ) -> Result<SavedPage, HistoryError> {
        let page = state.page();
        let mut ids = vec![state.scan_root, page.root];
        for promotion in &page.promotions {
            ids.extend([promotion.root, promotion.previous_view]);
        }
        match page.view.selected {
            Some(TileId::Entry(id)) => ids.push(id),
            Some(TileId::Group(group)) => ids.extend([group.parent, group.anchor]),
            None => {}
        }
        if let Some((TileId::Group(group), members)) = &page.group {
            ids.extend([group.parent, group.anchor]);
            ids.extend(members.iter().copied());
        }
        ids.sort_unstable();
        ids.dedup();
        if ids.len() > super::paged_projection::MAX_TRACKED {
            return Err(HistoryError::TooManyInterests);
        }
        let identities = ids
            .into_iter()
            .map(|id| {
                snapshot
                    .entry(id)
                    .map(PageIdentity::from_entry)
                    .ok_or(HistoryError::MissingEntry(id))
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(SavedPage {
            revision,
            page,
            identities,
            cursor,
        })
    }

    /// Return only evidence actually captured at this watermark. Older saved
    /// pages require ordered replay before they can be offered as interests.
    pub fn interests_at(&self, revision: Revision) -> Result<Vec<Entry>, HistoryError> {
        let mut entries = std::collections::BTreeMap::new();
        for page in self.previous.iter().chain(&self.next) {
            if page.revision != revision {
                return Err(HistoryError::StaleRevision);
            }
            for identity in &page.identities {
                if identity.object.is_none() {
                    return Err(HistoryError::UnresolvedEntry(identity.id));
                }
                if let Some(old) = entries.insert(identity.id, identity.entry.clone())
                    && old != identity.entry
                {
                    return Err(HistoryError::ReplacedEntry(identity.id));
                }
                if entries.len() > super::paged_projection::MAX_TRACKED {
                    return Err(HistoryError::TooManyInterests);
                }
            }
        }
        Ok(entries.into_values().collect())
    }

    /// Add the visible directory, selection, groups, and promoted roots to
    /// same-watermark history evidence without treating absent entries as gone.
    pub fn view_interests_at(
        &self,
        state: &MapState,
        snapshot: &Snapshot,
        revision: Revision,
    ) -> Result<Vec<Entry>, HistoryError> {
        let mut entries: std::collections::BTreeMap<_, _> = self
            .interests_at(revision)?
            .into_iter()
            .map(|entry| (entry.id, entry))
            .collect();
        let visible = Self::capture(state, snapshot, self.cursor, revision)?;
        for identity in visible.identities {
            if identity.object.is_none() {
                return Err(HistoryError::UnresolvedEntry(identity.id));
            }
            if let Some(old) = entries.insert(identity.id, identity.entry.clone())
                && old != identity.entry
            {
                return Err(HistoryError::ReplacedEntry(identity.id));
            }
            if entries.len() > super::paged_projection::MAX_TRACKED {
                return Err(HistoryError::TooManyInterests);
            }
        }
        Ok(entries.into_values().collect())
    }

    /// Advance saved identities only from the ordered worker post-images.
    /// Any page with missing, changed or unproven evidence is discarded.
    pub(super) fn advance_interests(
        &mut self,
        from: Revision,
        to: Revision,
        entries: &[Entry],
        changes: &[super::paged_projection::IdentityChange],
    ) -> usize {
        let by_id: std::collections::BTreeMap<_, _> =
            entries.iter().map(|entry| (entry.id, entry)).collect();
        let before = self.previous.len() + self.next.len();
        if to < from {
            self.previous.clear();
            self.next.clear();
            return before;
        }
        for stack in [&mut self.previous, &mut self.next] {
            stack.retain_mut(|page| {
                if page.revision != from {
                    return false;
                }
                let mut identities = Vec::with_capacity(page.identities.len());
                for old in &page.identities {
                    if changes.iter().any(|change| {
                        change.id == old.id
                            && (change.disappeared
                                || change.replaced
                                || change.moved
                                || change.unresolved)
                    }) {
                        return false;
                    }
                    let Some(entry) = by_id.get(&old.id) else {
                        return false;
                    };
                    if old.object.is_none()
                        || entry.object != old.object
                        || entry.path != old.path
                        || entry.kind != old.kind
                        || old
                            .created_at
                            .zip(entry.created_at)
                            .is_some_and(|(before, after)| before != after)
                    {
                        return false;
                    }
                    identities.push(PageIdentity::from_entry(entry));
                }
                page.identities = identities;
                page.revision = to;
                true
            });
        }
        before - self.previous.len() - self.next.len()
    }

    /// Set the cursor from the request associated with the displayed frame.
    pub fn set_cursor(&mut self, cursor: HistoryCursor) {
        self.cursor = cursor;
    }

    fn push(stack: &mut Vec<SavedPage>, page: SavedPage) {
        if stack.len() == Self::LIMIT {
            stack.remove(0);
        }
        stack.push(page);
    }

    /// Record a successful transition to another page.
    pub fn record(
        &mut self,
        state: &MapState,
        snapshot: &Snapshot,
        revision: Revision,
    ) -> Result<(), HistoryError> {
        let saved = Self::capture(state, snapshot, self.cursor, revision)?;
        Self::push(&mut self.previous, saved);
        self.next.clear();
        Ok(())
    }

    /// Install a fetched page only after validating its directory against the
    /// currently displayed snapshot and the requested revision.
    pub fn install(
        &mut self,
        state: &mut MapState,
        current: &Snapshot,
        fetched: &Snapshot,
        directory: EntryId,
        requested_revision: Revision,
        received_revision: Revision,
    ) -> Result<(), HistoryError> {
        if requested_revision != received_revision {
            return Err(HistoryError::StaleRevision);
        }
        if fetched.root().id != state.scan_root {
            return Err(HistoryError::ReplacedEntry(state.scan_root));
        }
        let scan_root = current
            .entry(state.scan_root)
            .ok_or(HistoryError::MissingEntry(state.scan_root))?;
        PageIdentity::from_entry(scan_root).validate(fetched)?;
        let original = current
            .entry(directory)
            .ok_or(HistoryError::MissingEntry(directory))?;
        PageIdentity::from_entry(original).validate(fetched)?;
        if original.kind != EntryKind::Directory {
            return Err(HistoryError::ReplacedEntry(directory));
        }
        let mut promotions = state.promotions.clone();
        if !under(fetched, directory, state.browse_root())
            && promotions
                .last()
                .is_some_and(|promotion| promotion.previous_view == directory)
        {
            promotions.pop();
        }
        for promotion in &promotions {
            for id in [promotion.root, promotion.previous_view] {
                let entry = current.entry(id).ok_or(HistoryError::MissingEntry(id))?;
                PageIdentity::from_entry(entry).validate(fetched)?;
            }
        }
        let browse_root = promotions
            .last()
            .map_or(state.scan_root, |promotion| promotion.root);
        if !under(fetched, directory, browse_root) {
            return Err(HistoryError::ReplacedEntry(directory));
        }
        self.record(state, current, requested_revision)?;
        let mut view = state.views.get(&directory).copied().unwrap_or_default();
        if let Some(TileId::Entry(selected)) = view.selected {
            let valid = current
                .entry(selected)
                .is_some_and(|old| PageIdentity::from_entry(old).validate(fetched).is_ok());
            if !valid {
                view.selected = None;
            }
        } else {
            view.selected = None;
        }
        state.scan_root = fetched.root().id;
        state.root = directory;
        state.promotions = promotions;
        state.group = None;
        state.views.clear();
        state.views.insert(directory, view);
        state.previous.clear();
        state.next.clear();
        Ok(())
    }

    /// Promote a fetched directory after validating it, without changing the
    /// visible state while the page request is in flight.
    pub fn install_promoted(
        &mut self,
        state: &mut MapState,
        current: &Snapshot,
        fetched: &Snapshot,
        directory: EntryId,
        requested_revision: Revision,
        received_revision: Revision,
    ) -> Result<(), HistoryError> {
        if directory == state.browse_root() {
            return Err(HistoryError::ReplacedEntry(directory));
        }
        let previous_view = state.root;
        self.install(
            state,
            current,
            fetched,
            directory,
            requested_revision,
            received_revision,
        )?;
        state.promotions.push(BrowsePromotion {
            root: directory,
            previous_view,
        });
        Ok(())
    }

    /// Discard a history target after the index confirms that it no longer exists.
    pub fn discard(&mut self, direction: HistoryDirection) -> Result<(), HistoryError> {
        match direction {
            HistoryDirection::Back => self.previous.pop(),
            HistoryDirection::Forward => self.next.pop(),
        }
        .map(|_| ())
        .ok_or(HistoryError::Empty)
    }

    /// Describe the page to fetch, pinning the request to the caller's revision.
    pub fn target(
        &self,
        direction: HistoryDirection,
        revision: Revision,
    ) -> Result<HistoryTarget, HistoryError> {
        let saved = match direction {
            HistoryDirection::Back => self.previous.last(),
            HistoryDirection::Forward => self.next.last(),
        }
        .ok_or(HistoryError::Empty)?;
        let selection = match saved.page.view.selected {
            Some(TileId::Entry(id)) => Some(id),
            Some(TileId::Group(group)) => Some(group.anchor),
            _ => None,
        };
        Ok(HistoryTarget {
            directory: saved.page.root,
            selection,
            revision,
            cursor: saved.cursor,
        })
    }

    /// Validate a fetched page before restoring history. On error the current
    /// state and both history stacks stay unchanged.
    pub fn restore(
        &mut self,
        state: &mut MapState,
        current: &Snapshot,
        fetched: &Snapshot,
        direction: HistoryDirection,
        requested: &HistoryTarget,
        revision: Revision,
    ) -> Result<(), HistoryError> {
        self.restore_inner(
            state, current, fetched, direction, requested, revision, None,
        )
    }

    /// Restore after a pinned index lookup confirms that the selected entry was
    /// deleted. A page omitting an entry is not itself proof of deletion.
    pub fn restore_without_selection(
        &mut self,
        state: &mut MapState,
        current: &Snapshot,
        fetched: &Snapshot,
        direction: HistoryDirection,
        requested: &HistoryTarget,
        revision: Revision,
    ) -> Result<(), HistoryError> {
        let missing = requested.selection.ok_or(HistoryError::InvalidFallback)?;
        self.restore_inner(
            state,
            current,
            fetched,
            direction,
            requested,
            revision,
            Some(missing),
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Restoration validates the frame and its request together"
    )]
    fn restore_inner(
        &mut self,
        state: &mut MapState,
        current: &Snapshot,
        fetched: &Snapshot,
        direction: HistoryDirection,
        requested: &HistoryTarget,
        revision: Revision,
        missing: Option<EntryId>,
    ) -> Result<(), HistoryError> {
        if requested.revision != revision {
            return Err(HistoryError::StaleRevision);
        }
        if fetched.root().id != state.scan_root {
            return Err(HistoryError::ReplacedEntry(state.scan_root));
        }
        if self.target(direction, revision)? != *requested {
            return Err(HistoryError::StaleRevision);
        }
        let saved = match direction {
            HistoryDirection::Back => self.previous.last(),
            HistoryDirection::Forward => self.next.last(),
        }
        .ok_or(HistoryError::Empty)?;
        if let Some(id) = missing {
            let selected = saved.page.view.selected == Some(TileId::Entry(id));
            let required = id == state.scan_root
                || id == saved.page.root
                || saved
                    .page
                    .promotions
                    .iter()
                    .any(|p| p.root == id || p.previous_view == id)
                || saved
                    .page
                    .group
                    .as_ref()
                    .is_some_and(|(_, members)| members.contains(&id));
            if !selected || required || fetched.entry(id).is_some() {
                return Err(HistoryError::InvalidFallback);
            }
        }
        for identity in &saved.identities {
            if Some(identity.id) == missing {
                continue;
            }
            identity.validate(fetched)?;
        }
        let root = fetched
            .entry(saved.page.root)
            .ok_or(HistoryError::MissingEntry(saved.page.root))?;
        if root.kind != EntryKind::Directory {
            return Err(HistoryError::ReplacedEntry(root.id));
        }
        let current = Self::capture(state, current, self.cursor, revision)?;
        let saved = match direction {
            HistoryDirection::Back => {
                let saved = self.previous.pop().expect("validated history");
                Self::push(&mut self.next, current);
                saved
            }
            HistoryDirection::Forward => {
                let saved = self.next.pop().expect("validated history");
                Self::push(&mut self.previous, current);
                saved
            }
        };
        self.cursor = saved.cursor;
        state.scan_root = fetched.root().id;
        state.views.clear();
        state.previous.clear();
        state.next.clear();
        let mut page = saved.page;
        if missing.is_some() {
            page.view.selected = None;
        }
        state.restore(page);
        Ok(())
    }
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
                .filter(|member| member.parent == Some(group.parent))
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

    /// Replace the entire view with an ephemeral, read-only indexed page.
    /// No selection, promotion, viewport or history from another page survives.
    pub(super) fn install_untrusted_page(
        &mut self,
        snapshot: &Snapshot,
        directory: EntryId,
    ) -> bool {
        if !snapshot
            .entry(directory)
            .is_some_and(|entry| entry.kind == EntryKind::Directory)
        {
            return false;
        }
        *self = Self::new(snapshot);
        self.root = directory;
        self.views.entry(directory).or_default();
        true
    }

    /// Move to a previously displayed ancestor after its identity was proven by
    /// ordered index replay. Never remap an evicted or invalidated identity by path.
    pub(super) fn recover_ancestor(
        &mut self,
        before: &Snapshot,
        after: &Snapshot,
        target: &Entry,
        invalidated: &std::collections::HashSet<EntryId>,
    ) -> bool {
        let same = |old: &Entry, new: &Entry| {
            old.id == new.id
                && old.path == new.path
                && old.kind == new.kind
                && old.object.is_some()
                && old.object == new.object
                && old
                    .created_at
                    .zip(new.created_at)
                    .is_none_or(|(a, b)| a == b)
                && !old.stale
                && !new.stale
                && !invalidated.contains(&old.id)
        };
        if target.kind != EntryKind::Directory
            || !std::iter::successors(Some(self.root), |id| before.entry(*id)?.parent)
                .any(|id| id == target.id)
            || !before
                .entry(target.id)
                .is_some_and(|entry| same(target, entry))
            || !after
                .entry(target.id)
                .is_some_and(|entry| same(target, entry))
            || !same(before.root(), after.root())
        {
            return false;
        }
        let viewport = self.viewport();
        let old_selected = self.selection();
        self.promotions.retain(|promotion| {
            before
                .entry(promotion.root)
                .zip(after.entry(promotion.root))
                .is_some_and(|(old, new)| same(old, new) && target.path.starts_with(&new.path))
                && before
                    .entry(promotion.previous_view)
                    .zip(after.entry(promotion.previous_view))
                    .is_some_and(|(old, new)| same(old, new))
        });
        self.views.retain(|id, _| {
            before
                .entry(*id)
                .zip(after.entry(*id))
                .is_some_and(|(old, new)| same(old, new))
        });
        self.scan_root = after.root().id;
        self.root = target.id;
        self.group = None;
        self.group_view = DirectoryView::default();
        self.previous.clear();
        self.next.clear();
        let selected = match old_selected {
            Some(TileId::Entry(id)) => before
                .entry(id)
                .zip(after.entry(id))
                .filter(|(old, new)| same(old, new) && new.parent == Some(target.id))
                .map(|(_, entry)| entry.id),
            _ => None,
        }
        .or_else(|| {
            after
                .children(target.id)
                .filter(|entry| !invalidated.contains(&entry.id))
                .min_by_key(|entry| &entry.path)
                .map(|entry| entry.id)
        });
        let view = self.views.entry(target.id).or_default();
        view.viewport = viewport;
        view.selected = selected.map(TileId::Entry);
        true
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

    pub(super) fn leave_group_for_refresh(&mut self, selection: Option<EntryId>) {
        let viewport = self.group_view.viewport;
        if let Some((group, _)) = self.group.take() {
            let keep = |page: &Page| page.group.as_ref().is_none_or(|(id, _)| *id != group);
            self.previous.retain(keep);
            self.next.retain(keep);
        }
        let view = self.views.entry(self.root).or_default();
        view.viewport = viewport;
        view.selected = selection.map(TileId::Entry);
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

#[cfg(test)]
mod paged_history_tests {
    use super::*;
    use crate::snapshot::{ByteAttribution, ByteSizes, Bytes, Counts, Coverage, SnapshotTimes};
    use std::{path::PathBuf, time::UNIX_EPOCH};

    fn entry(id: u64, parent: Option<u64>, path: &str, kind: EntryKind) -> Entry {
        let bytes = ByteSizes {
            apparent: Bytes::Known(1),
            allocated: Bytes::Known(1),
        };
        Entry {
            id: EntryId(id),
            parent: parent.map(EntryId),
            path: PathBuf::from(path),
            kind,
            object: Some(ObjectId {
                volume: 1,
                file: u128::from(id),
            }),
            observed_bytes: bytes,
            subtree_bytes: bytes,
            descendants: Counts::default(),
            observed_at: None,
            modified_at: None,
            created_at: None,
            coverage: Coverage::Complete,
            stale: false,
        }
    }

    fn page(children: impl IntoIterator<Item = Entry>) -> Snapshot {
        let root = entry(1, None, "root", EntryKind::Directory);
        Snapshot::new(
            root.id,
            std::iter::once(root).chain(children),
            SnapshotTimes {
                started_at: UNIX_EPOCH,
                finished_at: UNIX_EPOCH,
                reference_at: UNIX_EPOCH,
            },
            ByteAttribution::OncePerObject,
            Vec::new(),
        )
        .unwrap()
    }

    #[test]
    fn history_advances_only_with_complete_unchanged_ordered_evidence() {
        use crate::tui::paged_projection::IdentityChange;
        let file = entry(3, Some(1), "root/file", EntryKind::File);
        let snapshot = page([file.clone()]);
        let mut state = MapState::new(&snapshot);
        state.select(TileId::Entry(file.id));
        let mut history = PagedHistory::default();
        history.record(&state, &snapshot, Revision(7)).unwrap();
        let evidence = history
            .view_interests_at(&state, &snapshot, Revision(7))
            .unwrap();
        assert_eq!(
            history.advance_interests(Revision(7), Revision(8), &evidence, &[]),
            0
        );
        assert!(history.interests_at(Revision(8)).is_ok());
        let change = IdentityChange {
            id: file.id,
            disappeared: true,
            replaced: true,
            moved: false,
            unresolved: false,
        };
        assert_eq!(
            history.advance_interests(Revision(8), Revision(9), &evidence, &[change]),
            1
        );
        assert_eq!(
            history.target(HistoryDirection::Back, Revision(9)),
            Err(HistoryError::Empty)
        );
        history.record(&state, &snapshot, Revision(7)).unwrap();
        assert_eq!(
            history.advance_interests(Revision(7), Revision(8), &[], &[]),
            1
        );
    }

    #[test]
    fn saved_history_interests_require_matching_capture_watermarks_and_identity() {
        let file = entry(3, Some(1), "root/file", EntryKind::File);
        let snapshot = page([file.clone()]);
        let mut state = MapState::new(&snapshot);
        state.select(TileId::Entry(file.id));
        let mut history = PagedHistory::default();
        history.record(&state, &snapshot, Revision(7)).unwrap();
        history.record(&state, &snapshot, Revision(7)).unwrap();
        let entries = history
            .view_interests_at(&state, &snapshot, Revision(7))
            .unwrap();
        assert_eq!(entries.len(), 2);
        assert!(entries.contains(&file));
        assert_eq!(
            history.interests_at(Revision(8)),
            Err(HistoryError::StaleRevision)
        );
        let mut replaced = file.clone();
        replaced.object.as_mut().unwrap().file += 1;
        let changed = page([replaced]);
        history.record(&state, &changed, Revision(7)).unwrap();
        assert_eq!(
            history.interests_at(Revision(7)),
            Err(HistoryError::ReplacedEntry(file.id))
        );
        let mut unknown = file;
        unknown.object = None;
        let unknown_snapshot = page([unknown.clone()]);
        let mut unknown_history = PagedHistory::default();
        unknown_history
            .record(&state, &unknown_snapshot, Revision(7))
            .unwrap();
        assert_eq!(
            unknown_history.interests_at(Revision(7)),
            Err(HistoryError::UnresolvedEntry(unknown.id))
        );
    }

    #[test]
    fn retained_identity_requires_object_and_checks_available_birth_times() {
        let file = entry(2, Some(1), "root/file", EntryKind::File);
        let identity = PageIdentity::from_entry(&file);
        assert!(identity.validate(&page([file.clone()])).is_ok());
        let mut missing = file.clone();
        missing.object = None;
        assert_eq!(
            identity.validate(&page([missing.clone()])),
            Err(HistoryError::UnresolvedEntry(file.id))
        );
        assert_eq!(
            PageIdentity::from_entry(&missing).validate(&page([file.clone()])),
            Err(HistoryError::UnresolvedEntry(file.id))
        );
        let mut before = file.clone();
        before.created_at = Some(UNIX_EPOCH + std::time::Duration::from_secs(5));
        let mut after = before.clone();
        after.created_at = Some(UNIX_EPOCH + std::time::Duration::from_secs(6));
        assert_eq!(
            PageIdentity::from_entry(&before).validate(&page([after])),
            Err(HistoryError::ReplacedEntry(file.id))
        );
        assert!(
            PageIdentity::from_entry(&before)
                .validate(&page([file.clone()]))
                .is_ok()
        );
        assert!(
            PageIdentity::from_entry(&file)
                .validate(&page([before]))
                .is_ok()
        );
    }

    #[test]
    fn untrusted_page_discards_prior_selection_and_navigation() {
        let dir = entry(2, Some(1), "root/dir", EntryKind::Directory);
        let file = entry(3, Some(2), "root/dir/file", EntryKind::File);
        let snapshot = page([dir.clone(), file]);
        let mut state = MapState::new(&snapshot);
        state.select(TileId::Entry(dir.id));
        state.viewport_mut().zoom(true, (0.5, 0.5));
        assert!(state.install_untrusted_page(&snapshot, dir.id));
        assert_eq!(state.root(), dir.id);
        assert_eq!(state.browse_root(), snapshot.root().id);
        assert_eq!(state.selection(), None);
        assert_eq!(state.viewport(), Viewport::default());
        assert!(!state.history_back());
        assert!(!state.history_forward());
    }

    #[test]
    fn ancestor_recovery_preserves_verified_unrelated_indexed_history() {
        use crate::tui::paged_projection::IdentityChange;
        let a = entry(2, Some(1), "root/a", EntryKind::Directory);
        let b = entry(3, Some(2), "root/a/b", EntryKind::Directory);
        let old = page([a.clone(), b.clone()]);
        let new = page([a.clone()]);
        let mut state = MapState::new(&old);
        let mut history = PagedHistory::default();
        state.select(TileId::Entry(a.id));
        history
            .install(&mut state, &old, &old, a.id, Revision(7), Revision(7))
            .unwrap();
        state.select(TileId::Entry(b.id));
        history
            .install(&mut state, &old, &old, b.id, Revision(7), Revision(7))
            .unwrap();
        let invalidated = std::collections::HashSet::from([b.id]);
        assert!(state.recover_ancestor(&old, &new, &a, &invalidated));
        let change = IdentityChange {
            id: b.id,
            disappeared: true,
            replaced: false,
            moved: false,
            unresolved: false,
        };
        let evidence: Vec<_> = new.entries().cloned().collect();
        assert_eq!(
            history.advance_interests(Revision(7), Revision(8), &evidence, &[change]),
            1
        );
        let target = history.target(HistoryDirection::Back, Revision(8)).unwrap();
        assert_eq!(target.directory, new.root().id);
        history
            .restore(
                &mut state,
                &new,
                &new,
                HistoryDirection::Back,
                &target,
                Revision(8),
            )
            .unwrap();
        assert_eq!(state.root(), new.root().id);
        assert_eq!(state.selection(), Some(TileId::Entry(a.id)));
    }

    #[test]
    fn history_refetches_evicted_pages_without_drawing_a_missing_root() {
        let directory = entry(2, Some(1), "root/dir", EntryKind::Directory);
        let file = entry(3, Some(2), "root/dir/file", EntryKind::File);
        let outer = page([directory.clone()]);
        let inner = page([directory.clone(), file.clone()]);
        let mut state = MapState::new(&outer);
        state.select(TileId::Entry(directory.id));
        state.viewport_mut().zoom(true, (0.5, 0.5));
        let viewport = state.viewport();
        let mut history = PagedHistory::default();
        history
            .install(
                &mut state,
                &outer,
                &inner,
                directory.id,
                Revision(7),
                Revision(7),
            )
            .unwrap();
        state.select(TileId::Entry(file.id));
        let target = history.target(HistoryDirection::Back, Revision(7)).unwrap();
        assert_eq!(target.directory, outer.root().id);
        history
            .restore(
                &mut state,
                &inner,
                &outer,
                HistoryDirection::Back,
                &target,
                Revision(7),
            )
            .unwrap();
        assert_eq!(state.root(), outer.root().id);
        assert_eq!(state.selection(), Some(TileId::Entry(directory.id)));
        assert_eq!(state.viewport(), viewport);
        let target = history
            .target(HistoryDirection::Forward, Revision(7))
            .unwrap();
        assert_eq!(target.selection, Some(file.id));
        assert_eq!(
            history.restore(
                &mut state,
                &outer,
                &inner,
                HistoryDirection::Forward,
                &target,
                Revision(8)
            ),
            Err(HistoryError::StaleRevision)
        );
        let mut replacement = file.clone();
        replacement.object = Some(ObjectId {
            volume: 1,
            file: 999,
        });
        assert_eq!(
            history.restore(
                &mut state,
                &outer,
                &page([directory.clone(), replacement]),
                HistoryDirection::Forward,
                &target,
                Revision(7)
            ),
            Err(HistoryError::ReplacedEntry(file.id))
        );
        assert_eq!(
            history.restore(
                &mut state,
                &outer,
                &page([directory.clone()]),
                HistoryDirection::Forward,
                &target,
                Revision(7)
            ),
            Err(HistoryError::MissingEntry(file.id))
        );
        assert_eq!(state.root(), outer.root().id);
        history
            .restore(
                &mut state,
                &outer,
                &inner,
                HistoryDirection::Forward,
                &target,
                Revision(7),
            )
            .unwrap();
        assert_eq!(state.root(), directory.id);
        assert_eq!(state.selection(), Some(TileId::Entry(file.id)));
    }

    #[test]
    fn stale_deleted_and_replaced_entries_do_not_mutate_state() {
        let directory = entry(2, Some(1), "root/dir", EntryKind::Directory);
        let outer = page([directory.clone()]);
        let mut state = MapState::new(&outer);
        let mut history = PagedHistory::default();
        let empty = page([]);
        assert_eq!(
            history.install(
                &mut state,
                &outer,
                &outer,
                directory.id,
                Revision(2),
                Revision(3)
            ),
            Err(HistoryError::StaleRevision)
        );
        assert_eq!(
            history.install(
                &mut state,
                &outer,
                &empty,
                directory.id,
                Revision(2),
                Revision(2)
            ),
            Err(HistoryError::MissingEntry(directory.id))
        );
        let mut replacement = directory.clone();
        replacement.object = Some(ObjectId {
            volume: 1,
            file: 999,
        });
        assert_eq!(
            history.install(
                &mut state,
                &outer,
                &page([replacement]),
                directory.id,
                Revision(2),
                Revision(2)
            ),
            Err(HistoryError::ReplacedEntry(directory.id))
        );
        assert_eq!(state.root(), outer.root().id);
        assert_eq!(
            history.target(HistoryDirection::Back, Revision(2)),
            Err(HistoryError::Empty)
        );
    }

    #[test]
    fn same_directory_pages_keep_history_bounded_beyond_256_entries() {
        let children: Vec<_> = (0..300)
            .map(|n| entry(n + 2, Some(1), &format!("root/file{n}"), EntryKind::File))
            .collect();
        let first = page(children[..256].iter().cloned());
        let second = page(children[256..].iter().cloned());
        let mut state = MapState::new(&first);
        state.select(TileId::Entry(children[10].id));
        let mut history = PagedHistory::default();
        history
            .install(
                &mut state,
                &first,
                &second,
                EntryId(1),
                Revision(5),
                Revision(5),
            )
            .unwrap();
        assert_eq!(state.selection(), None);
        let second_cursor = HistoryCursor {
            after: Some(children[255].id),
            before: None,
        };
        history.set_cursor(second_cursor);
        state.select(TileId::Entry(children[299].id));
        let target = history.target(HistoryDirection::Back, Revision(5)).unwrap();
        assert_eq!(target.cursor, HistoryCursor::default());
        history
            .restore(
                &mut state,
                &second,
                &first,
                HistoryDirection::Back,
                &target,
                Revision(5),
            )
            .unwrap();
        assert_eq!(state.selection(), Some(TileId::Entry(children[10].id)));
        let target = history
            .target(HistoryDirection::Forward, Revision(5))
            .unwrap();
        assert_eq!(target.cursor, second_cursor);
        for _ in 0..100 {
            history.record(&state, &first, Revision(1)).unwrap();
        }
        assert_eq!(history.previous.len(), PagedHistory::LIMIT);
    }

    #[test]
    fn promoted_browse_root_survives_page_navigation() {
        let directory = entry(2, Some(1), "root/dir", EntryKind::Directory);
        let child = entry(3, Some(2), "root/dir/child", EntryKind::Directory);
        let outer = page([directory.clone()]);
        let inner = page([directory.clone(), child.clone()]);
        let nested = page([
            directory.clone(),
            child.clone(),
            entry(4, Some(3), "root/dir/child/file", EntryKind::File),
        ]);
        let mut state = MapState::new(&outer);
        assert!(state.promote(&outer, directory.id));
        let mut history = PagedHistory::default();
        history
            .install(
                &mut state,
                &inner,
                &nested,
                child.id,
                Revision(7),
                Revision(7),
            )
            .unwrap();
        assert_eq!(state.browse_root(), directory.id);
        let target = history.target(HistoryDirection::Back, Revision(7)).unwrap();
        history
            .restore(
                &mut state,
                &nested,
                &inner,
                HistoryDirection::Back,
                &target,
                Revision(7),
            )
            .unwrap();
        assert_eq!(state.root(), directory.id);
        assert_eq!(state.browse_root(), directory.id);
        history
            .install(
                &mut state,
                &inner,
                &outer,
                EntryId(1),
                Revision(7),
                Revision(7),
            )
            .unwrap();
        assert_eq!(state.root(), EntryId(1));
        assert_eq!(state.browse_root(), EntryId(1));
    }

    #[test]
    fn history_preserves_a_group_selection_for_layout_reconciliation() {
        let directory = entry(2, Some(1), "root/dir", EntryKind::Directory);
        let outer = page([directory.clone()]);
        let inner = page([
            directory.clone(),
            entry(3, Some(2), "root/dir/file", EntryKind::File),
        ]);
        let group = crate::map::GroupId {
            parent: EntryId(1),
            anchor: directory.id,
        };
        let mut state = MapState::new(&outer);
        state.select(TileId::Group(group));
        let mut history = PagedHistory::default();
        history
            .install(
                &mut state,
                &outer,
                &inner,
                directory.id,
                Revision(7),
                Revision(7),
            )
            .unwrap();
        let target = history.target(HistoryDirection::Back, Revision(7)).unwrap();
        assert_eq!(target.selection, Some(group.anchor));
        history
            .restore(
                &mut state,
                &inner,
                &outer,
                HistoryDirection::Back,
                &target,
                Revision(7),
            )
            .unwrap();
        assert_eq!(state.selection(), Some(TileId::Group(group)));
    }

    #[test]
    fn history_retains_cursor_when_no_tile_is_selected() {
        let snapshot = page([]);
        let state = MapState::new(&snapshot);
        let mut history = PagedHistory::default();
        let cursor = HistoryCursor {
            after: Some(EntryId(256)),
            before: None,
        };
        history.set_cursor(cursor);
        history.record(&state, &snapshot, Revision(1)).unwrap();
        let target = history.target(HistoryDirection::Back, Revision(1)).unwrap();
        assert_eq!(target.selection, None);
        assert_eq!(target.cursor, cursor);
    }

    #[test]
    fn promotion_is_installed_only_after_a_valid_page_arrives() {
        let directory = entry(2, Some(1), "root/dir", EntryKind::Directory);
        let outer = page([directory.clone()]);
        let inner = page([
            directory.clone(),
            entry(3, Some(2), "root/dir/file", EntryKind::File),
        ]);
        let mut state = MapState::new(&outer);
        let mut history = PagedHistory::default();
        assert_eq!(
            history.install_promoted(
                &mut state,
                &outer,
                &inner,
                directory.id,
                Revision(2),
                Revision(3)
            ),
            Err(HistoryError::StaleRevision)
        );
        assert_eq!(state.root(), outer.root().id);
        assert_eq!(state.browse_root(), outer.root().id);
        history
            .install_promoted(
                &mut state,
                &outer,
                &inner,
                directory.id,
                Revision(2),
                Revision(2),
            )
            .unwrap();
        assert_eq!(state.root(), directory.id);
        assert_eq!(state.browse_root(), directory.id);
        let target = history.target(HistoryDirection::Back, Revision(2)).unwrap();
        history
            .restore(
                &mut state,
                &inner,
                &outer,
                HistoryDirection::Back,
                &target,
                Revision(2),
            )
            .unwrap();
        assert_eq!(state.root(), outer.root().id);
        assert_eq!(state.browse_root(), outer.root().id);
    }

    #[test]
    fn confirmed_deleted_selection_restores_without_losing_the_directory() {
        let directory = entry(2, Some(1), "root/dir", EntryKind::Directory);
        let file = entry(3, Some(2), "root/dir/file", EntryKind::File);
        let outer = page([directory.clone()]);
        let inner = page([directory.clone(), file.clone()]);
        let without_file = page([directory.clone()]);
        let mut state = MapState::new(&outer);
        let mut history = PagedHistory::default();
        history
            .install_promoted(
                &mut state,
                &outer,
                &inner,
                directory.id,
                Revision(4),
                Revision(4),
            )
            .unwrap();
        state.select(TileId::Entry(file.id));
        let target = history.target(HistoryDirection::Back, Revision(4)).unwrap();
        history
            .restore(
                &mut state,
                &inner,
                &outer,
                HistoryDirection::Back,
                &target,
                Revision(4),
            )
            .unwrap();
        let forward = history
            .target(HistoryDirection::Forward, Revision(5))
            .unwrap();
        assert_eq!(
            history.restore_without_selection(
                &mut state,
                &outer,
                &inner,
                HistoryDirection::Forward,
                &forward,
                Revision(5)
            ),
            Err(HistoryError::InvalidFallback)
        );
        assert_eq!(state.root(), outer.root().id);
        assert_eq!(
            history.restore_without_selection(
                &mut state,
                &outer,
                &without_file,
                HistoryDirection::Forward,
                &forward,
                Revision(6)
            ),
            Err(HistoryError::StaleRevision)
        );
        history
            .restore_without_selection(
                &mut state,
                &outer,
                &without_file,
                HistoryDirection::Forward,
                &forward,
                Revision(5),
            )
            .unwrap();
        assert_eq!(state.root(), directory.id);
        assert_eq!(state.browse_root(), directory.id);
        assert_eq!(state.selection(), None);
        assert_eq!(
            history
                .target(HistoryDirection::Back, Revision(5))
                .unwrap()
                .directory,
            outer.root().id
        );
    }
}
