//! Revision-pinned remote tree state. Network I/O belongs to the host worker.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use crate::index::Revision;
use crate::snapshot::{ByteMetric, Entry, EntryId, EntryKind, ObjectId};
use crate::tui::panels::{MarkTarget, PaneIntent};

use super::{Expansion, TreeAction, TreeMotion, TreeQuery, TreeSort, measured};

/// One request is bound to both a revision and a local generation. Responses
/// from an earlier query, source or revision cannot mutate the current tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirectoryFetch {
    pub generation: u64,
    pub revision: Revision,
    pub root: PathBuf,
    pub directory: EntryId,
    pub after: Option<EntryId>,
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
}

/// The host resolves all search pages and ancestor chains at this revision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchFetch {
    pub generation: u64,
    pub revision: Revision,
    pub root: PathBuf,
    pub browse: EntryId,
    pub query: TreeQuery,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchError {
    Stale,
    InvalidPage,
}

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

#[derive(Default)]
struct Children {
    entries: Vec<Entry>,
    next: Option<EntryId>,
    requested: Option<DirectoryFetch>,
    complete: bool,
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
    metric: ByteMetric,
    sort: TreeSort,
    query: TreeQuery,
    search_request: Option<SearchFetch>,
    search_ready: bool,
    search_matches: BTreeSet<EntryId>,
    search_context: BTreeSet<EntryId>,
    before_search: Option<(EntryId, BTreeSet<EntryId>)>,
    before_search_restoration: Option<(Vec<Identity>, Vec<Identity>)>,
    recursive: BTreeSet<PathBuf>,
    saved_expanded: Vec<Identity>,
    saved_cursor: Vec<Identity>,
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
            metric,
            sort: TreeSort::Size,
            query: TreeQuery::default(),
            search_request: None,
            search_ready: true,
            search_matches: BTreeSet::new(),
            search_context: BTreeSet::new(),
            before_search: None,
            before_search_restoration: None,
            recursive: BTreeSet::new(),
            saved_expanded: Vec::new(),
            saved_cursor: Vec::new(),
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

    /// Reset only after the host has obtained the root at the new revision.
    /// Expanded paths are reopened as their identities are verified by pages.
    pub fn reset_revision(&mut self, root: Entry, revision: Revision) -> Result<(), FetchError> {
        if revision < self.revision {
            return Err(FetchError::Stale);
        }
        if root.path != self.root_path || root.kind != EntryKind::Directory {
            return Err(FetchError::InvalidPage);
        }
        let same_root = Identity::of(&self.entries[&self.root]).matches(&root);
        if same_root {
            if let Some((selected, expanded)) = self.before_search.take() {
                let mut ancestors = Vec::new();
                let mut current = Some(selected);
                while let Some(id) = current {
                    let Some(entry) = self.entries.get(&id) else {
                        break;
                    };
                    ancestors.push(Identity::of(entry));
                    current = entry.parent.filter(|_| id != self.root);
                }
                let expanded = expanded
                    .iter()
                    .filter_map(|id| self.entries.get(id))
                    .map(Identity::of)
                    .collect();
                self.before_search_restoration = Some((ancestors, expanded));
            }
        } else {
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
                .filter_map(|id| self.entries.get(id))
                .map(Identity::of)
                .collect()
        } else {
            Vec::new()
        };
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
        self.search_matches.clear();
        self.search_context.clear();
        self.before_search = None;
        self.recursive.clear();
        self.search_ready = self.query.text.is_empty();
        self.search_request = (!self.search_ready).then(|| SearchFetch {
            generation: self.generation,
            revision,
            root: self.source_root.clone(),
            browse: self.root,
            query: self.query.clone(),
        });
        Ok(())
    }

    pub fn pending_search(&self) -> Option<&SearchFetch> {
        self.search_request.as_ref()
    }

    /// Publish complete search results only after every result's ancestry has
    /// been fetched and validated at the request's revision.
    pub fn accept_search(
        &mut self,
        request: &SearchFetch,
        revision: Revision,
        chains: Vec<Vec<Entry>>,
    ) -> Result<(), FetchError> {
        if self.search_request.as_ref() != Some(request) || revision != self.revision {
            return Err(FetchError::Stale);
        }
        let mut entries: BTreeMap<EntryId, Entry> = BTreeMap::new();
        let mut matches = BTreeSet::new();
        let mut context = BTreeSet::from([self.root]);
        for chain in chains {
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
            matches.insert(chain.last().unwrap().id);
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
            }
        }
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
        self.search_request = None;
        if let Some(id) = self.visible().iter().find_map(|row| match row {
            RemoteRow::Entry { entry, .. } if self.search_matches.contains(&entry.id) => {
                Some(entry.id)
            }
            _ => None,
        }) {
            self.selected = id;
        }
        Ok(())
    }

    /// Returns newly scheduled requests. Repeated calls leave in-flight
    /// requests alone, allowing a host to bound its worker concurrency.
    pub fn pending_requests(&mut self) -> Vec<DirectoryFetch> {
        let mut requests = Vec::new();
        if !self.query.text.is_empty() {
            return requests;
        }
        for &directory in &self.expanded {
            let state = self.children.entry(directory).or_default();
            if !state.complete && state.requested.is_none() {
                let request = DirectoryFetch {
                    generation: self.generation,
                    revision: self.revision,
                    root: self.source_root.clone(),
                    directory,
                    after: state.next,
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

    /// Allows the host to retry a failed request without losing completed pages.
    pub fn fail_request(&mut self, request: &DirectoryFetch) {
        if let Some(state) = self.children.get_mut(&request.directory)
            && state.requested.as_ref() == Some(request)
        {
            state.requested = None;
        }
    }

    pub fn accept_page(
        &mut self,
        request: &DirectoryFetch,
        page: DirectoryResult,
    ) -> Result<(), FetchError> {
        if request.generation != self.generation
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
                    || state
                        .entries
                        .iter()
                        .any(|prior| prior.id == entry.id || prior.path == entry.path)
            })
            || page
                .next
                .is_some_and(|next| page.children.last().is_none_or(|entry| entry.id != next))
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
        let state = self.children.get_mut(&request.directory).unwrap();
        state.entries.extend(page.children);
        state.next = page.next;
        state.requested = None;
        if state.next.is_none() {
            state.complete = true;
            let entries = std::mem::take(&mut state.entries);
            for entry in entries {
                if entry.kind == EntryKind::Directory
                    && self
                        .recursive
                        .iter()
                        .any(|path| entry.path.starts_with(path))
                {
                    self.expanded.insert(entry.id);
                }
                if self.saved_expanded.iter().any(|old| old.matches(&entry)) {
                    self.expanded.insert(entry.id);
                }
                if let Some(rank) = self.saved_cursor.iter().position(|old| old.matches(&entry)) {
                    let current_rank = self
                        .entries
                        .get(&self.selected)
                        .and_then(|current| {
                            self.saved_cursor
                                .iter()
                                .position(|old| old.matches(current))
                        })
                        .unwrap_or(usize::MAX);
                    if rank < current_rank {
                        self.selected = entry.id;
                    }
                }
                self.entries.insert(entry.id, entry);
            }
        }
        Ok(())
    }

    fn ordered_children(&self, parent: EntryId) -> Vec<&Entry> {
        if self.query.text.is_empty()
            && !self
                .children
                .get(&parent)
                .is_some_and(|state| state.complete)
        {
            return Vec::new();
        }
        let mut children: Vec<_> = self
            .entries
            .values()
            .filter(|entry| {
                entry.parent == Some(parent)
                    && (self.query.text.is_empty() || self.search_context.contains(&entry.id))
            })
            .collect();
        children.sort_unstable_by(|left, right| {
            let order = match self.sort {
                TreeSort::Name => std::cmp::Ordering::Equal,
                TreeSort::Size => measured(right.subtree_bytes.get(self.metric))
                    .cmp(&measured(left.subtree_bytes.get(self.metric))),
                TreeSort::Modified => right.modified_at.cmp(&left.modified_at),
                TreeSort::Created => right.created_at.cmp(&left.created_at),
            };
            order
                .then_with(|| left.path.cmp(&right.path))
                .then_with(|| left.id.cmp(&right.id))
        });
        children
    }

    pub fn visible(&self) -> Vec<RemoteRow<'_>> {
        let mut rows = Vec::new();
        let mut stack = vec![(self.root, 0)];
        while let Some((id, depth)) = stack.pop() {
            let Some(entry) = self.entries.get(&id) else {
                continue;
            };
            let expanded = self.expanded.contains(&id);
            rows.push(RemoteRow::Entry {
                entry,
                depth,
                expanded,
            });
            if expanded {
                if (!self.query.text.is_empty() && !self.search_ready)
                    || (self.query.text.is_empty()
                        && !self.children.get(&id).is_some_and(|state| state.complete))
                {
                    rows.push(RemoteRow::Loading {
                        parent: id,
                        depth: depth + 1,
                    });
                } else {
                    stack.extend(
                        self.ordered_children(id)
                            .into_iter()
                            .rev()
                            .map(|entry| (entry.id, depth + 1)),
                    );
                }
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

    pub fn action(&mut self, action: TreeAction, height: usize) -> Option<PaneIntent> {
        let prior = self.selected;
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
                let entry_at = |i: usize| match rows.get(i) {
                    Some(RemoteRow::Entry { entry, .. }) => Some(entry.id),
                    _ => None,
                };
                let target = match motion {
                    TreeMotion::Up => (0..index).rev().find_map(entry_at),
                    TreeMotion::Down => (index + 1..rows.len())
                        .take_while(|&i| !matches!(rows[i], RemoteRow::Loading { .. }))
                        .find_map(entry_at),
                    TreeMotion::First => entry_at(0),
                    TreeMotion::Last
                        if !rows
                            .iter()
                            .any(|row| matches!(row, RemoteRow::Loading { .. })) =>
                    {
                        (0..rows.len()).rev().find_map(entry_at)
                    }
                    TreeMotion::PageUp => (0..index)
                        .rev()
                        .take_while(|&i| !matches!(rows[i], RemoteRow::Loading { .. }))
                        .filter_map(entry_at)
                        .nth(height.max(1) - 1)
                        .or_else(|| {
                            (0..index)
                                .rev()
                                .take_while(|&i| !matches!(rows[i], RemoteRow::Loading { .. }))
                                .filter_map(entry_at)
                                .last()
                        }),
                    TreeMotion::PageDown => (index + 1..rows.len())
                        .take_while(|&i| !matches!(rows[i], RemoteRow::Loading { .. }))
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
                    TreeMotion::Parent => self.entries.get(&prior).and_then(|entry| entry.parent),
                    TreeMotion::Left if self.expanded.contains(&prior) => {
                        self.expanded.remove(&prior);
                        None
                    }
                    TreeMotion::Left => self.entries.get(&prior).and_then(|entry| entry.parent),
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
                            self.expanded
                                .retain(|id| !self.entries[id].path.starts_with(&path));
                        }
                        Expansion::ExpandRecursively => {
                            let path = self.entries[&prior].path.clone();
                            self.recursive.insert(path.clone());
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
                    self.generation = self.generation.wrapping_add(1);
                    for state in self.children.values_mut().filter(|state| !state.complete) {
                        *state = Children::default();
                    }
                    if let Some(request) = &mut self.search_request {
                        request.generation = self.generation;
                    }
                }
            }
            TreeAction::SetQuery(query) => {
                if query.matcher().is_err() {
                    return None;
                }
                if !query.text.is_empty() && self.query.text.is_empty() {
                    self.before_search = Some((self.selected, self.expanded.clone()));
                }
                self.generation = self.generation.wrapping_add(1);
                for state in self.children.values_mut() {
                    state.requested = None;
                }
                self.query = query;
                self.search_matches.clear();
                self.search_context.clear();
                self.search_ready = self.query.text.is_empty();
                self.search_request = (!self.search_ready).then(|| SearchFetch {
                    generation: self.generation,
                    revision: self.revision,
                    root: self.source_root.clone(),
                    browse: self.root,
                    query: self.query.clone(),
                });
                if self.search_ready
                    && let Some((selected, expanded)) = self.before_search.take()
                {
                    self.selected = selected;
                    self.expanded = expanded;
                }
                if self.search_ready
                    && let Some((cursor, expanded)) = self.before_search_restoration.take()
                {
                    self.saved_cursor = cursor;
                    self.saved_expanded = expanded;
                    self.selected = self
                        .saved_cursor
                        .iter()
                        .find_map(|identity| {
                            self.entries
                                .values()
                                .find(|entry| identity.matches(entry))
                                .map(|entry| entry.id)
                        })
                        .unwrap_or(self.root);
                    self.expanded = self
                        .entries
                        .values()
                        .filter(|entry| {
                            self.saved_expanded
                                .iter()
                                .any(|identity| identity.matches(entry))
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
        use super::draw::{columns, write, write_time};
        use crate::map::{Glyphs, escape_label};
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
        let search = if self.state.query.text.is_empty() {
            String::new()
        } else if self.state.search_ready {
            format!(" | {} matches", self.state.search_matches.len())
        } else {
            " | Searching".into()
        };
        write(
            buf,
            Rect::new(area.x, area.y, area.width, 1),
            &format!(
                "{indicator}Tree | {metric} | {}{search}{fallback}",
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
                write(buf, name, "  Loading...", self.base);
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
            let icon = match (entry.kind, self.glyphs) {
                (EntryKind::Directory, Glyphs::Utf8) => "📁 ",
                (EntryKind::Directory, Glyphs::Ascii) => "[D] ",
                _ => "",
            };
            let label = escape_label(
                entry.path.file_name().unwrap_or(entry.path.as_os_str()),
                self.glyphs,
            );
            let indent = depth
                .saturating_mul(2)
                .min(usize::from(name.width.saturating_sub(10)) / 2);
            let title = format!(
                "{cursor}{mark}{highlight} {:indent$}{branch} {icon}{label}",
                ""
            );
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
        }
    }
}
