//! Shared selection, review and execution for native files and Docker.

mod filesystem;
mod frozen_replay;
mod frozen_replay_stream;
mod indexed_docker;
mod indexed_evidence;
pub(crate) use indexed_evidence::measure_missing_inventory;
mod indexed_scopes;
mod indexed_union;
mod instrumentation;

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use crate::{
    docker::{DockerEngine, DockerObject, DockerObjectRef, DockerReclaim},
    snapshot::{ByteMetric, ByteSizes, Bytes, Coverage, EntryKind, Snapshot},
};

pub use filesystem::FilesystemMark;
pub use frozen_replay::FrozenRevisionReplay;
pub use frozen_replay_stream::{FrozenReplayStatus, FrozenReplayStream};
pub use indexed_docker::{
    ConfirmedMixedReview, FrozenDockerMark, IndexedDockerMarks, MixedDockerResult,
    MixedDockerState, MixedIndexedResults, MixedIndexedReview,
};
pub use indexed_evidence::{
    ConfirmedIndexedReview, IndexedCleanupItem, IndexedCleanupName, IndexedCleanupResults,
    IndexedEvidence, IndexedEvidenceError, IndexedMarkWithReasons, IndexedMarks, IndexedNameState,
    IndexedReview, NativeCleanupRoot,
};
pub(crate) use indexed_evidence::{IndexedReviewEntry, MAX_REASON_BYTES};
pub(crate) use indexed_scopes::normalize_indexed_scopes_for_summary;
pub use indexed_scopes::{IndexedScopeMarks, normalize_indexed_scopes};
pub use indexed_union::{
    ConfirmedIndexedUnion, IndexedReviewUnion, IndexedUnionResults, IndexedUnionScopeResult,
    IndexedUnionUntouched,
};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CleanupMode {
    #[default]
    Trash,
    Permanent,
}

impl CleanupMode {
    pub fn confirmation(self) -> &'static str {
        match self {
            Self::Trash => "TRASH",
            Self::Permanent => "DELETE PERMANENTLY",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CleanupTarget {
    Filesystem(PathBuf),
    Docker(Box<DockerObjectRef>),
}

#[derive(Debug, Clone, Default)]
pub struct CleanupSelection {
    filesystem: Vec<FilesystemMark>,
    docker: Vec<DockerObject>,
}

impl CleanupSelection {
    /// Keeps an existing mark when a type group or another view adds the path.
    pub fn flag_filesystem(&mut self, mut mark: FilesystemMark) {
        if !self.filesystem.iter().any(|old| old.path() == mark.path()) {
            static NEXT_SELECTION: std::sync::atomic::AtomicUsize =
                std::sync::atomic::AtomicUsize::new(0);
            let order = NEXT_SELECTION
                .try_update(
                    std::sync::atomic::Ordering::Relaxed,
                    std::sync::atomic::Ordering::Relaxed,
                    |value| value.checked_add(1),
                )
                .unwrap_or(usize::MAX);
            mark.set_selection_order(order);
            self.filesystem.push(mark);
        }
    }

    pub fn flag_docker(&mut self, object: DockerObject) {
        let selected = &object.object_ref;
        if !self.docker.iter().any(|old| {
            let old = &old.object_ref;
            old.context() == selected.context()
                && old.kind() == selected.kind()
                && old.id() == selected.id()
        }) {
            self.docker.push(object);
        }
    }

    pub(crate) fn filesystem_only(&self) -> Self {
        Self {
            filesystem: self.filesystem.clone(),
            docker: Vec::new(),
        }
    }

    pub fn filesystem(&self) -> &[FilesystemMark] {
        &self.filesystem
    }

    pub fn docker(&self) -> &[DockerObject] {
        &self.docker
    }

    pub fn unflag(&mut self, target: &CleanupTarget) {
        match target {
            CleanupTarget::Filesystem(path) => self.filesystem.retain(|mark| mark.path() != path),
            CleanupTarget::Docker(object) => self
                .docker
                .retain(|mark| &mark.object_ref != object.as_ref()),
        }
    }

    /// Supply a snapshot scanned on this host. An indexed or remote snapshot
    /// without local provenance can supply marks, but must pass `None` here.
    pub fn plan(&self, local_snapshot: Option<&Snapshot>, mode: CleanupMode) -> CleanupPlan {
        instrumentation::plan(mode, || self.build_plan(local_snapshot, mode, true))
    }

    pub fn preview_indexed(&self, snapshot: &Snapshot, mode: CleanupMode) -> CleanupPlan {
        instrumentation::plan(mode, || self.build_plan(Some(snapshot), mode, false))
    }

    fn build_plan(
        &self,
        snapshot: Option<&Snapshot>,
        mode: CleanupMode,
        local: bool,
    ) -> CleanupPlan {
        let (mut rows, filesystem_estimate) = filesystem::review(&self.filesystem, snapshot, local);
        rows.extend(self.docker.iter().map(|object| {
            let estimate = match object.reclaim {
                DockerReclaim::Estimated(bytes) => Bytes::Known(bytes),
                _ => Bytes::Unknown,
            };
            let mut row = CleanupRow {
                target: CleanupTarget::Docker(Box::new(object.object_ref.clone())),
                source_root: None,
                reasons: vec![format!("{:?}", object.disposition)],
                members: Vec::new(),
                review_metadata: Vec::new(),
                member_sizes: Vec::new(),
                coverage: None,
                estimate: Bytes::Unknown,
                allocated: Bytes::Unknown,
                unselected_links: false,
                blocked: None,
                checked: None,
                docker_evidence: Some((object.disposition.is_candidate(), estimate)),
            };
            row.apply_mode(mode);
            row
        }));
        CleanupPlan {
            mode,
            rows,
            filesystem_estimate,
            read_only: false,
        }
    }
}

#[derive(Debug)]
pub struct CleanupRow {
    pub target: CleanupTarget,
    /// The scan root that supplied this filesystem target.
    pub source_root: Option<PathBuf>,
    pub reasons: Vec<String>,
    /// Exact reviewed descendants for a whole-directory operation.
    pub members: Vec<PathBuf>,
    /// Native types from the frozen review, including the target itself.
    review_metadata: Vec<ReviewMetadata>,
    /// Allocated sizes for the corresponding reviewed descendants.
    pub member_sizes: Vec<Bytes>,
    pub coverage: Option<Coverage>,
    /// Allocated filesystem bytes or a standalone Docker estimate.
    pub estimate: Bytes,
    /// Allocated bytes occupied by the selected objects, including shared hard links.
    pub allocated: Bytes,
    /// At least one selected object has hard links outside this target.
    pub unselected_links: bool,
    pub blocked: Option<&'static str>,
    checked: Option<filesystem::CheckedTarget>,
    docker_evidence: Option<(bool, Bytes)>,
}

#[derive(Debug, Clone, Copy)]
struct ReviewMetadata {
    kind: EntryKind,
    sizes: ByteSizes,
    modified: Option<std::time::SystemTime>,
    created: Option<std::time::SystemTime>,
    selected: usize,
}

pub(crate) struct ReviewItem<'a> {
    pub path: &'a Path,
    metadata: ReviewMetadata,
}

impl ReviewItem<'_> {
    pub(crate) fn allocated(&self) -> Bytes {
        self.metadata.sizes.allocated
    }
}

impl crate::util::sort::SortableEntry for ReviewItem<'_> {
    fn sort_path(&self) -> &Path {
        self.path
    }
    fn sort_size(&self, metric: ByteMetric) -> Bytes {
        self.metadata.sizes.get(metric)
    }
    fn sort_modified(&self) -> Option<std::time::SystemTime> {
        self.metadata.modified
    }
    fn sort_created(&self) -> Option<std::time::SystemTime> {
        self.metadata.created
    }
    fn sort_selected(&self) -> Option<usize> {
        Some(self.metadata.selected)
    }
}

impl CleanupRow {
    /// Flatten the frozen manifest into files and empty directories, so each
    /// affected name remains visible without repeating parent directories.
    pub(crate) fn review_items(&self) -> Vec<ReviewItem<'_>> {
        let CleanupTarget::Filesystem(target) = &self.target else {
            return Vec::new();
        };
        let paths = std::iter::once(target.as_path())
            .chain(self.members.iter().map(PathBuf::as_path))
            .collect::<Vec<_>>();
        paths
            .iter()
            .enumerate()
            .filter_map(|(index, path)| {
                let metadata = self.review_metadata.get(index)?;
                let has_descendant = paths
                    .get(index + 1)
                    .is_some_and(|next| next.starts_with(path));
                (metadata.kind != EntryKind::Directory || !has_descendant).then_some(ReviewItem {
                    path,
                    metadata: *metadata,
                })
            })
            .collect()
    }
    fn apply_mode(&mut self, mode: CleanupMode) {
        if let Some((eligible, estimate)) = self.docker_evidence {
            self.blocked = if mode == CleanupMode::Trash {
                Some("Docker removal requires permanent mode")
            } else if !eligible {
                Some("Docker inventory did not establish eligibility")
            } else {
                None
            };
            self.estimate = if self.blocked.is_none() {
                estimate
            } else {
                Bytes::Unknown
            };
        }
    }
}

pub(crate) type AllocationUpdate = (std::path::PathBuf, Option<crate::scan::Observation>);
pub(crate) type AllocationReceiver = std::sync::mpsc::Receiver<AllocationUpdate>;
pub(crate) type AllocationScan = (
    AllocationReceiver,
    std::collections::BTreeSet<std::path::PathBuf>,
);

#[derive(Debug)]
pub struct CleanupPlan {
    mode: CleanupMode,
    rows: Vec<CleanupRow>,
    filesystem_estimate: Bytes,
    read_only: bool,
}

impl CleanupPlan {
    pub(crate) fn reuse_allocation_evidence(&mut self) {
        if filesystem::reuse_allocation_evidence(&mut self.rows) {
            self.filesystem_estimate =
                filesystem::apply_allocation_retries(&mut self.rows, &Default::default());
        }
    }

    pub(crate) fn retry_allocations(&self) -> Option<AllocationScan> {
        filesystem::retry_allocations(&self.rows)
    }

    pub(crate) fn apply_allocation_retries(
        &mut self,
        observations: &std::collections::BTreeMap<
            std::path::PathBuf,
            Option<crate::scan::Observation>,
        >,
    ) {
        self.filesystem_estimate =
            filesystem::apply_allocation_retries(&mut self.rows, observations);
    }

    pub fn mode(&self) -> CleanupMode {
        self.mode
    }

    pub fn rows(&self) -> &[CleanupRow] {
        &self.rows
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// Change the operation and required confirmation. The reviewed paths,
    /// exact directory members, and identities stay frozen.
    pub fn with_mode(mut self, mode: CleanupMode) -> Self {
        self.mode = mode;
        for row in &mut self.rows {
            row.apply_mode(mode);
            if self.read_only && row.blocked.is_none() {
                row.blocked = Some("read-only preview; execution unavailable");
            }
        }
        self
    }

    /// Allocated bytes potentially reclaimable once all selected links are removed
    /// and, when using Trash, once the trashed items are emptied.
    pub fn filesystem_estimate(&self) -> Bytes {
        self.filesystem_estimate
    }

    /// Keep every selected row visible while permanently disabling execution
    /// for this plan, including after switching cleanup modes.
    pub fn into_read_only_preview(mut self) -> Self {
        self.read_only = true;
        for row in &mut self.rows {
            if row.blocked.is_none() {
                row.blocked = Some("read-only preview; execution unavailable");
            }
        }
        self
    }

    pub fn confirm(self, input: &str) -> Result<ConfirmedCleanup, Self> {
        let accepted = !self.read_only
            && input == self.mode.confirmation()
            && self.rows.iter().any(|row| row.blocked.is_none());
        instrumentation::confirmation(self.mode, accepted, input.is_empty());
        if accepted {
            Ok(ConfirmedCleanup(self))
        } else {
            Err(self)
        }
    }
}

#[derive(Debug)]
pub struct ConfirmedCleanup(CleanupPlan);

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum CleanupOutcome {
    Trashed,
    Removed,
    Gone,
    Changed(String),
    Blocked(String),
    Failed(String),
}

#[derive(Debug)]
pub struct CleanupResult {
    pub target: CleanupTarget,
    pub outcome: CleanupOutcome,
    /// Exact filesystem names removed from the source, even on a partial result.
    pub changed_paths: Vec<PathBuf>,
}

#[derive(Debug)]
pub struct CleanupRefresh {
    pub root: PathBuf,
    pub error: Option<String>,
}

#[derive(Debug)]
pub struct CleanupResults {
    pub items: Vec<CleanupResult>,
    pub refresh: Vec<CleanupRefresh>,
}

impl ConfirmedCleanup {
    /// Requests refresh once per affected root, including after partial failure.
    /// Successful Docker removals are reported by object and context. Hosts with
    /// an inventory view can reload that context after reading the results.
    pub fn execute(
        self,
        docker: &DockerEngine,
        refresh: impl FnMut(&Path) -> Result<(), String>,
    ) -> CleanupResults {
        instrumentation::execute(self.0.mode, || {
            self.execute_with(docker, refresh, filesystem::CheckedTarget::execute)
        })
    }

    fn execute_with(
        self,
        docker: &DockerEngine,
        mut refresh: impl FnMut(&Path) -> Result<(), String>,
        mut execute_file: impl FnMut(
            &filesystem::CheckedTarget,
            CleanupMode,
        ) -> (CleanupOutcome, Vec<PathBuf>),
    ) -> CleanupResults {
        let mut affected = BTreeMap::new();
        let items = self
            .0
            .rows
            .into_iter()
            .map(|row| {
                let mut changed_paths = Vec::new();
                let outcome = match (&row.target, row.blocked) {
                    (_, Some(reason)) => CleanupOutcome::Blocked(reason.into()),
                    (CleanupTarget::Docker(object), None) => docker.remove_for_cleanup(object),
                    (CleanupTarget::Filesystem(_), None) => {
                        let target = row.checked.expect("executable filesystem row");
                        let (outcome, paths) = execute_file(&target, self.0.mode);
                        affected.insert(target.root().to_owned(), target.refresh_scope_matches());
                        changed_paths = paths;
                        outcome
                    }
                };
                CleanupResult {
                    target: row.target,
                    outcome,
                    changed_paths,
                }
            })
            .collect();
        let refresh = affected
            .into_iter()
            .map(|(root, valid)| CleanupRefresh {
                error: instrumentation::refresh(self.0.mode, valid, || {
                    if valid {
                        refresh(&root).err()
                    } else {
                        Some("scan root identity changed during cleanup".into())
                    }
                }),
                root,
            })
            .collect();
        CleanupResults { items, refresh }
    }
}
