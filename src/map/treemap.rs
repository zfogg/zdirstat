use std::{
    collections::HashMap,
    error::Error,
    fmt,
    time::{Duration, SystemTime},
};

use super::{
    AgeBand, GroupId, Layout, LayoutRect, LayoutRequest, MapLayout, StyleRole, Tile, TileAge,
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

/// Weighted binary partitioning along the longer physical axis.
#[derive(Debug, Clone, Copy)]
pub struct Treemap {
    min_width: f64,
    min_height: f64,
}

impl Default for Treemap {
    fn default() -> Self {
        Self {
            min_width: 1.0,
            min_height: 1.0,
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
        }
    }

    pub(super) fn with_physical_footprint(min_width: f64, min_height: f64) -> Self {
        Self {
            min_width,
            min_height,
        }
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

/// Explain the evidence behind a tile age. Directory mtimes remain on their entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgeEvidence {
    /// When a usable maximum exists alongside missing evidence, coverage is partial.
    pub age: TileAge,
    /// An eligible entry has no recorded mtime.
    pub missing_timestamp: bool,
    /// An eligible entry has an mtime later than the snapshot reference.
    pub future_timestamp: bool,
    /// The scanner reported incomplete coverage for at least one contributing entry.
    pub incomplete_scan: bool,
}

#[derive(Debug, Clone, Copy, Default)]
struct AgeSummary {
    newest: Option<SystemTime>,
    missing: bool,
    future: bool,
    incomplete: bool,
}

impl AgeSummary {
    fn for_entry(entry: &Entry, reference: SystemTime) -> Self {
        let mut summary = Self {
            incomplete: entry.coverage != Coverage::Complete,
            ..Self::default()
        };
        if entry.kind != EntryKind::Directory {
            match entry.modified_at {
                Some(time) if time <= reference => summary.newest = Some(time),
                Some(_) => summary.future = true,
                None => summary.missing = true,
            }
        }
        summary
    }

    fn include(&mut self, other: Self) {
        self.newest = self.newest.max(other.newest);
        self.missing |= other.missing;
        self.future |= other.future;
        self.incomplete |= other.incomplete;
    }

    fn evidence(self, reference: SystemTime) -> AgeEvidence {
        let band = match self
            .newest
            .and_then(|time| reference.duration_since(time).ok())
        {
            Some(elapsed) if elapsed < Duration::from_secs(86_400) => AgeBand::Recent,
            Some(elapsed) if elapsed <= Duration::from_secs(30 * 86_400) => AgeBand::Middle,
            Some(_) => AgeBand::Old,
            None => AgeBand::Unknown,
        };
        let coverage = match self.newest {
            None => Coverage::Unobserved,
            Some(_) if self.missing || self.future || self.incomplete => Coverage::Partial,
            Some(_) => Coverage::Complete,
        };
        AgeEvidence {
            age: TileAge {
                band,
                modified_at: self.newest,
                coverage,
            },
            missing_timestamp: self.missing,
            future_timestamp: self.future,
            incomplete_scan: self.incomplete,
        }
    }
}

struct Tree<'a> {
    snapshot: &'a Snapshot,
    children: HashMap<EntryId, Vec<&'a Entry>>,
    ages: HashMap<EntryId, AgeSummary>,
}

impl<'a> Tree<'a> {
    fn new(snapshot: &'a Snapshot, root: &'a Entry) -> Self {
        let reference = snapshot.times().reference_at;
        let mut children = HashMap::<_, Vec<_>>::new();
        for entry in snapshot.entries() {
            if let Some(parent) = entry.parent {
                children.entry(parent).or_default().push(entry);
            }
        }
        let mut order = vec![root];
        let mut index = 0;
        while let Some(entry) = order.get(index) {
            order.extend(children.get(&entry.id).into_iter().flatten().copied());
            index += 1;
        }
        let mut ages = HashMap::new();
        for entry in order.into_iter().rev() {
            let mut summary = AgeSummary::for_entry(entry, reference);
            if entry.kind == EntryKind::Directory {
                for child in children.get(&entry.id).into_iter().flatten() {
                    if matches!(child.kind, EntryKind::File | EntryKind::Directory) {
                        summary.include(ages[&child.id]);
                    }
                }
            }
            ages.insert(entry.id, summary);
        }
        Self {
            snapshot,
            children,
            ages,
        }
    }

    fn age(&self, id: EntryId, members: &[EntryId]) -> AgeEvidence {
        let summary = if members.is_empty() {
            self.ages[&id]
        } else {
            let mut summary = AgeSummary::default();
            for member in members {
                summary.include(self.ages[member]);
            }
            summary
        };
        summary.evidence(self.snapshot.times().reference_at)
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
        let entry = snapshot.entry(id)?;
        let (age, children) = if entry.kind == EntryKind::Directory {
            let tree = Tree::new(snapshot, entry);
            (
                tree.age(id, &[]),
                tree.children.get(&id).cloned().unwrap_or_default(),
            )
        } else {
            let reference = snapshot.times().reference_at;
            (
                AgeSummary::for_entry(entry, reference).evidence(reference),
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
}

impl Tile {
    pub fn details<'a>(&self, snapshot: &'a Snapshot) -> Option<TileDetails<'a>> {
        match self.id {
            TileId::Entry(id) => TileDetails::for_entry(snapshot, id),
            TileId::Group(id) => {
                let tree = Tree::new(snapshot, snapshot.entry(id.parent)?);
                let children = self
                    .members
                    .iter()
                    .map(|id| snapshot.entry(*id))
                    .collect::<Option<Vec<_>>>()?;
                if children.iter().any(|entry| entry.parent != Some(id.parent)) {
                    return None;
                }
                let attributed = ByteSizes {
                    apparent: sum_bytes(children.iter().map(|entry| entry.subtree_bytes.apparent)),
                    allocated: sum_bytes(
                        children.iter().map(|entry| entry.subtree_bytes.allocated),
                    ),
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
                    age: tree.age(id.parent, &self.members),
                    children,
                })
            }
        }
    }
}

fn amount(bytes: Bytes) -> u64 {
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

fn split(parts: &[Part], rect: LayoutRect, total: u128, output: &mut Vec<LayoutRect>) {
    if parts.len() == 1 {
        output.push(rect);
        return;
    }
    let mut left = parts[0].area_weight;
    let mut at = 1;
    for part in &parts[1..parts.len() - 1] {
        let next = left + part.area_weight;
        if next.abs_diff(total - next) >= left.abs_diff(total - left) {
            break;
        }
        at += 1;
        left = next;
    }
    let fraction = left as f64 / total as f64;
    let mut first = rect;
    let mut second = rect;
    if rect.width() >= rect.height() {
        first.right = rect.left + rect.width() * fraction;
        second.left = first.right;
    } else {
        first.bottom = rect.top + rect.height() * fraction;
        second.top = first.bottom;
    }
    split(&parts[..at], first, left, output);
    split(&parts[at..], second, total - left, output);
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
                id: Some(TileId::Group(GroupId {
                    parent: self.parent,
                    anchor: rest[0].id,
                })),
                weight: sum_bytes(
                    rest.iter()
                        .map(|entry| entry.subtree_bytes.get(self.metric)),
                ),
                area_weight,
                members: rest.iter().map(|entry| entry.id).collect(),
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
    fn partition(
        self,
        parent: &Entry,
        tree: &Tree<'_>,
        metric: ByteMetric,
        rect: LayoutRect,
    ) -> Vec<(Part, LayoutRect)> {
        let mut entries = tree.children.get(&parent.id).cloned().unwrap_or_default();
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
        let parent_weight = amount(parent.subtree_bytes.get(metric));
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
            .max(1);
        let siblings = Siblings {
            parent: parent.id,
            entries,
            metric,
            overhead,
        };
        loop {
            let parts = siblings.parts(standalone);
            let mut rectangles = Vec::with_capacity(parts.len());
            split(&parts, rect, total, &mut rectangles);
            let failed = rectangles[..standalone]
                .iter()
                .enumerate()
                .skip(1)
                .find(|(_, rect)| !self.fits(**rect));
            match failed {
                Some((index, _)) => standalone = index,
                None => return parts.into_iter().zip(rectangles).collect(),
            }
        }
    }
}

impl MapLayout for Treemap {
    type Error = LayoutError;

    fn layout(&self, snapshot: &Snapshot, request: LayoutRequest) -> Result<Layout, LayoutError> {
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
        let metric = if request.metric == ByteMetric::Allocated
            && root.subtree_bytes.allocated == Bytes::Unknown
            && root.subtree_bytes.apparent != Bytes::Unknown
        {
            ByteMetric::Apparent
        } else {
            request.metric
        };
        let mut layout = Layout {
            root: root.id,
            metric,
            bounds,
            tiles: Vec::new(),
        };
        let weight = root.subtree_bytes.get(metric);
        if bounds.width() == 0.0 || bounds.height() == 0.0 || amount(weight) == 0 {
            return Ok(layout);
        }
        let tree = Tree::new(snapshot, root);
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
                && self.fits(tile.rect)
            {
                let parts = self.partition(snapshot.entry(id).unwrap(), &tree, metric, tile.rect);
                // An unbranched nested directory remains a single tile at this scale.
                if id == root.id || parts.len() > 1 {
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
