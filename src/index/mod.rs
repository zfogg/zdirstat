//! Persistent root-scoped index. See docs/index.md for writer and reader contracts.

pub mod candidate_stage;
#[allow(clippy::type_complexity)] // sqlc encodes unset builder fields in the type.
mod generated;
pub mod initial_scan;
mod queries;
mod replay;
pub mod source;
pub(crate) use replay::SemanticCursor;

pub use replay::{SemanticEvent, SemanticSubtree};
pub mod selection;
pub(crate) mod staging;
mod storage;
pub(crate) use storage::MAX_ENTRIES as MAX_SNAPSHOT_ENTRIES;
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
    scan::{NativeSnapshotProvider, Observation, PriorSnapshot, ScanEvent},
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
        let mut rejected = Vec::new();
        let stages = self.pipeline.drive(
            clock,
            |submissions| {
                let updates = submissions.iter().map(|item| (item.ticket, &item.update));
                match writer::commit(&self.index.database, updates, true) {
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
        })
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

    pub fn read(&self) -> Result<Read, Error> {
        storage::read(&self.database)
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
        mut progress: impl FnMut(ScanEvent<'_>) -> ControlFlow<()>,
    ) -> Result<Update, Error> {
        let root = storage::normalized(root)?;
        let read = self.read()?;
        let expected = read.root_revision(&root)?;
        let key = storage::NativePath::new(&root);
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

        let mut records = Vec::new();
        let mut prior_error = None;
        let mut load_prior = || -> io::Result<Option<Snapshot>> {
            let load = || -> Result<Vec<storage::Record>, Error> {
                let read = self.read()?;
                match subtree {
                    Some(id) => storage::subtree(&read.connection, &key, id),
                    None => storage::root_records(&read.connection, &key),
                }
            };
            let result = load().and_then(|loaded| {
                records = loaded;
                storage::previous_snapshot(&path, &records)
            });
            result.map_err(|error| {
                prior_error = Some(error);
                io::Error::other("read previous index data")
            })
        };
        let mut observed = 0;
        let mut issues = 0;
        let mut scan_bytes = 0usize;
        let mut limit_error = None;
        let staging = Some(
            self.database
                .parent()
                .ok_or(Error::Invalid("index has no staging directory"))?,
        );
        let mut visit = |event: ScanEvent<'_>| {
            scan_bytes += match &event {
                ScanEvent::Observed(observation) => observation.path.as_os_str().len(),
                ScanEvent::Issue(issue) => issue.path.as_os_str().len() + issue.message.len(),
                _ => 0,
            };
            if scan_bytes > storage::MAX_MATERIALIZED_BYTES as usize {
                limit_error = Some(Error::limit(
                    "indexed scan",
                    storage::MAX_MATERIALIZED_BYTES,
                    "path and issue bytes",
                ));
                return ControlFlow::Break(());
            }
            match &event {
                ScanEvent::Observed(_) => {
                    if observed == storage::MAX_ENTRIES {
                        limit_error = Some(Error::limit(
                            "indexed scan",
                            storage::MAX_ENTRIES,
                            "entries",
                        ));
                        return ControlFlow::Break(());
                    }
                    observed += 1;
                }
                ScanEvent::Issue(_) => {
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
                _ => {}
            }
            progress(event)
        };
        let next = if ntfs_mft {
            NativeSnapshotProvider.scan_index_with_ntfs(
                &path,
                PriorSnapshot::Deferred(&mut load_prior),
                &ancestors,
                worker_limit,
                staging,
                &mut visit,
            )
        } else {
            NativeSnapshotProvider.scan_with_ancestors(
                &path,
                PriorSnapshot::Deferred(&mut load_prior),
                &ancestors,
                worker_limit,
                staging,
                &mut visit,
            )
        };
        if let Some(error) = limit_error {
            return Err(error);
        }
        if let Some(error) = prior_error {
            return Err(error);
        }
        let tree = next?;
        let next = tree.snapshot;
        if next.entries().len() > storage::MAX_ENTRIES as usize {
            return Err(Error::limit(
                "indexed scan with retained entries",
                storage::MAX_ENTRIES,
                "entries",
            ));
        }
        let retained_bytes = next
            .entries()
            .map(|entry| entry.path.as_os_str().len())
            .sum::<usize>()
            + next
                .issues()
                .iter()
                .map(|issue| issue.path.as_os_str().len() + issue.message.len())
                .sum::<usize>();
        if retained_bytes > storage::MAX_MATERIALIZED_BYTES as usize {
            return Err(Error::limit(
                "indexed scan with retained entries",
                storage::MAX_MATERIALIZED_BYTES,
                "path and issue bytes",
            ));
        }
        Ok(Update {
            root,
            expected,
            changes: writer::Changes::Refresh(Box::new(writer::Refresh::prepare(
                records,
                &next,
                &tree.observations,
                subtree,
                parent,
            ))),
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
}

/// A pinned database read transaction and its global watermark.
pub struct Read {
    connection: rusqlite::Connection,
    watermark: Revision,
}

impl Read {
    pub fn watermark(&self) -> Revision {
        self.watermark
    }
}
