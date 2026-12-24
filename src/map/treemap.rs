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

    pub(super) fn with_physical_footprint(min_width: f64, min_height: f64) -> Self {
        Self {
            min_width,
            min_height,
            ..Self::default()
        }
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
}

impl Treemap {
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
        let parent = &stage.context().directory.entry;
        if parent.id != request.root {
            return Err(Error::Invalid("staged treemap root differs from request"));
        }
        let metric = effective_metric(parent, request.metric);
        if metric != stage.metric() {
            return Err(Error::Invalid(
                "staged treemap metric differs from effective metric",
            ));
        }
        let totals = stage
            .totals()
            .ok_or(Error::Invalid("treemap stage is incomplete"))?;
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
            });
        }
        let min_area = self.min_width * self.min_height;
        if min_area <= 0.0 || max_retained == 0 {
            return Err(Error::Invalid(
                "staged treemap requires a positive footprint and retention limit",
            ));
        }
        let reference = stage.context().reference_at;
        layout.tiles.push(Tile {
            id: TileId::Entry(parent.id),
            weight: parent.subtree_bytes.get(metric),
            age: indexed_age_summary(&stage.context().directory, reference, self.age_source)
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
            });
        }
        let overhead = parent_weight.saturating_sub(totals.weight.try_into().unwrap_or(u64::MAX));
        let total = totals.weight + u128::from(overhead);
        let canvas_area = bounds.width() * bounds.height();
        let mut visible = Vec::<(crate::index::IndexedEntry, AgeSummary)>::new();
        let mut remainder = GroupSummary::default();
        let mut remainder_age = GroupAge::new(reference, self.age_source);
        let mut first_remainder = None;
        let mut after = None;
        loop {
            let page = stage.page(after, 512, cancel)?;
            for entry in page.entries {
                let weight = entry.entry.subtree_bytes.get(metric);
                let age = indexed_age_summary(&entry, reference, self.age_source);
                let qualifies = amount(weight) > 0
                    && amount(weight) as f64 / total as f64 * canvas_area >= min_area;
                if visible.is_empty() || (qualifies && visible.len() < self.limit) {
                    if visible.len() == max_retained {
                        return Err(Error::Invalid("staged treemap retention limit exceeded"));
                    }
                    visible.push((entry, age));
                } else {
                    remainder.push(entry.entry.id, weight);
                    remainder_age.push(&entry.entry, age);
                    if remainder.count == 1 {
                        first_remainder = Some(entry);
                    } else {
                        first_remainder = None;
                    }
                }
            }
            after = page.next;
            if after.is_none() {
                break;
            }
        }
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
        Ok(PagedDirectoryLayout { layout, entries })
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
        let mut stage =
            TreemapStage::new(temp.path(), read, root, root_id, ByteMetric::Apparent, 600).unwrap();
        while !stage.build_step(&|| false).unwrap() {}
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
