//! Bounded best-first tree model shared across local scans, archives, SQLite indexes, and API clients.

use std::{
    cmp::Ordering,
    collections::{BTreeSet, BinaryHeap, HashMap},
    path::{Path, PathBuf},
};

use crate::{
    api::{Client, DirectorySort, MAX_QUERY_PAGE, RootSortedDirectoryRequest},
    index::{Read, Revision},
    snapshot::{ByteMetric, Bytes, Entry, EntryId, EntryKind, Snapshot},
};

pub use crate::tui::tree::TreeSort;

pub mod render;

pub use render::{
    IconMode, RenderOptions, render_tree, render_tree_styled, render_tree_styled_with_icons,
};

#[derive(Debug, thiserror::Error)]
pub enum TreeError {
    #[error(transparent)]
    Index(#[from] crate::index::Error),
    #[error(transparent)]
    Api(#[from] crate::api::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Message(String),
}

impl TreeError {
    pub fn watermark_changed(&self) -> bool {
        matches!(self, Self::Api(error) if error.watermark_changed())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SortedChildren {
    pub entries: Vec<Entry>,
    pub total: u64,
}

pub trait TreeDirectorySource {
    fn root(&self) -> &Entry;

    fn display_path<'a>(&'a self, entry: &'a Entry) -> &'a Path {
        &entry.path
    }

    fn children(
        &mut self,
        parent: EntryId,
        sort: TreeSort,
        metric: ByteMetric,
        limit: u32,
    ) -> Result<SortedChildren, TreeError>;

    /// Return the total number of direct children of `parent` without
    /// materializing or sorting child entries.
    ///
    /// Like [`Self::children`], calling this consumes `parent` from any
    /// stateful traversal table.
    fn child_count(
        &mut self,
        parent: EntryId,
        sort: TreeSort,
        metric: ByteMetric,
    ) -> Result<u64, TreeError> {
        Ok(self.children(parent, sort, metric, 0)?.total)
    }

    /// Notify the source that a previously returned directory candidate will
    /// never be expanded via [`Self::children`] or queried via [`Self::child_count`],
    /// allowing stateful sources to release retained traversal metadata.
    fn discard_candidate(&mut self, _id: EntryId) {}
}

/// Tree source backed by an in-memory `Snapshot` (local walk, NTFS MFT scan,
/// archive container, or direct MFT `api::direct::snapshot::load_existing`).
pub struct SnapshotTreeSource<'a>(pub &'a Snapshot);

impl<'a> SnapshotTreeSource<'a> {
    pub fn new(snapshot: &'a Snapshot) -> Self {
        Self(snapshot)
    }
}

impl TreeDirectorySource for SnapshotTreeSource<'_> {
    fn root(&self) -> &Entry {
        self.0.root()
    }

    fn display_path<'a>(&'a self, entry: &'a Entry) -> &'a Path {
        self.0.display_path(entry)
    }

    fn child_count(
        &mut self,
        parent: EntryId,
        _sort: TreeSort,
        _metric: ByteMetric,
    ) -> Result<u64, TreeError> {
        Ok(self.0.children(parent).count() as u64)
    }

    fn children(
        &mut self,
        parent: EntryId,
        sort: TreeSort,
        metric: ByteMetric,
        limit: u32,
    ) -> Result<SortedChildren, TreeError> {
        let mut children: Vec<&Entry> = self.0.children(parent).collect();
        let total = children.len() as u64;
        if limit == 0 || children.is_empty() {
            return Ok(SortedChildren {
                entries: Vec::new(),
                total,
            });
        }
        children.sort_unstable_by(|left, right| sort.compare_entries(left, right, metric));
        children.truncate(limit as usize);
        Ok(SortedChildren {
            entries: children.into_iter().cloned().collect(),
            total,
        })
    }
}

/// Bounded tree source backed by a pinned read-only SQLite index handle.
/// Queries direct children in bounded pages without materializing a full snapshot.
pub struct IndexReadTreeSource<'a> {
    read: &'a Read,
    index_root: PathBuf,
    root: Entry,
}

impl<'a> IndexReadTreeSource<'a> {
    pub fn new(read: &'a Read, index_root: PathBuf, root: Entry) -> Self {
        Self {
            read,
            index_root,
            root,
        }
    }

    pub fn index_root(&self) -> &Path {
        &self.index_root
    }
}

struct WorstFirstEntry {
    entry: Entry,
    sort: TreeSort,
    metric: ByteMetric,
}

impl PartialEq for WorstFirstEntry {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for WorstFirstEntry {}

impl PartialOrd for WorstFirstEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for WorstFirstEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        self.sort
            .compare_entries(&self.entry, &other.entry, self.metric)
    }
}

impl TreeDirectorySource for IndexReadTreeSource<'_> {
    fn root(&self) -> &Entry {
        &self.root
    }

    fn children(
        &mut self,
        parent: EntryId,
        sort: TreeSort,
        metric: ByteMetric,
        limit: u32,
    ) -> Result<SortedChildren, TreeError> {
        if self
            .read
            .entry(&self.index_root, parent)?
            .is_none_or(|row| row.entry.kind != EntryKind::Directory)
        {
            return Err(TreeError::Message(format!(
                "indexed directory {parent:?} is missing in root {:?}",
                self.index_root
            )));
        }

        let capacity = limit as usize;
        let mut retained =
            BinaryHeap::<WorstFirstEntry>::with_capacity(capacity.min(MAX_QUERY_PAGE as usize));
        let mut total = 0u64;
        let mut after = None;
        loop {
            let batch =
                self.read
                    .children_after(&self.index_root, parent, after, MAX_QUERY_PAGE)?;
            if batch.is_empty() {
                break;
            }
            after = batch.last().map(|row| row.entry.id);
            for row in batch {
                total = total.checked_add(1).ok_or(crate::index::Error::Invalid(
                    "directory child count overflow",
                ))?;
                if capacity == 0 {
                    continue;
                }
                if retained.len() < capacity {
                    retained.push(WorstFirstEntry {
                        entry: row.entry,
                        sort,
                        metric,
                    });
                } else if retained.peek().is_some_and(|worst| {
                    sort.compare_entries(&row.entry, &worst.entry, metric) == Ordering::Less
                }) {
                    retained.pop();
                    retained.push(WorstFirstEntry {
                        entry: row.entry,
                        sort,
                        metric,
                    });
                }
            }
        }

        let mut entries: Vec<Entry> = retained.into_iter().map(|item| item.entry).collect();
        entries.sort_unstable_by(|left, right| sort.compare_entries(left, right, metric));
        Ok(SortedChildren { entries, total })
    }
}

/// Bounded tree source backed by a remote or in-process API `Client` via `/v1/root-sorted-directory`,
/// pinned to a single root's committed revision so unrelated root commits do not interrupt pagination.
pub struct ClientTreeSource<'a> {
    client: &'a Client,
    runtime: &'a tokio::runtime::Runtime,
    index_root: PathBuf,
    revision: Revision,
    root: Entry,
}

impl<'a> ClientTreeSource<'a> {
    pub fn new(
        client: &'a Client,
        runtime: &'a tokio::runtime::Runtime,
        index_root: PathBuf,
        revision: Revision,
        root: Entry,
    ) -> Self {
        Self {
            client,
            runtime,
            index_root,
            revision,
            root,
        }
    }

    pub fn index_root(&self) -> &Path {
        &self.index_root
    }

    pub fn revision(&self) -> Revision {
        self.revision
    }
}

impl TreeDirectorySource for ClientTreeSource<'_> {
    fn root(&self) -> &Entry {
        &self.root
    }

    fn children(
        &mut self,
        parent: EntryId,
        sort: TreeSort,
        metric: ByteMetric,
        limit: u32,
    ) -> Result<SortedChildren, TreeError> {
        let directory_sort = DirectorySort::from(sort);
        if limit == 0 {
            let page = self.runtime.block_on(self.client.root_sorted_directory(
                &RootSortedDirectoryRequest {
                    root: self.index_root.clone(),
                    directory: parent,
                    revision: self.revision,
                    sort: directory_sort,
                    metric,
                    after: None,
                    before: None,
                    last: false,
                    limit: 1,
                },
            ))?;
            if page.watermark < self.revision {
                return Err(TreeError::Api(crate::api::Error::Response {
                    status: 409,
                    code: "watermark_changed".to_owned(),
                    message: format!(
                        "sorted directory watermark {} precedes pinned root revision {}",
                        page.watermark.0, self.revision.0
                    ),
                }));
            }
            if page.directory.entry.id != parent {
                return Err(TreeError::Message(
                    "sorted directory response did not match requested directory".to_owned(),
                ));
            }
            return Ok(SortedChildren {
                entries: Vec::new(),
                total: page.total,
            });
        }

        let target = limit as usize;
        let mut entries = Vec::with_capacity(target.min(MAX_QUERY_PAGE as usize));
        let mut total = 0u64;
        let mut after = None;

        while entries.len() < target {
            let page_limit = (target - entries.len()).min(MAX_QUERY_PAGE as usize) as u32;
            let page = self.runtime.block_on(self.client.root_sorted_directory(
                &RootSortedDirectoryRequest {
                    root: self.index_root.clone(),
                    directory: parent,
                    revision: self.revision,
                    sort: directory_sort,
                    metric,
                    after,
                    before: None,
                    last: false,
                    limit: page_limit,
                },
            ))?;
            if page.watermark < self.revision {
                return Err(TreeError::Api(crate::api::Error::Response {
                    status: 409,
                    code: "watermark_changed".to_owned(),
                    message: format!(
                        "sorted directory watermark {} precedes pinned root revision {}",
                        page.watermark.0, self.revision.0
                    ),
                }));
            }
            if page.directory.entry.id != parent {
                return Err(TreeError::Message(
                    "sorted directory response did not match requested directory".to_owned(),
                ));
            }
            total = page.total;
            if page.children.is_empty() {
                break;
            }
            entries.extend(page.children.into_iter().map(|item| item.entry));
            if entries.len() >= target {
                entries.truncate(target);
                break;
            }
            let Some(next) = page.next else {
                break;
            };
            if after == Some(next) {
                return Err(TreeError::Message(
                    "sorted directory cursor did not advance".to_owned(),
                ));
            }
            after = Some(next);
        }

        Ok(SortedChildren { entries, total })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TreeOptions {
    pub max_depth: usize,
    pub limit: usize,
    pub summarize: bool,
    pub sort: TreeSort,
    pub metric: ByteMetric,
}

impl Default for TreeOptions {
    fn default() -> Self {
        Self {
            max_depth: 4,
            limit: 20,
            summarize: false,
            sort: TreeSort::SizeAscending,
            metric: ByteMetric::Allocated,
        }
    }
}

pub fn effective_metric(root: &Entry, requested: ByteMetric) -> ByteMetric {
    if requested == ByteMetric::Allocated
        && root.subtree_bytes.allocated == Bytes::Unknown
        && root.subtree_bytes.apparent != Bytes::Unknown
    {
        ByteMetric::Apparent
    } else {
        requested
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundedTree {
    pub root: Entry,
    pub root_display_path: PathBuf,
    pub requested_metric: ByteMetric,
    pub effective_metric: ByteMetric,
    pub sort: TreeSort,
    pub max_depth: usize,
    pub limit: usize,
    pub summarize: bool,
    pub lines: Vec<TreeLine>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeLine {
    pub depth: usize,
    pub ancestors_continue: Vec<bool>,
    pub is_last: bool,
    pub kind: TreeLineKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::large_enum_variant)]
pub enum TreeLineKind {
    Entry {
        entry: Entry,
        display_path: PathBuf,
        expanded: bool,
        child_count: Option<u64>,
    },
    More {
        omitted: u64,
    },
}

struct BestFirstCandidate {
    parent: EntryId,
    entry: Entry,
    depth: usize,
    sort: TreeSort,
    metric: ByteMetric,
}

impl PartialEq for BestFirstCandidate {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for BestFirstCandidate {}

impl PartialOrd for BestFirstCandidate {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for BestFirstCandidate {
    fn cmp(&self, other: &Self) -> Ordering {
        // Ascending best-first order so `BTreeSet::pop_first` yields the highest-ranked
        // candidate and `BTreeSet::pop_last` evicts the worst candidate beyond `remaining`.
        // Tie-break by `entry.id` so distinct entries never collide in the set.
        self.sort
            .compare_entries(&self.entry, &other.entry, self.metric)
            .then_with(|| self.depth.cmp(&other.depth))
            .then_with(|| self.parent.cmp(&other.parent))
            .then_with(|| self.entry.id.cmp(&other.entry.id))
    }
}

fn push_bounded_candidate(
    frontier: &mut BTreeSet<BestFirstCandidate>,
    candidate: BestFirstCandidate,
    remaining: usize,
) -> Option<BestFirstCandidate> {
    if remaining == 0 {
        return Some(candidate);
    }
    if frontier.len() < remaining {
        frontier.insert(candidate);
        None
    } else if frontier.last().is_some_and(|worst| candidate < *worst) {
        let evicted = frontier.pop_last();
        frontier.insert(candidate);
        evicted
    } else {
        Some(candidate)
    }
}

enum EmitFrame {
    Entry {
        entry: Box<Entry>,
        display_path: PathBuf,
        depth: usize,
        ancestors_continue: Vec<bool>,
        is_last: bool,
    },
    More {
        omitted: u64,
        depth: usize,
        ancestors_continue: Vec<bool>,
        is_last: bool,
    },
}

/// Build a tree from any `TreeDirectorySource`.
///
/// When `options.summarize` is `false` (default), all entries on every level up
/// to `options.max_depth` are included with no `More` truncation rows. When
/// `options.summarize` is `true`, a bounded best-first selection keeps at most
/// `options.limit` descendant entries and emits `More` rows for omitted siblings.
/// Under `TreeSort::SizeAscending`, summarization still selects the largest
/// entries while ordering displayed siblings smallest-to-largest so the biggest
/// items appear at the bottom.
pub fn build_tree<S: TreeDirectorySource>(
    source: &mut S,
    options: TreeOptions,
) -> Result<BoundedTree, TreeError> {
    let root = source.root().clone();
    let root_display_path = source.display_path(&root).to_path_buf();
    let effective = effective_metric(&root, options.metric);
    let selection_sort = if options.summarize && options.sort == TreeSort::SizeAscending {
        TreeSort::Size
    } else {
        options.sort
    };

    if options.max_depth == 0
        || (options.summarize && options.limit == 0)
        || root.kind != EntryKind::Directory
    {
        let child_count = if root.kind == EntryKind::Directory
            && root.coverage != crate::snapshot::Coverage::Unobserved
        {
            Some(source.child_count(root.id, selection_sort, effective)?)
        } else {
            None
        };
        return Ok(BoundedTree {
            root: root.clone(),
            root_display_path: root_display_path.clone(),
            requested_metric: options.metric,
            effective_metric: effective,
            sort: options.sort,
            max_depth: options.max_depth,
            limit: options.limit,
            summarize: options.summarize,
            lines: vec![TreeLine {
                depth: 0,
                ancestors_continue: Vec::new(),
                is_last: true,
                kind: TreeLineKind::Entry {
                    entry: root,
                    display_path: root_display_path,
                    expanded: false,
                    child_count,
                },
            }],
        });
    }

    let mut total_children: HashMap<EntryId, u64> = HashMap::new();
    let mut selected_children: HashMap<EntryId, Vec<(Entry, PathBuf)>> = HashMap::new();
    let mut selected_count = 0usize;

    if options.summarize && options.limit < usize::MAX {
        let mut frontier: BTreeSet<BestFirstCandidate> = BTreeSet::new();

        let root_page = source.children(
            root.id,
            selection_sort,
            effective,
            u32::try_from(options.limit).unwrap_or(u32::MAX),
        )?;
        total_children.insert(root.id, root_page.total);
        for child in root_page.entries {
            if let Some(discarded) = push_bounded_candidate(
                &mut frontier,
                BestFirstCandidate {
                    parent: root.id,
                    entry: child,
                    depth: 1,
                    sort: selection_sort,
                    metric: effective,
                },
                options.limit,
            ) && discarded.entry.kind == EntryKind::Directory
            {
                source.discard_candidate(discarded.entry.id);
            }
        }

        while selected_count < options.limit {
            let Some(candidate) = frontier.pop_first() else {
                break;
            };
            let entry = candidate.entry;
            let display_path = source.display_path(&entry).to_path_buf();
            let entry_id = entry.id;
            let entry_kind = entry.kind;
            let depth = candidate.depth;

            selected_children
                .entry(candidate.parent)
                .or_default()
                .push((entry, display_path));
            selected_count += 1;

            let remaining = options.limit - selected_count;
            while frontier.len() > remaining {
                if let Some(evicted) = frontier.pop_last()
                    && evicted.entry.kind == EntryKind::Directory
                {
                    source.discard_candidate(evicted.entry.id);
                }
            }

            if entry_kind == EntryKind::Directory {
                if depth < options.max_depth && remaining > 0 {
                    let page = source.children(
                        entry_id,
                        selection_sort,
                        effective,
                        u32::try_from(remaining).unwrap_or(u32::MAX),
                    )?;
                    total_children.insert(entry_id, page.total);
                    for child in page.entries {
                        if let Some(discarded) = push_bounded_candidate(
                            &mut frontier,
                            BestFirstCandidate {
                                parent: entry_id,
                                entry: child,
                                depth: depth + 1,
                                sort: selection_sort,
                                metric: effective,
                            },
                            remaining,
                        ) && discarded.entry.kind == EntryKind::Directory
                        {
                            source.discard_candidate(discarded.entry.id);
                        }
                    }
                } else {
                    let count = source.child_count(entry_id, selection_sort, effective)?;
                    total_children.insert(entry_id, count);
                }
            }
        }
    } else {
        let mut pending_dirs = vec![(root.id, 0usize)];
        while let Some((dir_id, depth)) = pending_dirs.pop() {
            let page = source.children(dir_id, options.sort, effective, u32::MAX)?;
            total_children.insert(dir_id, page.total);
            let mut children_vec = Vec::with_capacity(page.entries.len());
            for child in page.entries {
                let display_path = source.display_path(&child).to_path_buf();
                let child_id = child.id;
                let is_dir = child.kind == EntryKind::Directory;
                children_vec.push((child, display_path));
                selected_count += 1;
                if is_dir {
                    if depth + 1 < options.max_depth {
                        pending_dirs.push((child_id, depth + 1));
                    } else {
                        let count = source.child_count(child_id, options.sort, effective)?;
                        total_children.insert(child_id, count);
                    }
                }
            }
            selected_children.insert(dir_id, children_vec);
        }
    }

    let root_id = root.id;
    let mut lines = Vec::with_capacity(selected_count.saturating_add(1));
    let mut stack = vec![EmitFrame::Entry {
        entry: Box::new(root.clone()),
        display_path: root_display_path.clone(),
        depth: 0,
        ancestors_continue: Vec::new(),
        is_last: true,
    }];

    while let Some(frame) = stack.pop() {
        match frame {
            EmitFrame::Entry {
                entry,
                display_path,
                depth,
                ancestors_continue,
                is_last,
            } => {
                let entry = *entry;
                let child_count = (entry.kind == EntryKind::Directory)
                    .then(|| total_children.get(&entry.id).copied())
                    .flatten()
                    .filter(|&count| {
                        count > 0 || entry.coverage != crate::snapshot::Coverage::Unobserved
                    });
                let mut children = selected_children.remove(&entry.id).unwrap_or_default();
                children.sort_unstable_by(|left, right| {
                    options.sort.compare_entries(&left.0, &right.0, effective)
                });
                let shown = children.len();
                let omitted = total_children
                    .get(&entry.id)
                    .copied()
                    .unwrap_or(0)
                    .saturating_sub(shown as u64);
                let emit_more = options.summarize
                    && options.limit < usize::MAX
                    && omitted > 0
                    && (shown > 0 || (entry.id == root_id && options.max_depth > 0));
                let expanded = shown > 0 || emit_more;
                let more_first = emit_more && options.sort == TreeSort::SizeAscending;

                lines.push(TreeLine {
                    depth,
                    ancestors_continue: ancestors_continue.clone(),
                    is_last,
                    kind: TreeLineKind::Entry {
                        entry,
                        display_path,
                        expanded,
                        child_count,
                    },
                });

                if expanded {
                    let mut child_ancestors = ancestors_continue;
                    if depth > 0 {
                        child_ancestors.push(!is_last);
                    }
                    if emit_more && !more_first {
                        stack.push(EmitFrame::More {
                            omitted,
                            depth: depth + 1,
                            ancestors_continue: child_ancestors.clone(),
                            is_last: true,
                        });
                    }
                    for (index, (child_entry, child_display_path)) in
                        children.into_iter().enumerate().rev()
                    {
                        let child_is_last = (more_first || !emit_more) && index + 1 == shown;
                        stack.push(EmitFrame::Entry {
                            entry: Box::new(child_entry),
                            display_path: child_display_path,
                            depth: depth + 1,
                            ancestors_continue: child_ancestors.clone(),
                            is_last: child_is_last,
                        });
                    }
                    if more_first {
                        stack.push(EmitFrame::More {
                            omitted,
                            depth: depth + 1,
                            ancestors_continue: child_ancestors,
                            is_last: shown == 0,
                        });
                    }
                }
            }
            EmitFrame::More {
                omitted,
                depth,
                ancestors_continue,
                is_last,
            } => {
                lines.push(TreeLine {
                    depth,
                    ancestors_continue,
                    is_last,
                    kind: TreeLineKind::More { omitted },
                });
            }
        }
    }

    Ok(BoundedTree {
        root,
        root_display_path,
        requested_metric: options.metric,
        effective_metric: effective,
        sort: options.sort,
        max_depth: options.max_depth,
        limit: options.limit,
        summarize: options.summarize,
        lines,
    })
}

/// Convenience helper for building a bounded tree directly from a `Snapshot`
/// (including local scans, archives, and direct MFT snapshots loaded via
/// `api::direct::snapshot::load_existing`).
pub fn build_snapshot_tree(
    snapshot: &Snapshot,
    options: TreeOptions,
) -> Result<BoundedTree, TreeError> {
    let mut source = SnapshotTreeSource::new(snapshot);
    build_tree(&mut source, options)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::ErrorKind,
        ops::ControlFlow,
        sync::Arc,
        time::{Duration, SystemTime, UNIX_EPOCH},
    };

    use crate::{
        api::{Api, Refresh, RefreshReply},
        index::Index,
        scan::NativeSnapshotProvider,
        snapshot::{
            ByteAttribution, ByteSizes, Counts, Coverage, LocalSnapshotProvider, ObjectId,
            ScanIssue, SnapshotTimes,
        },
    };

    const ALL_SORTS: [TreeSort; 7] = [
        TreeSort::Size,
        TreeSort::SizeAscending,
        TreeSort::Name,
        TreeSort::Modified,
        TreeSort::ModifiedAscending,
        TreeSort::Created,
        TreeSort::CreatedAscending,
    ];

    struct NoRoots;
    impl Refresh for NoRoots {
        fn roots(&self) -> Vec<PathBuf> {
            Vec::new()
        }
        fn request(&self, _root: &Path) -> RefreshReply {
            RefreshReply::Fresh
        }
    }

    fn ts(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(1_700_000_000 + secs)
    }

    fn known(apparent: u64, allocated: u64) -> ByteSizes {
        ByteSizes {
            apparent: Bytes::Known(apparent),
            allocated: Bytes::Known(allocated),
        }
    }

    fn make_entry(
        id: u64,
        parent: Option<u64>,
        path: &str,
        kind: EntryKind,
        observed_bytes: ByteSizes,
        subtree_bytes: ByteSizes,
    ) -> Entry {
        Entry {
            id: EntryId(id),
            parent: parent.map(EntryId),
            path: PathBuf::from(path),
            kind,
            object: None,
            observed_bytes,
            subtree_bytes,
            descendants: Counts::default(),
            observed_at: Some(ts(1000)),
            modified_at: None,
            created_at: None,
            coverage: Coverage::Complete,
            stale: false,
        }
    }

    fn test_times() -> SnapshotTimes {
        SnapshotTimes {
            started_at: ts(990),
            finished_at: ts(1000),
            reference_at: ts(1000),
        }
    }

    fn line_names(tree: &BoundedTree) -> Vec<String> {
        tree.lines
            .iter()
            .map(|line| match &line.kind {
                TreeLineKind::Entry { entry, .. } => entry.path.file_name().map_or_else(
                    || entry.path.display().to_string(),
                    |n| n.to_string_lossy().into_owned(),
                ),
                TreeLineKind::More { omitted } => format!("...{omitted}"),
            })
            .collect()
    }

    #[test]
    fn all_seven_sorts_keep_unknowns_last_in_both_directions() {
        let entries = vec![
            Entry {
                modified_at: Some(ts(500)),
                created_at: Some(ts(500)),
                ..make_entry(
                    1,
                    None,
                    "/root",
                    EntryKind::Directory,
                    known(0, 0),
                    ByteSizes {
                        apparent: Bytes::Partial(300),
                        allocated: Bytes::Partial(300),
                    },
                )
            },
            Entry {
                modified_at: Some(ts(200)),
                created_at: Some(ts(300)),
                ..make_entry(
                    2,
                    Some(1),
                    "/root/alpha",
                    EntryKind::File,
                    known(100, 100),
                    known(100, 100),
                )
            },
            Entry {
                modified_at: Some(ts(400)),
                created_at: Some(ts(100)),
                ..make_entry(
                    3,
                    Some(1),
                    "/root/beta",
                    EntryKind::File,
                    known(200, 200),
                    known(200, 200),
                )
            },
            make_entry(
                4,
                Some(1),
                "/root/gamma",
                EntryKind::File,
                ByteSizes {
                    apparent: Bytes::Unknown,
                    allocated: Bytes::Unknown,
                },
                ByteSizes {
                    apparent: Bytes::Unknown,
                    allocated: Bytes::Unknown,
                },
            ),
        ];
        let snapshot = Snapshot::new(
            EntryId(1),
            entries,
            test_times(),
            ByteAttribution::OncePerObject,
            Vec::new(),
        )
        .unwrap();

        let expected: &[(TreeSort, &[&str])] = &[
            (TreeSort::Size, &["root", "beta", "alpha", "gamma"]),
            (TreeSort::SizeAscending, &["root", "alpha", "beta", "gamma"]),
            (TreeSort::Name, &["root", "alpha", "beta", "gamma"]),
            (TreeSort::Modified, &["root", "beta", "alpha", "gamma"]),
            (
                TreeSort::ModifiedAscending,
                &["root", "alpha", "beta", "gamma"],
            ),
            (TreeSort::Created, &["root", "alpha", "beta", "gamma"]),
            (
                TreeSort::CreatedAscending,
                &["root", "beta", "alpha", "gamma"],
            ),
        ];

        for &(sort, want) in expected {
            let tree = build_snapshot_tree(
                &snapshot,
                TreeOptions {
                    max_depth: 1,
                    limit: 10,
                    summarize: false,
                    sort,
                    metric: ByteMetric::Allocated,
                },
            )
            .unwrap();
            let got = line_names(&tree);
            assert_eq!(got, want, "mismatch for sort {sort:?}");
        }
    }

    #[test]
    fn tree_sort_maps_one_to_one_to_directory_sort() {
        assert_eq!(DirectorySort::from(TreeSort::Name), DirectorySort::Name);
        assert_eq!(DirectorySort::from(TreeSort::Size), DirectorySort::Size);
        assert_eq!(
            DirectorySort::from(TreeSort::SizeAscending),
            DirectorySort::SizeAscending
        );
        assert_eq!(
            DirectorySort::from(TreeSort::Modified),
            DirectorySort::Modified
        );
        assert_eq!(
            DirectorySort::from(TreeSort::ModifiedAscending),
            DirectorySort::ModifiedAscending
        );
        assert_eq!(
            DirectorySort::from(TreeSort::Created),
            DirectorySort::Created
        );
        assert_eq!(
            DirectorySort::from(TreeSort::CreatedAscending),
            DirectorySort::CreatedAscending
        );
    }

    #[test]
    fn depth_limit_omitted_and_connectors_are_exact() {
        // Structure:
        // /root (1000)
        //   ├── a/ (600)
        //   │   ├── a1/ (400)
        //   │   │   ├── leaf1 (350)
        //   │   │   └── leaf2 (50)
        //   │   ├── a2 (150)
        //   │   └── a3 (50)
        //   ├── b/ (300)
        //   │   ├── b1 (250)
        //   │   └── b2 (50)
        //   └── c (100)
        let entries = vec![
            make_entry(
                1,
                None,
                "/root",
                EntryKind::Directory,
                known(0, 0),
                known(1000, 1000),
            ),
            make_entry(
                2,
                Some(1),
                "/root/a",
                EntryKind::Directory,
                known(0, 0),
                known(600, 600),
            ),
            make_entry(
                3,
                Some(2),
                "/root/a/a1",
                EntryKind::Directory,
                known(0, 0),
                known(400, 400),
            ),
            make_entry(
                4,
                Some(3),
                "/root/a/a1/leaf1",
                EntryKind::File,
                known(350, 350),
                known(350, 350),
            ),
            make_entry(
                5,
                Some(3),
                "/root/a/a1/leaf2",
                EntryKind::File,
                known(50, 50),
                known(50, 50),
            ),
            make_entry(
                6,
                Some(2),
                "/root/a/a2",
                EntryKind::File,
                known(150, 150),
                known(150, 150),
            ),
            make_entry(
                7,
                Some(2),
                "/root/a/a3",
                EntryKind::File,
                known(50, 50),
                known(50, 50),
            ),
            make_entry(
                8,
                Some(1),
                "/root/b",
                EntryKind::Directory,
                known(0, 0),
                known(300, 300),
            ),
            make_entry(
                9,
                Some(8),
                "/root/b/b1",
                EntryKind::File,
                known(250, 250),
                known(250, 250),
            ),
            make_entry(
                10,
                Some(8),
                "/root/b/b2",
                EntryKind::File,
                known(50, 50),
                known(50, 50),
            ),
            make_entry(
                11,
                Some(1),
                "/root/c",
                EntryKind::File,
                known(100, 100),
                known(100, 100),
            ),
        ];
        let snapshot = Snapshot::new(
            EntryId(1),
            entries,
            test_times(),
            ByteAttribution::OncePerObject,
            Vec::new(),
        )
        .unwrap();

        // depth = 0 -> root only, collapsed, with direct child count = 3
        let d0 = build_snapshot_tree(
            &snapshot,
            TreeOptions {
                max_depth: 0,
                limit: 20,
                summarize: true,
                sort: TreeSort::Size,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(d0.lines.len(), 1);
        assert_eq!(d0.lines[0].depth, 0);
        assert!(d0.lines[0].ancestors_continue.is_empty());
        assert!(d0.lines[0].is_last);
        assert!(matches!(
            d0.lines[0].kind,
            TreeLineKind::Entry {
                expanded: false,
                child_count: Some(3),
                ..
            }
        ));

        // limit = 0 with summarize=true -> root only, collapsed, with direct child count = 3
        let l0 = build_snapshot_tree(
            &snapshot,
            TreeOptions {
                max_depth: 3,
                limit: 0,
                summarize: true,
                sort: TreeSort::Size,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(l0.lines.len(), 1);
        assert!(matches!(
            l0.lines[0].kind,
            TreeLineKind::Entry {
                expanded: false,
                child_count: Some(3),
                ..
            }
        ));

        // depth = 1, limit = 1, summarize=true -> root, a/, ...2 more
        let d1l1 = build_snapshot_tree(
            &snapshot,
            TreeOptions {
                max_depth: 1,
                limit: 1,
                summarize: true,
                sort: TreeSort::Size,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(line_names(&d1l1), vec!["root", "a", "...2"]);
        assert!(matches!(
            d1l1.lines[0].kind,
            TreeLineKind::Entry {
                expanded: true,
                child_count: Some(3),
                ..
            }
        ));
        assert!(!d1l1.lines[1].is_last);
        assert!(matches!(
            d1l1.lines[1].kind,
            TreeLineKind::Entry {
                expanded: false,
                child_count: Some(3),
                ..
            }
        ));
        assert!(d1l1.lines[2].is_last);
        assert_eq!(d1l1.lines[2].depth, 1);
        assert!(d1l1.lines[2].ancestors_continue.is_empty());

        // depth = 3, limit = 3, summarize=true:
        // Pop order: a (600) -> push a1(400), a2(150); pop a1 (400) -> push leaf1(350); pop leaf1 (350).
        // Selected: a (under root, omitted 2), a1 (under a, omitted 2), leaf1 (under a1, omitted 1).
        let d3l3 = build_snapshot_tree(
            &snapshot,
            TreeOptions {
                max_depth: 3,
                limit: 3,
                summarize: true,
                sort: TreeSort::Size,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            line_names(&d3l3),
            vec!["root", "a", "a1", "leaf1", "...1", "...2", "...2"]
        );
        // Verify connectors and expanded flags for every line:
        // 0: root     depth=0 anc=[]           is_last=true  expanded=true
        // 1: a        depth=1 anc=[]           is_last=false expanded=true
        // 2: a1       depth=2 anc=[true]       is_last=false expanded=true
        // 3: leaf1    depth=3 anc=[true, true] is_last=false expanded=false
        // 4: ...1     depth=3 anc=[true, true] is_last=true
        // 5: ...2     depth=2 anc=[true]       is_last=true
        // 6: ...2     depth=1 anc=[]           is_last=true
        let expected_geometry: &[(usize, &[bool], bool, Option<bool>)] = &[
            (0, &[], true, Some(true)),
            (1, &[], false, Some(true)),
            (2, &[true], false, Some(true)),
            (3, &[true, true], false, Some(false)),
            (3, &[true, true], true, None),
            (2, &[true], true, None),
            (1, &[], true, None),
        ];
        for (idx, &(depth, anc, is_last, expanded)) in expected_geometry.iter().enumerate() {
            let line = &d3l3.lines[idx];
            assert_eq!(line.depth, depth, "line {idx} depth");
            assert_eq!(
                line.ancestors_continue.as_slice(),
                anc,
                "line {idx} ancestors"
            );
            assert_eq!(line.is_last, is_last, "line {idx} is_last");
            match (&line.kind, expanded) {
                (TreeLineKind::Entry { expanded: got, .. }, Some(want)) => {
                    assert_eq!(*got, want, "line {idx} expanded");
                }
                (TreeLineKind::More { .. }, None) => {}
                other => panic!("line {idx} unexpected kind: {other:?}"),
            }
        }

        // summarize=true + SizeAscending selects the same top-3 biggest entries
        // and places `More` rows BEFORE kept entries so the biggest items appear last.
        let d3l3_asc = build_snapshot_tree(
            &snapshot,
            TreeOptions {
                max_depth: 3,
                limit: 3,
                summarize: true,
                sort: TreeSort::SizeAscending,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            line_names(&d3l3_asc),
            vec!["root", "...2", "a", "...2", "a1", "...1", "leaf1"]
        );
        assert!(!d3l3_asc.lines[1].is_last); // ...2 under root
        assert!(d3l3_asc.lines[2].is_last); // a is last under root
        assert_eq!(d3l3_asc.lines[3].ancestors_continue, vec![false]); // ...2 under a
        assert!(!d3l3_asc.lines[3].is_last);
        assert!(d3l3_asc.lines[4].is_last); // a1 is last under a
        assert_eq!(d3l3_asc.lines[5].ancestors_continue, vec![false, false]); // ...1 under a1
        assert!(!d3l3_asc.lines[5].is_last);
        assert!(d3l3_asc.lines[6].is_last); // leaf1 is last under a1

        // depth = 2, summarize=false (even with limit=1) -> ALL nodes at depth <= 2, zero More rows,
        // and collapsed depth-2 dir `a1` still has its exact direct child_count = Some(2).
        let d2 = build_snapshot_tree(
            &snapshot,
            TreeOptions {
                max_depth: 2,
                limit: 1,
                summarize: false,
                sort: TreeSort::Size,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            line_names(&d2),
            vec!["root", "a", "a1", "a2", "a3", "b", "b1", "b2", "c"]
        );
        assert!(matches!(
            d2.lines[2].kind,
            TreeLineKind::Entry {
                expanded: false,
                child_count: Some(2),
                ..
            }
        ));
        // `b` is NOT last (followed by `c`), so `b1` and `b2` have ancestors_continue = [true].
        let b1 = &d2.lines[6];
        let b2 = &d2.lines[7];
        assert_eq!(b1.ancestors_continue, vec![true]);
        assert!(!b1.is_last);
        assert_eq!(b2.ancestors_continue, vec![true]);
        assert!(b2.is_last);
        // `c` IS last at depth 1.
        assert!(d2.lines[8].is_last);
        assert!(d2.lines[8].ancestors_continue.is_empty());

        // Default options (max_depth=4, summarize=false, sort=SizeAscending) -> full tree
        // with biggest items at the bottom and zero More lines.
        let full = build_snapshot_tree(&snapshot, TreeOptions::default()).unwrap();
        assert_eq!(
            line_names(&full),
            vec![
                "root", "c", "b", "b2", "b1", "a", "a3", "a2", "a1", "leaf2", "leaf1"
            ]
        );
        assert!(
            full.lines
                .iter()
                .all(|line| matches!(line.kind, TreeLineKind::Entry { .. }))
        );
    }

    #[test]
    fn collapsed_non_root_directory_does_not_emit_more_when_zero_children_selected() {
        // Root has dir `big` (500, 3 children each 10) and file `mid` (400).
        // With limit = 2, best-first pops `big` (500), fetches its children (10), then pops `mid` (400).
        // `big` has total_children = 3, shown = 0 -> must NOT emit `More`, and expanded = false.
        let entries = vec![
            make_entry(
                1,
                None,
                "/root",
                EntryKind::Directory,
                known(0, 0),
                known(900, 900),
            ),
            make_entry(
                2,
                Some(1),
                "/root/big",
                EntryKind::Directory,
                known(0, 0),
                known(500, 500),
            ),
            make_entry(
                3,
                Some(2),
                "/root/big/x1",
                EntryKind::File,
                known(10, 10),
                known(10, 10),
            ),
            make_entry(
                4,
                Some(2),
                "/root/big/x2",
                EntryKind::File,
                known(10, 10),
                known(10, 10),
            ),
            make_entry(
                5,
                Some(2),
                "/root/big/x3",
                EntryKind::File,
                known(10, 10),
                known(10, 10),
            ),
            make_entry(
                6,
                Some(1),
                "/root/mid",
                EntryKind::File,
                known(400, 400),
                known(400, 400),
            ),
        ];
        let snapshot = Snapshot::new(
            EntryId(1),
            entries,
            test_times(),
            ByteAttribution::OncePerObject,
            Vec::new(),
        )
        .unwrap();

        let tree = build_snapshot_tree(
            &snapshot,
            TreeOptions {
                max_depth: 3,
                limit: 2,
                summarize: true,
                sort: TreeSort::Size,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(line_names(&tree), vec!["root", "big", "mid"]);
        assert!(matches!(
            tree.lines[1].kind,
            TreeLineKind::Entry {
                expanded: false,
                child_count: Some(3),
                ..
            }
        ));
    }

    #[test]
    fn effective_metric_falls_back_to_apparent_when_allocated_is_unknown() {
        let archive_like_root = make_entry(
            1,
            None,
            "/archive.tar.gz",
            EntryKind::Directory,
            ByteSizes {
                apparent: Bytes::Known(0),
                allocated: Bytes::Unknown,
            },
            ByteSizes {
                apparent: Bytes::Known(512),
                allocated: Bytes::Unknown,
            },
        );
        assert_eq!(
            effective_metric(&archive_like_root, ByteMetric::Allocated),
            ByteMetric::Apparent
        );
        assert_eq!(
            effective_metric(&archive_like_root, ByteMetric::Apparent),
            ByteMetric::Apparent
        );

        let both_unknown = make_entry(
            2,
            None,
            "/unreadable",
            EntryKind::Directory,
            ByteSizes {
                apparent: Bytes::Unknown,
                allocated: Bytes::Unknown,
            },
            ByteSizes {
                apparent: Bytes::Unknown,
                allocated: Bytes::Unknown,
            },
        );
        assert_eq!(
            effective_metric(&both_unknown, ByteMetric::Allocated),
            ByteMetric::Allocated
        );

        let allocated_known = make_entry(
            3,
            None,
            "/normal",
            EntryKind::Directory,
            known(0, 0),
            known(100, 4096),
        );
        assert_eq!(
            effective_metric(&allocated_known, ByteMetric::Allocated),
            ByteMetric::Allocated
        );
    }

    #[test]
    fn preserves_hardlink_alias_partial_coverage_and_unknown_bytes() {
        let shared = ObjectId { volume: 1, file: 9 };
        let entries = vec![
            Entry {
                coverage: Coverage::Partial,
                ..make_entry(
                    1,
                    None,
                    "/seed",
                    EntryKind::Directory,
                    known(0, 0),
                    ByteSizes {
                        apparent: Bytes::Partial(156),
                        allocated: Bytes::Partial(80),
                    },
                )
            },
            Entry {
                object: Some(shared),
                ..make_entry(
                    2,
                    Some(1),
                    "/seed/primary.dat",
                    EntryKind::File,
                    known(64, 40),
                    known(64, 40),
                )
            },
            Entry {
                object: Some(shared),
                ..make_entry(
                    3,
                    Some(1),
                    "/seed/alias.dat",
                    EntryKind::File,
                    known(64, 40),
                    known(0, 0),
                )
            },
            Entry {
                coverage: Coverage::Partial,
                ..make_entry(
                    4,
                    Some(1),
                    "/seed/unknown.bin",
                    EntryKind::File,
                    ByteSizes {
                        apparent: Bytes::Known(12),
                        allocated: Bytes::Unknown,
                    },
                    ByteSizes {
                        apparent: Bytes::Known(12),
                        allocated: Bytes::Unknown,
                    },
                )
            },
        ];
        let snapshot = Snapshot::new(
            EntryId(1),
            entries,
            test_times(),
            ByteAttribution::OncePerObject,
            vec![ScanIssue {
                path: PathBuf::from("/seed/blocked"),
                kind: ErrorKind::PermissionDenied,
                message: "permission denied".to_owned(),
            }],
        )
        .unwrap();

        let tree = build_snapshot_tree(
            &snapshot,
            TreeOptions {
                sort: TreeSort::Size,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(tree.effective_metric, ByteMetric::Allocated);
        assert_eq!(
            line_names(&tree),
            vec!["seed", "primary.dat", "alias.dat", "unknown.bin"]
        );

        let TreeLineKind::Entry { entry: root, .. } = &tree.lines[0].kind else {
            panic!("expected root entry");
        };
        assert_eq!(root.coverage, Coverage::Partial);
        assert_eq!(root.subtree_bytes.allocated, Bytes::Partial(80));

        let TreeLineKind::Entry { entry: alias, .. } = &tree.lines[2].kind else {
            panic!("expected alias entry");
        };
        assert_eq!(alias.observed_bytes.allocated, Bytes::Known(40));
        assert_eq!(alias.subtree_bytes.allocated, Bytes::Known(0));

        let TreeLineKind::Entry { entry: unknown, .. } = &tree.lines[3].kind else {
            panic!("expected unknown entry");
        };
        assert_eq!(unknown.subtree_bytes.allocated, Bytes::Unknown);
        assert_eq!(unknown.subtree_bytes.apparent, Bytes::Known(12));
    }

    #[test]
    fn snapshot_index_and_client_sources_have_exact_parity() {
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap().join("workspace");
        std::fs::create_dir_all(root.join("alpha/deep")).unwrap();
        std::fs::create_dir_all(root.join("beta")).unwrap();
        std::fs::write(root.join("alpha/deep/big.bin"), vec![b'a'; 16_384]).unwrap();
        std::fs::write(root.join("alpha/mid.txt"), vec![b'b'; 4_096]).unwrap();
        std::fs::write(root.join("beta/one.txt"), vec![b'c'; 8_192]).unwrap();
        std::fs::write(root.join("beta/two.txt"), vec![b'd'; 512]).unwrap();
        std::fs::write(root.join("root_small.txt"), b"hello").unwrap();

        // Hard link to verify OncePerObject parity across all three sources.
        let _ = std::fs::hard_link(
            root.join("alpha/deep/big.bin"),
            root.join("beta/big_link.bin"),
        );

        let snapshot = NativeSnapshotProvider.open(&root).unwrap();

        let db_path = temp.path().join("index.sqlite");
        let index = Index::open(&db_path).unwrap();
        let update = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        index.commit(&[update]).unwrap();

        let read = index.read().unwrap();
        let indexed_root = read.by_path(&root, &root).unwrap().unwrap().entry;
        let watermark = read.watermark();

        let api = Api::new(index, Arc::new(NoRoots)).unwrap();
        let client = Client::in_process(api.clone());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        type NormalizedLine = (usize, Vec<bool>, bool, String, ByteSizes, bool, Option<u64>);
        let normalize = |tree: &BoundedTree| -> Vec<NormalizedLine> {
            tree.lines
                .iter()
                .map(|line| match &line.kind {
                    TreeLineKind::Entry {
                        entry,
                        display_path,
                        expanded,
                        child_count,
                    } => (
                        line.depth,
                        line.ancestors_continue.clone(),
                        line.is_last,
                        display_path.display().to_string(),
                        entry.subtree_bytes,
                        *expanded,
                        *child_count,
                    ),
                    TreeLineKind::More { omitted } => (
                        line.depth,
                        line.ancestors_continue.clone(),
                        line.is_last,
                        format!("more:{omitted}"),
                        ByteSizes {
                            apparent: Bytes::Unknown,
                            allocated: Bytes::Unknown,
                        },
                        false,
                        None,
                    ),
                })
                .collect()
        };

        for sort in ALL_SORTS {
            for metric in [ByteMetric::Allocated, ByteMetric::Apparent] {
                for summarize in [false, true] {
                    for (max_depth, limit) in [(0, 20), (1, 2), (2, 4), (3, 3), (3, 20)] {
                        let options = TreeOptions {
                            max_depth,
                            limit,
                            summarize,
                            sort,
                            metric,
                        };
                        let mut snap_source = SnapshotTreeSource::new(&snapshot);
                        let mut idx_source =
                            IndexReadTreeSource::new(&read, root.clone(), indexed_root.clone());
                        let mut client_source = ClientTreeSource::new(
                            &client,
                            &runtime,
                            root.clone(),
                            watermark,
                            indexed_root.clone(),
                        );

                        let snap_tree = build_tree(&mut snap_source, options).unwrap();
                        let idx_tree = build_tree(&mut idx_source, options).unwrap();
                        let client_tree = build_tree(&mut client_source, options).unwrap();

                        assert_eq!(
                            normalize(&snap_tree),
                            normalize(&idx_tree),
                            "snapshot vs index mismatch for sort={sort:?} metric={metric:?} summarize={summarize} depth={max_depth} limit={limit}"
                        );
                        assert_eq!(
                            normalize(&idx_tree),
                            normalize(&client_tree),
                            "index vs client mismatch for sort={sort:?} metric={metric:?} summarize={summarize} depth={max_depth} limit={limit}"
                        );
                    }
                }
            }
        }

        drop(client);
        drop(api);
    }

    #[test]
    fn client_tree_source_pages_past_server_limit_and_propagates_watermark_change() {
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap().join("many");
        std::fs::create_dir_all(&root).unwrap();
        for i in 0..550u32 {
            std::fs::write(root.join(format!("file_{i:04}.txt")), b"x").unwrap();
        }

        let db_path = temp.path().join("many.sqlite");
        let index = Index::open(&db_path).unwrap();
        let update = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        index.commit(&[update]).unwrap();

        let read = index.read().unwrap();
        let indexed_root = read.by_path(&root, &root).unwrap().unwrap().entry;
        let old_revision = read.root_revision(&root).unwrap();

        // Commit an unrelated root so the global watermark advances ahead of `root`'s revision.
        let other = dunce::canonicalize(temp.path()).unwrap().join("other");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("busy.txt"), b"busy").unwrap();
        let other_update = index.scan(&other, |_| ControlFlow::Continue(())).unwrap();
        index.commit(&[other_update]).unwrap();
        assert!(index.read().unwrap().watermark() > old_revision);

        let api = Api::new(index, Arc::new(NoRoots)).unwrap();
        let client = Client::in_process(api.clone());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        // Request 540 children (> MAX_QUERY_PAGE = 512) to verify multi-page cursor continuation
        // remains valid even when the global watermark is ahead of this root's revision.
        let mut client_source = ClientTreeSource::new(
            &client,
            &runtime,
            root.clone(),
            old_revision,
            indexed_root.clone(),
        );
        let tree = build_tree(
            &mut client_source,
            TreeOptions {
                max_depth: 1,
                limit: 540,
                summarize: true,
                sort: TreeSort::Name,
                metric: ByteMetric::Apparent,
            },
        )
        .unwrap();

        // 1 root + 540 entries + 1 More { omitted: 10 }
        assert_eq!(tree.lines.len(), 542);
        assert!(matches!(
            tree.lines.last().unwrap().kind,
            TreeLineKind::More { omitted: 10 }
        ));
        let TreeLineKind::Entry { entry: first, .. } = &tree.lines[1].kind else {
            panic!("expected first child entry");
        };
        let TreeLineKind::Entry {
            entry: last_shown, ..
        } = &tree.lines[540].kind
        else {
            panic!("expected 540th child entry");
        };
        assert_eq!(first.path.file_name().unwrap(), "file_0000.txt");
        assert_eq!(last_shown.path.file_name().unwrap(), "file_0539.txt");

        // Advance this root's revision by committing a new scan, then verify stale revision propagates cleanly.
        let index2 = Index::open(&db_path).unwrap();
        std::fs::write(root.join("file_9999.txt"), b"y").unwrap();
        let update2 = index2.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        index2.commit(&[update2]).unwrap();

        let mut stale_source =
            ClientTreeSource::new(&client, &runtime, root.clone(), old_revision, indexed_root);
        let err = build_tree(
            &mut stale_source,
            TreeOptions {
                max_depth: 1,
                limit: 10,
                summarize: true,
                sort: TreeSort::Name,
                metric: ByteMetric::Apparent,
            },
        )
        .unwrap_err();
        assert!(
            err.watermark_changed(),
            "expected watermark_changed error, got: {err:?}"
        );

        drop(client);
        drop(api);
    }

    #[test]
    fn bounded_frontier_preserves_exact_best_first_selection_on_wide_multi_level_tree() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("wide");
        std::fs::create_dir_all(&root).unwrap();
        // 8 directories each with 8 files of varying sizes so an unbounded frontier
        // would accumulate far more than `limit` entries.
        for dir_idx in 0..8usize {
            let dir = root.join(format!("dir_{dir_idx:02}"));
            std::fs::create_dir_all(&dir).unwrap();
            for file_idx in 0..8usize {
                let size = ((dir_idx + 1) * 100 + (file_idx + 1) * 37) % 1000 + 50;
                std::fs::write(dir.join(format!("f_{file_idx:02}.bin")), vec![b'x'; size]).unwrap();
            }
        }
        let snapshot = NativeSnapshotProvider.open(&root).unwrap();
        let tree = build_snapshot_tree(
            &snapshot,
            TreeOptions {
                max_depth: 3,
                limit: 12,
                summarize: true,
                sort: TreeSort::Size,
                metric: ByteMetric::Apparent,
            },
        )
        .unwrap();

        let selected_entries: Vec<&Entry> = tree
            .lines
            .iter()
            .skip(1)
            .filter_map(|line| match &line.kind {
                TreeLineKind::Entry { entry, .. } => Some(entry),
                TreeLineKind::More { .. } => None,
            })
            .collect();
        assert_eq!(selected_entries.len(), 12);
        // All 8 directories have total size > any individual file, so all 8 dirs +
        // the 4 largest files across all 8 directories must be selected.
        let selected_dirs = selected_entries
            .iter()
            .filter(|entry| entry.kind == EntryKind::Directory)
            .count();
        assert_eq!(selected_dirs, 8);
        let mut selected_file_sizes: Vec<u64> = selected_entries
            .iter()
            .filter(|entry| entry.kind == EntryKind::File)
            .map(|entry| match entry.subtree_bytes.apparent {
                Bytes::Known(v) | Bytes::Partial(v) => v,
                Bytes::Unknown => 0,
            })
            .collect();
        selected_file_sizes.sort_unstable_by(|a, b| b.cmp(a));

        let mut all_file_sizes: Vec<u64> = snapshot
            .entries()
            .filter(|entry| entry.kind == EntryKind::File)
            .map(|entry| match entry.subtree_bytes.apparent {
                Bytes::Known(v) | Bytes::Partial(v) => v,
                Bytes::Unknown => 0,
            })
            .collect();
        all_file_sizes.sort_unstable_by(|a, b| b.cmp(a));
        all_file_sizes.truncate(4);
        assert_eq!(selected_file_sizes, all_file_sizes);
    }

    #[test]
    fn build_tree_discards_all_evicted_max_depth_and_unexpanded_directory_candidates() {
        use std::collections::HashSet;

        struct TrackingSource<'a> {
            inner: SnapshotTreeSource<'a>,
            active_dirs: HashSet<EntryId>,
            expanded_dirs: Vec<EntryId>,
            discarded_dirs: Vec<EntryId>,
            max_active_before_expand: usize,
        }

        impl<'a> TrackingSource<'a> {
            fn new(snapshot: &'a Snapshot) -> Self {
                let mut active_dirs = HashSet::new();
                if snapshot.root().kind == EntryKind::Directory {
                    active_dirs.insert(snapshot.root().id);
                }
                Self {
                    inner: SnapshotTreeSource::new(snapshot),
                    active_dirs,
                    expanded_dirs: Vec::new(),
                    discarded_dirs: Vec::new(),
                    max_active_before_expand: 0,
                }
            }
        }

        impl TreeDirectorySource for TrackingSource<'_> {
            fn root(&self) -> &Entry {
                self.inner.root()
            }

            fn display_path<'a>(&'a self, entry: &'a Entry) -> &'a Path {
                self.inner.display_path(entry)
            }

            fn children(
                &mut self,
                parent: EntryId,
                sort: TreeSort,
                metric: ByteMetric,
                limit: u32,
            ) -> Result<SortedChildren, TreeError> {
                self.max_active_before_expand =
                    self.max_active_before_expand.max(self.active_dirs.len());
                assert!(
                    self.active_dirs.remove(&parent),
                    "directory {parent:?} must be active when expanded"
                );
                self.expanded_dirs.push(parent);
                let page = self.inner.children(parent, sort, metric, limit)?;
                for entry in &page.entries {
                    if entry.kind == EntryKind::Directory {
                        assert!(
                            self.active_dirs.insert(entry.id),
                            "duplicate active directory {:?}",
                            entry.id
                        );
                    }
                }
                Ok(page)
            }

            fn discard_candidate(&mut self, id: EntryId) {
                assert!(
                    self.active_dirs.remove(&id),
                    "discarded directory {id:?} must be active and discarded only once"
                );
                self.discarded_dirs.push(id);
            }
        }

        // Build a 3-level directory-heavy tree:
        // root -> 6 depth-1 dirs -> 6 depth-2 dirs each -> 2 depth-3 dirs each.
        let mut entries = vec![make_entry(
            1,
            None,
            "/root",
            EntryKind::Directory,
            known(0, 0),
            known(1_000_000, 1_000_000),
        )];
        let mut next_id = 2u64;
        for d1 in 0..6u64 {
            let d1_id = next_id;
            next_id += 1;
            let d1_size = (10 - d1) * 10_000;
            entries.push(make_entry(
                d1_id,
                Some(1),
                &format!("/root/d{d1}"),
                EntryKind::Directory,
                known(0, 0),
                known(d1_size, d1_size),
            ));
            for d2 in 0..6u64 {
                let d2_id = next_id;
                next_id += 1;
                // Make top d2 children of d0 larger than lower d1 siblings so
                // push_bounded_candidate evicts existing frontier entries.
                let d2_size = (10 - d1) * 1_500 + (6 - d2) * 1_000;
                entries.push(make_entry(
                    d2_id,
                    Some(d1_id),
                    &format!("/root/d{d1}/sub{d2}"),
                    EntryKind::Directory,
                    known(0, 0),
                    known(d2_size, d2_size),
                ));
                for d3 in 0..2u64 {
                    let d3_id = next_id;
                    next_id += 1;
                    let d3_size = d2_size / 4 + d3 * 10;
                    entries.push(make_entry(
                        d3_id,
                        Some(d2_id),
                        &format!("/root/d{d1}/sub{d2}/leaf{d3}"),
                        EntryKind::Directory,
                        known(0, 0),
                        known(d3_size, d3_size),
                    ));
                }
            }
        }
        let snapshot = Snapshot::new(
            EntryId(1),
            entries,
            test_times(),
            ByteAttribution::OncePerObject,
            Vec::new(),
        )
        .unwrap();

        // Case 1: max_depth=2, limit=5, summarize=true exercises frontier eviction,
        // max-depth child_count queries, and remaining==0 child_count queries.
        let mut source = TrackingSource::new(&snapshot);
        let options = TreeOptions {
            max_depth: 2,
            limit: 5,
            summarize: true,
            sort: TreeSort::Size,
            metric: ByteMetric::Allocated,
        };
        let tree = build_tree(&mut source, options).unwrap();
        assert_eq!(
            tree.lines.len()
                - 1
                - tree
                    .lines
                    .iter()
                    .filter(|l| matches!(l.kind, TreeLineKind::More { .. }))
                    .count(),
            5
        );
        assert!(
            source.active_dirs.is_empty(),
            "all non-expanded directory candidates must be consumed or discarded: {:?}",
            source.active_dirs
        );
        assert!(
            !source.discarded_dirs.is_empty(),
            "expected evicted frontier directories to be discarded"
        );
        assert!(
            source.max_active_before_expand <= options.limit,
            "active directories before expansion ({}) exceeded limit ({})",
            source.max_active_before_expand,
            options.limit
        );

        // Case 2: max_depth=1, summarize=true exercises every selected child sitting at max_depth.
        let mut depth1_source = TrackingSource::new(&snapshot);
        build_tree(
            &mut depth1_source,
            TreeOptions {
                max_depth: 1,
                limit: 4,
                summarize: true,
                sort: TreeSort::Size,
                metric: ByteMetric::Allocated,
            },
        )
        .unwrap();
        assert!(depth1_source.active_dirs.is_empty());
        // Root (expanded) + 4 selected depth-1 dirs (queried via child_count -> children(..., 0))
        assert_eq!(depth1_source.expanded_dirs.len(), 5);

        // Case 3: max_depth=0 and summarize=true+limit=0 query root child_count cleanly.
        for (max_depth, limit) in [(0, 5), (3, 0)] {
            let mut zero_source = TrackingSource::new(&snapshot);
            let zero_tree = build_tree(
                &mut zero_source,
                TreeOptions {
                    max_depth,
                    limit,
                    summarize: true,
                    sort: TreeSort::Size,
                    metric: ByteMetric::Allocated,
                },
            )
            .unwrap();
            assert!(zero_source.active_dirs.is_empty());
            assert_eq!(zero_source.expanded_dirs, vec![EntryId(1)]);
            assert!(matches!(
                zero_tree.lines[0].kind,
                TreeLineKind::Entry {
                    expanded: false,
                    child_count: Some(6),
                    ..
                }
            ));
        }

        // Case 4: summarize=false consumes every directory at depth <= max_depth cleanly.
        let mut full_source = TrackingSource::new(&snapshot);
        build_tree(
            &mut full_source,
            TreeOptions {
                max_depth: 2,
                limit: 1,
                summarize: false,
                sort: TreeSort::SizeAscending,
                metric: ByteMetric::Allocated,
            },
        )
        .unwrap();
        assert!(full_source.active_dirs.is_empty());
    }
}
