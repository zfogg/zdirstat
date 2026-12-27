use std::{collections::HashMap, error::Error, fmt};

use super::age::AgeSummary;
use super::{
    AgeEvidence, AgeSource, GroupId, Layout, LayoutRect, LayoutRequest, MapLayout, StyleRole, Tile,
    TileId,
};
use crate::snapshot::{
    ByteMetric, ByteSizes, Bytes, Counts, Coverage, Entry, EntryId, EntryKind, Snapshot,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayoutError {
    MissingRoot(EntryId),
    InvalidBounds,
}

impl fmt::Display for LayoutError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingRoot(id) => write!(formatter, "missing map root {id:?}"),
            Self::InvalidBounds => {
                formatter.write_str("map bounds must have finite, ordered edges")
            }
        }
    }
}

impl Error for LayoutError {}

/// Proportional rows packed in physical display coordinates.
#[derive(Debug, Clone, Copy)]
pub struct Treemap {
    min_width: f64,
    min_height: f64,
    age_source: AgeSource,
    recursive: bool,
    limit: usize,
}

impl Default for Treemap {
    fn default() -> Self {
        Self {
            min_width: 1.0,
            min_height: 1.0,
            age_source: AgeSource::default(),
            recursive: true,
            limit: usize::MAX,
        }
    }
}

impl Treemap {
    /// Set the standalone footprint in the same units as the requested bounds.
    /// Zero disables the threshold on that axis.
    pub fn with_minimum_footprint(width: u16, height: u16) -> Self {
        Self {
            min_width: f64::from(width),
            min_height: f64::from(height),
            ..Self::default()
        }
    }

    pub fn with_physical_footprint(min_width: f64, min_height: f64) -> Self {
        Self {
            min_width,
            min_height,
            ..Self::default()
        }
    }

    pub fn min_width(self) -> f64 {
        self.min_width
    }

    pub fn min_height(self) -> f64 {
        self.min_height
    }

    pub(crate) fn one_level(mut self) -> Self {
        self.recursive = false;
        self.limit = 18;
        self
    }

    pub fn with_age_source(mut self, source: AgeSource) -> Self {
        self.age_source = source;
        self
    }

    fn fits(self, rect: LayoutRect) -> bool {
        rect.width() >= self.min_width && rect.height() >= self.min_height
    }
}

impl LayoutRect {
    pub fn width(self) -> f64 {
        self.right - self.left
    }

    pub fn height(self) -> f64 {
        self.bottom - self.top
    }
}

impl Layout {
    pub(crate) fn root_age_coverage(&self) -> Option<Coverage> {
        self.tiles
            .iter()
            .find(|tile| tile.id == TileId::Entry(self.root))
            .map(|tile| tile.age.coverage)
    }

    /// Entries under this view root whose measurements are unavailable for
    /// the effective metric. Their native paths remain available for details.
    pub fn entries_without_bytes<'a>(
        &self,
        snapshot: &'a Snapshot,
    ) -> impl Iterator<Item = &'a Entry> + use<'a> {
        let metric = self.metric;
        let root = snapshot.entry(self.root);
        snapshot.entries().filter(move |entry| {
            root.is_some_and(|root| {
                entry.path.starts_with(&root.path)
                    && entry.subtree_bytes.get(metric) == Bytes::Unknown
            })
        })
    }
}

struct Tree<'a> {
    snapshot: &'a Snapshot,
    ages: HashMap<EntryId, AgeSummary>,
    age_source: AgeSource,
}

/// Accumulates group age evidence without retaining the member identities.
struct GroupAge {
    summary: AgeSummary,
    reference: std::time::SystemTime,
    source: AgeSource,
}

impl GroupAge {
    fn new(reference: std::time::SystemTime, source: AgeSource) -> Self {
        Self {
            summary: AgeSummary::default(),
            reference,
            source,
        }
    }

    fn push(&mut self, entry: &Entry, age: AgeSummary) {
        self.summary.include(age, self.source);
        if self.source == AgeSource::Birth && entry.kind == EntryKind::Directory {
            self.summary
                .observe(entry.created_at, self.reference, self.source);
        }
    }

    fn finish(self) -> AgeEvidence {
        self.summary.evidence(self.reference, self.source)
    }

    fn append(&mut self, other: &Self) {
        self.summary.include(other.summary, self.source);
    }
}

fn indexed_age_summary(
    indexed: &crate::index::IndexedEntry,
    reference: std::time::SystemTime,
    source: AgeSource,
) -> AgeSummary {
    let mut summary = AgeSummary::for_entry(&indexed.entry, reference, source);
    if indexed.entry.kind == EntryKind::Directory {
        summary.mark_incomplete();
        summary.observe(
            match source {
                AgeSource::Modification => indexed.newest_file_mtime,
                AgeSource::Birth => indexed.earliest_file_birth,
            },
            reference,
            source,
        );
    }
    summary
}

impl<'a> Tree<'a> {
    fn new(snapshot: &'a Snapshot, age_source: AgeSource) -> Self {
        Self {
            snapshot,
            ages: HashMap::new(),
            age_source,
        }
    }

    fn ensure_age(&mut self, root: EntryId) {
        let reference = self.snapshot.times().reference_at;
        let mut pending = vec![(root, false)];
        while let Some((id, visited)) = pending.pop() {
            if self.ages.contains_key(&id) {
                continue;
            }
            let entry = self.snapshot.entry(id).expect("map age entry exists");
            if !visited
                && entry.kind == EntryKind::Directory
                && self.snapshot.indexed_age(id).is_none()
            {
                pending.push((id, true));
                pending.extend(
                    self.snapshot
                        .children(id)
                        .filter(|child| !self.ages.contains_key(&child.id))
                        .map(|child| (child.id, false)),
                );
                continue;
            }
            let mut summary = AgeSummary::for_entry(entry, reference, self.age_source);
            if let Some(age) = self.snapshot.indexed_age(entry.id) {
                // The index stores timestamp extrema. A projected page has no
                // per-file completeness evidence or byte-by-age distribution.
                summary.mark_incomplete();
                summary.observe(
                    match self.age_source {
                        AgeSource::Modification => age.modified,
                        AgeSource::Birth => age.created,
                    },
                    reference,
                    self.age_source,
                );
            } else if entry.kind == EntryKind::Directory {
                for child in self.snapshot.children(entry.id) {
                    if self.age_source == AgeSource::Birth
                        || matches!(child.kind, EntryKind::File | EntryKind::Directory)
                    {
                        summary.include(self.ages[&child.id], self.age_source);
                    }
                    if self.age_source == AgeSource::Birth && child.kind == EntryKind::Directory {
                        summary.observe(child.created_at, reference, self.age_source);
                    }
                }
            }
            self.ages.insert(entry.id, summary);
        }
    }

    fn age(&mut self, id: EntryId, members: &[EntryId]) -> AgeEvidence {
        if members.is_empty() {
            self.ensure_age(id);
            self.ages[&id].evidence(self.snapshot.times().reference_at, self.age_source)
        } else {
            let mut summary = GroupAge::new(self.snapshot.times().reference_at, self.age_source);
            for member in members {
                self.ensure_age(*member);
                let entry = self.snapshot.entry(*member).unwrap();
                summary.push(entry, self.ages[member]);
            }
            summary.finish()
        }
    }
}

/// The attributed figures use the same policy as tile area. For an entry,
/// observed sizes describe the entry itself. Counts include group members.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TileDetails<'a> {
    pub entry: Option<&'a Entry>,
    pub attributed: ByteSizes,
    pub counts: Counts,
    pub age: AgeEvidence,
    pub children: Vec<&'a Entry>,
}

impl TileDetails<'_> {
    pub fn for_entry(snapshot: &Snapshot, id: EntryId) -> Option<TileDetails<'_>> {
        Self::for_entry_with_age(snapshot, id, AgeSource::default())
    }

    pub fn for_entry_with_age(
        snapshot: &Snapshot,
        id: EntryId,
        age_source: AgeSource,
    ) -> Option<TileDetails<'_>> {
        let entry = snapshot.entry(id)?;
        let (age, children) = if entry.kind == EntryKind::Directory {
            let mut tree = Tree::new(snapshot, age_source);
            (tree.age(id, &[]), snapshot.children(id).collect())
        } else {
            let reference = snapshot.times().reference_at;
            (
                AgeSummary::for_entry(entry, reference, age_source).evidence(reference, age_source),
                Vec::new(),
            )
        };
        Some(TileDetails {
            entry: Some(entry),
            attributed: entry.subtree_bytes,
            counts: entry.descendants,
            age,
            children,
        })
    }

    pub(crate) fn for_group_with_age<'a>(
        snapshot: &'a Snapshot,
        parent: EntryId,
        members: &[EntryId],
        age_source: AgeSource,
    ) -> Option<TileDetails<'a>> {
        let children = members
            .iter()
            .map(|id| snapshot.entry(*id))
            .collect::<Option<Vec<_>>>()?;
        if children.is_empty() || children.iter().any(|entry| entry.parent != Some(parent)) {
            return None;
        }
        let mut tree = Tree::new(snapshot, age_source);
        let attributed = ByteSizes {
            apparent: sum_bytes(children.iter().map(|entry| entry.subtree_bytes.apparent)),
            allocated: sum_bytes(children.iter().map(|entry| entry.subtree_bytes.allocated)),
        };
        let mut counts = Counts::default();
        for entry in &children {
            counts.files = counts
                .files
                .saturating_add(entry.descendants.files)
                .saturating_add(u64::from(entry.kind == EntryKind::File));
            counts.directories = counts
                .directories
                .saturating_add(entry.descendants.directories)
                .saturating_add(u64::from(entry.kind == EntryKind::Directory));
        }
        Some(TileDetails {
            entry: None,
            attributed,
            counts,
            age: tree.age(parent, members),
            children,
        })
    }
}

impl Tile {
    pub fn details<'a>(&self, snapshot: &'a Snapshot) -> Option<TileDetails<'a>> {
        self.details_with_age(snapshot, self.age.source)
    }

    pub fn details_with_age<'a>(
        &self,
        snapshot: &'a Snapshot,
        age_source: AgeSource,
    ) -> Option<TileDetails<'a>> {
        match self.id {
            TileId::Entry(id) => TileDetails::for_entry_with_age(snapshot, id, age_source),
            TileId::Group(id) if self.member_count == self.members.len() => {
                TileDetails::for_group_with_age(snapshot, id.parent, &self.members, age_source)
            }
            TileId::Group(_) => None,
        }
    }
}

pub(crate) fn effective_metric(root: &Entry, requested: ByteMetric) -> ByteMetric {
    if requested == ByteMetric::Allocated
        && root.subtree_bytes.allocated == Bytes::Unknown
        && root.subtree_bytes.apparent != Bytes::Unknown
    {
        ByteMetric::Apparent
    } else {
        requested
    }
}

pub(super) fn amount(bytes: Bytes) -> u64 {
    match bytes {
        Bytes::Known(value) | Bytes::Partial(value) => value,
        Bytes::Unknown => 0,
    }
}

#[derive(Clone)]
struct ByteSum {
    sum: u64,
    complete: bool,
    measured: bool,
}

impl Default for ByteSum {
    fn default() -> Self {
        Self {
            sum: 0,
            complete: true,
            measured: false,
        }
    }
}

impl ByteSum {
    fn push(&mut self, value: Bytes) {
        let (total, overflow) = self.sum.overflowing_add(amount(value));
        self.sum = if overflow { u64::MAX } else { total };
        self.complete &= !overflow && matches!(value, Bytes::Known(_));
        self.measured |= value != Bytes::Unknown;
    }

    fn finish(&self) -> Bytes {
        if self.complete {
            Bytes::Known(self.sum)
        } else if self.measured {
            Bytes::Partial(self.sum)
        } else {
            Bytes::Unknown
        }
    }
}

fn sum_bytes(values: impl Iterator<Item = Bytes>) -> Bytes {
    let mut sum = ByteSum::default();
    for value in values {
        sum.push(value);
    }
    sum.finish()
}

/// Aggregates already ordered group members without retaining their IDs.
/// The first member is the same stable anchor used by the interactive map.
#[derive(Default, Clone)]
struct GroupSummary {
    anchor: Option<EntryId>,
    count: usize,
    area_weight: u128,
    weight: ByteSum,
}

impl GroupSummary {
    fn push(&mut self, id: EntryId, weight: Bytes) {
        self.anchor.get_or_insert(id);
        self.count += 1;
        self.area_weight += u128::from(amount(weight));
        self.weight.push(weight);
    }

    fn append(&mut self, other: &Self) {
        if other.count == 0 {
            return;
        }
        if self.anchor.is_none() {
            self.anchor = other.anchor;
        }
        self.count += other.count;
        self.area_weight += other.area_weight;
        self.weight.push(other.weight.finish());
    }
}

/// Keeps the highest-ranked siblings in memory and folds all others into a
/// group. Input may arrive in any order; rank is weight descending, ID ascending.
struct StreamSelection {
    selected: std::collections::BTreeMap<
        (std::cmp::Reverse<u64>, EntryId),
        (crate::index::IndexedEntry, AgeSummary),
    >,
    remainder: GroupSummary,
    remainder_age: GroupAge,
    remainder_rank: Option<(std::cmp::Reverse<u64>, EntryId)>,
    first_remainder: Option<crate::index::IndexedEntry>,
    metric: ByteMetric,
    total: u128,
    canvas_area: f64,
    min_area: f64,
    capacity: usize,
    layout_limit: usize,
}

impl StreamSelection {
    fn qualifies(&self, weight: u64) -> bool {
        weight > 0 && weight as f64 / self.total as f64 * self.canvas_area >= self.min_area
    }

    fn fold(&mut self, entry: crate::index::IndexedEntry, age: AgeSummary) {
        let weight = entry.entry.subtree_bytes.get(self.metric);
        let rank = (std::cmp::Reverse(amount(weight)), entry.entry.id);
        self.remainder.push(entry.entry.id, weight);
        self.remainder_age.push(&entry.entry, age);
        if self.remainder_rank.is_none_or(|previous| rank < previous) {
            self.remainder_rank = Some(rank);
            self.remainder.anchor = Some(entry.entry.id);
        }
        self.first_remainder = if self.remainder.count == 1 {
            Some(entry)
        } else {
            None
        };
    }

    fn push(
        &mut self,
        entry: crate::index::IndexedEntry,
        age: AgeSummary,
    ) -> Result<(), crate::index::Error> {
        let key = (
            std::cmp::Reverse(amount(entry.entry.subtree_bytes.get(self.metric))),
            entry.entry.id,
        );
        self.selected.insert(key, (entry, age));
        if self.selected.len() > self.capacity {
            let (rank, (entry, age)) = self
                .selected
                .pop_last()
                .expect("selection exceeds capacity");
            if self.layout_limit > self.capacity && self.qualifies(rank.0.0) {
                return Err(crate::index::Error::Invalid(
                    "streamed treemap retention limit exceeded",
                ));
            }
            self.fold(entry, age);
        }
        Ok(())
    }

    fn finish(
        mut self,
    ) -> (
        Vec<(crate::index::IndexedEntry, AgeSummary)>,
        GroupSummary,
        GroupAge,
        Option<crate::index::IndexedEntry>,
    ) {
        let mut visible = Vec::with_capacity(self.selected.len());
        for (rank, (entry, age)) in std::mem::take(&mut self.selected) {
            if visible.is_empty() || (visible.len() < self.layout_limit && self.qualifies(rank.0.0))
            {
                visible.push((entry, age));
            } else {
                self.fold(entry, age);
            }
        }
        (
            visible,
            self.remainder,
            self.remainder_age,
            self.first_remainder,
        )
    }
}

/// A weighted slice of the parent. A missing ID represents the directory's
/// own attributed bytes, which retain the parent's paint and hit ID.
struct Part {
    id: Option<TileId>,
    weight: Bytes,
    area_weight: u128,
    members: Vec<EntryId>,
    member_count: usize,
}

fn pack(mut parts: &[Part], mut rect: LayoutRect, mut total: u128) -> Vec<LayoutRect> {
    let mut output = Vec::with_capacity(parts.len());
    while let Some(first) = parts.first() {
        let vertical = rect.width() >= rect.height();
        let (run, depth) = if vertical {
            (rect.height(), rect.width())
        } else {
            (rect.width(), rect.height())
        };
        // The row consumes its exact weight fraction on the long axis.
        // Choose the row length that keeps its worst rectangle closest to square.
        let worst = |weight: u128, smallest: u128| {
            let thickness = depth * (weight as f64 / total as f64);
            let longest = run * (first.area_weight as f64 / weight as f64);
            let shortest = run * (smallest as f64 / weight as f64);
            (longest / thickness).max(thickness / shortest)
        };
        let mut weight = first.area_weight;
        let mut end = 1;
        let mut score = worst(weight, weight);
        for part in &parts[1..] {
            let next = weight + part.area_weight;
            let next_score = worst(next, part.area_weight);
            if next_score > score {
                break;
            }
            score = next_score;
            weight = next;
            end += 1;
        }
        let thickness = depth * (weight as f64 / total as f64);
        let edge = if weight == total {
            if vertical { rect.right } else { rect.bottom }
        } else if vertical {
            (rect.left + thickness).min(rect.right)
        } else {
            (rect.top + thickness).min(rect.bottom)
        };
        let mut start = if vertical { rect.top } else { rect.left };
        let start_of_run = start;
        let mut used = 0;
        for part in &parts[..end] {
            used += part.area_weight;
            let end_of_run = if vertical { rect.bottom } else { rect.right };
            let stop = if used == weight {
                end_of_run
            } else {
                (start_of_run + run * (used as f64 / weight as f64)).min(end_of_run)
            };
            output.push(if vertical {
                LayoutRect {
                    left: rect.left,
                    right: edge,
                    top: start,
                    bottom: stop,
                }
            } else {
                LayoutRect {
                    left: start,
                    right: stop,
                    top: rect.top,
                    bottom: edge,
                }
            });
            start = stop;
        }
        if vertical {
            rect.left = edge;
        } else {
            rect.top = edge;
        }
        total -= weight;
        parts = &parts[end..];
    }
    output
}

struct Siblings<'a> {
    parent: EntryId,
    entries: Vec<&'a Entry>,
    metric: ByteMetric,
    overhead: u64,
}

impl Siblings<'_> {
    fn parts(&self, standalone: usize) -> Vec<Part> {
        let mut parts: Vec<_> = self.entries[..standalone]
            .iter()
            .map(|entry| {
                let weight = entry.subtree_bytes.get(self.metric);
                Part {
                    id: Some(TileId::Entry(entry.id)),
                    weight,
                    area_weight: u128::from(amount(weight)),
                    members: Vec::new(),
                    member_count: 0,
                }
            })
            .collect();
        let rest = &self.entries[standalone..];
        let mut summary = GroupSummary::default();
        for entry in rest {
            summary.push(entry.id, entry.subtree_bytes.get(self.metric));
        }
        if summary.area_weight > 0 {
            parts.push(Part {
                id: Some(if summary.count == 1 {
                    TileId::Entry(summary.anchor.expect("nonempty group"))
                } else {
                    TileId::Group(GroupId {
                        parent: self.parent,
                        anchor: summary.anchor.expect("nonempty group"),
                    })
                }),
                weight: summary.weight.finish(),
                area_weight: summary.area_weight,
                member_count: if summary.count == 1 { 0 } else { summary.count },
                members: if summary.count == 1 {
                    Vec::new()
                } else {
                    rest.iter().map(|entry| entry.id).collect()
                },
            });
        }
        if self.overhead > 0 {
            parts.push(Part {
                id: None,
                weight: Bytes::Known(self.overhead),
                area_weight: self.overhead.into(),
                members: Vec::new(),
                member_count: 0,
            });
        }
        parts
    }
}

impl Treemap {
    fn partition(
        self,
        parent: &Entry,
        mut entries: Vec<&Entry>,
        metric: ByteMetric,
        rect: LayoutRect,
        parent_weight: u64,
    ) -> Vec<(Part, LayoutRect)> {
        if entries.is_empty() {
            return Vec::new();
        }
        entries.sort_unstable_by_key(|entry| {
            (
                std::cmp::Reverse(amount(entry.subtree_bytes.get(metric))),
                entry.id,
            )
        });
        let child_total: u128 = entries
            .iter()
            .map(|entry| u128::from(amount(entry.subtree_bytes.get(metric))))
            .sum();
        if child_total == 0 {
            return Vec::new();
        }
        let overhead = parent_weight.saturating_sub(child_total.try_into().unwrap_or(u64::MAX));
        let total = child_total + u128::from(overhead);
        let min_area = self.min_width * self.min_height;
        let canvas_area = rect.width() * rect.height();
        // Area gives an upper bound before splitting. Always try the dominant entry.
        let mut standalone = entries
            .iter()
            .take_while(|entry| {
                let weight = amount(entry.subtree_bytes.get(metric));
                weight > 0 && weight as f64 / total as f64 * canvas_area >= min_area
            })
            .count()
            .clamp(1, self.limit);
        let siblings = Siblings {
            parent: parent.id,
            entries,
            metric,
            overhead,
        };
        loop {
            let mut parts = siblings.parts(standalone);
            parts.sort_by_key(|part| std::cmp::Reverse(part.area_weight));
            let rectangles = pack(&parts, rect, total);
            let failed = parts.iter().zip(&rectangles).find_map(|(part, rect)| {
                let Some(TileId::Entry(id)) = part.id else {
                    return None;
                };
                if self.fits(*rect) {
                    return None;
                }
                siblings.entries[..standalone]
                    .iter()
                    .position(|entry| entry.id == id)
                    .filter(|index| *index > 0)
            });
            match failed {
                Some(index) => standalone = index,
                None => return parts.into_iter().zip(rectangles).collect(),
            }
        }
    }
}

impl MapLayout for Treemap {
    type Error = LayoutError;

    fn layout(&self, snapshot: &Snapshot, request: LayoutRequest) -> Result<Layout, LayoutError> {
        self.layout_members(snapshot, request, None)
    }
}

/// A single directory's layout and the bounded entries retained for painting.
/// Group IDs are intentionally omitted; `member_count` remains exact.
pub struct PagedDirectoryLayout {
    /// Geometry and age evidence for the staged directory and its children.
    pub layout: Layout,
    /// Retained direct children; the directory itself comes from stage context.
    /// This is not a complete snapshot of the directory.
    pub entries: Vec<crate::index::IndexedEntry>,
    partition_parts: usize,
    remainder_dominates: bool,
}

impl PagedDirectoryLayout {
    /// Whether nested children would be expanded by the standard treemap.
    pub fn expands_nested(&self) -> bool {
        self.partition_parts > 1 && !self.remainder_dominates
    }
}

/// A bounded projection of the entries actually painted by a staged map.
/// It is not a complete snapshot and cannot enumerate grouped members.
pub struct PagedTreeLayout {
    pub layout: Layout,
    pub entries: HashMap<EntryId, crate::index::IndexedEntry>,
    pub reference_at: std::time::SystemTime,
    pub unknown_count: Option<usize>,
}

/// Limits for temporary ordering and the retained map projection.
#[derive(Debug, Clone, Copy)]
pub struct StagedTreeLimits {
    pub max_children: u32,
    pub max_retained: usize,
}

/// Supplies all direct children from one stable source generation.
/// Implementations must reject duplicate identities and paths, preserve the
/// parent relationship, propagate visitor errors immediately, and fail if
/// their generation changes between visits. Equal counts and byte totals do
/// not establish that two visits observed the same entries.
/// Potentially blocking implementations must run outside the UI thread.
pub trait MapDirectorySource {
    fn visit_children(
        &self,
        directory: &crate::index::IndexedEntry,
        cancel: &dyn Fn() -> bool,
        visit: &mut dyn FnMut(crate::index::IndexedEntry) -> Result<(), crate::index::Error>,
    ) -> Result<(), crate::index::Error>;
}

/// A directory and its fixed age reference for a streamed map pass.
pub struct SourceDirectory<'a> {
    pub directory: crate::index::IndexedEntry,
    pub reference_at: std::time::SystemTime,
    pub source: &'a dyn MapDirectorySource,
    pub max_children: u32,
}

struct DirectoryContext {
    directory: crate::index::IndexedEntry,
    reference_at: std::time::SystemTime,
}

struct TreeWalk<'a> {
    limits: StagedTreeLimits,
    cancel: &'a dyn Fn() -> bool,
    progress: Option<&'a dyn crate::loading::LoadingReporter>,
}

struct TreeAssembly<'a> {
    reference_at: std::time::SystemTime,
    unknown_count: Option<usize>,
    max_retained: usize,
    cancel: &'a dyn Fn() -> bool,
}

enum DirectorySource<'a> {
    Staged(&'a crate::index::treemap_stage::TreemapStage),
    Pinned {
        read: &'a crate::index::Read,
        root: &'a std::path::Path,
    },
    External(&'a dyn MapDirectorySource),
}

struct DirectoryInput<'a> {
    context: DirectoryContext,
    metric: ByteMetric,
    totals: crate::index::treemap_stage::TreemapTotals,
    source: DirectorySource<'a>,
    child_count: u32,
}

impl<'a> DirectoryInput<'a> {
    fn staged(
        stage: &'a crate::index::treemap_stage::TreemapStage,
    ) -> Result<Self, crate::index::Error> {
        Ok(Self {
            context: DirectoryContext {
                directory: stage.context().directory.clone(),
                reference_at: stage.context().reference_at,
            },
            metric: stage.metric(),
            totals: stage
                .totals()
                .ok_or(crate::index::Error::Invalid("treemap stage is incomplete"))?,
            source: DirectorySource::Staged(stage),
            child_count: stage.progress().processed,
        })
    }

    fn visit(
        &self,
        cancel: &dyn Fn() -> bool,
        visit: &mut dyn FnMut(crate::index::IndexedEntry) -> Result<(), crate::index::Error>,
    ) -> Result<(), crate::index::Error> {
        if let DirectorySource::External(source) = &self.source {
            let mut count = 0_u32;
            let mut totals = crate::index::treemap_stage::TreemapTotals {
                weight: 0,
                unknown_children: 0,
            };
            source.visit_children(&self.context.directory, cancel, &mut |row| {
                validate_source_child(&self.context.directory, &row, cancel)?;
                count = count
                    .checked_add(1)
                    .ok_or(crate::index::Error::Invalid("treemap child count overflow"))?;
                if count > self.child_count {
                    return Err(crate::index::Error::Invalid(
                        "treemap source changed between passes",
                    ));
                }
                totals.observe(row.entry.subtree_bytes.get(self.metric))?;
                visit(row)
            })?;
            if cancel() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "treemap ordering cancelled",
                )
                .into());
            }
            if count != self.child_count || totals != self.totals {
                return Err(crate::index::Error::Invalid(
                    "treemap source changed between passes",
                ));
            }
            return Ok(());
        }
        let mut after = None;
        loop {
            if cancel() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "treemap ordering cancelled",
                )
                .into());
            }
            let (rows, next) = match &self.source {
                DirectorySource::Staged(stage) => {
                    let page = stage.page(after, 512, cancel)?;
                    (page.entries, page.next)
                }
                DirectorySource::Pinned { read, root } => {
                    let rows =
                        read.children_after(root, self.context.directory.entry.id, after, 512)?;
                    let next = if rows.len() == 512 {
                        rows.last().map(|row| row.entry.id)
                    } else {
                        None
                    };
                    (rows, next)
                }
                DirectorySource::External(_) => unreachable!("external source returned above"),
            };
            for row in rows {
                if cancel() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::Interrupted,
                        "treemap ordering cancelled",
                    )
                    .into());
                }
                visit(row)?;
            }
            after = next;
            if after.is_none() {
                break;
            }
        }
        Ok(())
    }

    fn pinned(
        read: &'a crate::index::Read,
        root: &'a std::path::Path,
        directory: EntryId,
        metric: ByteMetric,
        max_children: u32,
        cancel: &dyn Fn() -> bool,
    ) -> Result<Self, crate::index::Error> {
        use crate::index::{Error, treemap_stage::TreemapTotals};
        if max_children == 0 {
            return Err(Error::Invalid("treemap stage limit must be positive"));
        }
        let entry = read
            .entry(root, directory)?
            .ok_or(Error::Invalid("treemap directory missing"))?;
        if entry.entry.kind != EntryKind::Directory {
            return Err(Error::Invalid("treemap target is not a directory"));
        }
        let context = DirectoryContext {
            directory: entry,
            reference_at: read
                .root_reference(root)?
                .ok_or(Error::Invalid("treemap root has no reference time"))?,
        };
        let mut input = Self {
            context,
            metric,
            totals: TreemapTotals {
                weight: 0,
                unknown_children: 0,
            },
            source: DirectorySource::Pinned { read, root },
            child_count: 0,
        };
        let mut totals = input.totals;
        let mut count = 0_u32;
        input.visit(cancel, &mut |row| {
            count = count
                .checked_add(1)
                .ok_or(Error::Invalid("treemap stage count overflow"))?;
            if count > max_children {
                return Err(Error::LimitExceeded {
                    operation: "treemap ordering",
                    limit: max_children,
                    unit: "entries",
                });
            }
            totals.observe(row.entry.subtree_bytes.get(metric))
        })?;
        input.totals = totals;
        input.child_count = count;
        Ok(input)
    }

    fn external(
        source: SourceDirectory<'a>,
        metric: ByteMetric,
        cancel: &dyn Fn() -> bool,
    ) -> Result<Self, crate::index::Error> {
        use crate::index::{Error, treemap_stage::TreemapTotals};
        if source.max_children == 0 || source.directory.entry.kind != EntryKind::Directory {
            return Err(Error::Invalid("invalid streamed treemap directory"));
        }
        let mut totals = TreemapTotals {
            weight: 0,
            unknown_children: 0,
        };
        let mut count = 0_u32;
        source
            .source
            .visit_children(&source.directory, cancel, &mut |row| {
                validate_source_child(&source.directory, &row, cancel)?;
                count = count
                    .checked_add(1)
                    .ok_or(Error::Invalid("treemap child count overflow"))?;
                if count > source.max_children {
                    return Err(Error::LimitExceeded {
                        operation: "treemap ordering",
                        limit: source.max_children,
                        unit: "entries",
                    });
                }
                totals.observe(row.entry.subtree_bytes.get(metric))
            })?;
        if cancel() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "treemap ordering cancelled",
            )
            .into());
        }
        Ok(Self {
            context: DirectoryContext {
                directory: source.directory,
                reference_at: source.reference_at,
            },
            metric,
            totals,
            source: DirectorySource::External(source.source),
            child_count: count,
        })
    }
}

fn validate_source_child(
    parent: &crate::index::IndexedEntry,
    row: &crate::index::IndexedEntry,
    cancel: &dyn Fn() -> bool,
) -> Result<(), crate::index::Error> {
    if cancel() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            "treemap ordering cancelled",
        )
        .into());
    }
    if row.entry.id == parent.entry.id
        || row.entry.parent != Some(parent.entry.id)
        || row.entry.path.parent() != Some(parent.entry.path.as_path())
    {
        return Err(crate::index::Error::Invalid(
            "treemap source returned an invalid child",
        ));
    }
    Ok(())
}

impl Treemap {
    /// Lay out visible descendants using one pinned index revision. Each
    /// directory's ordering is discarded before opening the next one.
    /// The temporary directory must be private and excluded from scans in all
    /// processes. Both directory size and retained projection are bounded.
    pub fn layout_staged_tree(
        &self,
        temp_dir: &std::path::Path,
        read: crate::index::Read,
        root: std::path::PathBuf,
        request: LayoutRequest,
        limits: StagedTreeLimits,
        cancel: &dyn Fn() -> bool,
    ) -> Result<PagedTreeLayout, crate::index::Error> {
        self.layout_tree_inner(
            Some(temp_dir),
            read,
            root,
            request,
            TreeWalk {
                limits,
                cancel,
                progress: None,
            },
        )
    }

    /// Lay out a pinned index using bounded in-memory sibling selection.
    /// No temporary files are created, and no complete directory is retained.
    pub fn layout_streamed_tree(
        &self,
        read: crate::index::Read,
        root: std::path::PathBuf,
        request: LayoutRequest,
        limits: StagedTreeLimits,
        cancel: &dyn Fn() -> bool,
    ) -> Result<PagedTreeLayout, crate::index::Error> {
        self.layout_tree_inner(
            None,
            read,
            root,
            request,
            TreeWalk {
                limits,
                cancel,
                progress: None,
            },
        )
    }

    /// Stream a map and report the number of indexed files examined.
    pub fn layout_streamed_tree_reporting(
        &self,
        read: crate::index::Read,
        root: std::path::PathBuf,
        request: LayoutRequest,
        limits: StagedTreeLimits,
        cancel: &dyn Fn() -> bool,
        progress: &dyn crate::loading::LoadingReporter,
    ) -> Result<PagedTreeLayout, crate::index::Error> {
        self.layout_tree_inner(
            None,
            read,
            root,
            request,
            TreeWalk {
                limits,
                cancel,
                progress: Some(progress),
            },
        )
    }

    fn layout_tree_inner(
        &self,
        temp_dir: Option<&std::path::Path>,
        read: crate::index::Read,
        root: std::path::PathBuf,
        request: LayoutRequest,
        walk: TreeWalk<'_>,
    ) -> Result<PagedTreeLayout, crate::index::Error> {
        use crate::index::{Error, treemap_stage::TreemapStage};
        let TreeWalk {
            limits,
            cancel,
            progress,
        } = walk;
        let StagedTreeLimits {
            max_children,
            max_retained,
        } = limits;
        if max_retained == 0 {
            return Err(Error::Invalid(
                "staged treemap retention limit must be positive",
            ));
        }
        let root_entry = read
            .entry(&root, request.root)?
            .ok_or(Error::Invalid("treemap root missing"))?;
        let metric = effective_metric(&root_entry.entry, request.metric);
        if let Some(progress) = progress {
            progress.set_total(root_entry.entry.descendants.files);
        }
        let unknown_count = if progress.is_none()
            && matches!(root_entry.entry.subtree_bytes.get(metric), Bytes::Known(_))
        {
            0
        } else {
            read.count_unknown_in_scope_with(
                &root,
                &root_entry.entry.path,
                metric,
                cancel,
                &mut |entry| {
                    if entry.entry.kind == EntryKind::File
                        && let Some(progress) = progress
                    {
                        progress.advance(1);
                    }
                },
            )?
            .ok_or(Error::Invalid("treemap scope missing"))?
        };
        let reference_at = read
            .root_reference(&root)?
            .ok_or(Error::Invalid("treemap root has no reference time"))?;
        let mut pinned = Some(read);
        self.assemble_tree(
            root_entry,
            request,
            TreeAssembly {
                reference_at,
                unknown_count: Some(unknown_count),
                max_retained,
                cancel,
            },
            &mut |directory, child_request| {
                if let Some(temp_dir) = temp_dir {
                    let owned = pinned
                        .take()
                        .ok_or(Error::Invalid("treemap read unavailable"))?;
                    let mut stage = TreemapStage::new(
                        temp_dir,
                        owned,
                        root.clone(),
                        directory.entry.id,
                        metric,
                        max_children,
                    )?;
                    while !stage.build_step(cancel)? {}
                    let result = self.layout_staged_directory_inner(
                        &DirectoryInput::staged(&stage)?,
                        child_request,
                        max_retained,
                        cancel,
                        true,
                    )?;
                    pinned = Some(stage.into_read());
                    Ok(result)
                } else {
                    let read = pinned
                        .as_ref()
                        .ok_or(Error::Invalid("treemap read unavailable"))?;
                    let input = DirectoryInput::pinned(
                        read,
                        &root,
                        directory.entry.id,
                        metric,
                        max_children,
                        cancel,
                    )?;
                    self.layout_staged_directory_inner(
                        &input,
                        child_request,
                        max_retained,
                        cancel,
                        true,
                    )
                }
            },
        )
    }

    /// Lay out the visible tree from a stable, bounded directory source.
    /// Unknown-file counts are unavailable unless the source can establish them
    /// for the whole scope; this method does not infer a count from visible tiles.
    pub fn layout_source_tree(
        &self,
        source: SourceDirectory<'_>,
        request: LayoutRequest,
        max_retained: usize,
        cancel: &dyn Fn() -> bool,
    ) -> Result<PagedTreeLayout, crate::index::Error> {
        use crate::index::Error;
        if source.directory.entry.id != request.root {
            return Err(Error::Invalid("treemap source root differs from request"));
        }
        let bounds = request.bounds;
        if ![
            bounds.left,
            bounds.top,
            bounds.right,
            bounds.bottom,
            bounds.width(),
            bounds.height(),
            bounds.width() * bounds.height(),
        ]
        .into_iter()
        .all(f64::is_finite)
            || bounds.width() < 0.0
            || bounds.height() < 0.0
        {
            return Err(Error::Invalid("invalid staged treemap bounds"));
        }
        if max_retained == 0 || self.min_width * self.min_height <= 0.0 {
            return Err(Error::Invalid(
                "staged treemap requires a positive footprint and retention limit",
            ));
        }
        if cancel() {
            return Err(
                std::io::Error::new(std::io::ErrorKind::Interrupted, "treemap cancelled").into(),
            );
        }
        let metric = effective_metric(&source.directory.entry, request.metric);
        let reference_at = source.reference_at;
        let max_children = source.max_children;
        let provider = source.source;
        self.assemble_tree(
            source.directory,
            request,
            TreeAssembly {
                reference_at,
                unknown_count: None,
                max_retained,
                cancel,
            },
            &mut |directory, child_request| {
                let input = DirectoryInput::external(
                    SourceDirectory {
                        directory: directory.clone(),
                        reference_at,
                        source: provider,
                        max_children,
                    },
                    metric,
                    cancel,
                )?;
                self.layout_staged_directory_inner(
                    &input,
                    child_request,
                    max_retained,
                    cancel,
                    true,
                )
            },
        )
    }

    /// Lay out only the visible tiles of a pinned index directory in O(visible tiles),
    /// using precomputed `subtree_bytes` rollups without scanning hidden descendants.
    #[allow(clippy::too_many_arguments)]
    pub fn layout_pinned_cached(
        &self,
        read: &crate::index::Read,
        root: &std::path::Path,
        root_entry: crate::index::IndexedEntry,
        request: LayoutRequest,
        reference_at: std::time::SystemTime,
        limits: StagedTreeLimits,
        cancel: &dyn Fn() -> bool,
    ) -> Result<PagedTreeLayout, crate::index::Error> {
        use crate::index::Error;
        let bounds = request.bounds;
        if ![
            bounds.left,
            bounds.top,
            bounds.right,
            bounds.bottom,
            bounds.width(),
            bounds.height(),
            bounds.width() * bounds.height(),
        ]
        .into_iter()
        .all(f64::is_finite)
            || bounds.width() < 0.0
            || bounds.height() < 0.0
        {
            return Err(Error::Invalid("invalid cached treemap bounds"));
        }
        if limits.max_retained == 0 || self.min_width * self.min_height <= 0.0 {
            return Err(Error::Invalid(
                "cached treemap requires a positive footprint and retention limit",
            ));
        }
        let metric = effective_metric(&root_entry.entry, request.metric);
        let unknown_count = if matches!(root_entry.entry.subtree_bytes.get(metric), Bytes::Known(_))
        {
            Some(0)
        } else {
            None
        };
        self.assemble_tree(
            root_entry,
            request,
            TreeAssembly {
                reference_at,
                unknown_count,
                max_retained: limits.max_retained,
                cancel,
            },
            &mut |directory, child_request| {
                let input = DirectoryInput::pinned(
                    read,
                    root,
                    directory.entry.id,
                    metric,
                    limits.max_children,
                    cancel,
                )?;
                self.layout_staged_directory_inner(
                    &input,
                    child_request,
                    limits.max_retained,
                    cancel,
                    true,
                )
            },
        )
    }

    fn assemble_tree(
        &self,
        root_entry: crate::index::IndexedEntry,
        request: LayoutRequest,
        assembly: TreeAssembly<'_>,
        directory_layout: &mut dyn FnMut(
            &crate::index::IndexedEntry,
            LayoutRequest,
        )
            -> Result<PagedDirectoryLayout, crate::index::Error>,
    ) -> Result<PagedTreeLayout, crate::index::Error> {
        use crate::index::Error;
        let TreeAssembly {
            reference_at,
            unknown_count,
            max_retained,
            cancel,
        } = assembly;
        if max_retained == 0 {
            return Err(Error::Invalid(
                "staged treemap retention limit must be positive",
            ));
        }
        let metric = effective_metric(&root_entry.entry, request.metric);
        let first = directory_layout(&root_entry, LayoutRequest { metric, ..request })?;
        let mut layout = Layout {
            root: request.root,
            metric,
            age_source: self.age_source,
            bounds: request.bounds,
            tiles: Vec::new(),
        };
        let mut entries = HashMap::from([(root_entry.entry.id, root_entry)]);
        let first_ids: std::collections::HashSet<_> = first
            .layout
            .tiles
            .iter()
            .filter_map(|tile| match tile.id {
                TileId::Entry(id) if id != request.root => Some(id),
                _ => None,
            })
            .collect();
        let mut available: HashMap<_, _> = first
            .entries
            .into_iter()
            .filter(|entry| first_ids.contains(&entry.entry.id))
            .map(|entry| (entry.entry.id, entry))
            .collect();
        let mut pending = first.layout.tiles.into_iter().rev().collect::<Vec<_>>();
        let mut first_root = true;
        while let Some(tile) = pending.pop() {
            if cancel() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "staged treemap cancelled",
                )
                .into());
            }
            let id = match tile.id {
                TileId::Entry(id) => Some(id),
                TileId::Group(_) => None,
            };
            if let Some(id) = id
                && id != request.root
            {
                let entry = available
                    .remove(&id)
                    .ok_or(Error::Invalid("staged treemap entry missing"))?;
                if entries.len() >= max_retained {
                    return Err(Error::Invalid("staged treemap retention limit exceeded"));
                }
                entries.insert(id, entry);
            }
            if first_root {
                first_root = false;
            } else if let Some(id) = id
                && self.recursive
                && self.fits(tile.rect)
                && entries
                    .get(&id)
                    .is_some_and(|entry| entry.entry.kind == EntryKind::Directory)
            {
                let child_request = LayoutRequest {
                    root: id,
                    metric,
                    bounds: tile.rect,
                };
                let child = directory_layout(
                    entries
                        .get(&id)
                        .ok_or(Error::Invalid("treemap directory missing"))?,
                    child_request,
                )?;
                if child.partition_parts > 1 && !child.remainder_dominates {
                    let child_ids: std::collections::HashSet<_> = child
                        .layout
                        .tiles
                        .iter()
                        .skip(1)
                        .filter_map(|tile| match tile.id {
                            TileId::Entry(id) => Some(id),
                            TileId::Group(_) => None,
                        })
                        .collect();
                    for entry in child
                        .entries
                        .into_iter()
                        .filter(|entry| child_ids.contains(&entry.entry.id))
                    {
                        if available.len() + entries.len() >= max_retained {
                            return Err(Error::Invalid("staged treemap retention limit exceeded"));
                        }
                        available.insert(entry.entry.id, entry);
                    }
                    let children = child
                        .layout
                        .tiles
                        .into_iter()
                        .skip(1)
                        .rev()
                        .map(|mut child| {
                            child.style = StyleRole::SiblingGroup(id);
                            child
                        });
                    pending.extend(children);
                }
            }
            if layout.tiles.len() >= max_retained {
                return Err(Error::Invalid("staged treemap tile limit exceeded"));
            }
            layout.tiles.push(tile);
        }
        Ok(PagedTreeLayout {
            layout,
            entries,
            reference_at,
            unknown_count,
        })
    }

    /// Lay out one staged directory without retaining the complete sibling set.
    /// The caller can use the returned entry IDs to visit visible directories.
    /// A zero footprint or an exceeded retention limit is an error rather than
    /// silently changing the geometry.
    pub fn layout_staged_directory(
        &self,
        stage: &crate::index::treemap_stage::TreemapStage,
        request: LayoutRequest,
        max_retained: usize,
        cancel: &dyn Fn() -> bool,
    ) -> Result<PagedDirectoryLayout, crate::index::Error> {
        self.layout_staged_directory_inner(
            &DirectoryInput::staged(stage)?,
            request,
            max_retained,
            cancel,
            false,
        )
    }

    /// Lay out an arbitrary stable paged source using bounded selection.
    /// The source is visited twice and must fence both visits to one generation.
    pub fn layout_source_directory(
        &self,
        source: SourceDirectory<'_>,
        request: LayoutRequest,
        max_retained: usize,
        cancel: &dyn Fn() -> bool,
    ) -> Result<PagedDirectoryLayout, crate::index::Error> {
        if source.directory.entry.id != request.root {
            return Err(crate::index::Error::Invalid(
                "treemap source root differs from request",
            ));
        }
        let bounds = request.bounds;
        if ![
            bounds.left,
            bounds.top,
            bounds.right,
            bounds.bottom,
            bounds.width(),
            bounds.height(),
            bounds.width() * bounds.height(),
        ]
        .into_iter()
        .all(f64::is_finite)
            || bounds.width() < 0.0
            || bounds.height() < 0.0
        {
            return Err(crate::index::Error::Invalid(
                "invalid staged treemap bounds",
            ));
        }
        if max_retained == 0 || self.min_width * self.min_height <= 0.0 {
            return Err(crate::index::Error::Invalid(
                "staged treemap requires a positive footprint and retention limit",
            ));
        }
        if cancel() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "treemap ordering cancelled",
            )
            .into());
        }
        let metric = effective_metric(&source.directory.entry, request.metric);
        let input = DirectoryInput::external(source, metric, cancel)?;
        self.layout_staged_directory_inner(&input, request, max_retained, cancel, false)
    }

    fn layout_staged_directory_inner(
        &self,
        input: &DirectoryInput<'_>,
        request: LayoutRequest,
        max_retained: usize,
        cancel: &dyn Fn() -> bool,
        fixed_metric: bool,
    ) -> Result<PagedDirectoryLayout, crate::index::Error> {
        use crate::index::Error;
        let bounds = request.bounds;
        if ![
            bounds.left,
            bounds.top,
            bounds.right,
            bounds.bottom,
            bounds.width(),
            bounds.height(),
            bounds.width() * bounds.height(),
        ]
        .into_iter()
        .all(f64::is_finite)
            || bounds.width() < 0.0
            || bounds.height() < 0.0
        {
            return Err(Error::Invalid("invalid staged treemap bounds"));
        }
        let parent = &input.context.directory.entry;
        if parent.id != request.root {
            return Err(Error::Invalid("staged treemap root differs from request"));
        }
        let metric = if fixed_metric {
            request.metric
        } else {
            effective_metric(parent, request.metric)
        };
        if metric != input.metric {
            return Err(Error::Invalid(
                "staged treemap metric differs from effective metric",
            ));
        }
        let totals = input.totals;
        let mut layout = Layout {
            root: parent.id,
            metric,
            age_source: self.age_source,
            bounds,
            tiles: Vec::new(),
        };
        let parent_weight = amount(parent.subtree_bytes.get(metric));
        if bounds.width() == 0.0 || bounds.height() == 0.0 || parent_weight == 0 {
            return Ok(PagedDirectoryLayout {
                layout,
                entries: Vec::new(),
                partition_parts: 0,
                remainder_dominates: false,
            });
        }
        let min_area = self.min_width * self.min_height;
        if min_area <= 0.0 || max_retained == 0 {
            return Err(Error::Invalid(
                "staged treemap requires a positive footprint and retention limit",
            ));
        }
        let reference = input.context.reference_at;
        layout.tiles.push(Tile {
            id: TileId::Entry(parent.id),
            weight: parent.subtree_bytes.get(metric),
            age: indexed_age_summary(&input.context.directory, reference, self.age_source)
                .evidence(reference, self.age_source)
                .age,
            style: StyleRole::SiblingGroup(parent.id),
            rect: bounds,
            members: Vec::new(),
            member_count: 0,
        });
        if totals.weight == 0 || (self.recursive && !self.fits(bounds)) {
            return Ok(PagedDirectoryLayout {
                layout,
                entries: Vec::new(),
                partition_parts: 0,
                remainder_dominates: false,
            });
        }
        let overhead = parent_weight.saturating_sub(totals.weight.try_into().unwrap_or(u64::MAX));
        let total = totals.weight + u128::from(overhead);
        let canvas_area = bounds.width() * bounds.height();
        let mut selection = StreamSelection {
            selected: std::collections::BTreeMap::new(),
            remainder: GroupSummary::default(),
            remainder_age: GroupAge::new(reference, self.age_source),
            remainder_rank: None,
            first_remainder: None,
            metric,
            total,
            canvas_area,
            min_area,
            // At most canvas_area/min_area siblings can each claim the minimum
            // area. Keep one spare for floating-point boundaries and the
            // mandatory dominant entry when none reaches the threshold.
            capacity: self
                .limit
                .min(max_retained)
                .min(((canvas_area / min_area) as usize).saturating_add(1).max(1)),
            layout_limit: self.limit,
        };
        input.visit(cancel, &mut |entry| {
            let age = indexed_age_summary(&entry, reference, self.age_source);
            selection.push(entry, age)
        })?;
        let (visible, remainder, remainder_age, first_remainder) = selection.finish();
        if visible.is_empty() {
            return Err(Error::Invalid("nonempty treemap totals without children"));
        }
        let mut standalone = visible.len();
        let (parts, rectangles, group_age) = loop {
            let mut summary = GroupSummary::default();
            let mut age = GroupAge::new(reference, self.age_source);
            for (entry, evidence) in &visible[standalone..] {
                summary.push(entry.entry.id, entry.entry.subtree_bytes.get(metric));
                age.push(&entry.entry, *evidence);
            }
            summary.append(&remainder);
            age.append(&remainder_age);
            let mut parts: Vec<Part> = visible[..standalone]
                .iter()
                .map(|(entry, _)| {
                    let weight = entry.entry.subtree_bytes.get(metric);
                    Part {
                        id: Some(TileId::Entry(entry.entry.id)),
                        weight,
                        area_weight: u128::from(amount(weight)),
                        members: Vec::new(),
                        member_count: 0,
                    }
                })
                .collect();
            if summary.area_weight > 0 {
                let anchor = summary.anchor.expect("nonempty group");
                parts.push(Part {
                    id: Some(if summary.count == 1 {
                        TileId::Entry(anchor)
                    } else {
                        TileId::Group(GroupId {
                            parent: parent.id,
                            anchor,
                        })
                    }),
                    weight: summary.weight.finish(),
                    area_weight: summary.area_weight,
                    members: Vec::new(),
                    member_count: if summary.count == 1 { 0 } else { summary.count },
                });
            }
            if overhead > 0 {
                parts.push(Part {
                    id: None,
                    weight: Bytes::Known(overhead),
                    area_weight: u128::from(overhead),
                    members: Vec::new(),
                    member_count: 0,
                });
            }
            parts.sort_by_key(|part| std::cmp::Reverse(part.area_weight));
            let rectangles = pack(&parts, bounds, total);
            let failed = parts.iter().zip(&rectangles).find_map(|(part, rect)| {
                let Some(TileId::Entry(id)) = part.id else {
                    return None;
                };
                if self.fits(*rect) {
                    return None;
                }
                visible[..standalone]
                    .iter()
                    .position(|(entry, _)| entry.entry.id == id)
                    .filter(|index| *index > 0)
            });
            match failed {
                Some(index) => standalone = index,
                None => break (parts, rectangles, age.finish()),
            }
        };
        let visible_ages: HashMap<_, _> = visible
            .iter()
            .map(|(entry, age)| (entry.entry.id, *age))
            .collect();
        let partition_parts = parts.len();
        let remainder_dominates = parts.iter().any(|part| {
            matches!(part.id, Some(TileId::Group(_)))
                && part.area_weight * 2 > u128::from(parent_weight)
        });
        for (part, rect) in parts.into_iter().zip(rectangles) {
            let Some(id) = part.id else { continue };
            let age = match id {
                TileId::Group(_) => group_age.age,
                TileId::Entry(id) => visible_ages
                    .get(&id)
                    .map(|age| age.evidence(reference, self.age_source).age)
                    .or_else(|| {
                        first_remainder
                            .as_ref()
                            .filter(|entry| entry.entry.id == id)
                            .map(|entry| {
                                indexed_age_summary(entry, reference, self.age_source)
                                    .evidence(reference, self.age_source)
                                    .age
                            })
                    })
                    .ok_or(Error::Invalid("staged treemap entry was not retained"))?,
            };
            let style_id = match id {
                TileId::Entry(id) => id,
                TileId::Group(group) => group.anchor,
            };
            layout.tiles.push(Tile {
                id,
                weight: part.weight,
                age,
                style: StyleRole::SiblingGroup(style_id),
                rect,
                members: Vec::new(),
                member_count: part.member_count,
            });
        }
        let mut entries: Vec<_> = visible.into_iter().map(|(entry, _)| entry).collect();
        if let Some(entry) = first_remainder
            && layout
                .tiles
                .iter()
                .any(|tile| tile.id == TileId::Entry(entry.entry.id))
        {
            if entries.len() == max_retained {
                return Err(Error::Invalid("staged treemap retention limit exceeded"));
            }
            entries.push(entry);
        }
        Ok(PagedDirectoryLayout {
            layout,
            entries,
            partition_parts,
            remainder_dominates,
        })
    }

    pub(crate) fn layout_members(
        &self,
        snapshot: &Snapshot,
        request: LayoutRequest,
        members: Option<&[EntryId]>,
    ) -> Result<Layout, LayoutError> {
        let bounds = request.bounds;
        if ![
            bounds.left,
            bounds.top,
            bounds.right,
            bounds.bottom,
            bounds.width(),
            bounds.height(),
            bounds.width() * bounds.height(),
        ]
        .into_iter()
        .all(f64::is_finite)
            || bounds.width() < 0.0
            || bounds.height() < 0.0
        {
            return Err(LayoutError::InvalidBounds);
        }
        let root = snapshot
            .entry(request.root)
            .ok_or(LayoutError::MissingRoot(request.root))?;
        let metric = effective_metric(root, request.metric);
        let mut layout = Layout {
            root: root.id,
            metric,
            age_source: self.age_source,
            bounds,
            tiles: Vec::new(),
        };
        let roots = members.map(|ids| {
            ids.iter()
                .filter_map(|id| snapshot.entry(*id))
                .filter(|entry| entry.parent == Some(root.id))
                .collect::<Vec<_>>()
        });
        let weight = roots.as_ref().map_or_else(
            || root.subtree_bytes.get(metric),
            |entries| sum_bytes(entries.iter().map(|entry| entry.subtree_bytes.get(metric))),
        );
        if bounds.width() == 0.0 || bounds.height() == 0.0 || amount(weight) == 0 {
            return Ok(layout);
        }
        let mut tree = Tree::new(snapshot, self.age_source);
        let mut pending = vec![Tile {
            id: TileId::Entry(root.id),
            rect: bounds,
            weight,
            age: tree.age(root.id, &[]).age,
            style: StyleRole::SiblingGroup(root.id),
            members: Vec::new(),
            member_count: 0,
        }];
        while let Some(tile) = pending.pop() {
            if let TileId::Entry(id) = tile.id
                && (id == root.id || self.recursive)
                && (self.fits(tile.rect) || !self.recursive)
            {
                let entries = if id == root.id {
                    roots
                        .clone()
                        .unwrap_or_else(|| snapshot.children(id).collect())
                } else {
                    snapshot.children(id).collect()
                };
                let parts = self.partition(
                    snapshot.entry(id).unwrap(),
                    entries,
                    metric,
                    tile.rect,
                    amount(tile.weight),
                );
                // An unbranched nested directory remains a single tile at this scale.
                let remainder_dominates = parts.iter().any(|(part, _)| {
                    matches!(part.id, Some(TileId::Group(_)))
                        && part.area_weight * 2 > u128::from(amount(tile.weight))
                });
                if id == root.id || (parts.len() > 1 && !remainder_dominates) {
                    pending.extend(parts.into_iter().rev().filter_map(|(part, rect)| {
                        let part_id = part.id?;
                        let (age_id, style_id) = match part_id {
                            TileId::Entry(entry) => (entry, entry),
                            TileId::Group(group) => (group.parent, group.anchor),
                        };
                        let sibling_group = if id == root.id { style_id } else { id };
                        Some(Tile {
                            id: part_id,
                            rect,
                            weight: part.weight,
                            age: tree.age(age_id, &part.members).age,
                            style: StyleRole::SiblingGroup(sibling_group),
                            member_count: part.member_count,
                            members: part.members,
                        })
                    }));
                }
            }
            layout.tiles.push(tile);
        }
        Ok(layout)
    }
}

#[cfg(test)]
mod lazy_age_tests {
    use super::*;
    use crate::snapshot::{ByteAttribution, IndexedAge, SnapshotTimes};
    use std::time::SystemTime;

    #[test]
    fn staged_directory_matches_regular_sibling_layout() {
        use crate::index::{Index, treemap_stage::TreemapStage};
        use std::{fs, ops::ControlFlow};
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir(&root).unwrap();
        for i in 0..513 {
            fs::write(root.join(format!("file-{i:04}")), vec![0; i % 7]).unwrap();
        }
        let root = dunce::canonicalize(root).unwrap();
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let update = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        index.commit_revision(&[update]).unwrap();
        let read = index.read().unwrap();
        let snapshot = read.snapshot(&root).unwrap().unwrap();
        let root_id = snapshot.root().id;
        let mut stage = TreemapStage::new(
            temp.path(),
            read,
            root.clone(),
            root_id,
            ByteMetric::Apparent,
            600,
        )
        .unwrap();
        while !stage.build_step(&|| false).unwrap() {}
        let mut rows = Vec::new();
        let mut cursor = None;
        loop {
            let page = stage.page(cursor, 512, &|| false).unwrap();
            rows.extend(page.entries);
            cursor = page.next;
            if cursor.is_none() {
                break;
            }
        }
        let select = |rows: Vec<crate::index::IndexedEntry>| {
            let reference = stage.context().reference_at;
            let mut selected = StreamSelection {
                selected: std::collections::BTreeMap::new(),
                remainder: GroupSummary::default(),
                remainder_age: GroupAge::new(reference, AgeSource::Modification),
                remainder_rank: None,
                first_remainder: None,
                metric: ByteMetric::Apparent,
                total: stage.totals().unwrap().weight,
                canvas_area: 3200.0,
                min_area: 1.0,
                capacity: 18,
                layout_limit: 18,
            };
            for row in rows {
                let age = indexed_age_summary(&row, reference, AgeSource::Modification);
                selected.push(row, age).unwrap();
            }
            let (visible, remainder, age, _) = selected.finish();
            (
                visible
                    .into_iter()
                    .map(|(row, _)| row.entry.id)
                    .collect::<Vec<_>>(),
                remainder.anchor,
                remainder.count,
                remainder.weight.finish(),
                age.finish().age,
            )
        };
        let ordered = select(rows.clone());
        rows.reverse();
        assert_eq!(select(rows), ordered);
        let request = LayoutRequest {
            root: root_id,
            metric: ByteMetric::Apparent,
            bounds: LayoutRect {
                left: 0.0,
                top: 0.0,
                right: 80.0,
                bottom: 40.0,
            },
        };
        let geometry = |layout: &Layout| {
            layout
                .tiles
                .iter()
                .map(|tile| (tile.id, tile.rect, tile.weight, tile.member_count))
                .collect::<Vec<_>>()
        };
        for treemap in [
            Treemap::with_minimum_footprint(8, 4).one_level(),
            Treemap::with_minimum_footprint(1, 1),
            Treemap::with_minimum_footprint(16, 8),
            Treemap::with_minimum_footprint(100, 100),
        ] {
            let expected = treemap.layout(&snapshot, request).unwrap();
            let actual = treemap
                .layout_staged_directory(&stage, request, 600, &|| false)
                .unwrap();
            assert_eq!(geometry(&actual.layout), geometry(&expected));
            let streamed = treemap
                .layout_streamed_tree(
                    index.read().unwrap(),
                    root.clone(),
                    request,
                    StagedTreeLimits {
                        max_children: 600,
                        max_retained: 600,
                    },
                    &|| false,
                )
                .unwrap();
            assert_eq!(geometry(&streamed.layout), geometry(&actual.layout));
            for (actual_tile, expected_tile) in
                actual.layout.tiles.iter().zip(&expected.tiles).skip(1)
            {
                assert_eq!(actual_tile.age, expected_tile.age);
            }
            assert!(
                actual
                    .layout
                    .tiles
                    .iter()
                    .filter(|tile| matches!(tile.id, TileId::Group(_)))
                    .all(|tile| tile.members.is_empty() && tile.member_count > 1)
            );
        }
        let treemap = Treemap::with_minimum_footprint(1, 1).one_level();
        assert!(
            treemap
                .layout_staged_directory(&stage, request, 1, &|| false)
                .is_err()
        );
        struct Source<'a> {
            read: &'a crate::index::Read,
            root: &'a std::path::Path,
            calls: std::cell::Cell<usize>,
            change_second_pass: bool,
        }
        impl MapDirectorySource for Source<'_> {
            fn visit_children(
                &self,
                directory: &crate::index::IndexedEntry,
                cancel: &dyn Fn() -> bool,
                visit: &mut dyn FnMut(
                    crate::index::IndexedEntry,
                ) -> Result<(), crate::index::Error>,
            ) -> Result<(), crate::index::Error> {
                let call = self.calls.get();
                self.calls.set(call + 1);
                let mut after = None;
                loop {
                    let rows =
                        self.read
                            .children_after(self.root, directory.entry.id, after, 256)?;
                    let len = rows.len();
                    after = rows.last().map(|row| row.entry.id);
                    for (index, row) in rows.into_iter().enumerate() {
                        if cancel() {
                            return Err(std::io::Error::new(
                                std::io::ErrorKind::Interrupted,
                                "cancelled",
                            )
                            .into());
                        }
                        if self.change_second_pass && call == 1 && after.is_some() && index == 0 {
                            continue;
                        }
                        visit(row)?;
                    }
                    if len < 256 {
                        break;
                    }
                }
                Ok(())
            }
        }
        let read = index.read().unwrap();
        let source = Source {
            read: &read,
            root: &root,
            calls: std::cell::Cell::new(0),
            change_second_pass: false,
        };
        let streamed = Treemap::with_minimum_footprint(1, 1)
            .one_level()
            .layout_source_directory(
                SourceDirectory {
                    directory: stage.context().directory.clone(),
                    reference_at: stage.context().reference_at,
                    source: &source,
                    max_children: 600,
                },
                request,
                600,
                &|| false,
            )
            .unwrap();
        let expected = Treemap::with_minimum_footprint(1, 1)
            .one_level()
            .layout_staged_directory(&stage, request, 600, &|| false)
            .unwrap();
        assert_eq!(geometry(&streamed.layout), geometry(&expected.layout));
        assert_eq!(streamed.expands_nested(), expected.expands_nested());
        let changed = Source {
            read: &read,
            root: &root,
            calls: std::cell::Cell::new(0),
            change_second_pass: true,
        };
        assert!(
            Treemap::with_minimum_footprint(1, 1)
                .one_level()
                .layout_source_directory(
                    SourceDirectory {
                        directory: stage.context().directory.clone(),
                        reference_at: stage.context().reference_at,
                        source: &changed,
                        max_children: 600
                    },
                    request,
                    600,
                    &|| false,
                )
                .is_err()
        );
    }

    #[test]
    fn staged_tree_matches_nested_geometry_and_enforces_limits() {
        use crate::index::{Change, Index, Update};
        use std::{fs, ops::ControlFlow};
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        for directory in ["a", "b", "a/nested"] {
            fs::create_dir_all(root.join(directory)).unwrap();
            for i in 0..8 {
                fs::write(
                    root.join(directory).join(format!("file-{i}")),
                    vec![0; (i + 1) * 7],
                )
                .unwrap();
            }
        }
        let root = dunce::canonicalize(root).unwrap();
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let update = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        index.commit_revision(&[update]).unwrap();
        let snapshot = index.read().unwrap().snapshot(&root).unwrap().unwrap();
        let request = LayoutRequest {
            root: snapshot.root().id,
            metric: ByteMetric::Apparent,
            bounds: LayoutRect {
                left: 0.0,
                top: 0.0,
                right: 120.0,
                bottom: 60.0,
            },
        };
        let treemap = Treemap::with_minimum_footprint(2, 2);
        let expected = treemap.layout(&snapshot, request).unwrap();
        let actual = treemap
            .layout_staged_tree(
                temp.path(),
                index.read().unwrap(),
                root.clone(),
                request,
                StagedTreeLimits {
                    max_children: 100,
                    max_retained: 100,
                },
                &|| false,
            )
            .unwrap();
        let geometry = |layout: &Layout| {
            layout
                .tiles
                .iter()
                .map(|tile| {
                    (
                        tile.id,
                        tile.rect,
                        tile.weight,
                        tile.member_count,
                        tile.style,
                    )
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(geometry(&actual.layout), geometry(&expected));
        let streamed = treemap
            .layout_streamed_tree(
                index.read().unwrap(),
                root.clone(),
                request,
                StagedTreeLimits {
                    max_children: 100,
                    max_retained: 100,
                },
                &|| false,
            )
            .unwrap();
        assert_eq!(geometry(&streamed.layout), geometry(&actual.layout));
        assert_eq!(streamed.unknown_count, actual.unknown_count);
        struct IndexedSource<'a> {
            read: &'a crate::index::Read,
            root: &'a std::path::Path,
        }
        impl MapDirectorySource for IndexedSource<'_> {
            fn visit_children(
                &self,
                directory: &crate::index::IndexedEntry,
                cancel: &dyn Fn() -> bool,
                visit: &mut dyn FnMut(
                    crate::index::IndexedEntry,
                ) -> Result<(), crate::index::Error>,
            ) -> Result<(), crate::index::Error> {
                let mut after = None;
                loop {
                    if cancel() {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::Interrupted,
                            "cancelled",
                        )
                        .into());
                    }
                    let rows = self
                        .read
                        .children_after(self.root, directory.entry.id, after, 3)?;
                    let len = rows.len();
                    after = rows.last().map(|row| row.entry.id);
                    for row in rows {
                        visit(row)?;
                    }
                    if len < 3 {
                        return Ok(());
                    }
                }
            }
        }
        let read = index.read().unwrap();
        let root_entry = read.entry(&root, request.root).unwrap().unwrap();
        let source = IndexedSource {
            read: &read,
            root: &root,
        };
        let external = treemap
            .layout_source_tree(
                SourceDirectory {
                    directory: root_entry.clone(),
                    reference_at: read.root_reference(&root).unwrap().unwrap(),
                    source: &source,
                    max_children: 100,
                },
                request,
                100,
                &|| false,
            )
            .unwrap();
        assert_eq!(geometry(&external.layout), geometry(&actual.layout));
        assert_eq!(external.unknown_count, None);
        assert_eq!(
            external
                .entries
                .keys()
                .collect::<std::collections::HashSet<_>>(),
            actual
                .entries
                .keys()
                .collect::<std::collections::HashSet<_>>()
        );
        assert!(
            treemap
                .layout_source_tree(
                    SourceDirectory {
                        directory: root_entry,
                        reference_at: external.reference_at,
                        source: &source,
                        max_children: 1
                    },
                    request,
                    100,
                    &|| false,
                )
                .is_err()
        );
        let progress = crate::loading::LoadingTracker::new(crate::loading::LoadingKind::LocalIndex);
        treemap
            .layout_streamed_tree_reporting(
                index.read().unwrap(),
                root.clone(),
                request,
                StagedTreeLimits {
                    max_children: 100,
                    max_retained: 100,
                },
                &|| false,
                &progress,
            )
            .unwrap();
        let reported = crate::loading::LoadingSource::progress(&progress);
        assert_eq!(reported.completed, snapshot.root().descendants.files);
        assert_eq!(reported.total, Some(snapshot.root().descendants.files));
        assert!(
            treemap
                .layout_streamed_tree(
                    index.read().unwrap(),
                    root.clone(),
                    request,
                    StagedTreeLimits {
                        max_children: 1,
                        max_retained: 100
                    },
                    &|| false,
                )
                .is_err()
        );
        assert!(
            treemap
                .layout_streamed_tree(
                    index.read().unwrap(),
                    root.clone(),
                    request,
                    StagedTreeLimits {
                        max_children: 100,
                        max_retained: 100
                    },
                    &|| true,
                )
                .is_err()
        );
        let clip = super::super::CellRect {
            left: 0,
            top: 0,
            right: 80,
            bottom: 24,
        };
        let metrics = super::super::TerminalMetrics::default();
        let frame = super::super::TerminalFrame::quantize(
            &actual.layout,
            metrics,
            super::super::TerminalViewport::new(clip),
        );
        let output = super::super::TerminalText {
            glyphs: super::super::Glyphs::Ascii,
        }
        .render(&actual, &actual.layout, &frame, clip, ByteMetric::Apparent);
        assert!(!output.contains("Unknown apparent bytes:"));
        assert!(output.contains("file-"));
        let pinned = index.read().unwrap();
        let revision = pinned.watermark();
        let path = root.join("a/file-0");
        let (mut observation, _) = crate::scan::observe_file(&path).unwrap();
        observation.bytes.apparent = Bytes::Unknown;
        observation.observed_at = std::time::SystemTime::now() + std::time::Duration::from_secs(1);
        index
            .commit(&[Update::changes(
                root.clone(),
                revision,
                vec![Change::Put {
                    observation,
                    coverage: Coverage::Complete,
                }],
            )])
            .unwrap();
        assert_eq!(
            pinned
                .count_unknown_in_scope(&root, &root, ByteMetric::Apparent, &|| false)
                .unwrap(),
            Some(0)
        );
        let fresh = index.read().unwrap();
        assert_eq!(
            fresh
                .count_unknown_in_scope(&root, &root.join("a"), ByteMetric::Apparent, &|| false)
                .unwrap(),
            Some(1)
        );
        assert_eq!(
            fresh
                .count_unknown_in_scope(&root, &root.join("b"), ByteMetric::Apparent, &|| false)
                .unwrap(),
            Some(0)
        );
        assert!(
            matches!(fresh.count_unknown_in_scope(&root, &root, ByteMetric::Apparent, &|| true), Err(crate::index::Error::Scan(error)) if error.kind() == std::io::ErrorKind::Interrupted)
        );
        let checks = std::cell::Cell::new(0);
        let cancel_during_count = || {
            checks.set(checks.get() + 1);
            checks.get() == 4
        };
        assert!(
            matches!(fresh.count_unknown_in_scope(&root, &root, ByteMetric::Apparent, &cancel_during_count), Err(crate::index::Error::Scan(error)) if error.kind() == std::io::ErrorKind::Interrupted)
        );
        let refreshed = treemap
            .layout_staged_tree(
                temp.path(),
                fresh,
                root.clone(),
                request,
                StagedTreeLimits {
                    max_children: 100,
                    max_retained: 100,
                },
                &|| false,
            )
            .unwrap();
        assert_eq!(refreshed.unknown_count, Some(1));
        let frame = super::super::TerminalFrame::quantize(
            &refreshed.layout,
            metrics,
            super::super::TerminalViewport::new(clip),
        );
        let output = super::super::TerminalText {
            glyphs: super::super::Glyphs::Ascii,
        }
        .render(
            &refreshed,
            &refreshed.layout,
            &frame,
            clip,
            ByteMetric::Apparent,
        );
        assert!(output.contains("Unknown apparent bytes: 1 entry"));
        assert!(
            treemap
                .layout_staged_tree(
                    temp.path(),
                    index.read().unwrap(),
                    root.clone(),
                    request,
                    StagedTreeLimits {
                        max_children: 100,
                        max_retained: 1
                    },
                    &|| false,
                )
                .is_err()
        );
        assert!(
            treemap
                .layout_staged_tree(
                    temp.path(),
                    index.read().unwrap(),
                    root,
                    request,
                    StagedTreeLimits {
                        max_children: 100,
                        max_retained: 100
                    },
                    &|| true,
                )
                .is_err()
        );
    }

    #[test]
    fn streamed_group_summary_preserves_anchor_and_partial_overflow() {
        let mut group = GroupSummary::default();
        group.push(EntryId(7), Bytes::Known(u64::MAX));
        group.push(EntryId(2), Bytes::Unknown);
        group.push(EntryId(9), Bytes::Known(3));
        assert_eq!(group.anchor, Some(EntryId(7)));
        assert_eq!(group.count, 3);
        assert_eq!(group.area_weight, u128::from(u64::MAX) + 3);
        assert_eq!(group.weight.finish(), Bytes::Partial(u64::MAX));

        let mut unknown = GroupSummary::default();
        unknown.push(EntryId(3), Bytes::Unknown);
        assert_eq!(unknown.weight.finish(), Bytes::Unknown);
    }

    #[test]
    fn streamed_group_age_preserves_incomplete_and_birth_evidence() {
        let reference = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(100_000);
        let sizes = ByteSizes {
            apparent: Bytes::Known(1),
            allocated: Bytes::Known(1),
        };
        let mut entry = Entry {
            id: EntryId(1),
            parent: None,
            path: std::env::temp_dir().join("age-stream"),
            kind: EntryKind::File,
            object: None,
            observed_bytes: sizes,
            subtree_bytes: sizes,
            descendants: Counts::default(),
            observed_at: Some(reference),
            modified_at: None,
            created_at: Some(reference),
            coverage: Coverage::Complete,
            stale: false,
        };
        let mut modified = GroupAge::new(reference, AgeSource::Modification);
        modified.push(
            &entry,
            AgeSummary::for_entry(&entry, reference, AgeSource::Modification),
        );
        entry.modified_at = Some(reference + std::time::Duration::from_secs(1));
        entry.coverage = Coverage::Partial;
        modified.push(
            &entry,
            AgeSummary::for_entry(&entry, reference, AgeSource::Modification),
        );
        entry.modified_at = Some(reference);
        modified.push(
            &entry,
            AgeSummary::for_entry(&entry, reference, AgeSource::Modification),
        );
        let evidence = modified.finish();
        assert!(
            evidence.missing_timestamp && evidence.future_timestamp && evidence.incomplete_scan
        );
        assert_eq!(evidence.age.coverage, Coverage::Partial);

        entry.kind = EntryKind::Directory;
        entry.created_at = Some(reference - std::time::Duration::from_secs(10));
        let mut birth = GroupAge::new(reference, AgeSource::Birth);
        birth.push(
            &entry,
            AgeSummary::for_entry(&entry, reference, AgeSource::Birth),
        );
        assert_eq!(birth.finish().age.timestamp, entry.created_at);
    }

    #[test]
    fn indexed_age_does_not_force_unvisited_descendant_summaries() {
        let now = SystemTime::UNIX_EPOCH;
        let sizes = ByteSizes {
            apparent: Bytes::Known(1),
            allocated: Bytes::Known(1),
        };
        let root = std::env::temp_dir().join("zdirstat-age-test");
        let entry = |id, parent: Option<u64>, path, kind| Entry {
            id: EntryId(id),
            parent: parent.map(EntryId),
            path,
            kind,
            object: None,
            observed_bytes: sizes,
            subtree_bytes: sizes,
            descendants: Counts::default(),
            observed_at: Some(now),
            modified_at: Some(now),
            created_at: Some(now),
            coverage: Coverage::Complete,
            stale: false,
        };
        let snapshot = Snapshot::new(
            EntryId(1),
            [
                entry(1, None, root.clone(), EntryKind::Directory),
                entry(2, Some(1), root.join("child"), EntryKind::Directory),
                entry(3, Some(2), root.join("child/file"), EntryKind::File),
            ],
            SnapshotTimes {
                started_at: now,
                finished_at: now,
                reference_at: now,
            },
            ByteAttribution::OncePerObject,
            Vec::new(),
        )
        .unwrap()
        .with_indexed_ages([(
            EntryId(1),
            IndexedAge {
                modified: Some(now),
                created: Some(now),
            },
        )]);
        let mut tree = Tree::new(&snapshot, AgeSource::Modification);
        let _ = tree.age(EntryId(1), &[]);
        assert_eq!(tree.ages.len(), 1);
        let _ = tree.age(EntryId(2), &[]);
        assert_eq!(tree.ages.len(), 3);
    }
}
