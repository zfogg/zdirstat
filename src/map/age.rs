use std::time::{Duration, SystemTime};

use super::{AgeBand, TileAge, treemap::amount};
use crate::snapshot::{ByteMetric, Bytes, Coverage, Entry, EntryId, EntryKind, Snapshot};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AgeSource {
    #[default]
    Modification,
    Birth,
}

impl AgeSource {
    pub(crate) fn short_label(self) -> &'static str {
        match self {
            Self::Modification => "Mtime",
            Self::Birth => "Birth",
        }
    }

    pub(crate) fn subtree_label(self) -> &'static str {
        match self {
            Self::Modification => "Newest indexed file modification",
            Self::Birth => "Earliest known descendant creation",
        }
    }
}

impl AgeBand {
    fn at(timestamp: Option<SystemTime>, reference: SystemTime) -> Self {
        match timestamp.and_then(|time| reference.duration_since(time).ok()) {
            Some(age) if age < Duration::from_secs(86_400) => Self::Recent,
            Some(age) if age <= Duration::from_secs(30 * 86_400) => Self::Middle,
            Some(_) => Self::Old,
            None => Self::Unknown,
        }
    }
}

/// Evidence behind a tile's age in the selected overlay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgeEvidence {
    pub age: TileAge,
    pub missing_timestamp: bool,
    pub future_timestamp: bool,
    pub incomplete_scan: bool,
}

#[derive(Debug, Clone, Copy, Default, serde::Serialize, serde::Deserialize)]
pub(super) struct AgeSummary {
    #[serde(with = "crate::api::codec::optional_time")]
    timestamp: Option<SystemTime>,
    missing: bool,
    future: bool,
    incomplete: bool,
}

impl AgeSummary {
    pub(super) fn for_entry(entry: &Entry, reference: SystemTime, source: AgeSource) -> Self {
        let mut summary = Self {
            incomplete: entry.coverage != Coverage::Complete || entry.stale,
            ..Self::default()
        };
        if entry.kind != EntryKind::Directory {
            let timestamp = match source {
                AgeSource::Modification => entry.modified_at,
                AgeSource::Birth => entry.created_at,
            };
            summary.observe(timestamp, reference, source);
        }
        summary
    }

    pub(super) fn observe(
        &mut self,
        timestamp: Option<SystemTime>,
        reference: SystemTime,
        source: AgeSource,
    ) {
        match timestamp {
            Some(time) if time <= reference => self.include_timestamp(time, source),
            Some(_) => self.future = true,
            None => self.missing = true,
        }
    }

    pub(super) fn mark_incomplete(&mut self) {
        self.incomplete = true;
    }

    fn include_timestamp(&mut self, time: SystemTime, source: AgeSource) {
        self.timestamp = Some(self.timestamp.map_or(time, |current| match source {
            AgeSource::Modification => current.max(time),
            AgeSource::Birth => current.min(time),
        }));
    }

    pub(super) fn include(&mut self, other: Self, source: AgeSource) {
        if let Some(time) = other.timestamp {
            self.include_timestamp(time, source);
        }
        self.missing |= other.missing;
        self.future |= other.future;
        self.incomplete |= other.incomplete;
    }

    pub(super) fn evidence(self, reference: SystemTime, source: AgeSource) -> AgeEvidence {
        let coverage = match self.timestamp {
            None => Coverage::Unobserved,
            Some(_) if self.missing || self.future || self.incomplete => Coverage::Partial,
            Some(_) => Coverage::Complete,
        };
        AgeEvidence {
            age: TileAge {
                band: AgeBand::at(self.timestamp, reference),
                source,
                timestamp: self.timestamp,
                coverage,
            },
            missing_timestamp: self.missing,
            future_timestamp: self.future,
            incomplete_scan: self.incomplete,
        }
    }
}

/// Measurable bytes in a directory in the effective area metric. File buckets
/// use the bytes charged to each path by the snapshot, including zero for an
/// uncharged hard-link alias. Bytes beyond the observed total are unmeasured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModificationBytes {
    pub metric: ByteMetric,
    pub total: Bytes,
    pub coverage: Coverage,
    pub recent: u64,
    pub middle: u64,
    pub old: u64,
    pub unknown_mtime: u64,
    /// Measured map bytes outside file buckets, including directory overhead.
    pub other: u64,
    pub files_with_incomplete_sizes: usize,
    /// Saturated or inconsistent file totals cannot be divided against the area.
    pub unattributed: u64,
}

impl ModificationBytes {
    pub fn for_directory(snapshot: &Snapshot, id: EntryId, metric: ByteMetric) -> Option<Self> {
        let dir = snapshot.entry(id)?;
        if dir.kind != EntryKind::Directory || snapshot.indexed_age(id).is_some() {
            return None;
        }
        let total = dir.subtree_bytes.get(metric);
        let reference = snapshot.times().reference_at;
        let mut recent = 0u128;
        let mut middle = 0u128;
        let mut old = 0u128;
        let mut unknown = 0u128;
        let mut partial_scan = false;
        let mut files_with_incomplete_sizes = 0;
        let mut pending = vec![dir];
        while let Some(entry) = pending.pop() {
            partial_scan |= entry.coverage != Coverage::Complete || entry.stale;
            match entry.kind {
                EntryKind::Directory => pending.extend(snapshot.children(entry.id)),
                EntryKind::File => {
                    let size = entry.subtree_bytes.get(metric);
                    files_with_incomplete_sizes += usize::from(!matches!(size, Bytes::Known(_)));
                    let bucket = match AgeBand::at(entry.modified_at, reference) {
                        AgeBand::Recent => &mut recent,
                        AgeBand::Middle => &mut middle,
                        AgeBand::Old => &mut old,
                        AgeBand::Unknown => &mut unknown,
                    };
                    *bucket += u128::from(amount(size));
                }
                _ => {}
            }
        }
        let measured = amount(total);
        let file_bytes = recent + middle + old + unknown;
        let reconciles = file_bytes <= u128::from(measured);
        let coverage = match total {
            Bytes::Unknown => Coverage::Unobserved,
            Bytes::Partial(_) => Coverage::Partial,
            Bytes::Known(_) if partial_scan || files_with_incomplete_sizes > 0 || !reconciles => {
                Coverage::Partial
            }
            Bytes::Known(_) => Coverage::Complete,
        };
        // A saturated directory total can be smaller than its file subtotals.
        // Keep its measured area visible without assigning incorrect bucket sizes.
        let (recent, middle, old, unknown_mtime, other, unattributed) = if reconciles {
            (
                recent as u64,
                middle as u64,
                old as u64,
                unknown as u64,
                measured - file_bytes as u64,
                0,
            )
        } else {
            (0, 0, 0, 0, 0, measured)
        };
        Some(Self {
            metric,
            total,
            coverage,
            recent,
            middle,
            old,
            unknown_mtime,
            other,
            files_with_incomplete_sizes,
            unattributed,
        })
    }
}
