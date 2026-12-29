//! Versioned local API and shared foreground/managed listener. See docs/api.md.

pub mod bridge;
mod candidate_sessions;
mod client;
pub(crate) mod codec;
pub mod direct;
mod forced_refresh;
pub(crate) use forced_refresh::{bounded_preview_page, valid_preview_batch};
mod foreground;
mod freshness_session;
mod listener;
mod local_direct;
mod local_index;
mod local_refresh;
mod scoped_search;
mod selection;
mod server;
mod sorted_directory;
pub mod source;
mod type_sessions;
pub(crate) mod type_summary;
pub use scoped_search::{ScopedSearchHit, ScopedSearchPage, ScopedSearchRequest};
pub use selection::{
    SelectionAppend, SelectionInventoryRequest, SelectionMeasuredInventory, SelectionMeasurement,
    SelectionOffset, SelectionPageRequest, SelectionSession, SelectionStart,
};
pub use sorted_directory::{
    DirectorySort, RootSortedDirectoryRequest, SortedDirectoryPage, SortedDirectoryRequest,
};
pub use type_sessions::{
    TypeBuildRequest, TypeClosed, TypeLookup, TypeLookupRequest, TypeRankRequest, TypeRankStart,
    TypeRankToken, TypeSession, TypeSessionRef, TypeSessionStart,
};
pub use type_summary::{
    AgeBuckets, TypeCohort, TypeKey, TypeMember, TypeMembers, TypeMembersRequest, TypeSummary,
    TypeSummaryRequest,
};

pub use candidate_sessions::{
    CandidateBuildRequest, CandidateClosed, CandidateEstimateAppend, CandidateEstimateOffset,
    CandidateEstimateRequest, CandidateEstimateStart, CandidateEstimateToken, CandidateLookup,
    CandidateLookupRequest, CandidatePath, CandidateRankRequest, CandidateRankStart,
    CandidateRankToken, CandidateRules, CandidateSearchRequest, CandidateSearchStart,
    CandidateSearchToken, CandidateSession, CandidateSessionRef, CandidateSessionStart,
};
pub use client::{
    Client, DirectDirectoryHandle, DirectDirectoryPager, DirectSubscription, Error, Subscription,
};
pub use direct::preview::{load_fresh_direct, load_fresh_direct_with_preview};
pub(crate) use forced_refresh::stream_initial_scan_browsing;
pub use forced_refresh::{
    ForcedRefreshResult, ForcedRefreshUpdate, PreviewBrowse, stream_forced_refresh,
    stream_forced_refresh_browsing, stream_forced_refresh_paged,
};
pub use foreground::Foreground;
pub use listener::{BoundApi, ListenerConfig, TlsFiles, TlsPassword, WriterLease};
pub use local_direct::{LocalDirectMft, LocalDirectMftSource};
pub use local_index::{LocalDirectory, LocalIndex};
pub use server::{
    Api, BridgeDirectReservation, ManagedBackendToken, PublishError, StaleManagedBackend,
};

use std::{
    path::{Path, PathBuf},
    time::SystemTime,
};

use serde::{Deserialize, Serialize};

use crate::{
    index::{Commit, CompletedScan, CompletedSubtreeScan, IndexedEntry, Revision},
    snapshot::{
        ByteAttribution, Entry, EntryId, InvalidSnapshot, ScanIssue, Snapshot, SnapshotTimes,
    },
};

pub const DEFAULT_ENDPOINT: &str = "http://127.0.0.1:8118";
pub(crate) const STREAM_INSTANCE_HEADER: &str = "x-zdirstat-instance";
pub const DEFAULT_PORT: u16 = 8118;
pub const MAX_QUERY_PAGE: u32 = 512;
const PATH_FORMAT_HEADER: &str = "x-zdirstat-path-format";

#[derive(Debug, Default)]
pub struct ClientOverrides {
    pub endpoint: Option<String>,
    pub token_file: Option<PathBuf>,
    pub ca_file: Option<PathBuf>,
}

/// The managed runtime supplies configured roots and a nonblocking refresh admission call.
pub trait Refresh: Send + Sync + 'static {
    fn roots(&self) -> Vec<PathBuf>;
    fn request(&self, root: &Path) -> RefreshReply;
    /// The authorized roots, or None while the backend cannot advertise them.
    fn roots_if_available(&self) -> Option<Vec<PathBuf>> {
        Some(self.roots())
    }
    /// Read a bounded provisional page from a separate indexer, if present.
    fn preview_page(
        &self,
        _request: PreviewDirectoryRequest,
    ) -> Result<PreviewDirectoryPage, String> {
        Err("preview unavailable".into())
    }
    /// Queue a new root scan after admission and return its unique preview generation.
    fn force(&self, _root: &Path, _completion: ReconcileCompletion) -> Option<u64> {
        None
    }
    fn reconcile_path(&self, _root: &Path, _path: &Path, _completion: ReconcileCompletion) -> bool {
        false
    }
    fn reconcile(&self, _root: &Path, _completion: ReconcileCompletion) -> bool {
        false
    }
    fn scope_sync(&self, _root: &Path, _scope: &Path) -> Option<SnapshotSync> {
        None
    }
    fn ingest(
        &self,
        _kind: crate::daemon::ClientIngestKind,
    ) -> Option<tokio::sync::oneshot::Receiver<Result<crate::daemon::ClientIngestReport, String>>>
    {
        None
    }
}

pub type ReconcileCompletion = tokio::sync::oneshot::Sender<Result<(), String>>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForceRefreshTicket {
    pub generation: u64,
    pub instance: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ForceRefreshState {
    Pending,
    /// The scan attempt and publication finished. Coverage and staleness still
    /// need to be checked in the resulting snapshot.
    Complete {
        watermark: Revision,
    },
    Failed {
        message: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForceRefreshStatus {
    #[serde(with = "codec::path")]
    pub root: PathBuf,
    pub generation: u64,
    pub instance: String,
    #[serde(flatten)]
    pub state: ForceRefreshState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReconcileReply {
    Complete,
    Busy,
    StillRunning,
    Failed(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefreshReply {
    Queued,
    AlreadyPending,
    Fresh,
    Busy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefreshPhase {
    Queued,
    Scanning,
    Committing,
    Complete,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Progress {
    #[serde(with = "codec::path")]
    pub root: PathBuf,
    pub phase: RefreshPhase,
    pub observed: u64,
    pub issues: u64,
    pub message: Option<String>,
    /// File or MFT progress when supplied by the indexer. Older peers omit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loading: Option<crate::loading::LoadingProgress>,
}

impl Progress {
    /// Adapt a compatible wire progress message to the local display phase.
    pub fn display_loading(&self) -> Option<crate::loading::LoadingProgress> {
        let mut loading = self.loading?;
        if loading.kind == crate::loading::LoadingKind::Files
            && self
                .message
                .as_deref()
                .is_some_and(|message| message.starts_with(CATCH_UP_MESSAGE))
        {
            loading.kind = crate::loading::LoadingKind::RecheckingFiles;
        }
        Some(loading)
    }
}

impl From<crate::daemon::Progress> for Progress {
    fn from(progress: crate::daemon::Progress) -> Self {
        let phase = if progress.committing {
            RefreshPhase::Committing
        } else if progress.active {
            RefreshPhase::Scanning
        } else if progress.error.is_some() {
            RefreshPhase::Failed
        } else {
            RefreshPhase::Complete
        };
        let mut message = match (progress.error, progress.issue_examples) {
            (Some(error), Some(examples)) => {
                let details = examples.strip_prefix("Scan issues: ").unwrap_or(&examples);
                if details.is_empty() || error.contains(details) {
                    Some(error)
                } else {
                    Some(format!("{error}. {examples}"))
                }
            }
            (error, examples) => error.or(examples),
        };
        let scanner = match (progress.provider, progress.fallback_reason) {
            (Some(provider), Some(reason)) => {
                Some(format!("Scanner: {provider}; NTFS MFT fallback: {reason}"))
            }
            (Some(provider), None) => Some(format!("Scanner: {provider}")),
            (None, Some(reason)) => Some(format!("NTFS MFT fallback: {reason}")),
            (None, None) => None,
        };
        if let Some(scanner) = scanner {
            message =
                Some(message.map_or(scanner.clone(), |message| format!("{message}. {scanner}")));
        }
        let mut loading = progress.loading;
        if progress.committing
            && let Some(activity) =
                loading.filter(|loading| loading.kind == crate::loading::LoadingKind::SavingIndex)
        {
            let detail = format!("Database work: {}", activity.completed);
            message = Some(match message {
                Some(message) => format!("{message}. {detail}"),
                None => detail,
            });
            loading = None;
        }
        if progress.active && progress.catch_up {
            message = Some(match message {
                Some(message) => format!("{CATCH_UP_MESSAGE}. {message}"),
                None => CATCH_UP_MESSAGE.to_owned(),
            });
        }
        Self {
            root: progress.root,
            phase,
            observed: progress.observed,
            issues: progress.issues,
            message,
            loading,
        }
    }
}

pub(crate) const CATCH_UP_MESSAGE: &str = "Rechecking previously visited directories";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RootStatus {
    #[serde(with = "codec::path")]
    pub root: PathBuf,
    /// True only for a root the service can reconcile, not a retained index alias.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub configured: Option<bool>,
    pub revision: Revision,
    #[serde(with = "codec::optional_time")]
    pub reference_at: Option<SystemTime>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    pub pid: u32,
    pub watermark: Revision,
    pub roots: Vec<RootStatus>,
    pub progress: Vec<Progress>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct ReconcileRequest {
    #[serde(with = "codec::path")]
    root: PathBuf,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "codec::optional_path"
    )]
    path: Option<PathBuf>,
}

pub(crate) fn mutation_path_in_scope(root: &Path, path: &Path) -> bool {
    path.strip_prefix(root).is_ok_and(|relative| {
        relative.components().next().is_some()
            && relative
                .components()
                .all(|part| matches!(part, std::path::Component::Normal(_)))
            && root.join(relative) == path
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RootRequest {
    #[serde(with = "codec::path")]
    pub root: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopedSnapshotRequest {
    #[serde(with = "codec::path")]
    pub root: PathBuf,
    #[serde(with = "codec::path")]
    pub scope: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ScopedSnapshotAtRequest {
    #[serde(with = "codec::path")]
    pub root: PathBuf,
    #[serde(with = "codec::path")]
    pub scope: PathBuf,
    /// Reject a snapshot from a different committed index revision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watermark: Option<Revision>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotSync {
    pub fresh: bool,
    pub watched: bool,
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        with = "codec::path_vec"
    )]
    pub dirty_paths: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub incomplete_dirs: Vec<EntryId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotResponse {
    pub watermark: Revision,
    pub snapshot: Option<SnapshotData>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sync: Option<SnapshotSync>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CachedViewRequest {
    #[serde(with = "codec::path")]
    pub path: PathBuf,
    pub metric: crate::snapshot::ByteMetric,
    pub age_source: crate::map::AgeSource,
    pub bounds: crate::map::LayoutRect,
    pub min_width: f64,
    pub min_height: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum CachedViewOutcome {
    FreshFile {
        entry: Entry,
        #[serde(with = "codec::time")]
        reference_at: SystemTime,
        sync: SnapshotSync,
    },
    FreshDirectory {
        layout: crate::map::Layout,
        entries: Vec<IndexedEntry>,
        #[serde(with = "codec::time")]
        reference_at: SystemTime,
        unknown_count: Option<u64>,
        issues: Vec<ScanIssue>,
        sync: SnapshotSync,
    },
    NeedsDelta {
        sync: SnapshotSync,
    },
    Unindexed {
        configured: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CachedViewResponse {
    pub watermark: Revision,
    #[serde(flatten)]
    pub outcome: CachedViewOutcome,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IngestObservation {
    #[serde(with = "codec::path")]
    pub path: PathBuf,
    pub kind: crate::snapshot::EntryKind,
    pub object: Option<crate::snapshot::ObjectId>,
    pub links: Option<u64>,
    pub bytes: crate::snapshot::ByteSizes,
    #[serde(with = "codec::time")]
    pub observed_at: SystemTime,
    #[serde(with = "codec::optional_time")]
    pub modified_at: Option<SystemTime>,
    #[serde(with = "codec::optional_time")]
    pub created_at: Option<SystemTime>,
}

impl From<crate::scan::Observation> for IngestObservation {
    fn from(obs: crate::scan::Observation) -> Self {
        Self {
            path: obs.path,
            kind: obs.kind,
            object: obs.object,
            links: obs.links,
            bytes: obs.bytes,
            observed_at: obs.observed_at,
            modified_at: obs.modified_at,
            created_at: obs.created_at,
        }
    }
}

impl From<IngestObservation> for crate::scan::Observation {
    fn from(obs: IngestObservation) -> Self {
        Self {
            path: obs.path,
            kind: obs.kind,
            object: obs.object,
            links: obs.links,
            bytes: obs.bytes,
            observed_at: obs.observed_at,
            modified_at: obs.modified_at,
            created_at: obs.created_at,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum IngestChange {
    Put {
        observation: IngestObservation,
        coverage: crate::snapshot::Coverage,
    },
    Remove {
        #[serde(with = "codec::path")]
        path: PathBuf,
        #[serde(with = "codec::time")]
        at: SystemTime,
    },
}

impl From<crate::index::Change> for Option<IngestChange> {
    fn from(change: crate::index::Change) -> Self {
        match change {
            crate::index::Change::Put {
                observation,
                coverage,
            } => Some(IngestChange::Put {
                observation: observation.into(),
                coverage,
            }),
            crate::index::Change::Remove { path, at } => Some(IngestChange::Remove { path, at }),
            _ => None,
        }
    }
}

impl From<IngestChange> for crate::index::Change {
    fn from(change: IngestChange) -> Self {
        match change {
            IngestChange::Put {
                observation,
                coverage,
            } => Self::Put {
                observation: observation.into(),
                coverage,
            },
            IngestChange::Remove { path, at } => Self::Remove { path, at },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IngestEntry {
    pub observation: IngestObservation,
    pub coverage: crate::snapshot::Coverage,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum IngestRequest {
    Delta {
        #[serde(with = "codec::path")]
        scope: PathBuf,
        changes: Vec<IngestChange>,
    },
    FullRoot {
        #[serde(with = "codec::path")]
        root: PathBuf,
        entries: Vec<IngestEntry>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IngestResponse {
    pub accepted: bool,
    pub committed_changes: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<Revision>,
    pub watching: bool,
    pub deferred: bool,
    pub read_only: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotData {
    pub root: EntryId,
    pub entries: Vec<Entry>,
    pub times: SnapshotTimes,
    pub issues: Vec<ScanIssue>,
    pub completed_scan: Option<CompletedScan>,
    pub subtree_scans: Vec<CompletedSubtreeScan>,
}

impl SnapshotData {
    pub fn into_snapshot(self) -> Result<Snapshot, InvalidSnapshot> {
        Snapshot::new(
            self.root,
            self.entries,
            self.times,
            ByteAttribution::OncePerObject,
            self.issues,
        )
    }
}

impl SnapshotData {
    pub(crate) fn from_snapshot(
        snapshot: Snapshot,
        completed_scan: Option<CompletedScan>,
        subtree_scans: Vec<CompletedSubtreeScan>,
    ) -> Self {
        let root = snapshot.root().id;
        let times = snapshot.times();
        let issues = snapshot.issues().to_vec();
        Self {
            root,
            entries: snapshot.into_entries().collect(),
            times,
            issues,
            completed_scan,
            subtree_scans,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootDirectory {
    pub source: crate::snapshot::Entry,
    pub directory: crate::snapshot::Entry,
    pub revision: Revision,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RootQueryRequest {
    #[serde(with = "codec::path")]
    pub root: PathBuf,
    pub revision: Revision,
    pub query: Query,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexReportRequest {
    #[serde(with = "codec::path")]
    pub root: PathBuf,
    pub revision: Revision,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexReport {
    pub watermark: Revision,
    pub times: crate::snapshot::SnapshotTimes,
    pub issues: Vec<crate::snapshot::ScanIssue>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueryRequest {
    #[serde(with = "codec::path")]
    pub root: PathBuf,
    pub watermark: Option<Revision>,
    pub query: Query,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Query {
    Entry {
        id: EntryId,
    },
    ByPath {
        #[serde(with = "codec::path")]
        path: PathBuf,
    },
    Ancestry {
        id: EntryId,
    },
    Page {
        after: Option<EntryId>,
        limit: u32,
        filter: PageFilter,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PageFilter {
    All,
    Children {
        directory: EntryId,
    },
    NoExtension,
    Extension {
        /// Native suffix without the leading dot.
        #[serde(with = "codec::path")]
        suffix: PathBuf,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueryResult {
    pub watermark: Revision,
    pub entries: Vec<IndexedEntry>,
    pub next: Option<EntryId>,
}

/// Direct children and stored rollup of a directory at one committed watermark.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectoryRequest {
    #[serde(with = "codec::path")]
    pub root: PathBuf,
    /// Use None to select the indexed root itself.
    pub directory: Option<EntryId>,
    pub after: Option<EntryId>,
    pub before: Option<EntryId>,
    pub limit: u32,
    pub watermark: Option<Revision>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectoryPage {
    pub watermark: Revision,
    #[serde(with = "codec::time")]
    pub reference_at: SystemTime,
    pub directory: IndexedEntry,
    pub children: Vec<IndexedEntry>,
    pub next: Option<EntryId>,
    pub previous: Option<EntryId>,
}

/// A bounded page from one provisional scan attempt, never a cleanup authority.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewDirectoryRequest {
    pub instance: String,
    #[serde(with = "codec::path")]
    pub root: PathBuf,
    pub generation: u64,
    pub epoch: u64,
    pub revision: Revision,
    pub directory: Option<EntryId>,
    pub after: Option<EntryId>,
    pub before: Option<EntryId>,
    pub limit: u32,
}

/// A provisional directory page and its same-revision ancestry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewDirectoryPage {
    pub page: DirectoryPage,
    pub ancestors: Vec<IndexedEntry>,
}

/// Identifies an ephemeral, paged scan view within a service instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewDescriptor {
    pub epoch: u64,
    pub revision: Revision,
    /// Files observed and sized in this scan attempt.
    #[serde(default)]
    pub files_sized: u64,
    /// Files found so far; this can grow until discovery completes.
    #[serde(default)]
    pub files_found: u64,
    #[serde(default)]
    pub discovery_complete: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitChunkRequest {
    pub revision: Revision,
    pub ordinal: u32,
}

/// A fragment of the version-two journal encoding for one committed revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitChunk {
    pub revision: Revision,
    pub ordinal: u32,
    pub encoded_bytes: u64,
    pub data: Vec<u8>,
}

/// A bounded continuation through the semantic events of one journal revision.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SemanticReplayRequest {
    pub revision: Revision,
    pub ordinal: u64,
    pub cursor: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SemanticReplayPage {
    pub revision: Revision,
    pub ordinal: u64,
    pub events: Vec<crate::index::SemanticEvent>,
    pub next: Option<String>,
    /// Service instance that produced this page, when supported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance: Option<String>,
}

/// A ranked query evaluated against one committed database read.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SearchRequest {
    pub query: crate::query::Query,
    pub limit: u32,
    pub cursor: Option<String>,
    /// Queue catch-up for configured roots after reading the committed page.
    #[serde(default)]
    pub catch_up: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StreamEvent {
    Ready {
        watermark: Revision,
    },
    Commit {
        commit: Commit,
    },
    CommitPaged {
        revision: Revision,
    },
    Progress {
        roots: Vec<Progress>,
    },
    /// Ephemeral scan data. It is not a committed revision and cannot authorize mutations.
    Preview {
        generation: u64,
        instance: String,
        base: Revision,
        #[serde(with = "codec::path")]
        root: PathBuf,
        snapshot: Option<Box<SnapshotData>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        paged: Option<PreviewDescriptor>,
        #[serde(default)]
        problem: Option<String>,
    },
    Resnapshot {
        watermark: Revision,
        reason: Gap,
    },
}

#[derive(Serialize, Deserialize)]
struct StreamAck {
    ack: Revision,
}

#[derive(Serialize, Deserialize)]
struct StreamReplayProgress {
    progress: Revision,
    ordinal: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Gap {
    Ahead,
    Missing,
    ReplayLimit,
    OversizedCommit,
}

#[cfg(test)]
mod root_status_tests {
    use super::*;

    #[test]
    fn older_status_without_configured_evidence_is_not_authorized() {
        let root = RootStatus {
            root: PathBuf::from("fixture"),
            configured: Some(true),
            revision: Revision(1),
            reference_at: None,
        };
        let mut value = serde_json::to_value(root).unwrap();
        value.as_object_mut().unwrap().remove("configured");
        let decoded: RootStatus = serde_json::from_value(value).unwrap();
        assert_eq!(decoded.configured, None);
    }

    #[tokio::test]
    async fn reconcile_refuses_old_status_without_configured_evidence() {
        use axum::{
            Json, Router,
            routing::{get, post},
        };
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_owned();
        let status = Status {
            pid: 1,
            watermark: Revision(1),
            progress: Vec::new(),
            roots: vec![RootStatus {
                root: root.clone(),
                configured: None,
                revision: Revision(1),
                reference_at: None,
            }],
        };
        let calls = Arc::new(AtomicUsize::new(0));
        let requests = calls.clone();
        let app = Router::new()
            .route(
                "/v1/status",
                get(move || {
                    let status = status.clone();
                    async move { Json(status) }
                }),
            )
            .route(
                "/v1/reconcile",
                post(move || {
                    let requests = requests.clone();
                    async move {
                        requests.fetch_add(1, Ordering::SeqCst);
                        Json(ReconcileReply::Complete)
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let client = Client::new(&format!("http://{address}"), None, None).unwrap();
        assert!(client.reconcile_after_mutation(&root).await.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        server.abort();
    }
    #[cfg(windows)]
    #[tokio::test]
    async fn local_reconcile_accepts_only_verbatim_spelling_of_configured_root() {
        use axum::{
            Json, Router,
            routing::{get, post},
        };
        use std::sync::{Arc, Mutex};
        let temp = tempfile::tempdir().unwrap();
        let native = std::fs::canonicalize(temp.path()).unwrap();
        let configured = dunce::canonicalize(temp.path()).unwrap();
        assert_ne!(native, configured);
        let status = Status {
            pid: 1,
            watermark: Revision(1),
            progress: Vec::new(),
            roots: vec![RootStatus {
                root: configured.clone(),
                configured: Some(true),
                revision: Revision(1),
                reference_at: None,
            }],
        };
        let status = Arc::new(Mutex::new(status));
        let shared_status = status.clone();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let requests = seen.clone();
        let app = Router::new()
            .route(
                "/v1/status",
                get(move || {
                    let status = shared_status.lock().unwrap().clone();
                    async move { Json(status) }
                }),
            )
            .route(
                "/v1/reconcile",
                post(move |Json(request): Json<ReconcileRequest>| {
                    let requests = requests.clone();
                    async move {
                        requests.lock().unwrap().push(request.root);
                        Json(ReconcileReply::Complete)
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let client = Client::new(&format!("http://{address}"), None, None).unwrap();
        assert!(client.reconcile_after_mutation(&native).await.is_err());
        client
            .reconcile_after_local_mutation(&native)
            .await
            .unwrap();
        assert!(
            client
                .reconcile_after_local_mutation(&native.join("unrelated"))
                .await
                .is_err()
        );
        assert_eq!(*seen.lock().unwrap(), vec![configured.clone()]);
        let configured_status = status.lock().unwrap().roots[0].clone();
        status.lock().unwrap().roots.push(RootStatus {
            root: native.clone(),
            ..configured_status.clone()
        });
        client
            .reconcile_after_local_mutation(&native)
            .await
            .unwrap();
        assert_eq!(
            *seen.lock().unwrap(),
            vec![configured.clone(), native.clone()]
        );
        status.lock().unwrap().roots = vec![configured_status.clone(), configured_status];
        assert!(
            client
                .reconcile_after_local_mutation(&native)
                .await
                .is_err()
        );
        assert_eq!(seen.lock().unwrap().len(), 2);
        server.abort();
    }
}

#[cfg(test)]
mod commit_activity_tests {
    #[test]
    fn daemon_commit_activity_preserves_wire_compatibility() {
        let root = std::path::PathBuf::from("root");
        let progress = crate::daemon::Progress {
            root: root.clone(),
            path: root,
            active: true,
            committing: true,
            observed: 42,
            issues: 1,
            last_completed: None,
            error: None,
            issue_examples: Some("Scan issues: unavailable".into()),
            catch_up: false,
            fallback_reason: Some("unverified root"),
            provider: Some("walk"),
            loading: Some(crate::loading::LoadingProgress {
                kind: crate::loading::LoadingKind::SavingIndex,
                completed: 5,
                total: None,
            }),
        };
        let progress = super::Progress::from(progress);
        assert_eq!(progress.phase, super::RefreshPhase::Committing);
        assert_eq!(progress.observed, 42);
        assert!(
            progress
                .message
                .as_deref()
                .unwrap()
                .contains("Scanner: walk; NTFS MFT fallback: unverified root")
        );
        assert!(progress.loading.is_none());
        assert!(
            progress
                .message
                .as_deref()
                .unwrap()
                .contains("Database work: 5")
        );
        assert!(serde_json::to_string(&progress).is_ok());
    }
}

#[cfg(test)]
mod snapshot_sync_tests {
    use super::*;

    #[test]
    fn snapshot_sync_round_trips_with_native_paths_and_omits_empty_fields() {
        #[cfg(unix)]
        let unusual = {
            use std::os::unix::ffi::OsStringExt;
            PathBuf::from(std::ffi::OsString::from_vec(vec![b'/', b'a', 0xff, b'b']))
        };
        #[cfg(windows)]
        let unusual = {
            use std::os::windows::ffi::OsStringExt;
            PathBuf::from(std::ffi::OsString::from_wide(&[
                b'C' as u16,
                b':' as u16,
                b'\\' as u16,
                0xd800,
                b'b' as u16,
            ]))
        };
        let response = SnapshotResponse {
            watermark: Revision(7),
            snapshot: None,
            sync: Some(SnapshotSync {
                fresh: false,
                watched: true,
                dirty_paths: vec![PathBuf::from("/scope/dir"), unusual],
                incomplete_dirs: vec![EntryId(3), EntryId(9)],
            }),
        };
        let encoded = serde_json::to_value(&response).unwrap();
        assert!(encoded.get("sync").is_some());
        let decoded: SnapshotResponse = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, response);

        let clean = SnapshotSync {
            fresh: true,
            watched: true,
            dirty_paths: Vec::new(),
            incomplete_dirs: Vec::new(),
        };
        let clean_json = serde_json::to_value(&clean).unwrap();
        assert!(clean_json.get("dirty_paths").is_none());
        assert!(clean_json.get("incomplete_dirs").is_none());
        assert_eq!(
            serde_json::from_value::<SnapshotSync>(clean_json).unwrap(),
            clean
        );
    }

    #[test]
    fn snapshot_response_without_sync_field_decodes_as_none() {
        let legacy = serde_json::json!({
            "watermark": 4,
            "snapshot": null
        });
        let decoded: SnapshotResponse = serde_json::from_value(legacy).unwrap();
        assert_eq!(decoded.watermark, Revision(4));
        assert_eq!(decoded.snapshot, None);
        assert_eq!(decoded.sync, None);

        let encoded = serde_json::to_value(&decoded).unwrap();
        assert!(encoded.get("sync").is_none());
    }
}
