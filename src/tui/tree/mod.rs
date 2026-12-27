//! Filesystem tree navigation over an immutable snapshot. The host owns marks.

mod actions;
mod draw;
mod metrics;
pub mod remote;

use std::{
    collections::{BTreeSet, HashMap},
    ffi::OsString,
};

use crate::{
    query::{Error, Query, View, matcher::Matcher},
    snapshot::{ByteMetric, Entry, EntryId, EntryKind, Snapshot},
};

use super::panels::{CleanupMode, MarkTarget, PaneIntent};

pub use actions::{from_action, from_remote_action, represented_by};
pub(super) use draw::entry_detail_fields;
pub use draw::{TreeWidget, entry_details};
pub use metrics::record_mark_state;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TreeSort {
    Name,
    #[default]
    Size,
    SizeAscending,
    Modified,
    ModifiedAscending,
    Created,
    CreatedAscending,
}

impl TreeSort {
    pub fn next(self) -> Self {
        match self {
            Self::Name | Self::CreatedAscending => Self::Size,
            Self::Size => Self::SizeAscending,
            Self::SizeAscending => Self::Modified,
            Self::Modified => Self::ModifiedAscending,
            Self::ModifiedAscending => Self::Created,
            Self::Created => Self::CreatedAscending,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Name => "Name",
            Self::Size => "Size-",
            Self::SizeAscending => "Size+",
            Self::Modified => "Modified-",
            Self::ModifiedAscending => "Modified+",
            Self::Created => "Created-",
            Self::CreatedAscending => "Created+",
        }
    }

    pub fn order(self) -> Option<crate::util::sort::SortOrder> {
        use crate::util::sort::SortOrder as S;
        match self {
            Self::Name => None,
            Self::Size => Some(S::SizeLargest),
            Self::SizeAscending => Some(S::SizeSmallest),
            Self::Modified => Some(S::ModifiedNewest),
            Self::ModifiedAscending => Some(S::ModifiedOldest),
            Self::Created => Some(S::CreatedNewest),
            Self::CreatedAscending => Some(S::CreatedOldest),
        }
    }

    pub fn compare_entries(
        self,
        left: &Entry,
        right: &Entry,
        metric: ByteMetric,
    ) -> std::cmp::Ordering {
        let order = self.order().map_or(std::cmp::Ordering::Equal, |order| {
            crate::util::sort::compare(left, right, order, metric)
        });
        order
            .then_with(|| left.path.cmp(&right.path))
            .then_with(|| left.id.cmp(&right.id))
    }
}

impl From<TreeSort> for crate::api::DirectorySort {
    fn from(sort: TreeSort) -> Self {
        match sort {
            TreeSort::Name => Self::Name,
            TreeSort::Size => Self::Size,
            TreeSort::SizeAscending => Self::SizeAscending,
            TreeSort::Modified => Self::Modified,
            TreeSort::ModifiedAscending => Self::ModifiedAscending,
            TreeSort::Created => Self::Created,
            TreeSort::CreatedAscending => Self::CreatedAscending,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TreeQuery {
    pub text: OsString,
    pub pattern: bool,
}

impl TreeQuery {
    fn matcher(&self) -> Result<Matcher, Error> {
        let mut query = Query {
            view: View::Search,
            text: self.text.clone(),
            scope: None,
            metric: ByteMetric::Apparent,
            filters: Default::default(),
        };
        query.filters.pattern = self.pattern;
        Matcher::new(&query)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TreeMotion {
    Up,
    Down,
    First,
    Last,
    PageUp,
    PageDown,
    Left,
    Right,
    Parent,
    NextMatch,
    PreviousMatch,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Expansion {
    Toggle,
    Expand,
    Collapse,
    ExpandRecursively,
    CollapseRecursively,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TreeAction {
    Move(TreeMotion),
    Reveal(EntryId),
    SetExpanded(Expansion),
    SetSort(TreeSort),
    SetQuery(TreeQuery),
    ToggleMark,
    ReviewCleanup(CleanupMode),
}

#[derive(Clone, Copy, Debug)]
pub struct TreeRow<'a> {
    pub entry: &'a Entry,
    pub depth: usize,
    pub expanded: bool,
}

#[derive(Clone, Default)]
struct Cursor {
    expanded: BTreeSet<EntryId>,
    selected: Option<EntryId>,
    first_row: usize,
}

/// Construct for one source and browse root. Call `reconcile` before using a
/// replacement snapshot, even when the new source reuses the same IDs.
pub struct TreeState {
    root: EntryId,
    cursor: Cursor,
    sort: TreeSort,
    metric: ByteMetric,
    query: TreeQuery,
    before_search: Option<Cursor>,
    matches: Vec<EntryId>,
    search_order: HashMap<EntryId, usize>,
    search_context: BTreeSet<EntryId>,
    // Rebuild topology only on a structural action. Moving the cursor and
    // painting read the indexed slice directly, independent of total rows.
    visible: Vec<(EntryId, usize)>,
    positions: HashMap<EntryId, usize>,
}

impl TreeState {
    pub fn new(snapshot: &Snapshot, root: EntryId, metric: ByteMetric) -> Self {
        let mut state = Self {
            root,
            cursor: Cursor {
                expanded: BTreeSet::from([root]),
                selected: Some(root),
                first_row: 0,
            },
            sort: TreeSort::default(),
            metric,
            query: TreeQuery::default(),
            before_search: None,
            matches: Vec::new(),
            search_order: HashMap::new(),
            search_context: BTreeSet::new(),
            visible: Vec::new(),
            positions: HashMap::new(),
        };
        state.rebuild(snapshot);
        state
    }

    pub fn root(&self) -> EntryId {
        self.root
    }

    pub fn cursor(&self) -> Option<EntryId> {
        self.cursor.selected
    }

    pub fn sort(&self) -> TreeSort {
        self.sort
    }

    pub fn metric(&self) -> ByteMetric {
        self.metric
    }

    pub fn query(&self) -> &TreeQuery {
        &self.query
    }

    pub fn match_count(&self) -> usize {
        self.matches.len()
    }

    pub fn set_metric(&mut self, snapshot: &Snapshot, metric: ByteMetric) {
        if self.metric != metric {
            self.metric = metric;
            self.index_search(snapshot);
            self.rebuild(snapshot);
        }
    }

    pub fn rows<'s>(
        &'s self,
        snapshot: &'s Snapshot,
        height: usize,
    ) -> impl Iterator<Item = TreeRow<'s>> + 's {
        self.visible
            .iter()
            .skip(self.cursor.first_row)
            .take(height)
            .filter_map(move |&(id, depth)| {
                Some(TreeRow {
                    entry: snapshot.entry(id)?,
                    depth,
                    expanded: self.cursor.expanded.contains(&id),
                })
            })
    }

    pub fn fit_viewport(&mut self, height: usize) {
        let height = height.max(1);
        if let Some(&row) = self
            .cursor
            .selected
            .as_ref()
            .and_then(|id| self.positions.get(id))
        {
            self.cursor.first_row = self
                .cursor
                .first_row
                .max((row + 1).saturating_sub(height))
                .min(row)
                .min(self.visible.len().saturating_sub(height));
        }
    }

    pub fn action(
        &mut self,
        snapshot: &Snapshot,
        action: TreeAction,
        page: usize,
    ) -> Result<Option<PaneIntent>, Error> {
        if !crate::telemetry::enabled() {
            return self.apply_action(snapshot, action, page);
        }
        let before = self.view_state();
        let is_query = matches!(action, TreeAction::SetQuery(_));
        let observation = metrics::ActionObservation::start(&action);
        let result = self.apply_action(snapshot, action, page);
        let outcome = match &result {
            Err(_) => "invalid",
            Ok(Some(PaneIntent::ToggleMark(_) | PaneIntent::ReviewCleanup(_))) => "intent",
            Ok(_) if is_query || before != self.view_state() => "applied",
            Ok(_) => "unchanged",
        };
        observation.finish(outcome, result.is_ok(), self.matches.len());
        result
    }

    fn view_state(&self) -> (Option<EntryId>, usize, usize, usize, TreeSort) {
        (
            self.cursor.selected,
            self.cursor.first_row,
            self.cursor.expanded.len(),
            self.visible.len(),
            self.sort,
        )
    }

    fn apply_action(
        &mut self,
        snapshot: &Snapshot,
        action: TreeAction,
        page: usize,
    ) -> Result<Option<PaneIntent>, Error> {
        let previous = self.cursor.selected;
        match action {
            TreeAction::Move(motion) => self.navigate(snapshot, motion, page),
            TreeAction::Reveal(id) => self.reveal_entries(snapshot, [id], page),
            TreeAction::SetExpanded(expansion) => self.expand(snapshot, expansion),
            TreeAction::SetSort(sort) => {
                self.sort = sort;
                self.index_search(snapshot);
                self.rebuild(snapshot);
            }
            TreeAction::SetQuery(query) => self.set_query(snapshot, query)?,
            TreeAction::ToggleMark => {
                return Ok(self
                    .cursor
                    .selected
                    .map(|id| PaneIntent::ToggleMark(MarkTarget::Entry(id))));
            }
            TreeAction::ReviewCleanup(mode) => return Ok(Some(PaneIntent::ReviewCleanup(mode))),
        }
        self.fit_viewport(page);
        Ok(self
            .cursor
            .selected
            .filter(|id| Some(*id) != previous)
            .map(PaneIntent::RevealEntry))
    }

    /// Reveal concrete members of an aggregate without making the aggregate a mark target.
    pub fn reveal_entries(
        &mut self,
        snapshot: &Snapshot,
        entries: impl IntoIterator<Item = EntryId>,
        height: usize,
    ) {
        let mut first = None;
        let mut changed = false;
        for id in entries {
            let Some(ancestors) = ancestors(snapshot, self.root, id) else {
                continue;
            };
            first.get_or_insert(id);
            if !self.query.text.is_empty() {
                changed |= self.search_context.insert(id);
                self.search_context.extend(ancestors.iter().copied());
            }
            for ancestor in ancestors {
                changed |= self.cursor.expanded.insert(ancestor);
            }
        }
        if changed {
            self.rebuild(snapshot);
        }
        if first.is_some() {
            self.cursor.selected = first;
            self.fit_viewport(height);
        }
    }

    /// Remap IDs using the same native path and verified object identity.
    /// Pass the old and new snapshots for the same source; use a fresh state
    /// when switching sources. Synthetic archive members reset on refresh.
    pub fn reconcile(&mut self, previous: &Snapshot, next: &Snapshot) {
        let entries: HashMap<_, _> = next.entries().map(|entry| (&entry.path, entry)).collect();
        let remap = |id| {
            let old = previous.entry(id)?;
            let new = entries.get(&old.path)?;
            (old.object.is_some()
                && old.object == new.object
                && old.kind == new.kind
                && old.created_at == new.created_at)
                .then_some(new.id)
        };
        let Some(root) = remap(self.root) else {
            *self = Self::new(next, next.root().id, self.metric);
            return;
        };
        let old_root = self.root;
        let update = |cursor: &mut Cursor| {
            cursor.expanded = cursor.expanded.iter().filter_map(|&id| remap(id)).collect();
            cursor.selected = cursor
                .selected
                .and_then(|id| {
                    remap(id).or_else(|| {
                        ancestors(previous, old_root, id)?
                            .into_iter()
                            .find_map(remap)
                    })
                })
                .filter(|&id| ancestors(next, root, id).is_some())
                .or(Some(root));
        };
        update(&mut self.cursor);
        if let Some(cursor) = &mut self.before_search {
            update(cursor);
        }
        self.root = root;
        self.index_search(next);
        self.rebuild(next);
    }

    fn navigate(&mut self, snapshot: &Snapshot, motion: TreeMotion, page: usize) {
        let Some(id) = self.cursor.selected else {
            return;
        };
        let index = self.positions.get(&id).copied().unwrap_or(0);
        let last = self.visible.len().saturating_sub(1);
        let offset = page.max(1);
        let target = match motion {
            TreeMotion::Up => self.visible.get(index.saturating_sub(1)).map(|row| row.0),
            TreeMotion::Down => self.visible.get((index + 1).min(last)).map(|row| row.0),
            TreeMotion::First => self.visible.first().map(|row| row.0),
            TreeMotion::Last => self.visible.last().map(|row| row.0),
            TreeMotion::PageUp => self
                .visible
                .get(index.saturating_sub(offset))
                .map(|row| row.0),
            TreeMotion::PageDown => self
                .visible
                .get(index.saturating_add(offset).min(last))
                .map(|row| row.0),
            TreeMotion::Left if self.cursor.expanded.contains(&id) => {
                self.expand(snapshot, Expansion::Collapse);
                return;
            }
            TreeMotion::Left | TreeMotion::Parent if id != self.root => {
                snapshot.entry(id).and_then(|entry| entry.parent)
            }
            TreeMotion::Right if !self.cursor.expanded.contains(&id) => {
                self.expand(snapshot, Expansion::Expand);
                return;
            }
            TreeMotion::Right => self
                .visible
                .get(index + 1)
                .filter(|row| row.1 > self.visible[index].1)
                .map(|row| row.0),
            TreeMotion::NextMatch | TreeMotion::PreviousMatch => {
                let rank = self.search_order.get(&id).copied().unwrap_or(0);
                let before = self
                    .matches
                    .partition_point(|candidate| self.search_order[candidate] < rank);
                let target = if motion == TreeMotion::NextMatch {
                    let after = before + usize::from(self.matches.get(before) == Some(&id));
                    self.matches.get(after).or_else(|| self.matches.first())
                } else {
                    before
                        .checked_sub(1)
                        .and_then(|index| self.matches.get(index))
                        .or_else(|| self.matches.last())
                };
                if let Some(&target) = target {
                    self.reveal_entries(snapshot, [target], page);
                }
                return;
            }
            _ => None,
        };
        if let Some(target) = target {
            self.cursor.selected = Some(target);
        }
    }

    fn expand(&mut self, snapshot: &Snapshot, expansion: Expansion) {
        let Some(entry) = self.cursor.selected.and_then(|id| snapshot.entry(id)) else {
            return;
        };
        if entry.kind != EntryKind::Directory {
            return;
        }
        let opening = match expansion {
            Expansion::Toggle => !self.cursor.expanded.contains(&entry.id),
            Expansion::Expand | Expansion::ExpandRecursively => true,
            Expansion::Collapse | Expansion::CollapseRecursively => false,
        };
        let recursive = matches!(
            expansion,
            Expansion::ExpandRecursively | Expansion::CollapseRecursively
        );
        let mut stack = vec![entry.id];
        while let Some(id) = stack.pop() {
            if opening {
                self.cursor.expanded.insert(id);
            } else {
                self.cursor.expanded.remove(&id);
            }
            if recursive {
                stack.extend(
                    snapshot
                        .children(id)
                        .filter(|entry| entry.kind == EntryKind::Directory)
                        .map(|entry| entry.id),
                );
            }
        }
        self.rebuild(snapshot);
    }

    fn set_query(&mut self, snapshot: &Snapshot, query: TreeQuery) -> Result<(), Error> {
        // Validate before replacing the current context.
        query.matcher()?;
        if query.text.is_empty() {
            if let Some(saved) = self.before_search.take() {
                self.cursor = saved;
            }
        } else if let Some(saved) = &self.before_search {
            self.cursor = saved.clone();
        } else {
            self.before_search = Some(self.cursor.clone());
        }
        self.query = query;
        self.index_search(snapshot);
        if !self.query.text.is_empty() {
            self.cursor
                .expanded
                .extend(self.search_context.iter().copied().filter(|&id| {
                    snapshot
                        .entry(id)
                        .is_some_and(|entry| entry.kind == EntryKind::Directory)
                }));
        }
        self.rebuild(snapshot);
        if let Some(&id) = self.matches.first() {
            self.cursor.selected = Some(id);
        }
        Ok(())
    }

    fn index_search(&mut self, snapshot: &Snapshot) {
        self.matches.clear();
        self.search_order.clear();
        self.search_context.clear();
        if self.query.text.is_empty() {
            return;
        }
        let (Some(root), Ok(matcher)) = (snapshot.entry(self.root), self.query.matcher()) else {
            return;
        };
        let started = metrics::start();
        let all = walk(snapshot, root, self.sort, self.metric, |_| true, |_| true);
        let root_path = snapshot.display_path(root);
        self.search_context.insert(self.root);
        for (index, &(id, _)) in all.iter().enumerate() {
            self.search_order.insert(id, index);
            let path = snapshot.display_path(snapshot.entry(id).unwrap());
            if matcher.matches(path, root_path).is_some() {
                self.matches.push(id);
                let mut parent = Some(id);
                while let Some(id) = parent.filter(|&id| self.search_context.insert(id)) {
                    parent = snapshot.entry(id).and_then(|entry| entry.parent);
                }
            }
        }
        metrics::searched(started, all.len(), self.matches.len());
    }

    fn rebuild(&mut self, snapshot: &Snapshot) {
        let started = metrics::start();
        self.visible = snapshot.entry(self.root).map_or_else(Vec::new, |root| {
            walk(
                snapshot,
                root,
                self.sort,
                self.metric,
                |id| self.cursor.expanded.contains(&id),
                |id| self.query.text.is_empty() || self.search_context.contains(&id),
            )
        });
        self.positions = self
            .visible
            .iter()
            .enumerate()
            .map(|(index, &(id, _))| (id, index))
            .collect();
        self.cursor.selected = self
            .cursor
            .selected
            .filter(|id| self.positions.contains_key(id))
            .or_else(|| self.visible.first().map(|row| row.0));
        metrics::rebuilt(started, self.visible.len());
    }
}

fn ancestors(snapshot: &Snapshot, root: EntryId, id: EntryId) -> Option<Vec<EntryId>> {
    let mut chain = Vec::new();
    let mut id = id;
    while id != root {
        id = snapshot.entry(id)?.parent?;
        chain.push(id);
    }
    Some(chain)
}

fn walk(
    snapshot: &Snapshot,
    root: &Entry,
    sort: TreeSort,
    metric: ByteMetric,
    expanded: impl Fn(EntryId) -> bool,
    included: impl Fn(EntryId) -> bool,
) -> Vec<(EntryId, usize)> {
    let mut stack = vec![(root, 0)];
    let mut rows = Vec::new();
    while let Some((entry, depth)) = stack.pop() {
        rows.push((entry.id, depth));
        if !expanded(entry.id) {
            continue;
        }
        let mut children: Vec<_> = snapshot
            .children(entry.id)
            .filter(|child| included(child.id))
            .collect();
        children.sort_unstable_by(|left, right| sort.compare_entries(left, right, metric));
        stack.extend(children.into_iter().rev().map(|child| (child, depth + 1)));
    }
    rows
}
