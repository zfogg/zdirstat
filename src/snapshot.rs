//! Read-only observations shared by local scan producers and consumers.

use std::{
    collections::BTreeMap,
    fmt,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use time::{OffsetDateTime, format_description::well_known::Rfc3339};

pub(crate) const ARCHIVE_METRIC_LABEL: &str = "Archive uncompressed bytes";

/// Identifies a path entry. A producer should retain IDs for unchanged paths across revisions.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct EntryId(pub u64);

/// Native filesystem identity, scoped to a volume. Hard-linked paths can share this ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct ObjectId {
    pub volume: u64,
    #[serde(with = "crate::api::codec::object_id")]
    pub file: u128,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum EntryKind {
    File,
    Directory,
    Symlink,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ByteMetric {
    Apparent,
    Allocated,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ByteAttribution {
    /// Attribute an object's bytes to each observed path.
    PerPath,
    /// Attribute a shared object's bytes once within the snapshot.
    OncePerObject,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Bytes {
    Known(u64),
    /// The sum of available contributions to an incomplete total.
    Partial(u64),
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ByteSizes {
    pub apparent: Bytes,
    pub allocated: Bytes,
}

impl ByteSizes {
    pub fn get(self, metric: ByteMetric) -> Bytes {
        match metric {
            ByteMetric::Apparent => self.apparent,
            ByteMetric::Allocated => self.allocated,
        }
    }
}

/// Observed descendant path counts, excluding the entry itself.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Counts {
    pub files: u64,
    pub directories: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Coverage {
    Complete,
    Partial,
    Unobserved,
}

impl Coverage {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::Partial => "partial",
            Self::Unobserved => "unobserved",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SnapshotTimes {
    #[serde(with = "crate::api::codec::time")]
    pub started_at: SystemTime,
    #[serde(with = "crate::api::codec::time")]
    pub finished_at: SystemTime,
    /// Fixed reference for age calculations across all consumers.
    #[serde(with = "crate::api::codec::time")]
    pub reference_at: SystemTime,
}

impl SnapshotTimes {
    /// The age reference in UTC for terminal legends and image metadata.
    pub fn format_reference_utc(self) -> String {
        let nanos = match self.reference_at.duration_since(UNIX_EPOCH) {
            Ok(duration) => duration.as_nanos() as i128,
            Err(error) => -(error.duration().as_nanos() as i128),
        };
        OffsetDateTime::from_unix_timestamp_nanos(nanos)
            .ok()
            .and_then(|time| time.format(&Rfc3339).ok())
            .unwrap_or_else(|| format!("{nanos} ns since Unix epoch"))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Entry {
    pub id: EntryId,
    pub parent: Option<EntryId>,
    #[serde(with = "crate::api::codec::path")]
    pub path: PathBuf,
    pub kind: EntryKind,
    pub object: Option<ObjectId>,
    /// Direct filesystem sizes before hard-link attribution.
    pub observed_bytes: ByteSizes,
    /// The entry and its observed descendants under the snapshot's attribution policy.
    /// For a leaf this is the amount attributed to the path.
    pub subtree_bytes: ByteSizes,
    pub descendants: Counts,
    #[serde(with = "crate::api::codec::optional_time")]
    pub observed_at: Option<SystemTime>,
    #[serde(with = "crate::api::codec::optional_time")]
    pub modified_at: Option<SystemTime>,
    #[serde(with = "crate::api::codec::optional_time")]
    pub created_at: Option<SystemTime>,
    pub coverage: Coverage,
    /// Retained from an earlier observation after a failed or skipped refresh.
    pub stale: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ScanIssue {
    /// Can refer to a path that could not be added to the snapshot.
    #[serde(with = "crate::api::codec::path")]
    pub path: PathBuf,
    #[serde(with = "crate::api::codec::issue_kind")]
    pub kind: std::io::ErrorKind,
    pub message: String,
}

pub(crate) const ROOT_IDENTITY_UNVERIFIED_ISSUE: &str =
    "root identity changed; a complete scan is required";
pub(crate) const ANCESTOR_SCAN_ISSUE: &str =
    "an ancestor has incomplete scan evidence; this subtree may be stale";
pub(crate) const RETAINED_REFRESH_ISSUE: &str =
    "refresh in progress; retained observations may be stale";

pub(crate) fn project_ancestor_issue(issue: &ScanIssue, scope: &Path) -> ScanIssue {
    ScanIssue {
        path: scope.to_owned(),
        kind: std::io::ErrorKind::Other,
        message: match issue.message.as_str() {
            ROOT_IDENTITY_UNVERIFIED_ISSUE => ROOT_IDENTITY_UNVERIFIED_ISSUE,
            RETAINED_REFRESH_ISSUE => RETAINED_REFRESH_ISSUE,
            _ => ANCESTOR_SCAN_ISSUE,
        }
        .into(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InvalidSnapshot {
    MissingRoot(EntryId),
    DuplicateId(EntryId),
    DuplicatePath(PathBuf),
    InvalidParent(EntryId),
}

impl fmt::Display for InvalidSnapshot {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingRoot(id) => write!(formatter, "missing snapshot root {id:?}"),
            Self::DuplicateId(id) => write!(formatter, "duplicate snapshot entry {id:?}"),
            Self::DuplicatePath(path) => write!(formatter, "duplicate snapshot path {path:?}"),
            Self::InvalidParent(id) => {
                write!(formatter, "invalid parent for snapshot entry {id:?}")
            }
        }
    }
}

impl std::error::Error for InvalidSnapshot {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    root: EntryId,
    entries: Vec<Entry>,
    children: Vec<Vec<usize>>,
    times: SnapshotTimes,
    attribution: ByteAttribution,
    issues: Vec<ScanIssue>,
    archive: Option<ArchiveInfo>,
    indexed_ages: BTreeMap<EntryId, IndexedAge>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct IndexedAge {
    pub modified: Option<SystemTime>,
    pub created: Option<SystemTime>,
}

/// The native file that contains an otherwise archive-local tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveInfo {
    pub(crate) container: PathBuf,
    pub(crate) container_bytes: u64,
    pub(crate) compressed_bytes: BTreeMap<EntryId, u64>,
}

impl ArchiveInfo {
    pub fn container(&self) -> &Path {
        &self.container
    }

    /// Logical length of the container file.
    pub fn container_bytes(&self) -> u64 {
        self.container_bytes
    }

    /// ZIP member's recorded packed length. No per-member measure exists for gzip TAR.
    pub fn compressed_bytes(&self, id: EntryId) -> Option<u64> {
        self.compressed_bytes.get(&id).copied()
    }
}

impl Snapshot {
    /// Freeze a tree whose entry paths are all in the same namespace.
    /// Totals, timestamps and coverage are supplied by the producer.
    pub fn new(
        root: EntryId,
        entries: impl IntoIterator<Item = Entry>,
        times: SnapshotTimes,
        attribution: ByteAttribution,
        issues: Vec<ScanIssue>,
    ) -> Result<Self, InvalidSnapshot> {
        let mut ordered: Vec<_> = entries.into_iter().collect();
        ordered.sort_unstable_by_key(|entry| entry.id);
        if let Some(duplicate) = ordered.windows(2).find(|pair| pair[0].id == pair[1].id) {
            return Err(InvalidSnapshot::DuplicateId(duplicate[0].id));
        }
        let index_of_id = |id: EntryId| -> Option<usize> {
            if let Some(candidate) = id.0.checked_sub(1).and_then(|v| usize::try_from(v).ok())
                && let Some(entry) = ordered.get(candidate)
                && entry.id == id
            {
                return Some(candidate);
            }
            ordered.binary_search_by_key(&id, |entry| entry.id).ok()
        };
        if index_of_id(root).is_none() {
            return Err(InvalidSnapshot::MissingRoot(root));
        }

        let mut children = vec![Vec::new(); ordered.len()];
        let mut root_count = 0usize;
        for (child_idx, entry) in ordered.iter().enumerate() {
            if entry.id == root {
                if entry.parent.is_some() {
                    return Err(InvalidSnapshot::InvalidParent(entry.id));
                }
                root_count += 1;
                if root_count > 1 {
                    return Err(InvalidSnapshot::DuplicatePath(entry.path.clone()));
                }
            } else {
                let Some(parent_id) = entry.parent else {
                    return Err(InvalidSnapshot::InvalidParent(entry.id));
                };
                let Some(parent_idx) = index_of_id(parent_id) else {
                    return Err(InvalidSnapshot::InvalidParent(entry.id));
                };
                let parent = &ordered[parent_idx];
                if parent.kind != EntryKind::Directory
                    || entry.path.parent() != Some(parent.path.as_path())
                {
                    return Err(InvalidSnapshot::InvalidParent(entry.id));
                }
                if entry.path == ordered[index_of_id(root).unwrap()].path {
                    return Err(InvalidSnapshot::DuplicatePath(entry.path.clone()));
                }
                children[parent_idx].push(child_idx);
            }
        }
        for siblings in &children {
            if siblings.len() <= 1 {
                continue;
            }
            if siblings.len() <= 16 {
                for (i, &a) in siblings.iter().enumerate() {
                    for &b in &siblings[i + 1..] {
                        if ordered[a].path == ordered[b].path {
                            return Err(InvalidSnapshot::DuplicatePath(ordered[b].path.clone()));
                        }
                    }
                }
            } else {
                let mut seen = rustc_hash::FxHashSet::with_capacity_and_hasher(
                    siblings.len(),
                    rustc_hash::FxBuildHasher,
                );
                for &idx in siblings {
                    if !seen.insert(ordered[idx].path.as_path()) {
                        return Err(InvalidSnapshot::DuplicatePath(ordered[idx].path.clone()));
                    }
                }
            }
        }

        Ok(Self {
            root,
            entries: ordered,
            children,
            times,
            attribution,
            issues,
            archive: None,
            indexed_ages: BTreeMap::new(),
        })
    }

    pub(crate) fn with_indexed_ages(
        mut self,
        ages: impl IntoIterator<Item = (EntryId, IndexedAge)>,
    ) -> Self {
        self.indexed_ages.extend(ages);
        self
    }

    pub(crate) fn with_issue(mut self, issue: ScanIssue) -> Self {
        self.issues.push(issue);
        self
    }

    pub(crate) fn indexed_age(&self, id: EntryId) -> Option<IndexedAge> {
        self.indexed_ages.get(&id).copied()
    }

    pub(crate) fn with_archive(mut self, archive: ArchiveInfo) -> Self {
        self.archive = Some(archive);
        self
    }

    /// Archive entries have relative virtual paths. The container has its own native path.
    pub fn archive(&self) -> Option<&ArchiveInfo> {
        self.archive.as_ref()
    }

    /// Use the native container path when presenting the archive root.
    pub fn display_path<'a>(&'a self, entry: &'a Entry) -> &'a Path {
        if entry.id == self.root
            && let Some(archive) = &self.archive
        {
            return archive.container();
        }
        &entry.path
    }

    fn index_of(&self, id: EntryId) -> Option<usize> {
        if let Some(candidate) = id.0.checked_sub(1).and_then(|v| usize::try_from(v).ok())
            && let Some(entry) = self.entries.get(candidate)
            && entry.id == id
        {
            return Some(candidate);
        }
        self.entries
            .binary_search_by_key(&id, |entry| entry.id)
            .ok()
    }

    pub fn root(&self) -> &Entry {
        self.entry(self.root).expect("snapshot root missing")
    }

    /// Retain a previously displayed view without treating any of its
    /// observations as current after its source generation is invalidated.
    pub(crate) fn stale_copy(&self) -> Self {
        let mut snapshot = self.clone();
        for entry in &mut snapshot.entries {
            entry.stale = true;
        }
        snapshot
    }

    pub fn entry(&self, id: EntryId) -> Option<&Entry> {
        self.index_of(id).map(|index| &self.entries[index])
    }

    /// Copy an already-accounted indexed subtree and retain its age evidence.
    pub fn subtree(&self, root: EntryId) -> Option<Self> {
        let root_path = self.entry(root)?.path.clone();
        let mut pending = vec![root];
        let mut entries = Vec::new();
        let mut ages = BTreeMap::new();
        while let Some(id) = pending.pop() {
            let mut entry = self.entry(id)?.clone();
            pending.extend(self.children(id).map(|child| child.id));
            if id == root {
                entry.parent = None;
            }
            if let Some(age) = self.indexed_ages.get(&id) {
                ages.insert(id, *age);
            }
            entries.push(entry);
        }
        let issues = self
            .issues
            .iter()
            .filter_map(|issue| {
                if issue.path.starts_with(&root_path) {
                    Some(issue.clone())
                // Only fixed, scope-wide evidence can safely follow navigation into
                // a child. Other ancestor issues may concern unrelated siblings.
                } else if root_path.starts_with(&issue.path)
                    && matches!(
                        issue.message.as_str(),
                        ROOT_IDENTITY_UNVERIFIED_ISSUE
                            | ANCESTOR_SCAN_ISSUE
                            | RETAINED_REFRESH_ISSUE
                    )
                {
                    Some(project_ancestor_issue(issue, &root_path))
                } else {
                    None
                }
            })
            .collect();
        let mut result = Self::new(root, entries, self.times, self.attribution, issues).ok()?;
        result.indexed_ages = ages;
        Some(result)
    }

    pub fn entries(&self) -> impl ExactSizeIterator<Item = &Entry> {
        self.entries.iter()
    }

    pub(crate) fn children(&self, parent: EntryId) -> impl ExactSizeIterator<Item = &Entry> {
        self.index_of(parent)
            .map_or(&[][..], |index| self.children[index].as_slice())
            .iter()
            .map(|&child_idx| &self.entries[child_idx])
    }

    pub(crate) fn into_entries(self) -> impl ExactSizeIterator<Item = Entry> {
        self.entries.into_iter()
    }

    pub fn times(&self) -> SnapshotTimes {
        self.times
    }

    pub fn attribution(&self) -> ByteAttribution {
        self.attribution
    }

    pub fn issues(&self) -> &[ScanIssue] {
        &self.issues
    }
}

/// Shared boundary for commands that open a local snapshot.
pub trait LocalSnapshotProvider {
    type Error: std::error::Error;

    fn open(&self, root: &Path) -> Result<Snapshot, Self::Error>;
}
