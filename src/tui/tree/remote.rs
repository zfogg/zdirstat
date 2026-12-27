//! Revision-pinned remote tree state. Network I/O belongs to the host worker.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use crate::file_type::IconStyle;
use crate::index::Revision;
use crate::palette::TerminalPalette;
use crate::snapshot::{ByteMetric, Entry, EntryId, EntryKind, ObjectId};
use crate::tui::paged_projection::{IdentityChange, MAX_TRACKED};
use crate::tui::panels::{MarkTarget, PaneIntent};

use super::{Expansion, TreeAction, TreeMotion, TreeQuery, TreeSort};

/// One request is bound to both a revision and a local generation. Responses
/// from an earlier query, source or revision cannot mutate the current tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirectoryFetch {
    pub generation: u64,
    pub revision: Revision,
    pub root: PathBuf,
    pub directory: EntryId,
    pub after: Option<EntryId>,
    pub before: Option<EntryId>,
    pub last: bool,
    pub sort: TreeSort,
    pub metric: ByteMetric,
    pub limit: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirectoryResult {
    pub revision: Revision,
    pub directory: Entry,
    pub children: Vec<Entry>,
    pub next: Option<EntryId>,
    pub previous: Option<EntryId>,
    pub total: u64,
}

/// The host resolves all search pages and ancestor chains at this revision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchFetch {
    pub generation: u64,
    pub revision: Revision,
    pub root: PathBuf,
    pub browse: EntryId,
    pub query: TreeQuery,
    pub position: SearchPosition,
    pub limit: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SearchPosition {
    First,
    After(String),
    Before(String),
    Last,
}

#[derive(Clone, Debug)]
pub struct SearchResult {
    pub revision: Revision,
    /// Cursor used to request this page. None identifies the first page.
    pub start_cursor: Option<String>,
    pub next: Option<String>,
    pub chains: Vec<Vec<Entry>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchError {
    Stale,
    InvalidPage,
    /// The current ancestry cannot fit in the bounded cache.
    Capacity,
}

/// Includes visible pages and cached ancestry; requests beyond this budget
/// evict offscreen subtrees rather than retaining the whole expanded tree.
pub const MAX_CACHED_ENTRIES: usize = 8192;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Identity {
    path: PathBuf,
    object: Option<ObjectId>,
    kind: EntryKind,
    created_at: Option<std::time::SystemTime>,
}

impl Identity {
    fn of(entry: &Entry) -> Self {
        Self {
            path: entry.path.clone(),
            object: entry.object,
            kind: entry.kind,
            created_at: entry.created_at,
        }
    }

    fn matches(&self, entry: &Entry) -> bool {
        self.object.is_some() && *self == Self::of(entry)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum WindowDirection {
    #[default]
    First,
    After(EntryId),
    Before(EntryId),
    Last,
}

#[derive(Default)]
struct Children {
    members: Vec<EntryId>,
    next: Option<EntryId>,
    previous: Option<EntryId>,
    total: Option<u64>,
    requested: Option<DirectoryFetch>,
    failed: Option<DirectoryFetch>,
    capacity_failed: bool,
    loaded: bool,
    fetch: Option<WindowDirection>,
    select_on_arrival: bool,
    navigation_origin: Option<EntryId>,
}

/// A row is either an actual entry or an explicit indication that the
/// expanded directory's children are being fetched.
#[derive(Clone, Copy, Debug)]
pub enum RemoteRow<'a> {
    Entry {
        entry: &'a Entry,
        depth: usize,
        expanded: bool,
    },
    Loading {
        parent: EntryId,
        depth: usize,
    },
    Gap {
        parent: EntryId,
        depth: usize,
        before: bool,
    },
    SearchGap {
        before: bool,
    },
}

pub struct RemoteTree {
    source_root: PathBuf,
    root_path: PathBuf,
    revision: Revision,
    generation: u64,
    root: EntryId,
    entries: BTreeMap<EntryId, Entry>,
    children: BTreeMap<EntryId, Children>,
    expanded: BTreeSet<EntryId>,
    selected: EntryId,
    first_row: usize,
    viewport_height: usize,
    end_pending: bool,
    page_pending: Option<(bool, usize, EntryId, bool)>,
    continuing_page: bool,
    metric: ByteMetric,
    sort: TreeSort,
    query: TreeQuery,
    search_request: Option<SearchFetch>,
    search_ready: bool,
    search_matches: BTreeSet<EntryId>,
    search_context: BTreeSet<EntryId>,
    search_only: BTreeSet<EntryId>,
    search_start: Option<String>,
    search_next: Option<String>,
    search_origin: Option<EntryId>,
    search_select_match: bool,
    search_retry: Option<SearchFetch>,
    search_capacity: bool,
    before_search_restoration: Option<(Vec<Identity>, Vec<Identity>)>,
    before_search_revision: Option<Revision>,
    recursive: BTreeSet<PathBuf>,
    recursive_capacity: bool,
    saved_expanded: Vec<Identity>,
    saved_cursor: Vec<Identity>,
    invalidated: BTreeMap<EntryId, Option<PathBuf>>,
    untrusted: bool,
    saved_revision: Option<Revision>,
}

impl RemoteTree {
    pub fn new(root: Entry, revision: Revision, metric: ByteMetric) -> Self {
        Self::new_in_root(root.path.clone(), root, revision, metric)
            .expect("the indexed root is its own browse root")
    }

    /// The indexed source root can contain a more deeply nested browse root.
    pub fn new_in_root(
        source_root: PathBuf,
        root: Entry,
        revision: Revision,
        metric: ByteMetric,
    ) -> Result<Self, FetchError> {
        if root.kind != EntryKind::Directory || !root.path.starts_with(&source_root) {
            return Err(FetchError::InvalidPage);
        }
        let root_id = root.id;
        Ok(Self {
            source_root,
            root_path: root.path.clone(),
            revision,
            generation: 0,
            root: root_id,
            entries: BTreeMap::from([(root_id, root)]),
            children: BTreeMap::new(),
            expanded: BTreeSet::from([root_id]),
            selected: root_id,
            first_row: 0,
            viewport_height: 1,
            end_pending: false,
            page_pending: None,
            continuing_page: false,
            metric,
            sort: TreeSort::Size,
            query: TreeQuery::default(),
            search_request: None,
            search_ready: true,
            search_matches: BTreeSet::new(),
            search_context: BTreeSet::new(),
            search_only: BTreeSet::new(),
            search_start: None,
            search_next: None,
            search_origin: None,
            search_select_match: true,
            search_retry: None,
            search_capacity: false,
            before_search_restoration: None,
            before_search_revision: None,
            recursive: BTreeSet::new(),
            recursive_capacity: false,
            saved_expanded: Vec::new(),
            saved_cursor: Vec::new(),
            invalidated: BTreeMap::new(),
            untrusted: false,
            saved_revision: None,
        })
    }

    pub fn revision(&self) -> Revision {
        self.revision
    }
    pub fn cursor(&self) -> EntryId {
        self.selected
    }
    pub fn focused_entry(&self) -> &Entry {
        &self.entries[&self.selected]
    }

    /// A stale tree remains drawable while its replacement is loading, but
    /// its cursor must not authorize file actions or cleanup selection.
    pub fn trusted_focused_entry(&self) -> Option<&Entry> {
        self.entries
            .get(&self.selected)
            .filter(|_| !self.invalid_entry(self.root) && !self.invalid_entry(self.selected))
    }
    /// Cached cursor ancestry to include in the reducer's bounded interests.
    pub fn cursor_interests(&self) -> Result<Vec<Entry>, FetchError> {
        let mut entries = Vec::new();
        let mut seen = BTreeSet::new();
        let mut next = Some(self.selected);
        while let Some(id) = next {
            if !seen.insert(id) || entries.len() >= MAX_TRACKED {
                return Err(FetchError::InvalidPage);
            }
            let entry = self.entries.get(&id).ok_or(FetchError::InvalidPage)?;
            entries.push(entry.clone());
            next = if id == self.root { None } else { entry.parent };
        }
        if entries.last().is_none_or(|entry| entry.id != self.root) {
            return Err(FetchError::InvalidPage);
        }
        Ok(entries)
    }

    fn invalid_entry(&self, id: EntryId) -> bool {
        self.untrusted
            || self.invalidated.values().any(Option::is_none)
            || self.invalidated.contains_key(&id)
            || self.entries.get(&id).is_some_and(|entry| {
                self.invalidated.values().any(|path| {
                    path.as_ref()
                        .is_some_and(|path| entry.path.starts_with(path))
                })
            })
    }

    /// Keep stale rows visible but prevent their selection until a newer
    /// revision is installed. Returns false if an invalidated path is unknown,
    /// the browse root is invalid, or the bounded invalidation set is full; the
    /// host must then block actions and rebuild the view.
    pub fn invalidate_identities(&mut self, changes: &[IdentityChange]) -> bool {
        for change in changes.iter().filter(|change| {
            change.disappeared || change.replaced || change.moved || change.unresolved
        }) {
            if !self.invalidated.contains_key(&change.id) && self.invalidated.len() == MAX_TRACKED {
                self.untrusted = true;
                return false;
            }
            self.invalidated.insert(
                change.id,
                self.entries.get(&change.id).map(|entry| entry.path.clone()),
            );
        }
        let unknown_path = self.invalidated.values().any(Option::is_none);
        if !self.invalidated.is_empty() {
            // Saved identities do not include IDs; an evicted stale item may
            // otherwise be restored after the barrier is cleared.
            self.saved_cursor.clear();
            self.saved_expanded.clear();
            self.saved_revision = None;
            self.before_search_restoration = None;
            self.before_search_revision = None;
            self.recursive.clear();
            let stale: Vec<_> = self
                .expanded
                .iter()
                .copied()
                .filter(|id| *id != self.root && (unknown_path || self.invalid_entry(*id)))
                .collect();
            for id in stale {
                self.expanded.remove(&id);
            }
        }
        if unknown_path || self.invalid_entry(self.root) {
            return false;
        }
        while self.invalid_entry(self.selected) {
            self.selected = self
                .entries
                .get(&self.selected)
                .and_then(|entry| entry.parent)
                .unwrap_or(self.root);
        }
        true
    }
    pub fn entry(&self, id: EntryId) -> Option<&Entry> {
        self.entries.get(&id)
    }
    pub fn sort(&self) -> TreeSort {
        self.sort
    }
    pub fn query(&self) -> &TreeQuery {
        &self.query
    }
    pub fn metric(&self) -> ByteMetric {
        self.metric
    }

    pub fn set_metric(&mut self, metric: ByteMetric) {
        if self.metric != metric {
            self.metric = metric;
            if matches!(self.sort, TreeSort::Size | TreeSort::SizeAscending)
                && self.query.text.is_empty()
            {
                let root = self.entries[&self.root].clone();
                let _ = self.reset_revision(root, self.revision);
            }
        }
    }

    /// Reset only after the host has obtained the root at the new revision.
    /// Expanded paths are reopened as their identities are verified by pages.
    pub fn reset_revision(&mut self, root: Entry, revision: Revision) -> Result<(), FetchError> {
        if revision < self.revision {
            return Err(FetchError::Stale);
        }
        if root.path != self.root_path || root.kind != EntryKind::Directory {
            return Err(FetchError::InvalidPage);
        }
        if self.invalid_entry(self.root) {
            return Err(FetchError::InvalidPage);
        }
        let root_identity = Identity::of(&self.entries[&self.root]);
        let same_revision = revision == self.revision && root_identity == Identity::of(&root);
        let same_root = same_revision || root_identity.matches(&root);
        if !same_revision {
            self.before_search_revision = None;
        }
        self.saved_revision = same_revision.then_some(revision);
        if !same_root {
            self.before_search_restoration = None;
        }
        let mut cursor = same_root.then_some(self.selected);
        self.saved_cursor.clear();
        while let Some(id) = cursor {
            let Some(entry) = self.entries.get(&id) else {
                break;
            };
            self.saved_cursor.push(Identity::of(entry));
            cursor = entry.parent.filter(|_| id != self.root);
        }
        self.saved_expanded = if same_root {
            self.expanded
                .iter()
                .filter(|id| !self.invalid_entry(**id))
                .filter_map(|id| self.entries.get(id))
                .map(Identity::of)
                .collect()
        } else {
            Vec::new()
        };
        if revision > self.revision {
            self.invalidated.clear();
        }
        self.generation = self.generation.wrapping_add(1);
        self.revision = revision;
        self.root = root.id;
        self.selected = root.id;
        self.entries.clear();
        self.entries.insert(root.id, root);
        self.children.clear();
        self.expanded.clear();
        self.expanded.insert(self.root);
        self.first_row = 0;
        self.end_pending = false;
        self.page_pending = None;
        self.search_matches.clear();
        self.search_context.clear();
        self.search_only.clear();
        self.search_start = None;
        self.search_next = None;
        self.search_origin = None;
        self.search_retry = None;
        self.search_capacity = false;
        self.recursive.clear();
        self.recursive_capacity = false;
        self.search_ready = self.query.text.is_empty();
        self.search_request = (!self.search_ready).then(|| SearchFetch {
            generation: self.generation,
            revision,
            root: self.source_root.clone(),
            browse: self.root,
            query: self.query.clone(),
            position: SearchPosition::First,
            limit: 256,
        });
        Ok(())
    }

    pub fn pending_search(&self) -> Option<&SearchFetch> {
        self.search_request
            .as_ref()
            .filter(|_| !self.invalid_entry(self.root))
    }

    pub fn search_failed(&self) -> bool {
        self.search_retry.is_some()
    }

    pub fn fail_search(&mut self, request: &SearchFetch) {
        if self.search_request.as_ref() == Some(request) {
            self.search_retry = self.search_request.take();
            self.search_capacity = false;
        }
    }

    pub fn retry_search(&mut self) {
        if self.search_request.is_none() {
            self.search_request = self.search_retry.take();
            self.search_capacity = false;
        }
    }

    fn discard_search_entries(&mut self) {
        let active: BTreeSet<_> = self
            .children
            .values()
            .flat_map(|state| state.members.iter().copied())
            .chain([self.root])
            .collect();
        if self.search_only.contains(&self.selected) && !active.contains(&self.selected) {
            let mut parent = self
                .entries
                .get(&self.selected)
                .and_then(|entry| entry.parent);
            let mut seen = BTreeSet::new();
            self.selected = loop {
                let Some(id) = parent.filter(|id| seen.insert(*id)) else {
                    break self.root;
                };
                if active.contains(&id) && !self.invalid_entry(id) {
                    break id;
                }
                parent = self.entries.get(&id).and_then(|entry| entry.parent);
            };
        }
        for id in std::mem::take(&mut self.search_only) {
            if !active.contains(&id) {
                self.entries.remove(&id);
                self.expanded.remove(&id);
            }
        }
    }

    /// Publish a bounded result page after validating every ancestry chain.
    pub fn accept_search(
        &mut self,
        request: &SearchFetch,
        page: SearchResult,
    ) -> Result<(), FetchError> {
        if self.invalid_entry(self.root)
            || self.search_request.as_ref() != Some(request)
            || page.revision != self.revision
        {
            return Err(FetchError::Stale);
        }
        if self.search_origin.is_some_and(|id| id != self.selected) {
            self.search_request = None;
            self.search_origin = None;
            self.page_pending = None;
            self.end_pending = false;
            return Err(FetchError::Stale);
        }
        if page.chains.len() > request.limit as usize
            || (page.chains.is_empty() && page.next.is_some())
            || (page.chains.is_empty() && !matches!(request.position, SearchPosition::First))
            || page
                .next
                .as_ref()
                .is_some_and(|next| Some(next) == page.start_cursor.as_ref())
            || matches!(&request.position, SearchPosition::First) && page.start_cursor.is_some()
            || matches!(&request.position, SearchPosition::After(cursor) if page.start_cursor.as_ref() != Some(cursor))
            || matches!(&request.position, SearchPosition::Before(cursor) if page.next.as_ref() != Some(cursor))
            || matches!(&request.position, SearchPosition::Last) && page.next.is_some()
        {
            return Err(FetchError::InvalidPage);
        }
        let mut entries: BTreeMap<EntryId, Entry> = BTreeMap::new();
        let mut matches = BTreeSet::new();
        let mut context = BTreeSet::from([self.root]);
        for chain in page.chains {
            let Some(first) = chain.first() else {
                return Err(FetchError::InvalidPage);
            };
            if first.id != self.root
                || first.path != self.root_path
                || first.object != self.entries[&self.root].object
                || first.kind != EntryKind::Directory
                || first.created_at != self.entries[&self.root].created_at
            {
                return Err(FetchError::InvalidPage);
            }
            for pair in chain.windows(2) {
                if pair[1].parent != Some(pair[0].id)
                    || pair[1].path.parent() != Some(pair[0].path.as_path())
                    || pair[0].kind != EntryKind::Directory
                {
                    return Err(FetchError::InvalidPage);
                }
            }
            if !matches.insert(chain.last().unwrap().id) {
                return Err(FetchError::InvalidPage);
            }
            for entry in chain {
                if entries.get(&entry.id).is_some_and(|prior| prior != &entry)
                    || self.entries.get(&entry.id).is_some_and(|prior| {
                        prior.path != entry.path
                            || prior.object != entry.object
                            || prior.kind != entry.kind
                            || prior.created_at != entry.created_at
                    })
                {
                    return Err(FetchError::InvalidPage);
                }
                context.insert(entry.id);
                entries.insert(entry.id, entry);
                if entries.len() > MAX_CACHED_ENTRIES {
                    self.fail_search(request);
                    self.search_capacity = true;
                    return Err(FetchError::Capacity);
                }
            }
        }
        let mut protected = BTreeSet::new();
        let mut cursor = Some(self.selected);
        while let Some(id) = cursor {
            if !protected.insert(id) {
                break;
            }
            cursor = self.entries.get(&id).and_then(|entry| entry.parent);
        }
        loop {
            let retained: BTreeSet<_> = self
                .children
                .values()
                .flat_map(|state| state.members.iter().copied())
                .chain([self.root])
                .collect();
            let existing = self
                .entries
                .keys()
                .filter(|id| !self.search_only.contains(id) || retained.contains(id))
                .count();
            let additional = entries
                .keys()
                .filter(|id| {
                    !self.entries.contains_key(id)
                        || self.search_only.contains(id) && !retained.contains(id)
                })
                .count();
            if existing.saturating_add(additional) <= MAX_CACHED_ENTRIES {
                break;
            }
            if !self.evict_offscreen_window(&protected)
                && !self.compact_ancestor_window(&protected, self.selected)
            {
                self.fail_search(request);
                self.search_capacity = true;
                return Err(FetchError::Capacity);
            }
        }
        self.discard_search_entries();
        self.search_only = entries.keys().copied().collect();
        self.entries.extend(entries);
        self.search_matches = matches;
        self.search_context = context;
        self.expanded.extend(
            self.search_context
                .iter()
                .copied()
                .filter(|id| self.entries[id].kind == EntryKind::Directory),
        );
        self.search_ready = true;
        self.search_start = page.start_cursor;
        self.search_next = page.next;
        self.search_origin = None;
        self.search_retry = None;
        self.search_capacity = false;
        self.search_request = None;
        let mut matching: Vec<_> = self
            .visible()
            .iter()
            .filter_map(|row| match row {
                RemoteRow::Entry { entry, .. }
                    if if self.search_select_match {
                        self.search_matches.contains(&entry.id)
                    } else {
                        entry.id != self.root
                    } =>
                {
                    Some(entry.id)
                }
                _ => None,
            })
            .collect();
        if matches!(
            request.position,
            SearchPosition::Before(_) | SearchPosition::Last
        ) {
            matching.reverse();
        }
        if let Some(id) = matching.first().copied() {
            self.selected = id;
        } else {
            self.selected = self.root;
        }
        self.restore_valid_cursor();
        self.complete_navigation(self.root);
        Ok(())
    }

    /// Returns newly scheduled requests. Repeated calls leave in-flight
    /// requests alone, allowing a host to bound its worker concurrency.
    pub fn pending_requests(&mut self) -> Vec<DirectoryFetch> {
        let mut requests = Vec::new();
        if self.invalid_entry(self.root) || !self.query.text.is_empty() {
            return requests;
        }
        let mut candidates = BTreeSet::new();
        for row in self
            .visible()
            .into_iter()
            .skip(self.first_row)
            .take(self.viewport_height.saturating_add(1))
        {
            match row {
                RemoteRow::Entry {
                    entry,
                    expanded: true,
                    ..
                } => {
                    candidates.insert(entry.id);
                }
                RemoteRow::Loading { parent, .. } | RemoteRow::Gap { parent, .. } => {
                    candidates.insert(parent);
                }
                _ => {}
            }
        }
        if self.end_pending
            && let Some(RemoteRow::Loading { parent, .. }) = self.visible().last()
        {
            candidates.insert(*parent);
        }
        candidates.insert(self.selected);
        if let Some((_, _, parent, _)) = self.page_pending {
            candidates.insert(parent);
        }
        candidates.extend(
            self.children
                .iter()
                .filter_map(|(&id, state)| state.fetch.is_some().then_some(id)),
        );
        for directory in candidates
            .into_iter()
            .filter(|directory| self.expanded.contains(directory))
        {
            let state = self.children.entry(directory).or_default();
            if state.requested.is_none()
                && state.failed.is_none()
                && (!state.loaded || state.fetch.is_some())
            {
                let direction = state.fetch.take().unwrap_or_default();
                if state.loaded && state.navigation_origin.is_none() {
                    state.navigation_origin = Some(self.selected);
                }
                let request = DirectoryFetch {
                    generation: self.generation,
                    revision: self.revision,
                    root: self.source_root.clone(),
                    directory,
                    after: match direction {
                        WindowDirection::After(id) => Some(id),
                        _ => None,
                    },
                    before: match direction {
                        WindowDirection::Before(id) => Some(id),
                        _ => None,
                    },
                    last: direction == WindowDirection::Last,
                    sort: self.sort,
                    metric: self.metric,
                    limit: 256,
                };
                state.requested = Some(request.clone());
                requests.push(request);
            }
        }
        requests
    }

    /// Whether a queued request can still affect the displayed tree.
    pub fn request_is_current(&self, request: &DirectoryFetch) -> bool {
        request.generation == self.generation
            && request.revision == self.revision
            && request.root == self.source_root
            && self.query.text.is_empty()
            && self.expanded.contains(&request.directory)
            && self.children.get(&request.directory).is_some_and(|state| {
                state.requested.as_ref() == Some(request)
                    && state.navigation_origin.is_none_or(|id| id == self.selected)
            })
    }

    /// Keep the displayed window and expose a retryable failure.
    pub fn fail_request(&mut self, request: &DirectoryFetch) {
        if let Some(state) = self.children.get_mut(&request.directory)
            && state.requested.as_ref() == Some(request)
        {
            state.requested = None;
            state.failed = Some(request.clone());
            state.capacity_failed = false;
        }
    }

    pub fn directory_failed(&self, directory: EntryId) -> bool {
        self.children
            .get(&directory)
            .is_some_and(|state| state.failed.is_some())
    }

    pub fn retry_directory(&mut self, directory: EntryId) {
        if let Some(state) = self.children.get_mut(&directory)
            && let Some(request) = state.failed.take()
        {
            state.capacity_failed = false;
            state.fetch = Some(if request.last {
                WindowDirection::Last
            } else if let Some(before) = request.before {
                WindowDirection::Before(before)
            } else if let Some(after) = request.after {
                WindowDirection::After(after)
            } else {
                WindowDirection::First
            });
        }
    }

    /// Drop an offscreen subtree while retaining its directory row. Expanded
    /// rows become loading placeholders and are fetched when visible again.
    fn evict_offscreen_window(&mut self, protected: &BTreeSet<EntryId>) -> bool {
        let visible: Vec<_> = self
            .rows(self.viewport_height.saturating_add(1))
            .into_iter()
            .filter_map(|row| match row {
                RemoteRow::Entry { entry, .. } => Some(entry.path.clone()),
                RemoteRow::Loading { parent, .. } | RemoteRow::Gap { parent, .. } => {
                    self.entries.get(&parent).map(|entry| entry.path.clone())
                }
                RemoteRow::SearchGap { .. } => None,
            })
            .collect();
        let victim = self
            .children
            .iter()
            .filter(|(id, state)| **id != self.root && state.loaded && !protected.contains(id))
            .filter_map(|(&id, _)| self.entries.get(&id).map(|entry| (id, entry.path.clone())))
            .find(|(_, path)| !visible.iter().any(|item| item.starts_with(path)));
        let Some((victim, _)) = victim else {
            return false;
        };
        let paths: Vec<_> = self.children[&victim]
            .members
            .iter()
            .filter_map(|id| self.entries.get(id).map(|entry| entry.path.clone()))
            .collect();
        let removed: Vec<_> = self
            .entries
            .values()
            .filter(|entry| paths.iter().any(|path| entry.path.starts_with(path)))
            .map(|entry| entry.id)
            .collect();
        for id in removed {
            if self.expanded.remove(&id)
                && let Some(entry) = self.entries.get(&id)
            {
                let identity = Identity::of(entry);
                if !self.saved_expanded.contains(&identity) {
                    if self.saved_expanded.len() < MAX_CACHED_ENTRIES {
                        self.saved_expanded.push(identity);
                    } else {
                        self.recursive_capacity = true;
                    }
                }
            }
            self.entries.remove(&id);
            self.children.remove(&id);
        }
        self.children.insert(victim, Children::default());
        true
    }

    fn reserve_page(&mut self, request: &DirectoryFetch, page: &DirectoryResult) -> bool {
        let mut protected = BTreeSet::new();
        for mut id in [self.selected, request.directory] {
            loop {
                if !protected.insert(id) {
                    break;
                }
                let Some(parent) = self.entries.get(&id).and_then(|entry| entry.parent) else {
                    break;
                };
                id = parent;
            }
        }
        loop {
            let incoming: BTreeSet<_> = page.children.iter().map(|entry| entry.id).collect();
            let outgoing: Vec<_> = self.children[&request.directory]
                .members
                .iter()
                .filter(|id| !incoming.contains(id))
                .filter_map(|id| self.entries.get(id).map(|entry| entry.path.clone()))
                .collect();
            let removed: BTreeSet<_> = self
                .entries
                .values()
                .filter(|entry| outgoing.iter().any(|path| entry.path.starts_with(path)))
                .map(|entry| entry.id)
                .collect();
            let added = page
                .children
                .iter()
                .filter(|entry| {
                    !self.entries.contains_key(&entry.id) || removed.contains(&entry.id)
                })
                .count();
            let projected = self
                .entries
                .len()
                .saturating_sub(removed.len())
                .saturating_add(added);
            if projected <= MAX_CACHED_ENTRIES {
                break;
            }
            if !self.evict_offscreen_window(&protected)
                && !self.compact_ancestor_window(&protected, request.directory)
            {
                return false;
            }
        }
        true
    }

    /// Retain the one branch needed by the selected/requested ancestry and
    /// represent its omitted siblings as ordinary exclusive-anchor gaps.
    fn compact_ancestor_window(&mut self, protected: &BTreeSet<EntryId>, request: EntryId) -> bool {
        let candidate = protected
            .iter()
            .copied()
            .filter(|id| *id != request)
            .find_map(|id| {
                let state = self.children.get(&id)?;
                if !state.loaded || state.requested.is_some() || state.members.len() < 2 {
                    return None;
                }
                let kept: Vec<_> = state
                    .members
                    .iter()
                    .copied()
                    .filter(|child| protected.contains(child))
                    .collect();
                (kept.len() == 1).then(|| (id, kept[0]))
            });
        let Some((parent, keep)) = candidate else {
            return false;
        };
        let state = &self.children[&parent];
        let index = state.members.iter().position(|id| *id == keep).unwrap();
        let previous = (index > 0 || state.previous.is_some()).then_some(keep);
        let next = (index + 1 < state.members.len() || state.next.is_some()).then_some(keep);
        let paths: Vec<_> = state
            .members
            .iter()
            .filter(|id| **id != keep)
            .filter_map(|id| self.entries.get(id).map(|entry| entry.path.clone()))
            .collect();
        let removed: Vec<_> = self
            .entries
            .values()
            .filter(|entry| paths.iter().any(|path| entry.path.starts_with(path)))
            .map(|entry| entry.id)
            .collect();
        for id in removed {
            if self.expanded.remove(&id)
                && let Some(entry) = self.entries.get(&id)
            {
                let identity = Identity::of(entry);
                if !self.saved_expanded.contains(&identity) {
                    if self.saved_expanded.len() < MAX_CACHED_ENTRIES {
                        self.saved_expanded.push(identity);
                    } else {
                        self.recursive_capacity = true;
                    }
                }
            }
            self.entries.remove(&id);
            self.children.remove(&id);
        }
        let state = self.children.get_mut(&parent).unwrap();
        state.members = vec![keep];
        state.previous = previous;
        state.next = next;
        true
    }

    pub fn accept_page(
        &mut self,
        request: &DirectoryFetch,
        page: DirectoryResult,
    ) -> Result<(), FetchError> {
        if self.invalid_entry(request.directory)
            || request.generation != self.generation
            || request.revision != self.revision
            || request.root != self.source_root
            || page.revision != self.revision
        {
            return Err(FetchError::Stale);
        }
        let state = self
            .children
            .get(&request.directory)
            .ok_or(FetchError::Stale)?;
        if state.requested.as_ref() != Some(request) {
            return Err(FetchError::Stale);
        }
        if state
            .navigation_origin
            .is_some_and(|id| id != self.selected)
        {
            let state = self.children.get_mut(&request.directory).unwrap();
            state.requested = None;
            state.navigation_origin = None;
            state.select_on_arrival = false;
            self.page_pending = None;
            self.end_pending = false;
            return Err(FetchError::Stale);
        }
        let parent = self
            .entries
            .get(&request.directory)
            .ok_or(FetchError::InvalidPage)?;
        if page.directory.id != parent.id
            || page.directory.path != parent.path
            || page.directory.object != parent.object
            || page.directory.created_at != parent.created_at
            || page.directory.kind != EntryKind::Directory
            || page.children.len() > request.limit as usize
            || page.children.iter().any(|entry| {
                entry.parent != Some(parent.id)
                    || entry.path.parent() != Some(parent.path.as_path())
                    || entry.id == parent.id
                    || self
                        .entries
                        .get(&entry.id)
                        .is_some_and(|existing| existing != entry)
            })
            || page
                .next
                .is_some_and(|next| page.children.last().is_none_or(|entry| entry.id != next))
            || page.previous.is_some_and(|previous| {
                page.children
                    .first()
                    .is_none_or(|entry| entry.id != previous)
            })
            || page.children.len() as u64 > page.total
            || state.total.is_some_and(|total| total != page.total)
            || (page.total > page.children.len() as u64
                && page.previous.is_none()
                && page.next.is_none())
            || (page.total == page.children.len() as u64
                && (page.previous.is_some() || page.next.is_some()))
            || (request.after.is_some() && page.previous.is_none())
            || (request.before.is_some() && page.next.is_none())
            || (page.children.is_empty() && (page.next.is_some() || page.previous.is_some()))
        {
            return Err(FetchError::InvalidPage);
        }
        let mut ids = BTreeSet::new();
        let mut paths = BTreeSet::new();
        if page
            .children
            .iter()
            .any(|entry| !ids.insert(entry.id) || !paths.insert(&entry.path))
        {
            return Err(FetchError::InvalidPage);
        }
        if !self.reserve_page(request, &page) {
            self.fail_request(request);
            if let Some(state) = self.children.get_mut(&request.directory) {
                state.capacity_failed = true;
            }
            return Err(FetchError::Capacity);
        }
        let old_members = self.children[&request.directory].members.clone();
        let new_members: BTreeSet<_> = page.children.iter().map(|entry| entry.id).collect();
        let evicted_paths: Vec<_> = old_members
            .iter()
            .filter(|id| !new_members.contains(id))
            .filter_map(|id| self.entries.get(id).map(|entry| entry.path.clone()))
            .collect();
        let evicted: Vec<_> = self
            .entries
            .values()
            .filter(|entry| {
                evicted_paths
                    .iter()
                    .any(|path| entry.path.starts_with(path))
            })
            .map(|entry| entry.id)
            .collect();
        for id in evicted {
            if self.expanded.remove(&id)
                && let Some(entry) = self.entries.get(&id)
            {
                let identity = Identity::of(entry);
                if !self.saved_expanded.contains(&identity) {
                    if self.saved_expanded.len() < MAX_CACHED_ENTRIES {
                        self.saved_expanded.push(identity);
                    } else {
                        self.recursive_capacity = true;
                    }
                }
            }
            self.entries.remove(&id);
            self.children.remove(&id);
        }
        let state = self.children.get_mut(&request.directory).unwrap();
        let select_on_arrival = state.select_on_arrival;
        state.members = page.children.iter().map(|entry| entry.id).collect();
        state.next = page.next;
        state.previous = page.previous;
        state.total = Some(page.total);
        state.requested = None;
        state.failed = None;
        state.capacity_failed = false;
        state.loaded = true;
        state.select_on_arrival = false;
        state.navigation_origin = None;
        let target = if request.before.is_some() || request.last {
            page.children.last().map(|entry| entry.id)
        } else {
            page.children.first().map(|entry| entry.id)
        };
        let same_revision = self.saved_revision == Some(self.revision);
        let matches_saved = |identity: &Identity, entry: &Entry| {
            identity.matches(entry) || (same_revision && *identity == Identity::of(entry))
        };
        for entry in page.children {
            if entry.kind == EntryKind::Directory
                && self
                    .recursive
                    .iter()
                    .any(|path| entry.path.starts_with(path))
            {
                self.expanded.insert(entry.id);
            }
            if self
                .saved_expanded
                .iter()
                .any(|old| matches_saved(old, &entry))
            {
                self.expanded.insert(entry.id);
            }
            if let Some(rank) = self
                .saved_cursor
                .iter()
                .position(|old| matches_saved(old, &entry))
            {
                let current_rank = self
                    .entries
                    .get(&self.selected)
                    .and_then(|current| {
                        self.saved_cursor
                            .iter()
                            .position(|old| matches_saved(old, current))
                    })
                    .unwrap_or(usize::MAX);
                if rank < current_rank {
                    self.selected = entry.id;
                }
            }
            self.entries.insert(entry.id, entry);
        }
        if select_on_arrival {
            self.selected = target.unwrap_or(request.directory);
        } else {
            let parent_path = &self.entries[&request.directory].path;
            let desired = self
                .saved_cursor
                .iter()
                .find(|identity| identity.path.parent() == Some(parent_path.as_path()));
            if let Some(desired) = desired
                && !self.children[&request.directory]
                    .members
                    .iter()
                    .any(|id| matches_saved(desired, &self.entries[id]))
                && let Some(next) = self.children[&request.directory].next
            {
                self.children.get_mut(&request.directory).unwrap().fetch =
                    Some(WindowDirection::After(next));
            }
        }
        self.restore_valid_cursor();
        self.complete_navigation(request.directory);
        Ok(())
    }

    fn complete_navigation(&mut self, directory: EntryId) {
        self.fit_viewport(self.viewport_height);
        if self.end_pending {
            self.action(TreeAction::Move(TreeMotion::Last), self.viewport_height);
        }
        if let Some((backwards, remaining, parent, consumed)) = self.page_pending
            && parent == directory
        {
            self.page_pending = None;
            let remaining = remaining.saturating_sub(usize::from(consumed));
            if remaining > 0 {
                let viewport = self.viewport_height;
                self.continuing_page = true;
                self.action(
                    TreeAction::Move(if backwards {
                        TreeMotion::PageUp
                    } else {
                        TreeMotion::PageDown
                    }),
                    remaining,
                );
                self.continuing_page = false;
                self.viewport_height = viewport;
                self.fit_viewport(viewport);
            }
        }
    }

    fn ordered_children(&self, parent: EntryId) -> Vec<&Entry> {
        if self.query.text.is_empty()
            && !self.children.get(&parent).is_some_and(|state| state.loaded)
        {
            return Vec::new();
        }
        let mut children: Vec<_> = self
            .entries
            .values()
            .filter(|entry| {
                entry.parent == Some(parent)
                    && if self.query.text.is_empty() {
                        self.children
                            .get(&parent)
                            .is_some_and(|state| state.members.contains(&entry.id))
                    } else {
                        self.search_context.contains(&entry.id)
                    }
            })
            .collect();
        children.sort_unstable_by(|left, right| {
            let order = self
                .sort
                .order()
                .map_or(std::cmp::Ordering::Equal, |order| {
                    crate::util::sort::compare(*left, *right, order, self.metric)
                });
            order
                .then_with(|| left.path.cmp(&right.path))
                .then_with(|| left.id.cmp(&right.id))
        });
        children
    }

    pub fn visible(&self) -> Vec<RemoteRow<'_>> {
        enum Item {
            Entry(EntryId, usize),
            Gap(EntryId, usize, bool),
            SearchGap(bool),
        }
        let mut rows = Vec::new();
        let mut stack = vec![Item::Entry(self.root, 0)];
        while let Some(item) = stack.pop() {
            let (id, depth) = match item {
                Item::SearchGap(before) => {
                    rows.push(RemoteRow::SearchGap { before });
                    continue;
                }
                Item::Gap(parent, depth, before) => {
                    rows.push(RemoteRow::Gap {
                        parent,
                        depth,
                        before,
                    });
                    continue;
                }
                Item::Entry(id, depth) => (id, depth),
            };
            let Some(entry) = self.entries.get(&id) else {
                continue;
            };
            let expanded = self.expanded.contains(&id);
            rows.push(RemoteRow::Entry {
                entry,
                depth,
                expanded,
            });
            if !expanded {
                continue;
            }
            if (!self.query.text.is_empty() && !self.search_ready)
                || (self.query.text.is_empty()
                    && !self.children.get(&id).is_some_and(|state| state.loaded))
            {
                rows.push(RemoteRow::Loading {
                    parent: id,
                    depth: depth + 1,
                });
                continue;
            }
            if self.query.text.is_empty()
                && self
                    .children
                    .get(&id)
                    .is_some_and(|state| state.next.is_some())
            {
                stack.push(Item::Gap(id, depth + 1, false));
            }
            if id == self.root && !self.query.text.is_empty() && self.search_next.is_some() {
                stack.push(Item::SearchGap(false));
            }
            stack.extend(
                self.ordered_children(id)
                    .into_iter()
                    .rev()
                    .map(|entry| Item::Entry(entry.id, depth + 1)),
            );
            if self.query.text.is_empty()
                && self
                    .children
                    .get(&id)
                    .is_some_and(|state| state.previous.is_some())
            {
                stack.push(Item::Gap(id, depth + 1, true));
            }
            if id == self.root && !self.query.text.is_empty() && self.search_start.is_some() {
                stack.push(Item::SearchGap(true));
            }
        }
        rows
    }

    pub fn rows(&self, height: usize) -> Vec<RemoteRow<'_>> {
        self.visible()
            .into_iter()
            .skip(self.first_row)
            .take(height)
            .collect()
    }

    pub fn fit_viewport(&mut self, height: usize) {
        let rows = self.visible();
        let selected = rows
            .iter()
            .position(
                |row| matches!(row, RemoteRow::Entry { entry, .. } if entry.id == self.selected),
            )
            .unwrap_or(0);
        self.first_row = self.first_row.min(selected);
        if height > 0 && selected >= self.first_row + height {
            self.first_row = selected + 1 - height;
        }
    }

    fn request_gap(&mut self, parent: EntryId, before: bool, last: bool) {
        let Some(state) = self.children.get_mut(&parent) else {
            return;
        };
        if state.requested.is_some() || state.fetch.is_some() || state.failed.is_some() {
            return;
        }
        state.fetch = if last {
            Some(WindowDirection::Last)
        } else if before {
            state.previous.map(WindowDirection::Before)
        } else {
            state.next.map(WindowDirection::After)
        };
        state.select_on_arrival = state.fetch.is_some();
        state.navigation_origin = state.fetch.map(|_| self.selected);
    }

    fn request_search_window(&mut self, before: bool, last: bool, select_match: bool) {
        let position = if last {
            Some(SearchPosition::Last)
        } else if before {
            self.search_start.clone().map(SearchPosition::Before)
        } else {
            self.search_next.clone().map(SearchPosition::After)
        };
        if let Some(position) = position {
            self.request_search_position(position, select_match);
        }
    }

    fn request_search_position(&mut self, position: SearchPosition, select_match: bool) {
        if self.search_request.is_some() {
            return;
        }
        self.search_origin = Some(self.selected);
        self.search_select_match = select_match;
        self.search_retry = None;
        self.search_capacity = false;
        self.search_request = Some(SearchFetch {
            generation: self.generation,
            revision: self.revision,
            root: self.source_root.clone(),
            browse: self.root,
            query: self.query.clone(),
            position,
            limit: 256,
        });
    }

    fn restore_valid_cursor(&mut self) {
        let mut seen = BTreeSet::new();
        while self.invalid_entry(self.selected) && seen.insert(self.selected) {
            self.selected = self
                .entries
                .get(&self.selected)
                .and_then(|entry| entry.parent)
                .unwrap_or(self.root);
        }
    }

    pub fn action(&mut self, action: TreeAction, height: usize) -> Option<PaneIntent> {
        if self.invalid_entry(self.root) {
            return None;
        }
        let prior = self.selected;
        let intent = self.action_inner(action, height);
        if self.invalid_entry(self.selected) {
            self.selected = if self.entries.contains_key(&prior) && !self.invalid_entry(prior) {
                prior
            } else {
                self.root
            };
            self.fit_viewport(height);
            return None;
        }
        intent
    }

    fn action_inner(&mut self, action: TreeAction, height: usize) -> Option<PaneIntent> {
        let prior = self.selected;
        self.viewport_height = height.max(1);
        if !self.continuing_page {
            self.page_pending = None;
        }
        if matches!(&action, TreeAction::Move(motion) if *motion != TreeMotion::Last)
            || matches!(&action, TreeAction::Reveal(_) | TreeAction::SetQuery(_))
        {
            self.end_pending = false;
        }
        let user_navigation = matches!(&action, TreeAction::Move(_) | TreeAction::Reveal(_));
        match action {
            TreeAction::Move(motion) => {
                let rows = self.visible();
                let index = rows
                    .iter()
                    .position(
                        |row| matches!(row, RemoteRow::Entry { entry, .. } if entry.id == prior),
                    )
                    .unwrap_or(0);
                if matches!(motion, TreeMotion::PageUp | TreeMotion::PageDown) {
                    let backwards = motion == TreeMotion::PageUp;
                    let indices: Box<dyn Iterator<Item = usize>> = if backwards {
                        Box::new((0..index).rev())
                    } else {
                        Box::new(index + 1..rows.len())
                    };
                    let mut targets = Vec::new();
                    let mut boundary = None;
                    for i in indices {
                        match rows[i] {
                            RemoteRow::Entry { entry, .. } => {
                                targets.push(entry.id);
                                if targets.len() == height.max(1) {
                                    break;
                                }
                            }
                            RemoteRow::Gap { parent, before, .. } => {
                                boundary = Some((parent, before, true, false));
                                break;
                            }
                            RemoteRow::SearchGap { before } => {
                                boundary = Some((self.root, before, true, true));
                                break;
                            }
                            RemoteRow::Loading { parent, .. } => {
                                boundary = Some((parent, backwards, false, false));
                                break;
                            }
                        }
                    }
                    if let Some((parent, before, consumed, search)) = boundary {
                        if let Some(&target) = targets.last() {
                            self.selected = target;
                        }
                        self.page_pending =
                            Some((backwards, height.max(1) - targets.len(), parent, consumed));
                        if search {
                            self.request_search_window(before, false, false);
                        } else if consumed {
                            self.request_gap(parent, before, false);
                        }
                        self.fit_viewport(height);
                        return (self.selected != prior)
                            .then_some(PaneIntent::RevealEntry(self.selected));
                    }
                }
                let gap = match motion {
                    TreeMotion::Down | TreeMotion::PageDown => rows.get(index + 1),
                    TreeMotion::Up | TreeMotion::PageUp => {
                        index.checked_sub(1).and_then(|i| rows.get(i))
                    }
                    TreeMotion::Last => rows.last(),
                    _ => None,
                };
                if let Some(RemoteRow::Gap { parent, before, .. }) = gap {
                    let (parent, before) = (*parent, *before);
                    if motion == TreeMotion::Last {
                        self.end_pending = true;
                    }
                    self.request_gap(parent, before, motion == TreeMotion::Last);
                    return None;
                }
                if let Some(RemoteRow::SearchGap { before }) = gap {
                    let before = *before;
                    if motion == TreeMotion::Last {
                        self.end_pending = true;
                    }
                    self.request_search_window(before, motion == TreeMotion::Last, false);
                    return None;
                }
                if matches!(motion, TreeMotion::NextMatch | TreeMotion::PreviousMatch)
                    && self.search_matches.contains(&prior)
                {
                    let matches: Vec<_> = rows
                        .iter()
                        .filter_map(|row| match row {
                            RemoteRow::Entry { entry, .. }
                                if self.search_matches.contains(&entry.id) =>
                            {
                                Some(entry.id)
                            }
                            _ => None,
                        })
                        .collect();
                    let before = motion == TreeMotion::PreviousMatch;
                    if (before && matches.first() == Some(&prior) && self.search_start.is_some())
                        || (!before && matches.last() == Some(&prior) && self.search_next.is_some())
                    {
                        self.request_search_window(before, false, true);
                        return None;
                    }
                    if before && matches.first() == Some(&prior) && self.search_next.is_some() {
                        self.request_search_position(SearchPosition::Last, true);
                        return None;
                    }
                    if !before && matches.last() == Some(&prior) && self.search_start.is_some() {
                        self.request_search_position(SearchPosition::First, true);
                        return None;
                    }
                }
                if motion == TreeMotion::Last
                    && matches!(rows.last(), Some(RemoteRow::Loading { .. }))
                {
                    self.end_pending = true;
                    return None;
                }
                let entry_at = |i: usize| match rows.get(i) {
                    Some(RemoteRow::Entry { entry, .. }) => Some(entry.id),
                    _ => None,
                };
                let target = match motion {
                    TreeMotion::Up => (0..index).rev().find_map(entry_at),
                    TreeMotion::Down => (index + 1..rows.len())
                        .take_while(|&i| {
                            !matches!(
                                rows[i],
                                RemoteRow::Loading { .. } | RemoteRow::SearchGap { .. }
                            )
                        })
                        .find_map(entry_at),
                    TreeMotion::First => entry_at(0),
                    TreeMotion::Last => (0..rows.len()).rev().find_map(entry_at),
                    TreeMotion::PageUp => (0..index)
                        .rev()
                        .take_while(|&i| {
                            !matches!(rows[i], RemoteRow::Loading { .. } | RemoteRow::Gap { .. })
                        })
                        .filter_map(entry_at)
                        .nth(height.max(1) - 1)
                        .or_else(|| {
                            (0..index)
                                .rev()
                                .take_while(|&i| {
                                    !matches!(
                                        rows[i],
                                        RemoteRow::Loading { .. } | RemoteRow::Gap { .. }
                                    )
                                })
                                .filter_map(entry_at)
                                .last()
                        }),
                    TreeMotion::PageDown => (index + 1..rows.len())
                        .take_while(|&i| {
                            !matches!(rows[i], RemoteRow::Loading { .. } | RemoteRow::Gap { .. })
                        })
                        .filter_map(entry_at)
                        .take(height.max(1))
                        .last(),
                    TreeMotion::NextMatch | TreeMotion::PreviousMatch if self.search_ready => {
                        let matches: Vec<_> = rows
                            .iter()
                            .filter_map(|row| match row {
                                RemoteRow::Entry { entry, .. }
                                    if self.search_matches.contains(&entry.id) =>
                                {
                                    Some(entry.id)
                                }
                                _ => None,
                            })
                            .collect();
                        if matches.is_empty() {
                            None
                        } else {
                            let current = matches.iter().position(|id| *id == prior);
                            let next = match (motion, current) {
                                (TreeMotion::NextMatch, Some(i)) => (i + 1) % matches.len(),
                                (TreeMotion::PreviousMatch, Some(i)) => {
                                    (i + matches.len() - 1) % matches.len()
                                }
                                (TreeMotion::PreviousMatch, None) => matches.len() - 1,
                                _ => 0,
                            };
                            Some(matches[next])
                        }
                    }
                    TreeMotion::Parent if prior != self.root => {
                        self.entries.get(&prior).and_then(|entry| entry.parent)
                    }
                    TreeMotion::Left if self.expanded.contains(&prior) => {
                        self.expanded.remove(&prior);
                        None
                    }
                    TreeMotion::Left if prior != self.root => {
                        self.entries.get(&prior).and_then(|entry| entry.parent)
                    }
                    TreeMotion::Right if !self.expanded.contains(&prior) => {
                        if self.entries[&prior].kind == EntryKind::Directory {
                            self.expanded.insert(prior);
                        }
                        None
                    }
                    TreeMotion::Right => {
                        entry_at(index + 1).filter(|id| self.entries[id].parent == Some(prior))
                    }
                    _ => None,
                };
                if let Some(id) = target {
                    self.selected = id;
                }
                if motion == TreeMotion::Last {
                    self.end_pending = false;
                }
            }
            TreeAction::Reveal(id) => {
                if self.entries.contains_key(&id) {
                    let mut current = self.entries[&id].parent;
                    while let Some(parent) = current.filter(|parent| *parent != self.root) {
                        self.expanded.insert(parent);
                        current = self.entries.get(&parent).and_then(|entry| entry.parent);
                    }
                    self.expanded.insert(self.root);
                    self.selected = id;
                }
            }
            TreeAction::SetExpanded(mode) => {
                if self.entries[&prior].kind == EntryKind::Directory {
                    match mode {
                        Expansion::Toggle => {
                            if !self.expanded.remove(&prior) {
                                self.expanded.insert(prior);
                            }
                        }
                        Expansion::Expand => {
                            self.expanded.insert(prior);
                        }
                        Expansion::Collapse => {
                            self.expanded.remove(&prior);
                        }
                        Expansion::CollapseRecursively => {
                            let path = self.entries[&prior].path.clone();
                            self.recursive.retain(|item| !item.starts_with(&path));
                            self.recursive_capacity = false;
                            self.expanded
                                .retain(|id| !self.entries[id].path.starts_with(&path));
                        }
                        Expansion::ExpandRecursively => {
                            let path = self.entries[&prior].path.clone();
                            if !self.recursive.iter().any(|root| path.starts_with(root)) {
                                self.recursive.retain(|root| !root.starts_with(&path));
                                if self.recursive.len() < MAX_CACHED_ENTRIES {
                                    self.recursive.insert(path.clone());
                                } else {
                                    self.recursive_capacity = true;
                                }
                            }
                            self.expanded.extend(
                                self.entries
                                    .values()
                                    .filter(|entry| {
                                        entry.kind == EntryKind::Directory
                                            && entry.path.starts_with(&path)
                                    })
                                    .map(|entry| entry.id),
                            );
                        }
                    }
                }
            }
            TreeAction::SetSort(sort) => {
                if self.sort != sort {
                    self.sort = sort;
                    if self.query.text.is_empty() {
                        let root = self.entries[&self.root].clone();
                        let _ = self.reset_revision(root, self.revision);
                    }
                }
            }
            TreeAction::SetQuery(query) => {
                if query.matcher().is_err() {
                    return None;
                }
                if !query.text.is_empty() && self.query.text.is_empty() {
                    let mut ancestors = Vec::new();
                    let mut current = Some(self.selected);
                    while let Some(id) = current {
                        let Some(entry) = self.entries.get(&id) else {
                            break;
                        };
                        ancestors.push(Identity::of(entry));
                        current = entry.parent.filter(|_| id != self.root);
                    }
                    let expanded = self
                        .expanded
                        .iter()
                        .filter_map(|id| self.entries.get(id))
                        .map(Identity::of)
                        .collect();
                    self.before_search_restoration = Some((ancestors, expanded));
                    self.before_search_revision = Some(self.revision);
                }
                if query.text.is_empty() {
                    self.discard_search_entries();
                }
                self.generation = self.generation.wrapping_add(1);
                for state in self.children.values_mut() {
                    state.requested = None;
                    state.failed = None;
                    state.capacity_failed = false;
                    state.fetch = None;
                    state.navigation_origin = None;
                    state.select_on_arrival = false;
                }
                self.query = query;
                self.search_matches.clear();
                self.search_context.clear();
                self.search_start = None;
                self.search_next = None;
                self.search_origin = None;
                self.search_retry = None;
                self.search_capacity = false;
                self.search_select_match = true;
                self.search_ready = self.query.text.is_empty();
                self.search_request = (!self.search_ready).then(|| SearchFetch {
                    generation: self.generation,
                    revision: self.revision,
                    root: self.source_root.clone(),
                    browse: self.root,
                    query: self.query.clone(),
                    position: SearchPosition::First,
                    limit: 256,
                });
                if self.search_ready
                    && let Some((cursor, expanded)) = self.before_search_restoration.take()
                {
                    let same_revision = self.before_search_revision.take() == Some(self.revision);
                    self.saved_revision = same_revision.then_some(self.revision);
                    self.saved_cursor = cursor;
                    self.saved_expanded = expanded;
                    self.selected = self
                        .saved_cursor
                        .iter()
                        .find_map(|identity| {
                            self.entries
                                .values()
                                .find(|entry| {
                                    identity.matches(entry)
                                        || (same_revision && *identity == Identity::of(entry))
                                })
                                .map(|entry| entry.id)
                        })
                        .unwrap_or(self.root);
                    self.expanded = self
                        .entries
                        .values()
                        .filter(|entry| {
                            self.saved_expanded.iter().any(|identity| {
                                identity.matches(entry)
                                    || (same_revision && *identity == Identity::of(entry))
                            })
                        })
                        .map(|entry| entry.id)
                        .collect();
                    self.expanded.insert(self.root);
                }
            }
            TreeAction::ToggleMark => {
                if !self.search_ready {
                    return None;
                }
                return Some(PaneIntent::ToggleMark(MarkTarget::Entry(prior)));
            }
            TreeAction::ReviewCleanup(mode) => return Some(PaneIntent::ReviewCleanup(mode)),
        }
        if user_navigation && self.selected != prior {
            self.saved_cursor.clear();
        }
        self.fit_viewport(height);
        (self.selected != prior).then_some(PaneIntent::RevealEntry(self.selected))
    }
}

/// Renderer for remote rows. Loading indicators occupy a row and are never
/// returned as selectable entries.
pub struct RemoteTreeWidget<'a> {
    pub state: &'a RemoteTree,
    pub glyphs: crate::map::Glyphs,
    pub focused: bool,
    pub base: ratatui::style::Style,
    pub focus: ratatui::style::Style,
    pub marked: &'a dyn Fn(&Entry) -> bool,
    pub highlighted: &'a dyn Fn(&Entry) -> bool,
}

impl RemoteTreeWidget<'_> {
    /// The path and details come from the revision-pinned remote node cache.
    pub fn details(&self, reference: std::time::SystemTime) -> Vec<String> {
        let entry = self.state.focused_entry();
        let (summary, fields) = super::entry_details(entry, reference);
        [crate::map::escape_label(
            entry.path.as_os_str(),
            self.glyphs,
        )]
        .into_iter()
        .chain(summary)
        .chain([String::new()])
        .chain(fields)
        .collect()
    }

    pub fn render_at(
        &self,
        area: ratatui::layout::Rect,
        buf: &mut ratatui::buffer::Buffer,
        reference: std::time::SystemTime,
    ) {
        self.render_with_icons(area, buf, reference, IconStyle::Emoji, None);
    }

    pub fn render_with_icons(
        &self,
        area: ratatui::layout::Rect,
        buf: &mut ratatui::buffer::Buffer,
        reference: std::time::SystemTime,
        icon_style: IconStyle,
        palette: Option<TerminalPalette>,
    ) {
        use super::draw::{columns, paint_row_icon_style, resolve_row_icon, write, write_time};
        use crate::map::escape_label;
        use crate::util::format::{ByteUnits, format_byte_measure};
        use ratatui::layout::Rect;
        use ratatui::style::Modifier;

        if area.is_empty() {
            return;
        }
        buf.set_style(area, self.base);
        let indicator = if self.focused { "> " } else { "  " };
        let metric = match self.state.metric {
            ByteMetric::Apparent => "Apparent",
            ByteMetric::Allocated => "Allocated",
        };
        let (_, _, modified, _) = columns(area);
        let fallback = if modified.is_empty() {
            " | d Dates"
        } else {
            ""
        };
        let capacity = if self
            .state
            .children
            .get(&self.state.selected)
            .is_some_and(|state| state.capacity_failed)
        {
            " | Cache full"
        } else if self.state.recursive_capacity {
            " | Expansion limit"
        } else {
            ""
        };
        let search = if self.state.query.text.is_empty() {
            String::new()
        } else if self.state.search_failed() {
            " | Search failed".into()
        } else if self.state.search_request.is_some() {
            " | Searching".into()
        } else if self.state.search_ready {
            format!(" | {} results in window", self.state.search_matches.len())
        } else {
            " | Searching".into()
        };
        write(
            buf,
            Rect::new(area.x, area.y, area.width, 1),
            &format!(
                "{indicator}Tree | {metric} | {}{search}{fallback}{capacity}",
                self.state.sort.label()
            ),
            if self.focused { self.focus } else { self.base },
        );
        if area.height < 2 {
            return;
        }
        let (name, size, modified, created) = columns(Rect::new(area.x, area.y + 1, area.width, 1));
        for (column, label) in [
            (name, "Name"),
            (size, "Size"),
            (modified, "Modified"),
            (created, "Created"),
        ] {
            write(buf, column, label, self.base);
        }
        for (index, row) in self
            .state
            .rows(usize::from(area.height.saturating_sub(2)))
            .into_iter()
            .enumerate()
        {
            let row_area = Rect::new(area.x, area.y + 2 + index as u16, area.width, 1);
            let (name, size, modified, created) = columns(row_area);
            let RemoteRow::Entry {
                entry,
                depth,
                expanded,
            } = row
            else {
                let label = match row {
                    RemoteRow::Loading { .. } if self.state.search_capacity => {
                        "  Search exceeds cache"
                    }
                    RemoteRow::Loading { .. } if self.state.search_failed() => "  Search failed",
                    RemoteRow::Gap { parent, .. } | RemoteRow::Loading { parent, .. }
                        if self
                            .state
                            .children
                            .get(&parent)
                            .is_some_and(|state| state.capacity_failed) =>
                    {
                        "  Cache full; collapse folders"
                    }
                    RemoteRow::SearchGap { .. } if self.state.search_capacity => {
                        "  Search exceeds cache"
                    }
                    RemoteRow::Gap { parent, .. } | RemoteRow::Loading { parent, .. }
                        if self.state.directory_failed(parent) =>
                    {
                        "  Load failed"
                    }
                    RemoteRow::SearchGap { .. } if self.state.search_failed() => "  Search failed",
                    RemoteRow::Gap { before: true, .. } => "  ... previous entries",
                    RemoteRow::Gap { before: false, .. } => "  ... more entries",
                    RemoteRow::SearchGap { before: true } => "  ... previous results",
                    RemoteRow::SearchGap { before: false } => "  ... more results",
                    _ => "  Loading...",
                };
                write(buf, name, label, self.base);
                continue;
            };
            let selected = entry.id == self.state.cursor();
            let marked = (self.marked)(entry);
            let cursor = if selected { '>' } else { ' ' };
            let mark = if marked { '*' } else { ' ' };
            let highlight = if (self.highlighted)(entry) { '=' } else { ' ' };
            let branch = match entry.kind {
                EntryKind::Directory if expanded => '-',
                EntryKind::Directory => '+',
                _ => ' ',
            };
            let (icon, icon_space, icon_color) =
                resolve_row_icon(&entry.path, entry.kind, expanded, self.glyphs, icon_style);
            let label = escape_label(
                entry.path.file_name().unwrap_or(entry.path.as_os_str()),
                self.glyphs,
            );
            let indent = depth
                .saturating_mul(2)
                .min(usize::from(name.width.saturating_sub(10)) / 2);
            let prefix = format!("{cursor}{mark}{highlight} {:indent$}{branch} ", "");
            let title = format!("{prefix}{icon}{icon_space}{label}");
            let mut style = if marked {
                self.base.add_modifier(Modifier::REVERSED)
            } else if selected && self.focused {
                self.focus.remove_modifier(Modifier::REVERSED)
            } else {
                self.base
            };
            if selected && self.focused {
                style = style.add_modifier(Modifier::BOLD | Modifier::UNDERLINED);
            }
            write(buf, name, &title, style);
            write(
                buf,
                size,
                &format_byte_measure(entry.subtree_bytes.get(self.state.metric), ByteUnits::Iec),
                style,
            );
            write_time(buf, modified, entry.modified_at, reference, style);
            write_time(buf, created, entry.created_at, reference, style);
            buf.set_style(row_area, style);
            if !(selected && self.focused) && !marked {
                paint_row_icon_style(buf, name, &prefix, icon, icon_color, self.base, palette);
            }
        }
    }
}
