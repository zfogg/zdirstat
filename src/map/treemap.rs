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

    pub(super) fn fits(self, rect: LayoutRect) -> bool {
        rect.width() >= self.min_width && rect.height() >= self.min_height
    }

    pub(super) fn recursive(self) -> bool {
        self.recursive
    }

    pub(super) fn age_source(self) -> AgeSource {
        self.age_source
    }
}

#[cfg(test)]
mod bounded_layout_tests {
    use super::*;
    use crate::snapshot::{ByteSizes, Counts};
    use std::time::UNIX_EPOCH;

    fn entry(id: u64, parent: Option<EntryId>, value: Bytes, kind: EntryKind) -> Entry {
        Entry {
            id: EntryId(id),
            parent,
            path: format!("root/{id}").into(),
            kind,
            object: None,
            observed_bytes: ByteSizes {
                apparent: value,
                allocated: value,
            },
            subtree_bytes: ByteSizes {
                apparent: value,
                allocated: value,
            },
            descendants: Counts::default(),
            observed_at: None,
            modified_at: None,
            created_at: None,
            coverage: Coverage::Complete,
            stale: false,
        }
    }

    #[test]
    fn bounded_partition_matches_existing_geometry_and_group_totals() {
        let parent = entry(1, None, Bytes::Known(1000), EntryKind::Directory);
        let entries: Vec<_> = (2..402)
            .map(|id| {
                let bytes = if id % 31 == 0 {
                    Bytes::Unknown
                } else if id % 23 == 0 {
                    Bytes::Partial(id % 53)
                } else {
                    Bytes::Known(id % 53)
                };
                entry(id, Some(parent.id), bytes, EntryKind::File)
            })
            .collect();
        let map = Treemap::with_minimum_footprint(4, 3);
        for rect in [
            LayoutRect {
                left: 0.0,
                top: 0.0,
                right: 20.0,
                bottom: 10.0,
            },
            LayoutRect {
                left: 0.0,
                top: 0.0,
                right: 40.0,
                bottom: 30.0,
            },
        ] {
            let baseline = map.partition(
                &parent,
                entries.iter().collect(),
                ByteMetric::Apparent,
                rect,
                1000,
            );
            let bounded = map
                .partition_bounded(
                    &parent,
                    entries.iter().cloned().map(|entry| {
                        let age =
                            AgeSummary::for_entry(&entry, UNIX_EPOCH, AgeSource::Modification);
                        super::super::bounded::Candidate { entry, age }
                    }),
                    ByteMetric::Apparent,
                    rect,
                    1000,
                    UNIX_EPOCH,
                )
                .unwrap();
            assert_eq!(bounded.len(), baseline.len());
            for (actual, (expected, expected_rect)) in bounded.iter().zip(baseline) {
                assert_eq!(actual.id, expected.id);
                assert_eq!(actual.weight, expected.weight);
                assert_eq!(actual.rect, expected_rect);
                assert_eq!(actual.group_count, expected.members.len() as u64);
            }
        }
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

impl<'a> Tree<'a> {
    fn new(
        snapshot: &'a Snapshot,
        roots: impl IntoIterator<Item = &'a Entry>,
        age_source: AgeSource,
    ) -> Self {
        let reference = snapshot.times().reference_at;
        let mut order: Vec<_> = roots.into_iter().collect();
        let mut index = 0;
        while let Some(entry) = order.get(index) {
            order.extend(snapshot.children(entry.id));
            index += 1;
        }
        let mut ages = HashMap::new();
        for entry in order.into_iter().rev() {
            let mut summary = AgeSummary::for_entry(entry, reference, age_source);
            if let Some(age) = snapshot.indexed_age(entry.id) {
                // The index stores timestamp extrema. A projected page has no
                // per-file completeness evidence or byte-by-age distribution.
                summary.mark_incomplete();
                summary.observe(
                    match age_source {
                        AgeSource::Modification => age.modified,
                        AgeSource::Birth => age.created,
                    },
                    reference,
                    age_source,
                );
            } else if entry.kind == EntryKind::Directory {
                for child in snapshot.children(entry.id) {
                    if age_source == AgeSource::Birth
                        || matches!(child.kind, EntryKind::File | EntryKind::Directory)
                    {
                        summary.include(ages[&child.id], age_source);
                    }
                    if age_source == AgeSource::Birth && child.kind == EntryKind::Directory {
                        summary.observe(child.created_at, reference, age_source);
                    }
                }
            }
            ages.insert(entry.id, summary);
        }
        Self {
            snapshot,
            ages,
            age_source,
        }
    }

    fn age(&self, id: EntryId, members: &[EntryId]) -> AgeEvidence {
        let summary = if members.is_empty() {
            self.ages[&id]
        } else {
            let mut summary = AgeSummary::default();
            for member in members {
                summary.include(self.ages[member], self.age_source);
                let entry = self.snapshot.entry(*member).unwrap();
                if self.age_source == AgeSource::Birth && entry.kind == EntryKind::Directory {
                    summary.observe(
                        entry.created_at,
                        self.snapshot.times().reference_at,
                        self.age_source,
                    );
                }
            }
            summary
        };
        summary.evidence(self.snapshot.times().reference_at, self.age_source)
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
            let tree = Tree::new(snapshot, [entry], age_source);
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
        let tree = Tree::new(snapshot, children.iter().copied(), age_source);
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
            TileId::Group(id) => {
                TileDetails::for_group_with_age(snapshot, id.parent, &self.members, age_source)
            }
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

fn sum_bytes(values: impl Iterator<Item = Bytes>) -> Bytes {
    let mut sum = 0u64;
    let mut complete = true;
    let mut measured = false;
    for value in values {
        let (total, overflow) = sum.overflowing_add(amount(value));
        sum = if overflow { u64::MAX } else { total };
        complete &= !overflow && matches!(value, Bytes::Known(_));
        measured |= value != Bytes::Unknown;
    }
    if complete {
        Bytes::Known(sum)
    } else if measured {
        Bytes::Partial(sum)
    } else {
        Bytes::Unknown
    }
}

/// A weighted slice of the parent. A missing ID represents the directory's
/// own attributed bytes, which retain the parent's paint and hit ID.
struct Part {
    id: Option<TileId>,
    weight: Bytes,
    area_weight: u128,
    members: Vec<EntryId>,
}

/// A layout part whose grouped members stay in the index instead of being
/// copied into a vector. The output adapter uses count for its Other label.
#[allow(dead_code, reason = "Indexed output is being connected to this layout")]
pub(super) struct BoundedPart {
    pub id: Option<TileId>,
    pub weight: Bytes,
    pub area_weight: u128,
    pub rect: LayoutRect,
    pub age: AgeSummary,
    pub group_count: u64,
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
                }
            })
            .collect();
        let rest = &self.entries[standalone..];
        let area_weight = rest
            .iter()
            .map(|entry| u128::from(amount(entry.subtree_bytes.get(self.metric))))
            .sum();
        if area_weight > 0 {
            parts.push(Part {
                id: Some(if rest.len() == 1 {
                    TileId::Entry(rest[0].id)
                } else {
                    TileId::Group(GroupId {
                        parent: self.parent,
                        anchor: rest[0].id,
                    })
                }),
                weight: sum_bytes(
                    rest.iter()
                        .map(|entry| entry.subtree_bytes.get(self.metric)),
                ),
                area_weight,
                members: if rest.len() == 1 {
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
            });
        }
        parts
    }
}

impl Treemap {
    /// Partition an indexed directory while retaining only siblings that
    /// could occupy a standalone footprint in this output rectangle.
    #[allow(dead_code, reason = "Indexed output is being connected to this layout")]
    pub(super) fn partition_bounded(
        self,
        parent: &Entry,
        entries: impl IntoIterator<Item = super::bounded::Candidate>,
        metric: ByteMetric,
        rect: LayoutRect,
        parent_weight: u64,
        reference: std::time::SystemTime,
    ) -> std::io::Result<Vec<BoundedPart>> {
        let mut siblings = self.bounded_siblings(metric, rect, reference)?;
        for entry in entries {
            siblings.push(entry)?;
        }
        self.partition_collected(parent, siblings, metric, rect, parent_weight)
    }

    pub(super) fn bounded_siblings(
        self,
        metric: ByteMetric,
        rect: LayoutRect,
        reference: std::time::SystemTime,
    ) -> std::io::Result<super::bounded::BoundedSiblings> {
        let min_area = self.min_width * self.min_height;
        let canvas_area = rect.width() * rect.height();
        if rect.width() < 0.0
            || rect.height() < 0.0
            || !min_area.is_finite()
            || min_area <= 0.0
            || !canvas_area.is_finite()
            || canvas_area < 0.0
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "invalid bounded map geometry",
            ));
        }
        // Include one extra candidate to avoid excluding a boundary tile due
        // to floating-point rounding. BTreeMap grows only as entries arrive.
        let capacity = ((canvas_area / min_area).ceil() as usize)
            .saturating_add(1)
            .max(1)
            .min(self.limit);
        super::bounded::BoundedSiblings::new(capacity, metric, self.age_source, reference)
    }

    pub(super) fn partition_collected(
        self,
        parent: &Entry,
        siblings: super::bounded::BoundedSiblings,
        metric: ByteMetric,
        rect: LayoutRect,
        parent_weight: u64,
    ) -> std::io::Result<Vec<BoundedPart>> {
        let min_area = self.min_width * self.min_height;
        let canvas_area = rect.width() * rect.height();
        let all = siblings.remainder(0)?;
        if all.area == 0 {
            return Ok(Vec::new());
        }
        let overhead = parent_weight.saturating_sub(all.area.try_into().unwrap_or(u64::MAX));
        let total = all
            .area
            .checked_add(u128::from(overhead))
            .ok_or_else(|| std::io::Error::other("map area weight overflow"))?;
        let top: Vec<_> = siblings.top().collect();
        let mut standalone = top
            .iter()
            .take_while(|item| {
                let weight = amount(item.entry.subtree_bytes.get(metric));
                weight > 0 && weight as f64 / total as f64 * canvas_area >= min_area
            })
            .count()
            .clamp(1, top.len());
        loop {
            let mut parts: Vec<_> = top[..standalone]
                .iter()
                .map(|item| {
                    let weight = item.entry.subtree_bytes.get(metric);
                    (
                        Part {
                            id: Some(TileId::Entry(item.entry.id)),
                            weight,
                            area_weight: u128::from(amount(weight)),
                            members: Vec::new(),
                        },
                        item.age,
                        0,
                    )
                })
                .collect();
            let rest = siblings.remainder(standalone)?;
            if rest.area > 0 {
                let anchor = rest.first.expect("nonempty remainder").1;
                let id = if rest.count == 1 {
                    TileId::Entry(anchor)
                } else {
                    TileId::Group(GroupId {
                        parent: parent.id,
                        anchor,
                    })
                };
                let age = if rest.count == 1 {
                    rest.first_age.expect("single remainder age")
                } else {
                    rest.age
                };
                parts.push((
                    Part {
                        id: Some(id),
                        weight: rest.weight(),
                        area_weight: rest.area,
                        members: Vec::new(),
                    },
                    age,
                    if rest.count == 1 { 0 } else { rest.count },
                ));
            }
            if overhead > 0 {
                parts.push((
                    Part {
                        id: None,
                        weight: Bytes::Known(overhead),
                        area_weight: overhead.into(),
                        members: Vec::new(),
                    },
                    AgeSummary::default(),
                    0,
                ));
            }
            parts.sort_by_key(|(part, _, _)| std::cmp::Reverse(part.area_weight));
            let geometry: Vec<_> = parts
                .iter()
                .map(|(part, _, _)| Part {
                    id: part.id,
                    weight: part.weight,
                    area_weight: part.area_weight,
                    members: Vec::new(),
                })
                .collect();
            let rectangles = pack(&geometry, rect, total);
            let failed = parts
                .iter()
                .zip(&rectangles)
                .find_map(|((part, _, _), rect)| {
                    let Some(TileId::Entry(id)) = part.id else {
                        return None;
                    };
                    if self.fits(*rect) {
                        return None;
                    }
                    top[..standalone]
                        .iter()
                        .position(|item| item.entry.id == id)
                        .filter(|index| *index > 0)
                });
            match failed {
                Some(index) => standalone = index,
                None => {
                    return Ok(parts
                        .into_iter()
                        .zip(rectangles)
                        .map(|((part, age, group_count), rect)| BoundedPart {
                            id: part.id,
                            weight: part.weight,
                            area_weight: part.area_weight,
                            rect,
                            age,
                            group_count,
                        })
                        .collect());
                }
            }
        }
    }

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

impl Treemap {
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
            group_counts: Default::default(),
            unknown_count: None,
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
        let tree = Tree::new(snapshot, [root], self.age_source);
        let mut pending = vec![Tile {
            id: TileId::Entry(root.id),
            rect: bounds,
            weight,
            age: tree.age(root.id, &[]).age,
            style: StyleRole::SiblingGroup(root.id),
            members: Vec::new(),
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
