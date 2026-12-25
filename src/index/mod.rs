//! Persistent root-scoped index. See docs/index.md for writer and reader contracts.

pub mod candidate_stage;
#[allow(clippy::type_complexity)] // sqlc encodes unset builder fields in the type.
mod generated;
pub mod initial_scan;
mod queries;
mod replay;
mod retire;
pub mod source;
pub(crate) use replay::SemanticCursor;

pub use replay::{SemanticEvent, SemanticSubtree};
pub(crate) mod mft_staging;
#[doc(hidden)]
pub mod preview;
pub mod selection;
pub(crate) mod staging;
mod storage;
pub(crate) use storage::MAX_ENTRIES as MAX_SNAPSHOT_ENTRIES;
pub(crate) use storage::describe_unreported_gaps;
pub mod treemap_stage;
pub mod type_stage;
mod writer;

pub(crate) use storage::{NativePath, Stamp, decode_issue_kind};

pub(crate) fn native_path_key(path: &Path) -> Vec<u8> {
    storage::NativePath::new(path).0
}

use std::{
    fmt, io,
    num::NonZeroUsize,
    ops::ControlFlow,
    path::{Path, PathBuf},
    time::{Instant, SystemTime},
};

use crate::{
    scan::{NativeSnapshotProvider, Observation, ScanEvent},
    snapshot::{Coverage, Entry, EntryId, ScanIssue, Snapshot},
    utils::batcher::{CommitPipeline, DriveResult, PushError},
};

/// Global committed watermark. Zero represents the empty index.
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    serde::Serialize,
    serde::Deserialize,
)]
pub struct Revision(pub u64);

#[derive(Debug)]
pub enum Error {
    Database(rusqlite::Error),
    Encoding(bincode::Error),
    Scan(io::Error),
    Snapshot(crate::snapshot::InvalidSnapshot),
    Invalid(&'static str),
    LimitExceeded {
        operation: &'static str,
        limit: u32,
        unit: &'static str,
    },
    Conflict {
        expected: Revision,
        actual: Revision,
    },
    Stale(PathBuf),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Database(error) => write!(f, "index database: {error}"),
            Self::Encoding(error) => write!(f, "index encoding: {error}"),
            Self::Scan(error) => write!(f, "index scan: {error}"),
            Self::Snapshot(error) => write!(f, "index snapshot: {error}"),
            Self::Invalid(reason) => f.write_str(reason),
            Self::LimitExceeded {
                operation,
                limit,
                unit,
            } => {
                write!(f, "{operation} exceeded the index limit of {limit} {unit}")
            }
            Self::Conflict { expected, actual } => {
                write!(
                    f,
                    "index revision conflict (expected {}, found {})",
                    expected.0, actual.0
                )
            }
            Self::Stale(path) => write!(f, "stale observation of {path:?}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Database(error) => Some(error),
            Self::Encoding(error) => Some(error),
            Self::Scan(error) => Some(error),
            Self::Snapshot(error) => Some(error),
            _ => None,
        }
    }
}

impl From<rusqlite::Error> for Error {
    fn from(error: rusqlite::Error) -> Self {
        Self::Database(error)
    }
}

impl From<bincode::Error> for Error {
    fn from(error: bincode::Error) -> Self {
        Self::Encoding(error)
    }
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Scan(error)
    }
}

impl Error {
    fn limit(operation: &'static str, limit: u32, unit: &'static str) -> Self {
        Self::LimitExceeded {
            operation,
            limit,
            unit,
        }
    }

    fn is_rejected_update(&self) -> bool {
        matches!(
            self,
            Self::Conflict { .. } | Self::Stale(_) | Self::Invalid(_) | Self::LimitExceeded { .. }
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct IndexedEntry {
    pub entry: Entry,
    /// Native link count when observed, including links outside this root.
    pub links: Option<u64>,
    /// Coverage of this entry's own observation or directory enumeration.
    pub direct_coverage: Coverage,
    #[serde(with = "crate::api::codec::optional_time")]
    pub newest_file_mtime: Option<SystemTime>,
    #[serde(with = "crate::api::codec::optional_time")]
    pub earliest_file_birth: Option<SystemTime>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    Put {
        observation: Observation,
        coverage: Coverage,
    },
    Remove {
        path: PathBuf,
        at: SystemTime,
    },
    Move {
        from: PathBuf,
        to: PathBuf,
        at: SystemTime,
    },
    MarkStale {
        path: PathBuf,
        at: SystemTime,
    },
}

/// An ordered update authored against a specific root revision.
#[derive(Debug)]
pub struct Update {
    root: PathBuf,
    expected: Revision,
    changes: writer::Changes,
}

impl Update {
    pub fn changes(root: PathBuf, expected: Revision, changes: Vec<Change>) -> Self {
        Self {
            root,
            expected,
            changes: writer::Changes::Incremental(changes),
        }
    }

    /// Record a fully verified initial walk without rebuilding its entries.
    pub(crate) fn completed_initial_walk(
        root: PathBuf,
        expected: Revision,
        times: crate::snapshot::SnapshotTimes,
    ) -> Self {
        Self {
            root,
            expected,
            changes: writer::Changes::CompletedScan(Box::new(storage::Scan::new(times, &[]))),
        }
    }

    pub(crate) fn expected_revision(&self) -> Revision {
        self.expected
    }

    pub(crate) fn root_path(&self) -> &Path {
        &self.root
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum EntryDelta {
    Upsert(Box<IndexedEntry>),
    Remove(EntryId),
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RootDelta {
    #[serde(with = "crate::api::codec::path")]
    pub root: PathBuf,
    pub entries: Vec<EntryDelta>,
    #[serde(with = "crate::api::codec::time")]
    pub reference_at: SystemTime,
    pub completed_scan: Option<CompletedScan>,
    pub subtree_scans: Vec<CompletedSubtreeScan>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CompletedSubtreeScan {
    pub entry: EntryId,
    #[serde(with = "crate::api::codec::path")]
    pub path: PathBuf,
    pub scan: CompletedScan,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CompletedScan {
    pub times: crate::snapshot::SnapshotTimes,
    pub issues: Vec<ScanIssue>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Commit {
    pub revision: Revision,
    pub roots: Vec<RootDelta>,
}

#[derive(Debug)]
pub struct RejectedUpdate {
    pub ticket: u64,
    pub root: PathBuf,
    pub error: Error,
}

/// A caller-assigned ticket identifies the producer's request in a rejection.
#[derive(Debug)]
pub struct Submission {
    pub ticket: u64,
    pub update: Update,
}

#[derive(Debug)]
#[must_use]
pub struct WriterResult<PublishError> {
    pub stages: DriveResult<Error, PublishError>,
    /// Returned once, after the transaction containing the accepted inputs succeeds.
    pub rejected: Vec<RejectedUpdate>,
}

/// The service's single-owner writer and publication scheduler.
pub struct IndexWriter {
    index: Index,
    pipeline: CommitPipeline<Submission, Commit>,
}

impl IndexWriter {
    pub fn new(
        index: Index,
        input_capacity: NonZeroUsize,
        publication_capacity: NonZeroUsize,
    ) -> Self {
        Self {
            index,
            pipeline: CommitPipeline::new(input_capacity, publication_capacity),
        }
    }

    pub fn try_push(
        &mut self,
        submission: Submission,
        now: Instant,
    ) -> Result<(), PushError<Submission>> {
        self.pipeline.try_push(submission, now)
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        self.pipeline.next_deadline()
    }

    pub fn close(&mut self) {
        self.pipeline.close();
    }

    pub(crate) fn discard_uncommitted(&mut self) {
        self.pipeline.discard_uncommitted();
    }

    pub fn is_finished(&self) -> bool {
        self.pipeline.is_finished()
    }

    /// Drive once from the service's monotonic clock. The publication sink must
    /// tolerate an identical retry after it reports a failure.
    pub fn drive<PublishError>(
        &mut self,
        clock: impl Fn() -> Instant,
        publish: impl FnOnce(&[Commit]) -> Result<(), PublishError>,
    ) -> WriterResult<PublishError> {
        self.drive_with_cancel(clock, publish, None)
    }

    pub(crate) fn drive_with_cancel<PublishError>(
        &mut self,
        clock: impl Fn() -> Instant,
        publish: impl FnOnce(&[Commit]) -> Result<(), PublishError>,
        cancelled: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    ) -> WriterResult<PublishError> {
        self.drive_with_activity(clock, publish, cancelled, None)
    }

    pub(crate) fn drive_with_activity<PublishError>(
        &mut self,
        clock: impl Fn() -> Instant,
        publish: impl FnOnce(&[Commit]) -> Result<(), PublishError>,
        cancelled: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
        activity: Option<std::sync::Arc<std::sync::atomic::AtomicU64>>,
    ) -> WriterResult<PublishError> {
        self.drive_with_guard(clock, publish, cancelled, activity, None)
    }

    pub(crate) fn drive_with_guard<PublishError>(
        &mut self,
        clock: impl Fn() -> Instant,
        publish: impl FnOnce(&[Commit]) -> Result<(), PublishError>,
        cancelled: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
        activity: Option<std::sync::Arc<std::sync::atomic::AtomicU64>>,
        guard: Option<&dyn Fn() -> io::Result<()>>,
    ) -> WriterResult<PublishError> {
        let mut rejected = Vec::new();
        let stages = self.pipeline.drive(
            clock,
            |submissions| {
                let updates = submissions.iter().map(|item| (item.ticket, &item.update));
                match writer::commit_with_guard(
                    &self.index.database,
                    updates,
                    true,
                    cancelled,
                    activity,
                    guard,
                ) {
                    Ok((commit, failures)) => {
                        rejected = failures;
                        Ok(commit)
                    }
                    Err(Error::LimitExceeded {
                        operation,
                        limit,
                        unit,
                    }) => {
                        // The transaction rolled back. Retrying the same oversized batch
                        // would block every later submission.
                        rejected.extend(submissions.iter().map(|submission| RejectedUpdate {
                            ticket: submission.ticket,
                            root: submission.update.root.clone(),
                            error: Error::limit(operation, limit, unit),
                        }));
                        Ok(None)
                    }
                    Err(error) => Err(error),
                }
            },
            publish,
        );
        WriterResult { stages, rejected }
    }
}

/// A writer that publishes revisions without materializing journal payloads.
pub struct RevisionIndexWriter {
    index: Index,
    pipeline: CommitPipeline<Submission, Revision>,
}

impl RevisionIndexWriter {
    pub fn new(
        index: Index,
        input_capacity: NonZeroUsize,
        publication_capacity: NonZeroUsize,
    ) -> Self {
        Self {
            index,
            pipeline: CommitPipeline::new(input_capacity, publication_capacity),
        }
    }

    pub fn try_push(
        &mut self,
        submission: Submission,
        now: Instant,
    ) -> Result<(), PushError<Submission>> {
        self.pipeline.try_push(submission, now)
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        self.pipeline.next_deadline()
    }

    pub fn close(&mut self) {
        self.pipeline.close();
    }

    pub(crate) fn discard_uncommitted(&mut self) {
        self.pipeline.discard_uncommitted();
    }

    pub fn is_finished(&self) -> bool {
        self.pipeline.is_finished()
    }

    /// Drive once from the service's monotonic clock. The publication sink must
    /// tolerate an identical retry after it reports a failure.
    pub fn drive<PublishError>(
        &mut self,
        clock: impl Fn() -> Instant,
        publish: impl FnOnce(&[Revision]) -> Result<(), PublishError>,
    ) -> WriterResult<PublishError> {
        self.drive_with_cancel(clock, publish, None)
    }

    pub(crate) fn drive_with_cancel<PublishError>(
        &mut self,
        clock: impl Fn() -> Instant,
        publish: impl FnOnce(&[Revision]) -> Result<(), PublishError>,
        cancelled: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    ) -> WriterResult<PublishError> {
        self.drive_with_activity(clock, publish, cancelled, None)
    }

    pub(crate) fn drive_with_activity<PublishError>(
        &mut self,
        clock: impl Fn() -> Instant,
        publish: impl FnOnce(&[Revision]) -> Result<(), PublishError>,
        cancelled: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
        activity: Option<std::sync::Arc<std::sync::atomic::AtomicU64>>,
    ) -> WriterResult<PublishError> {
        self.drive_with_guard(clock, publish, cancelled, activity, None)
    }

    pub(crate) fn drive_with_guard<PublishError>(
        &mut self,
        clock: impl Fn() -> Instant,
        publish: impl FnOnce(&[Revision]) -> Result<(), PublishError>,
        cancelled: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
        activity: Option<std::sync::Arc<std::sync::atomic::AtomicU64>>,
        guard: Option<&dyn Fn() -> io::Result<()>>,
    ) -> WriterResult<PublishError> {
        let mut rejected = Vec::new();
        let stages = self.pipeline.drive(
            clock,
            |submissions| {
                let updates = submissions.iter().map(|item| (item.ticket, &item.update));
                match writer::commit_revision_with_guard(
                    &self.index.database,
                    updates,
                    true,
                    cancelled,
                    activity,
                    guard,
                ) {
                    Ok((commit, failures)) => {
                        rejected = failures;
                        Ok(commit)
                    }
                    Err(Error::LimitExceeded {
                        operation,
                        limit,
                        unit,
                    }) => {
                        // The transaction rolled back. Retrying the same oversized batch
                        // would block every later submission.
                        rejected.extend(submissions.iter().map(|submission| RejectedUpdate {
                            ticket: submission.ticket,
                            root: submission.update.root.clone(),
                            error: Error::limit(operation, limit, unit),
                        }));
                        Ok(None)
                    }
                    Err(error) => Err(error),
                }
            },
            publish,
        );
        WriterResult { stages, rejected }
    }
}

/// A file-backed index handle. Open independent readers while a scan or commit is active.
#[derive(Debug, Clone)]
pub struct Index {
    database: PathBuf,
    pinned: Option<std::sync::Arc<PinnedDatabase>>,
}

struct PinnedDatabase {
    // Keep the original object alive so its identity cannot be reused while this
    // view is active, even if another process replaces the path.
    _file: std::fs::File,
    identity: crate::snapshot::ObjectId,
    // Retain temporary index storage until every cloned reader has stopped.
    _owner: Option<std::sync::Arc<dyn Send + Sync>>,
}

impl fmt::Debug for PinnedDatabase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PinnedDatabase")
            .field("identity", &self.identity)
            .finish_non_exhaustive()
    }
}

impl Index {
    pub fn open(database: impl AsRef<Path>) -> Result<Self, Error> {
        storage::open(database.as_ref())
    }

    /// Open an existing index for readers without creating or migrating it.
    pub fn open_existing(database: impl AsRef<Path>) -> Result<Self, Error> {
        let database = database.as_ref();
        drop(storage::read(database)?);
        Ok(Self {
            database: database.to_owned(),
            pinned: None,
        })
    }

    /// Open an existing index and reject subsequent reads if its file is replaced.
    pub fn open_existing_pinned(database: impl AsRef<Path>) -> Result<Self, Error> {
        Self::open_existing_pinned_with_owner(database, None)
    }

    pub(crate) fn open_existing_pinned_with_owner(
        database: impl AsRef<Path>,
        owner: Option<std::sync::Arc<dyn Send + Sync>>,
    ) -> Result<Self, Error> {
        let database = dunce::canonicalize(database).map_err(Error::Scan)?;
        let file = std::fs::File::open(&database).map_err(Error::Scan)?;
        let identity = Self::opened_database_identity(&file)?;
        if Self::database_identity(&database)? != identity {
            return Err(Error::Stale(database));
        }
        let index = Self {
            database,
            pinned: Some(std::sync::Arc::new(PinnedDatabase {
                _file: file,
                identity,
                _owner: owner,
            })),
        };
        drop(index.read()?);
        Ok(index)
    }

    fn database_identity(database: &Path) -> Result<crate::snapshot::ObjectId, Error> {
        crate::scan::observe_file(database)
            .map_err(Error::Scan)?
            .0
            .object
            .ok_or(Error::Invalid("index database identity is unavailable"))
    }

    #[cfg(unix)]
    fn opened_database_identity(file: &std::fs::File) -> Result<crate::snapshot::ObjectId, Error> {
        use std::os::unix::fs::MetadataExt;
        let metadata = file.metadata().map_err(Error::Scan)?;
        Ok(crate::snapshot::ObjectId {
            volume: metadata.dev(),
            file: metadata.ino().into(),
        })
    }

    #[cfg(windows)]
    fn opened_database_identity(file: &std::fs::File) -> Result<crate::snapshot::ObjectId, Error> {
        crate::scan::file_identity(file)
            .map_err(Error::Scan)?
            .ok_or(Error::Invalid("index database identity is unavailable"))
    }

    #[cfg(not(any(unix, windows)))]
    fn opened_database_identity(_: &std::fs::File) -> Result<crate::snapshot::ObjectId, Error> {
        Err(Error::Invalid("index database identity is unavailable"))
    }

    fn check_pinned(&self) -> Result<(), Error> {
        if let Some(pinned) = &self.pinned
            && Self::database_identity(&self.database)? != pinned.identity
        {
            return Err(Error::Stale(self.database.clone()));
        }
        Ok(())
    }

    /// Open a committed reader without creating, migrating or writing the index.
    pub fn read_existing(database: impl AsRef<Path>) -> Result<Read, Error> {
        storage::read(database.as_ref())
    }

    pub(crate) fn staging_directory(&self) -> &Path {
        self.database
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
    }

    pub(crate) fn database_path(&self) -> &Path {
        &self.database
    }

    pub fn read(&self) -> Result<Read, Error> {
        self.check_pinned()?;
        let mut read = storage::read(&self.database)?;
        self.check_pinned()?;
        read._pinned = self.pinned.clone();
        Ok(read)
    }

    /// Seed an unfinished parent root from a fully committed requested subtree.
    /// The update is fenced by the parent's current revision and leaves missing
    /// ancestors unobserved until the normal traversal reaches them.
    pub(crate) fn prepare_cached_seed(
        &self,
        parent: &Path,
        source: &Path,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Option<Update>, Error> {
        let parent = storage::normalized(parent)?;
        let source = storage::normalized(source)?;
        let read = self.read()?;
        let expected = read.root_revision(&parent)?;
        let seed =
            writer::Seed::prepare(&read, &parent, &source, self.staging_directory(), cancelled)?;
        Ok(seed.map(|seed| Update {
            root: parent,
            expected,
            changes: writer::Changes::Seed(Box::new(seed)),
        }))
    }

    /// Prepare a refresh against a consistent prior snapshot. Events are progress/error
    /// notifications only. Cancellation returns Interrupted and produces no update.
    pub fn scan(
        &self,
        root: &Path,
        progress: impl FnMut(ScanEvent<'_>) -> ControlFlow<()>,
    ) -> Result<Update, Error> {
        self.prepare_scan(root, None, usize::MAX, progress)
    }

    /// Prepare a refresh using the selected filesystem provider.
    pub fn scan_with_method(
        &self,
        root: &Path,
        ntfs_mft: bool,
        progress: impl FnMut(ScanEvent<'_>) -> ControlFlow<()>,
    ) -> Result<Update, Error> {
        self.prepare_scan_mode(root, None, usize::MAX, ntfs_mft, progress)
    }

    /// Like `scan_with_method`, but also stop while reconciling staged data.
    #[doc(hidden)]
    pub fn scan_with_method_cancellable(
        &self,
        root: &Path,
        ntfs_mft: bool,
        cancelled: impl Fn() -> bool,
        progress: impl FnMut(ScanEvent<'_>) -> ControlFlow<()>,
    ) -> Result<Update, Error> {
        self.prepare_scan_mode_cancellable(root, None, usize::MAX, ntfs_mft, cancelled, progress)
    }

    /// Scan an indexed directory within an existing root and prepare a scoped
    /// update. The revision captured before scanning protects the scoped merge.
    pub fn scan_subtree(
        &self,
        root: &Path,
        entry: EntryId,
        progress: impl FnMut(ScanEvent<'_>) -> ControlFlow<()>,
    ) -> Result<Update, Error> {
        self.prepare_scan(root, Some(entry), usize::MAX, progress)
    }

    pub(crate) fn prepare_scan(
        &self,
        root: &Path,
        subtree: Option<EntryId>,
        worker_limit: usize,
        progress: impl FnMut(ScanEvent<'_>) -> ControlFlow<()>,
    ) -> Result<Update, Error> {
        self.prepare_scan_mode(root, subtree, worker_limit, cfg!(windows), progress)
    }

    pub(crate) fn prepare_scan_mode(
        &self,
        root: &Path,
        subtree: Option<EntryId>,
        worker_limit: usize,
        ntfs_mft: bool,
        progress: impl FnMut(ScanEvent<'_>) -> ControlFlow<()>,
    ) -> Result<Update, Error> {
        self.prepare_scan_mode_cancellable(
            root,
            subtree,
            worker_limit,
            ntfs_mft,
            || false,
            progress,
        )
    }

    fn prepare_scan_mode_cancellable(
        &self,
        root: &Path,
        subtree: Option<EntryId>,
        worker_limit: usize,
        ntfs_mft: bool,
        cancelled: impl Fn() -> bool,
        progress: impl FnMut(ScanEvent<'_>) -> ControlFlow<()>,
    ) -> Result<Update, Error> {
        self.prepare_scan_mode_combined(
            root,
            subtree,
            worker_limit,
            ntfs_mft,
            cancelled,
            |_, _| false,
            progress,
        )
    }

    pub(crate) fn prepare_scan_mode_with_seed_rebase(
        &self,
        root: &Path,
        subtree: Option<EntryId>,
        worker_limit: usize,
        ntfs_mft: bool,
        allow_rebase: impl Fn(Revision, Revision) -> bool,
        progress: impl FnMut(ScanEvent<'_>) -> ControlFlow<()>,
    ) -> Result<Update, Error> {
        self.prepare_scan_mode_combined(
            root,
            subtree,
            worker_limit,
            ntfs_mft,
            || false,
            allow_rebase,
            progress,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "scan options and independent cancellation and revision guards"
    )]
    fn prepare_scan_mode_combined(
        &self,
        root: &Path,
        subtree: Option<EntryId>,
        worker_limit: usize,
        ntfs_mft: bool,
        cancelled: impl Fn() -> bool,
        allow_rebase: impl Fn(Revision, Revision) -> bool,
        progress: impl FnMut(ScanEvent<'_>) -> ControlFlow<()>,
    ) -> Result<Update, Error> {
        let root = storage::normalized(root)?;
        let read = self.read()?;
        let expected = read.root_revision(&root)?;
        let (path, parent, ancestors) = if let Some(id) = subtree {
            let mut ancestry = read.ancestry(&root, id)?.into_iter();
            let entry = ancestry
                .next()
                .ok_or(Error::Invalid("subtree is not indexed for this root"))?
                .entry;
            if entry.parent.is_none() || entry.kind != crate::snapshot::EntryKind::Directory {
                return Err(Error::Invalid(
                    "subtree refresh requires an indexed directory below the root",
                ));
            }
            let ancestors = ancestry.rev().map(|entry| entry.entry).collect::<Vec<_>>();
            (entry.path, entry.parent, ancestors)
        } else {
            (root.clone(), None, Vec::new())
        };
        drop(read);

        let staged = self.scan_staged(&path, &ancestors, worker_limit, ntfs_mft, progress)?;
        let staging = self
            .database
            .parent()
            .ok_or(Error::Invalid("index has no staging directory"))?;
        let read = self.read()?;
        let mut refresh = writer::Refresh::prepare_staged(
            staged, &read, &root, &path, subtree, parent, staging, &cancelled,
        )?;
        let latest = read.root_revision(&root)?;
        refresh.allow_seed_rebase =
            latest != expected && !refresh.missing_prior && allow_rebase(expected, latest);
        let expected = if refresh.allow_seed_rebase {
            latest
        } else {
            expected
        };
        Ok(Update {
            root,
            expected,
            changes: writer::Changes::Refresh(Box::new(refresh)),
        })
    }

    /// Collect a bounded staged scan independently of the index that will
    /// later reconcile it. The caller must still prepare and commit an update.
    pub(crate) fn scan_staged(
        &self,
        path: &Path,
        ancestors: &[Entry],
        worker_limit: usize,
        ntfs_mft: bool,
        mut progress: impl FnMut(ScanEvent<'_>) -> ControlFlow<()>,
    ) -> Result<crate::scan::StagedScan, Error> {
        let path = storage::normalized(path)?;
        let staging = self
            .database
            .parent()
            .ok_or(Error::Invalid("index has no staging directory"))?;
        let mut issues = 0_u32;
        let mut limit_error = None;
        let staged = NativeSnapshotProvider.scan_index_staged(
            &path,
            ancestors,
            worker_limit,
            ntfs_mft,
            staging,
            |event| {
                if let ScanEvent::Issue(_) = &event {
                    if issues == storage::MAX_SCAN_ISSUES {
                        limit_error = Some(Error::limit(
                            "indexed scan",
                            storage::MAX_SCAN_ISSUES,
                            "issues",
                        ));
                        return ControlFlow::Break(());
                    }
                    issues += 1;
                }
                progress(event)
            },
        );
        if let Some(error) = limit_error {
            return Err(error);
        }
        staged.map_err(Error::from)
    }

    /// Reconcile a completed scan into an exclusively owned temporary index.
    /// The caller must serialize all writes to this index while scanning.
    pub(crate) fn prepare_private_staged_root(
        &self,
        root: &Path,
        staged: crate::scan::StagedScan,
        cancelled: impl Fn() -> bool,
    ) -> Result<Update, Error> {
        let root = storage::normalized(root)?;
        let read = self.read()?;
        let expected = read.root_revision(&root)?;
        let staging = self
            .database
            .parent()
            .ok_or(Error::Invalid("index has no staging directory"))?;
        let refresh = writer::Refresh::prepare_staged(
            staged, &read, &root, &root, None, None, staging, &cancelled,
        )?;
        Ok(Update {
            root,
            expected,
            changes: writer::Changes::Refresh(Box::new(refresh)),
        })
    }

    /// Apply one ordered transaction. Returns None for a no-op and never returns a
    /// watermark for a failed or rolled-back transaction.
    pub fn commit(&self, updates: &[Update]) -> Result<Option<Commit>, Error> {
        writer::commit(
            &self.database,
            updates.iter().map(|update| (0, update)),
            false,
        )
        .map(|(commit, _)| commit)
    }

    /// Apply a transaction and return its revision without materializing the
    /// complete journal delta. The durable journal remains available to paged
    /// replay consumers after the transaction commits.
    pub fn commit_revision(&self, updates: &[Update]) -> Result<Option<Revision>, Error> {
        self.check_pinned()?;
        let (revision, _) = writer::commit_revision(
            &self.database,
            updates.iter().map(|update| (0, update)),
            false,
        )?;
        self.check_pinned()?;
        Ok(revision)
    }

    /// Commit a revision, rolling back if cancellation is observed in the transaction.
    #[doc(hidden)]
    pub fn commit_revision_cancellable(
        &self,
        updates: &[Update],
        cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<Option<Revision>, Error> {
        self.check_pinned()?;
        let revision = writer::commit_revision_cancellable(
            &self.database,
            updates.iter().map(|update| (0, update)),
            cancelled,
        )?;
        self.check_pinned()?;
        Ok(revision)
    }

    /// Retire one indexed root and invalidate retained journal replay. The
    /// caller must hold the index writer lease and serialize this operation
    /// with both commits and publication of the returned reset watermark.
    #[doc(hidden)]
    pub fn retire_root(&self, root: &Path, expected: Revision) -> Result<Revision, Error> {
        self.retire_root_cancellable(
            root,
            expected,
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
    }

    /// Like `retire_root`, but rolls back when cancellation is requested.
    #[doc(hidden)]
    pub fn retire_root_cancellable(
        &self,
        root: &Path,
        expected: Revision,
        cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<Revision, Error> {
        self.retire_root_guarded(root, expected, cancelled, None)
    }

    /// Cancel an in-progress retirement when a synchronous source guard fails.
    #[doc(hidden)]
    pub fn retire_root_guarded(
        &self,
        root: &Path,
        expected: Revision,
        cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
        guard: Option<std::sync::Arc<dyn Fn() -> bool + Send + Sync>>,
    ) -> Result<Revision, Error> {
        self.check_pinned()?;
        let revision = retire::root(&self.database, root, expected, cancelled, guard)?;
        self.check_pinned()?;
        Ok(revision)
    }
}

/// A pinned database read transaction and its global watermark.
pub struct Read {
    connection: rusqlite::Connection,
    watermark: Revision,
    // A pinned read can outlive the Index that created it.
    _pinned: Option<std::sync::Arc<PinnedDatabase>>,
}

impl Read {
    pub fn watermark(&self) -> Revision {
        self.watermark
    }
}

#[cfg(test)]
mod staged_scan_tests {
    #[test]
    fn reused_root_object_with_changed_creation_invalidates_scan_evidence() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let index = super::Index::open(temp.path().join("index.sqlite")).unwrap();
        let (mut observation, issues) = crate::scan::observe_file(&root).unwrap();
        assert!(issues.is_empty());
        assert!(observation.object.is_some());
        let created = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(10);
        observation.created_at = Some(created);
        index
            .commit_revision(&[super::Update::changes(
                root.clone(),
                super::Revision(0),
                vec![super::Change::Put {
                    observation: observation.clone(),
                    coverage: crate::snapshot::Coverage::Complete,
                }],
            )])
            .unwrap();
        let now = std::time::SystemTime::now();
        let revision = index.read().unwrap().root_revision(&root).unwrap();
        index
            .commit_revision(&[super::Update::completed_initial_walk(
                root.clone(),
                revision,
                crate::snapshot::SnapshotTimes {
                    started_at: now,
                    finished_at: now,
                    reference_at: now,
                },
            )])
            .unwrap();
        observation.created_at = Some(created + std::time::Duration::from_secs(1));
        observation.observed_at += std::time::Duration::from_secs(2);
        let revision = index.read().unwrap().root_revision(&root).unwrap();
        let commit = index
            .commit(&[super::Update::changes(
                root.clone(),
                revision,
                vec![super::Change::Put {
                    observation,
                    coverage: crate::snapshot::Coverage::Unobserved,
                }],
            )])
            .unwrap()
            .unwrap();
        assert!(
            index
                .read()
                .unwrap()
                .completed_scan(&root)
                .unwrap()
                .is_some_and(|scan| !scan.issues.is_empty())
        );
        assert!(
            commit.roots[0]
                .completed_scan
                .as_ref()
                .is_some_and(|scan| !scan.issues.is_empty())
        );
    }

    #[test]
    fn replaced_root_does_not_retain_clean_scan_evidence() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let index = super::Index::open(temp.path().join("index.sqlite")).unwrap();
        let scan = index
            .scan(&root, |_| std::ops::ControlFlow::Continue(()))
            .unwrap();
        index.commit_revision(&[scan]).unwrap();
        assert!(
            index
                .read()
                .unwrap()
                .completed_scan(&root)
                .unwrap()
                .is_some()
        );
        let (mut replacement, issues) = crate::scan::observe_file(&root).unwrap();
        assert!(issues.is_empty());
        let old = replacement.object.expect("root identity");
        replacement.object = Some(crate::snapshot::ObjectId {
            volume: old.volume,
            file: old.file ^ 1,
        });
        replacement.observed_at += std::time::Duration::from_secs(1);
        let revision = index.read().unwrap().root_revision(&root).unwrap();
        let commit = index
            .commit(&[super::Update::changes(
                root.clone(),
                revision,
                vec![super::Change::Put {
                    observation: replacement,
                    coverage: crate::snapshot::Coverage::Unobserved,
                }],
            )])
            .unwrap()
            .unwrap();
        let evidence = index.read().unwrap().completed_scan(&root).unwrap();
        assert!(
            evidence.is_none_or(|scan| !scan.issues.is_empty()),
            "old clean evidence survived root replacement"
        );
        assert!(
            commit.roots[0]
                .completed_scan
                .as_ref()
                .is_some_and(|scan| !scan.issues.is_empty()),
            "live consumers did not receive the invalidation"
        );
    }

    #[test]
    fn completed_initial_walk_publishes_only_complete_root_evidence() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let index = super::Index::open(temp.path().join("index.sqlite")).unwrap();
        let (observation, issues) = crate::scan::observe_file(&root).unwrap();
        assert!(issues.is_empty());
        let first = super::Update::changes(
            root.clone(),
            super::Revision(0),
            vec![super::Change::Put {
                observation: observation.clone(),
                coverage: crate::snapshot::Coverage::Unobserved,
            }],
        );
        index.commit_revision(&[first]).unwrap();
        let now = std::time::SystemTime::now();
        let times = crate::snapshot::SnapshotTimes {
            started_at: now,
            finished_at: now,
            reference_at: now,
        };
        let incomplete_revision = index.read().unwrap().root_revision(&root).unwrap();
        assert!(
            index
                .commit(&[super::Update::completed_initial_walk(
                    root.clone(),
                    incomplete_revision,
                    times
                )])
                .is_err()
        );
        assert!(
            index
                .read()
                .unwrap()
                .completed_scan(&root)
                .unwrap()
                .is_none()
        );
        index
            .commit_revision(&[super::Update::changes(
                root.clone(),
                incomplete_revision,
                vec![super::Change::Put {
                    observation,
                    coverage: crate::snapshot::Coverage::Complete,
                }],
            )])
            .unwrap();
        let revision = index.read().unwrap().root_revision(&root).unwrap();
        assert!(
            index
                .commit(&[super::Update::completed_initial_walk(
                    root.clone(),
                    incomplete_revision,
                    times
                )])
                .is_err()
        );
        let commit = index
            .commit(&[super::Update::completed_initial_walk(
                root.clone(),
                revision,
                times,
            )])
            .unwrap()
            .unwrap();
        assert!(commit.revision > revision);
        assert_eq!(
            commit.roots[0].completed_scan.as_ref().unwrap().times,
            times
        );
        let read = index.read().unwrap();
        assert_eq!(read.completed_scan(&root).unwrap().unwrap().times, times);
        drop(read);
        // An earlier no-op update for the same root must not discard the
        // report from the journal when the writer combines the batch.
        let batched = index
            .commit(&[
                super::Update::changes(root.clone(), commit.revision, Vec::new()),
                super::Update::completed_initial_walk(root, commit.revision, times),
            ])
            .unwrap()
            .unwrap();
        assert_eq!(
            batched.roots[0].completed_scan.as_ref().unwrap().times,
            times
        );
    }

    #[test]
    fn pinned_existing_index_rejects_replacement() {
        let temp = tempfile::tempdir().unwrap();
        let database = temp.path().join("index.sqlite");
        drop(super::Index::open(&database).unwrap());
        let pinned = super::Index::open_existing_pinned(&database).unwrap();
        pinned.read().unwrap();
        std::fs::rename(&database, temp.path().join("old.sqlite")).unwrap();
        drop(super::Index::open(&database).unwrap());
        assert!(matches!(pinned.read(), Err(super::Error::Stale(_))));
        assert!(matches!(
            pinned.commit_revision(&[]),
            Err(super::Error::Stale(_))
        ));
    }
    use super::*;
    use std::{fs, ops::ControlFlow};

    #[test]
    #[ignore = "extensive"]
    fn staged_walk_indexes_over_100000_entries_with_revision_publication() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir(&root).unwrap();
        for directory in 0..101 {
            let path = root.join(format!("d{directory:03}"));
            fs::create_dir(&path).unwrap();
            for file in 0..1000 {
                fs::write(path.join(format!("f{file:04}")), b"x").unwrap();
            }
        }
        let root = fs::canonicalize(root).unwrap();
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let scan = index
            .prepare_scan_mode(&root, None, 4, false, |_| ControlFlow::Continue(()))
            .unwrap();
        let first = index.commit_revision(&[scan]).unwrap().unwrap();
        assert_eq!(
            index
                .read()
                .unwrap()
                .by_path(&root, &root)
                .unwrap()
                .unwrap()
                .entry
                .descendants
                .files,
            101_000
        );
        fs::remove_file(root.join("d000/f0000")).unwrap();
        let scan = index
            .prepare_scan_mode(&root, None, 4, false, |_| ControlFlow::Continue(()))
            .unwrap();
        assert!(index.commit_revision(&[scan]).unwrap().unwrap() > first);
        let read = index.read().unwrap();
        assert_eq!(
            read.by_path(&root, &root)
                .unwrap()
                .unwrap()
                .entry
                .descendants
                .files,
            100_999
        );
        assert!(
            read.by_path(&root, &root.join("d000/f0000"))
                .unwrap()
                .is_none()
        );
    }

    #[cfg(unix)]
    #[test]
    fn staged_mft_falls_back_to_walk_for_non_ntfs() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("file"), b"data").unwrap();
        let root = fs::canonicalize(root).unwrap();
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let mut fallback = false;
        let update = index
            .prepare_scan_mode(&root, None, 2, true, |event| {
                fallback |= matches!(event, ScanEvent::Fallback);
                ControlFlow::Continue(())
            })
            .unwrap();
        assert!(fallback);
        index.commit_revision(&[update]).unwrap().unwrap();
        assert!(
            index
                .read()
                .unwrap()
                .by_path(&root, &root.join("file"))
                .unwrap()
                .is_some()
        );
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "extensive"]
    fn staged_mft_volume_root_indexes_over_100000_real_files() {
        let root = std::fs::canonicalize(PathBuf::from(
            std::env::var_os("ZDIRSTAT_NTFS_LARGE_MOUNT").expect("large NTFS test mount"),
        ))
        .unwrap();
        let temp = tempfile::tempdir().unwrap();
        let database = temp.path().join("index.sqlite");
        let index = Index::open(&database).unwrap();
        let mut used_mft = false;
        let scan = index
            .prepare_scan_mode(&root, None, 4, true, |event| {
                used_mft |= matches!(event, ScanEvent::Provider("ntfs-mft"));
                ControlFlow::Continue(())
            })
            .unwrap();
        assert!(used_mft, "volume root scan fell back from MFT");
        index.commit_revision(&[scan]).unwrap().unwrap();
        let read = index.read().unwrap();
        assert!(
            read.by_path(&root, &root)
                .unwrap()
                .unwrap()
                .entry
                .descendants
                .files
                >= 101_000
        );
        assert!(
            read.by_path(&root, &root.join("sample/d100/f0999"))
                .unwrap()
                .is_some()
        );
        drop(read);
        let local = crate::api::LocalIndex::open(&database).unwrap();
        let selected = local.resolve_directory(&root.join("sample/d100")).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let page = runtime.block_on(async {
            local
                .client()
                .directory(&crate::api::DirectoryRequest {
                    root: selected.source.path.clone(),
                    directory: Some(selected.directory.id),
                    after: None,
                    before: None,
                    limit: 256,
                    watermark: Some(selected.revision),
                })
                .await
                .unwrap()
        });
        assert_eq!(page.directory.entry.id, selected.directory.id);
        assert_eq!(page.children.len(), 256);
        assert!(page.next.is_some());
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "extensive"]
    fn staged_mft_indexes_over_100000_real_files() {
        let mount = PathBuf::from(
            std::env::var_os("ZDIRSTAT_NTFS_LARGE_MOUNT").expect("large NTFS test mount"),
        );
        let root = std::fs::canonicalize(mount.join("sample")).unwrap();
        let temp = tempfile::tempdir().unwrap();
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let mut used_mft = false;
        let mut scoped_problem = false;
        let scan = index
            .prepare_scan_mode(&root, None, 4, true, |event| {
                if let ScanEvent::Issue(issue) = &event {
                    scoped_problem |= issue.message.starts_with("scoped NTFS discovery failed:");
                }
                used_mft |= matches!(event, ScanEvent::Provider("ntfs-mft"));
                ControlFlow::Continue(())
            })
            .unwrap();
        assert!(used_mft, "indexed scan fell back from MFT");
        assert!(!scoped_problem, "scoped NTFS discovery fell back");
        index.commit_revision(&[scan]).unwrap().unwrap();
        let read = index.read().unwrap();
        assert_eq!(
            read.by_path(&root, &root)
                .unwrap()
                .unwrap()
                .entry
                .descendants
                .files,
            101_000
        );
        assert!(
            read.by_path(&root, &root.join("d100/f0999"))
                .unwrap()
                .is_some()
        );
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "extensive"]
    fn staged_mft_indexes_real_ntfs_hardlinks_and_cancels() {
        let mount =
            PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_MOUNT").expect("NTFS test mount"));
        let root = std::fs::canonicalize(mount.join("sample")).unwrap();
        let transient = root.join("codex-staged-mft-stale.tmp");
        fs::write(&transient, b"stale").unwrap();
        let temp = tempfile::tempdir().unwrap();
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let mut used_mft = false;
        let mut scoped_problem = false;
        let scan = index
            .prepare_scan_mode(&root, None, 2, true, |event| {
                if let ScanEvent::Issue(issue) = &event {
                    scoped_problem |= issue.message.starts_with("scoped NTFS discovery failed:");
                }
                used_mft |= matches!(event, ScanEvent::Provider("ntfs-mft"));
                ControlFlow::Continue(())
            })
            .unwrap();
        assert!(used_mft, "indexed scan fell back from MFT");
        assert!(
            !scoped_problem,
            "scoped NTFS discovery unexpectedly fell back"
        );
        index.commit_revision(&[scan]).unwrap().unwrap();
        let read = index.read().unwrap();
        let first = read
            .by_path(&root, &root.join("hello.txt"))
            .unwrap()
            .unwrap()
            .entry;
        let second = read
            .by_path(&root, &root.join("sub/hardlink.txt"))
            .unwrap()
            .unwrap()
            .entry;
        assert_eq!(first.object, second.object);
        assert_eq!(
            first.observed_bytes.apparent,
            crate::snapshot::Bytes::Known(5)
        );
        assert_eq!(
            read.by_path(&root, &root).unwrap().unwrap().entry.coverage,
            Coverage::Partial
        );
        drop(read);
        let interrupted = index
            .prepare_scan_mode(&root, None, 2, true, |event| {
                if matches!(
                    event,
                    ScanEvent::MftProgress {
                        verifying: true,
                        ..
                    }
                ) {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            })
            .unwrap_err();
        assert!(
            matches!(interrupted, Error::Scan(ref error) if error.kind() == io::ErrorKind::Interrupted)
        );
        fs::remove_file(&transient).unwrap();
        let update = index
            .prepare_scan_mode(&root, None, 2, true, |_| ControlFlow::Continue(()))
            .unwrap();
        index.commit_revision(&[update]).unwrap().unwrap();
        let retained = index
            .read()
            .unwrap()
            .by_path(&root, &transient)
            .unwrap()
            .unwrap()
            .entry;
        assert!(
            retained.stale,
            "unfenced MFT scan must retain missing prior entries as stale"
        );
    }

    #[test]
    fn staged_walk_refresh_preserves_identity_and_removes_missing_files() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("sub/file"), b"data").unwrap();
        fs::hard_link(root.join("sub/file"), root.join("alias")).unwrap();
        let root = fs::canonicalize(root).unwrap();
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let scan = index
            .prepare_scan_mode(&root, None, 2, false, |_| ControlFlow::Continue(()))
            .unwrap();
        index.commit(&[scan]).unwrap().unwrap();
        let read = index.read().unwrap();
        let before = read
            .by_path(&root, &root.join("sub/file"))
            .unwrap()
            .unwrap()
            .entry;
        let native = NativeSnapshotProvider
            .scan(&root, None, |_| ControlFlow::Continue(()))
            .unwrap();
        for entry in native.entries() {
            assert_eq!(
                read.by_path(&root, &entry.path).unwrap().unwrap().entry.id,
                entry.id
            );
        }
        assert_eq!(
            read.by_path(&root, &root)
                .unwrap()
                .unwrap()
                .entry
                .descendants
                .files,
            2
        );
        drop(read);
        fs::remove_file(root.join("alias")).unwrap();
        let scan = index
            .prepare_scan_mode(&root, None, 2, false, |_| ControlFlow::Continue(()))
            .unwrap();
        index.commit(&[scan]).unwrap().unwrap();
        let read = index.read().unwrap();
        let after = read
            .by_path(&root, &root.join("sub/file"))
            .unwrap()
            .unwrap()
            .entry;
        assert_eq!(before.id, after.id);
        assert!(read.by_path(&root, &root.join("alias")).unwrap().is_none());
        assert_eq!(
            read.by_path(&root, &root)
                .unwrap()
                .unwrap()
                .entry
                .descendants
                .files,
            1
        );
        assert_eq!(
            read.by_path(&root, &root)
                .unwrap()
                .unwrap()
                .entry
                .subtree_bytes
                .apparent,
            crate::snapshot::Bytes::Known(4)
        );
    }

    #[test]
    fn staged_reconciliation_stops_when_cancelled() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("file"), b"data").unwrap();
        let root = fs::canonicalize(root).unwrap();
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let staged = NativeSnapshotProvider
            .scan_walk_staged(&root, &[], 1, temp.path(), |_| ControlFlow::Continue(()))
            .unwrap();
        let read = index.read().unwrap();
        let checks = AtomicUsize::new(0);
        let result = writer::Refresh::prepare_staged(
            staged,
            &read,
            &root,
            &root,
            None,
            None,
            temp.path(),
            &|| checks.fetch_add(1, Ordering::Relaxed) >= 1,
        );
        assert!(
            matches!(result, Err(Error::Scan(ref error)) if error.kind() == io::ErrorKind::Interrupted)
        );
        assert!(read.snapshot(&root).unwrap().is_none());
    }

    #[test]
    fn commit_activity_counts_sqlite_work_and_preserves_commit() {
        use std::sync::{
            Arc,
            atomic::{AtomicU64, Ordering},
        };
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir(&root).unwrap();
        for n in 0..30 {
            fs::write(root.join(format!("file-{n}")), b"data").unwrap();
        }
        let root = fs::canonicalize(root).unwrap();
        let database = temp.path().join("index.sqlite");
        let index = Index::open(&database).unwrap();
        let update = index
            .scan_with_method(&root, false, |_| ControlFlow::Continue(()))
            .unwrap();
        let activity = Arc::new(AtomicU64::new(0));
        let (revision, rejected) = writer::commit_revision_with_activity(
            &database,
            [(0, &update)],
            true,
            None,
            Some(activity.clone()),
        )
        .unwrap();
        assert!(activity.load(Ordering::Relaxed) > 0);
        assert!(revision.is_some());
        assert!(rejected.is_empty());
        assert!(index.read().unwrap().snapshot(&root).unwrap().is_some());
    }

    #[test]
    fn cancelled_commit_rolls_back_already_written_entries() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("file"), b"data").unwrap();
        let root = fs::canonicalize(root).unwrap();
        let database = temp.path().join("index.sqlite");
        let index = Index::open(&database).unwrap();
        let update = index
            .scan_with_method(&root, false, |_| ControlFlow::Continue(()))
            .unwrap();
        // The second update is produced only after the first has written its
        // entries in the same transaction. Cancellation must roll them back.
        for mode in 0..3 {
            let cancelled = Arc::new(AtomicBool::new(false));
            let trigger = Arc::clone(&cancelled);
            let updates =
                [(0, &update), (1, &update)]
                    .into_iter()
                    .enumerate()
                    .map(|(position, update)| {
                        if position == 1 {
                            trigger.store(true, Ordering::Release);
                        }
                        update
                    });
            let result = match mode {
                0 => writer::commit_revision_cancellable(&database, updates, cancelled).map(|_| ()),
                1 => writer::commit_revision_with_cancel(&database, updates, true, Some(cancelled))
                    .map(|_| ()),
                _ => writer::commit_with_cancel(&database, updates, true, Some(cancelled))
                    .map(|_| ()),
            };
            assert!(
                matches!(result, Err(Error::Scan(ref error)) if error.kind() == io::ErrorKind::Interrupted)
            );
            let read = index.read().unwrap();
            assert_eq!(read.watermark(), Revision(0));
            assert!(read.snapshot(&root).unwrap().is_none());
            let stopped = AtomicBool::new(true);
            assert!(
                matches!(read.snapshot_cancellable(&root, &stopped), Err(Error::Scan(error)) if error.kind() == io::ErrorKind::Interrupted)
            );
        }
    }

    #[test]
    fn failed_precommit_guard_rolls_back_full_and_revision_transactions() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("file"), b"data").unwrap();
        let root = fs::canonicalize(root).unwrap();
        let database = temp.path().join("index.sqlite");
        let index = Index::open(&database).unwrap();
        let update = index
            .scan_with_method(&root, false, |_| ControlFlow::Continue(()))
            .unwrap();
        let calls = std::cell::Cell::new(0);
        let guard = || {
            calls.set(calls.get() + 1);
            Err(io::Error::other("root identity changed"))
        };
        for mode in 0..2 {
            let result = if mode == 0 {
                writer::commit_with_guard(&database, [(0, &update)], true, None, None, Some(&guard))
                    .map(|_| ())
            } else {
                writer::commit_revision_with_guard(
                    &database,
                    [(0, &update)],
                    true,
                    None,
                    None,
                    Some(&guard),
                )
                .map(|_| ())
            };
            assert!(
                matches!(result, Err(Error::Scan(error)) if error.to_string().contains("root identity changed"))
            );
            let read = index.read().unwrap();
            assert_eq!(read.watermark(), Revision(0));
            assert!(read.snapshot(&root).unwrap().is_none());
        }
        assert_eq!(calls.get(), 2);
        assert!(index.commit_revision(&[update]).unwrap().is_some());
    }

    #[test]
    fn cancelled_commit_does_not_wait_for_busy_timeout() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
            mpsc,
        };
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("file"), b"data").unwrap();
        let root = fs::canonicalize(root).unwrap();
        let database = temp.path().join("index.sqlite");
        let index = Index::open(&database).unwrap();
        let update = index
            .scan_with_method(&root, false, |_| ControlFlow::Continue(()))
            .unwrap();
        let lock = rusqlite::Connection::open(&database).unwrap();
        lock.execute_batch("BEGIN IMMEDIATE").unwrap();
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_flag = cancelled.clone();
        let (started, ready) = mpsc::sync_channel(1);
        let (done, result) = mpsc::sync_channel(1);
        let worker = std::thread::spawn(move || {
            started.send(()).unwrap();
            let value = writer::commit_revision_with_cancel(
                &database,
                [(0, &update)],
                true,
                Some(worker_flag),
            );
            done.send(value).unwrap();
        });
        ready.recv().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(150));
        cancelled.store(true, Ordering::Release);
        let result = result
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("cancelled commit waited for the ordinary busy timeout");
        assert!(
            matches!(result, Err(Error::Scan(ref error)) if error.kind() == io::ErrorKind::Interrupted)
        );
        worker.join().unwrap();
        lock.execute_batch("ROLLBACK").unwrap();
        assert_eq!(index.read().unwrap().watermark(), Revision(0));
        assert!(index.read().unwrap().snapshot(&root).unwrap().is_none());

        // The cancellable handler must still wait and commit normally when
        // another writer releases the lock without a stop request.
        let update = index
            .scan_with_method(&root, false, |_| ControlFlow::Continue(()))
            .unwrap();
        lock.execute_batch("BEGIN IMMEDIATE").unwrap();
        let database = index.database_path().to_owned();
        let worker = std::thread::spawn(move || {
            writer::commit_revision_with_cancel(
                &database,
                [(0, &update)],
                true,
                Some(Arc::new(AtomicBool::new(false))),
            )
        });
        std::thread::sleep(std::time::Duration::from_millis(150));
        lock.execute_batch("ROLLBACK").unwrap();
        assert!(worker.join().unwrap().unwrap().0.is_some());
        assert!(index.read().unwrap().snapshot(&root).unwrap().is_some());
    }

    #[test]
    fn staged_partial_directory_retains_old_child_but_replacement_does_not() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("sub/file"), b"data").unwrap();
        let root = fs::canonicalize(root).unwrap();
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let scan = index
            .prepare_scan_mode(&root, None, 2, false, |_| ControlFlow::Continue(()))
            .unwrap();
        index.commit(&[scan]).unwrap().unwrap();
        for replaced in [false, true] {
            let mut staged = NativeSnapshotProvider
                .scan_walk_staged(&root, &[], 2, temp.path(), |_| ControlFlow::Continue(()))
                .unwrap();
            let (parent_position, mut parent) =
                staged.stage.find(&root.join("sub")).unwrap().unwrap();
            let (file_position, _) = staged.stage.find(&root.join("sub/file")).unwrap().unwrap();
            staged.stage.rewind(file_position).unwrap();
            parent.retain_missing = true;
            parent.entry.coverage = Coverage::Partial;
            if replaced {
                let mut object = parent.entry.object.expect("native directory identity");
                object.file ^= 1;
                parent.entry.object = Some(object);
            }
            staged
                .stage
                .finish_directory(parent_position, &parent)
                .unwrap();
            let read = index.read().unwrap();
            let expected = read.root_revision(&root).unwrap();
            let refresh = writer::Refresh::prepare_staged(
                staged,
                &read,
                &root,
                &root,
                None,
                None,
                temp.path(),
                &|| false,
            )
            .unwrap();
            drop(read);
            index
                .commit(&[Update {
                    root: root.clone(),
                    expected,
                    changes: writer::Changes::Refresh(Box::new(refresh)),
                }])
                .unwrap()
                .unwrap();
            let read = index.read().unwrap();
            let file = read.by_path(&root, &root.join("sub/file")).unwrap();
            if replaced {
                assert!(file.is_none());
            } else {
                let file = file.unwrap().entry;
                assert!(file.stale);
                assert_eq!(file.coverage, Coverage::Unobserved);
            }
        }
    }

    #[test]
    fn staged_walk_rejects_revision_changed_during_scan() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir(&root).unwrap();
        let root = fs::canonicalize(root).unwrap();
        let file = root.join("file");
        fs::write(&file, b"data").unwrap();
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let first = index
            .prepare_scan_mode(&root, None, 2, false, |_| ControlFlow::Continue(()))
            .unwrap();
        let revision = index.commit(&[first]).unwrap().unwrap().revision;
        let mut committed = false;
        let scan = index
            .prepare_scan_mode(&root, None, 2, false, |event| {
                if !committed && matches!(event, ScanEvent::Observed(_)) {
                    let (mut observation, _) = crate::scan::observe_file(&file).unwrap();
                    observation.bytes.apparent = crate::snapshot::Bytes::Known(99);
                    observation.observed_at =
                        std::time::SystemTime::now() + std::time::Duration::from_secs(1);
                    let update = Update::changes(
                        root.clone(),
                        revision,
                        vec![Change::Put {
                            observation,
                            coverage: Coverage::Complete,
                        }],
                    );
                    index.commit(&[update]).unwrap().unwrap();
                    committed = true;
                }
                ControlFlow::Continue(())
            })
            .unwrap();
        assert!(committed);
        assert!(matches!(index.commit(&[scan]), Err(Error::Conflict { .. })));
        assert_eq!(
            index
                .read()
                .unwrap()
                .by_path(&root, &file)
                .unwrap()
                .unwrap()
                .entry
                .observed_bytes
                .apparent,
            crate::snapshot::Bytes::Known(99)
        );
    }

    #[test]
    fn seed_rebase_rejects_an_unrelated_parent_revision() {
        use std::cell::Cell;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir_all(root.join("requested")).unwrap();
        fs::write(root.join("requested/file"), b"cached").unwrap();
        fs::write(root.join("outside"), b"outside").unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let source = root.join("requested");
        let outside = root.join("outside");
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let scan = index.scan(&source, |_| ControlFlow::Continue(())).unwrap();
        index.commit(&[scan]).unwrap();
        let allowed = Cell::new(None);
        let mut committed = false;
        let scan = index
            .prepare_scan_mode_with_seed_rebase(
                &root,
                None,
                1,
                false,
                |start, latest| allowed.get() == Some((start, latest)),
                |event| {
                    if !committed && matches!(event, ScanEvent::Observed(_)) {
                        let seed = index
                            .prepare_cached_seed(&root, &source, &|| false)
                            .unwrap()
                            .unwrap();
                        let before = seed.expected_revision();
                        let seeded = index.commit(&[seed]).unwrap().unwrap().revision;
                        allowed.set(Some((before, seeded)));
                        let (mut observation, _) = crate::scan::observe_file(&outside).unwrap();
                        observation.bytes.apparent = crate::snapshot::Bytes::Known(99);
                        observation.observed_at =
                            SystemTime::now() + std::time::Duration::from_secs(1);
                        index
                            .commit(&[Update::changes(
                                root.clone(),
                                seeded,
                                vec![Change::Put {
                                    observation,
                                    coverage: Coverage::Complete,
                                }],
                            )])
                            .unwrap()
                            .unwrap();
                        committed = true;
                    }
                    ControlFlow::Continue(())
                },
            )
            .unwrap();
        assert!(committed);
        assert!(matches!(index.commit(&[scan]), Err(Error::Conflict { .. })));
        assert_eq!(
            index
                .read()
                .unwrap()
                .by_path(&root, &outside)
                .unwrap()
                .unwrap()
                .entry
                .observed_bytes
                .apparent,
            crate::snapshot::Bytes::Known(99)
        );
    }

    #[test]
    fn seed_rebase_does_not_overwrite_a_newer_different_observation() {
        use std::cell::Cell;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir_all(root.join("requested")).unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let source = root.join("requested");
        let file = source.join("file");
        fs::write(&file, b"old").unwrap();
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let allowed = Cell::new(None);
        let mut seeded = false;
        let scan = index.prepare_scan_mode_with_seed_rebase(
            &root, None, 1, false,
            |start, latest| allowed.get() == Some((start, latest)),
            |event| {
                if !seeded && matches!(event, ScanEvent::Observed(observation) if observation.path == file) {
                    fs::write(&file, b"new contents").unwrap();
                    let source_scan = index.scan(&source, |_| ControlFlow::Continue(())).unwrap();
                    index.commit(&[source_scan]).unwrap().unwrap();
                    let seed = index.prepare_cached_seed(&root, &source, &|| false).unwrap().unwrap();
                    let before = seed.expected_revision();
                    let after = index.commit(&[seed]).unwrap().unwrap().revision;
                    allowed.set(Some((before, after)));
                    seeded = true;
                }
                ControlFlow::Continue(())
            },
        ).unwrap();
        assert!(seeded);
        assert!(matches!(index.commit(&[scan]), Err(Error::Stale(_))));
        assert_eq!(
            index
                .read()
                .unwrap()
                .by_path(&root, &file)
                .unwrap()
                .unwrap()
                .entry
                .observed_bytes
                .apparent,
            crate::snapshot::Bytes::Known(12)
        );
    }

    #[test]
    fn staged_walk_detects_entries_seeded_after_enumeration() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir_all(root.join("requested")).unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let source = root.join("requested");
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let staged = NativeSnapshotProvider
            .scan_index_staged(&root, &[], 1, false, temp.path(), |_| {
                ControlFlow::Continue(())
            })
            .unwrap();
        fs::write(source.join("new"), b"new").unwrap();
        let scan = index.scan(&source, |_| ControlFlow::Continue(())).unwrap();
        index.commit(&[scan]).unwrap();
        let seed = index
            .prepare_cached_seed(&root, &source, &|| false)
            .unwrap()
            .unwrap();
        index.commit(&[seed]).unwrap();
        let read = index.read().unwrap();
        let refresh = writer::Refresh::prepare_staged(
            staged,
            &read,
            &root,
            &root,
            None,
            None,
            temp.path(),
            &|| false,
        )
        .unwrap();
        assert!(refresh.missing_prior);
    }

    #[test]
    fn staged_walk_cancellation_and_missing_root_preserve_prior_entries() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir(&root).unwrap();
        let root = fs::canonicalize(root).unwrap();
        let file = root.join("file");
        fs::write(&file, b"data").unwrap();
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let first = index
            .prepare_scan_mode(&root, None, 2, false, |_| ControlFlow::Continue(()))
            .unwrap();
        let revision = index.commit(&[first]).unwrap().unwrap().revision;
        let cancelled = index.prepare_scan_mode(&root, None, 2, false, |event| {
            if matches!(event, ScanEvent::Observed(_)) {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        });
        assert!(
            matches!(cancelled, Err(Error::Scan(error)) if error.kind() == std::io::ErrorKind::Interrupted)
        );
        assert_eq!(
            index.read().unwrap().root_revision(&root).unwrap(),
            revision
        );
        fs::remove_file(&file).unwrap();
        fs::remove_dir(&root).unwrap();
        let missing = index
            .prepare_scan_mode(&root, None, 2, false, |_| ControlFlow::Continue(()))
            .unwrap();
        index.commit(&[missing]).unwrap().unwrap();
        let read = index.read().unwrap();
        assert!(read.by_path(&root, &root).unwrap().unwrap().entry.stale);
        let child = read.by_path(&root, &file).unwrap().unwrap().entry;
        assert!(child.stale);
        assert_eq!(child.coverage, Coverage::Unobserved);
    }
}
