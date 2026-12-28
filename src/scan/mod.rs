//! Native, read-only filesystem observations and their in-memory snapshot provider.

#[cfg_attr(
    windows,
    allow(
        dead_code,
        reason = "the bounded worker pipeline is used on non-Windows hosts"
    )
)]
mod bounded_pipeline;
pub mod direct_mft;
pub mod dust;
mod dust_adapter;
pub(crate) mod internal_paths;
mod native;
pub mod ntfs;
#[allow(
    unused_imports,
    reason = "direct-MFT service integration consumes this seam"
)]
pub(crate) use ntfs::verified_mft_link_observation;
#[cfg(windows)]
pub(crate) use ntfs::{DirectRootSelection, full_volume_record_capacity};
#[allow(
    unused_imports,
    reason = "resumable daemon MFT initial scan consumes these exports"
)]
pub(crate) use ntfs::{
    MftCompletion, MftEmittedEntry, MftScanPhase, MftStep, MftStepProgress, ResumableMftScan,
};
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
#[allow(unused_imports, reason = "direct-MFT service source integration")]
pub(crate) use ntfs::{PinnedScopedIndex, RootVerificationFlow};
#[cfg(all(windows, feature = "ntfs-root-proof-tests"))]
#[doc(hidden)]
pub use ntfs::{probe_windows_retained_root_path, probe_windows_root_volume_binding};
mod parallel;
pub use dust_adapter::DustSnapshotProvider;
pub mod preview;
pub mod progressive;
pub mod reconcile;
mod root_preview;
#[cfg(windows)]
mod windows_dirinfo;
#[cfg(windows)]
mod windows_dirscan;
#[cfg(windows)]
mod windows_dirscan_parallel;
#[cfg(windows)]
pub(crate) use native::file_identity;
pub(crate) use native::observe as observe_file;

use std::{
    borrow::Cow,
    collections::{HashMap, HashSet, VecDeque},
    fs, io,
    ops::ControlFlow,
    path::{Path, PathBuf},
    sync::{Mutex, mpsc},
    thread,
    time::{Duration, Instant, SystemTime},
};

use crate::accounting::{incomplete, sum};
use crate::index::staging::DiskTree;
use crate::operation_metrics::{Count, Distribution, Size};
use crate::snapshot::{
    ByteAttribution, ByteSizes, Bytes, Counts, Coverage, Entry, EntryId, EntryKind,
    LocalSnapshotProvider, ObjectId, ScanIssue, Snapshot, SnapshotTimes,
};
use crate::telemetry::{self, KeyValue, Outcome, Severity};

static ENTRIES: Count = Count::new("zdirstat.scan.entries", "{entry}");
static BYTES: Size = Size::new("zdirstat.scan.bytes", "By");
static ISSUES: Count = Count::new("zdirstat.scan.issues", "{issue}");
static PARTIAL: Count = Count::new("zdirstat.scan.partial", "{scan}");
static THROUGHPUT: Distribution = Distribution::new("zdirstat.scan.throughput", "{entry}/s");
static NTFS_ATTEMPTS: Count = Count::new("zdirstat.scan.ntfs.attempts", "{scan}");
static NTFS_FALLBACKS: Count = Count::new("zdirstat.scan.ntfs.fallbacks", "{scan}");
static NTFS_DURATION: Distribution = Distribution::seconds("zdirstat.scan.ntfs.duration");
static NTFS_ENTRIES: Count = Count::new("zdirstat.scan.ntfs.entries", "{entry}");
static NTFS_ISSUES: Count = Count::new("zdirstat.scan.ntfs.issues", "{issue}");
static MANAGED_NTFS_FALLBACKS: Count = Count::new("zdirstat.daemon.ntfs.fallbacks", "{selection}");

#[doc(hidden)]
pub const MANAGED_MFT_FALLBACK_REASON: &str = "direct MFT unavailable";

/// Record a managed direct-MFT selection that chose the walk backend,
/// including when that backend was already active.
/// Attribute values are fixed and never contain a path or an OS error string.
#[doc(hidden)]
pub fn record_managed_mft_fallback() {
    MANAGED_NTFS_FALLBACKS.add(
        1,
        &[
            KeyValue::new("backend.selected", "walk"),
            KeyValue::new("fallback.reason", MANAGED_MFT_FALLBACK_REASON),
        ],
    );
}

fn record_scan_metrics(
    operation: &telemetry::Operation,
    scope: &'static str,
    counts: [u64; 4],
    mut issue_count: u64,
    elapsed: Duration,
    snapshot: Option<&Snapshot>,
) {
    let scope = KeyValue::new("scan.scope", scope);
    for (kind, count) in ["file", "directory", "symlink", "other"]
        .into_iter()
        .zip(counts)
    {
        ENTRIES.add(count, &[scope.clone(), KeyValue::new("entry.kind", kind)]);
    }
    if elapsed.as_secs_f64() > 0.0 {
        THROUGHPUT.record(
            counts.iter().sum::<u64>() as f64 / elapsed.as_secs_f64(),
            std::slice::from_ref(&scope),
        );
    }
    if let Some(snapshot) = snapshot {
        issue_count = snapshot.issues().len() as u64;
        let root = snapshot.root();
        for (metric, bytes) in [
            ("apparent", root.subtree_bytes.apparent),
            ("allocated", root.subtree_bytes.allocated),
        ] {
            if let Bytes::Known(value) | Bytes::Partial(value) = bytes {
                BYTES.record(
                    value,
                    &[scope.clone(), KeyValue::new("byte.metric", metric)],
                );
            }
        }
        if root.coverage != Coverage::Complete {
            PARTIAL.add(1, std::slice::from_ref(&scope));
            operation.event(
                Severity::Warn,
                "scan incomplete",
                &[
                    scope.clone(),
                    KeyValue::new("scan.coverage", root.coverage.as_str()),
                ],
            );
        }
    }
    ISSUES.add(issue_count, &[scope]);
}
pub(crate) const UNFENCED_NTFS_ISSUE: &str =
    "NTFS scan is provisional: journal continuity was not verified";

const BATCH_SIZE: usize = 32;
const MAX_WORKERS: usize = 8;
const ZERO: ByteSizes = ByteSizes {
    apparent: Bytes::Known(0),
    allocated: Bytes::Known(0),
};

/// A direct observation before snapshot-wide hard-link attribution.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Observation {
    pub path: PathBuf,
    pub kind: EntryKind,
    pub object: Option<ObjectId>,
    /// Native link count, including names outside the scan root, when available.
    pub links: Option<u64>,
    pub bytes: ByteSizes,
    pub observed_at: SystemTime,
    pub modified_at: Option<SystemTime>,
    pub created_at: Option<SystemTime>,
}

impl Observation {
    /// Whether this observation supplies a complete apparent size for a file.
    pub fn has_known_file_size(&self) -> bool {
        self.kind == EntryKind::File
            && matches!(self.bytes.apparent, crate::snapshot::Bytes::Known(_))
    }
}

#[derive(Debug, Clone, Copy)]
pub enum ScanEvent<'a> {
    Started(&'a Path),
    /// The selected provider is starting; it can still fall back before observations.
    ProviderStarting(&'static str),
    /// A provider successfully completed its scan.
    Provider(&'static str),
    /// Raw MFT record slots processed; these are not file counts.
    MftProgress {
        processed: u64,
        total: u64,
        verifying: bool,
    },
    /// A discovery heartbeat that permits cancellation without claiming a file count.
    Discovering,
    /// A regular file discovered by directory enumeration; further files may be found.
    FileFound,
    /// File discovery is complete; the number of files found will not increase.
    DiscoveryFinished,
    /// The MFT attempt was abandoned before observations; discard its start and progress events.
    Fallback,
    /// A bounded, path-free explanation for the abandoned MFT attempt.
    FallbackReason(&'static str),
    /// All discovery and metadata jobs completed; snapshot accounting follows.
    TraversalFinished,
    Observed(&'a Observation),
    Issue(&'a ScanIssue),
    /// Completion of this directory's own enumeration. Descendants can still be pending.
    /// Unobserved coverage invalidates any provisional children emitted for this directory.
    DirectoryFinished {
        path: &'a Path,
        coverage: Coverage,
    },
}

pub(crate) struct ScanTree {
    pub snapshot: Snapshot,
    #[allow(
        dead_code,
        reason = "retained for index consumers that need direct scan metadata"
    )]
    pub observations: HashMap<EntryId, (Coverage, Option<u64>)>,
}

fn publish_provider<T>(
    value: T,
    provider: &'static str,
    on_event: &mut impl FnMut(ScanEvent<'_>) -> ControlFlow<()>,
) -> io::Result<T> {
    if on_event(ScanEvent::Provider(provider)).is_break() {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "filesystem scan cancelled",
        ));
    }
    Ok(value)
}

fn start_provider(
    provider: &'static str,
    on_event: &mut impl FnMut(ScanEvent<'_>) -> ControlFlow<()>,
) -> io::Result<()> {
    if on_event(ScanEvent::ProviderStarting(provider)).is_break() {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "filesystem scan cancelled",
        ));
    }
    Ok(())
}

fn report_mft_fallback(
    error: &io::Error,
    on_event: &mut impl FnMut(ScanEvent<'_>) -> ControlFlow<()>,
) -> io::Result<()> {
    eprintln!("zdirstat: NTFS MFT fallback: {error}");
    let reason = match error.kind() {
        io::ErrorKind::PermissionDenied => "raw volume access was denied",
        io::ErrorKind::Unsupported => "volume or capability is unsupported",
        _ => "MFT access or validation failed",
    };
    if on_event(ScanEvent::Fallback).is_break()
        || on_event(ScanEvent::FallbackReason(reason)).is_break()
    {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "filesystem scan cancelled",
        ));
    }
    Ok(())
}

/// Native traversal retained on disk for index reconciliation. Unlike a
/// `ScanTree`, this has not constructed or accounted an in-memory snapshot.
pub(crate) struct StagedScan {
    pub stage: DiskTree,
    pub issues: Vec<ScanIssue>,
    pub failed_paths: HashSet<PathBuf>,
    pub root_error: Option<io::Error>,
    pub times: SnapshotTimes,
}

pub(crate) enum PriorSnapshot<'a> {
    Ready(Option<&'a Snapshot>),
}

impl<'a> PriorSnapshot<'a> {
    fn load(self) -> io::Result<Option<Cow<'a, Snapshot>>> {
        match self {
            Self::Ready(snapshot) => Ok(snapshot.map(Cow::Borrowed)),
        }
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct NativeSnapshotProvider;

impl LocalSnapshotProvider for NativeSnapshotProvider {
    type Error = io::Error;

    fn open(&self, root: &Path) -> io::Result<Snapshot> {
        self.scan(root, None, |_| ControlFlow::Continue(()))
    }
}

impl NativeSnapshotProvider {
    pub(crate) fn scan_index_staged(
        &self,
        root: &Path,
        ancestors: &[Entry],
        worker_limit: usize,
        prefer_mft: bool,
        staging_directory: &Path,
        mut on_event: impl FnMut(ScanEvent<'_>) -> ControlFlow<()>,
    ) -> io::Result<StagedScan> {
        if !prefer_mft || !ancestors.is_empty() || !telemetry::enabled() {
            return self.scan_index_staged_impl(
                root,
                ancestors,
                worker_limit,
                prefer_mft,
                staging_directory,
                on_event,
            );
        }
        let started = Instant::now();
        let mut provider = "unknown";
        let mut fallback = false;
        let mut reason = "unknown";
        let mut cancelled = false;
        let mut counts = [0u64; 4];
        let mut issues = 0u64;
        let result = self.scan_index_staged_impl(
            root,
            ancestors,
            worker_limit,
            prefer_mft,
            staging_directory,
            |event| {
                match event {
                    ScanEvent::ProviderStarting(name) | ScanEvent::Provider(name) => {
                        provider = name
                    }
                    ScanEvent::Fallback => fallback = true,
                    ScanEvent::FallbackReason(value) => reason = value,
                    ScanEvent::Observed(observation) => {
                        let index = match observation.kind {
                            EntryKind::File => 0,
                            EntryKind::Directory => 1,
                            EntryKind::Symlink => 2,
                            EntryKind::Other => 3,
                        };
                        counts[index] += 1;
                    }
                    ScanEvent::Issue(_) => issues += 1,
                    _ => {}
                }
                let flow = on_event(event);
                cancelled |= flow.is_break();
                flow
            },
        );
        let outcome = if cancelled
            || result
                .as_ref()
                .is_err_and(|error| error.kind() == io::ErrorKind::Interrupted)
        {
            "cancelled"
        } else if result.is_ok() {
            "success"
        } else {
            "error"
        };
        let attributes = [
            KeyValue::new("scan.provider", provider),
            KeyValue::new("scan.outcome", outcome),
        ];
        NTFS_ATTEMPTS.add(1, &attributes);
        NTFS_DURATION.record(started.elapsed().as_secs_f64(), &attributes);
        if fallback {
            NTFS_FALLBACKS.add(
                1,
                &[
                    KeyValue::new("scan.provider", provider),
                    KeyValue::new("scan.outcome", outcome),
                    KeyValue::new("scan.fallback_reason", reason),
                ],
            );
        }
        for (kind, count) in ["file", "directory", "symlink", "other"]
            .into_iter()
            .zip(counts)
        {
            NTFS_ENTRIES.add(
                count,
                &[
                    KeyValue::new("scan.provider", provider),
                    KeyValue::new("entry.kind", kind),
                ],
            );
        }
        NTFS_ISSUES.add(issues, &attributes);
        result
    }

    fn scan_index_staged_impl(
        &self,
        root: &Path,
        ancestors: &[Entry],
        worker_limit: usize,
        prefer_mft: bool,
        staging_directory: &Path,
        mut on_event: impl FnMut(ScanEvent<'_>) -> ControlFlow<()>,
    ) -> io::Result<StagedScan> {
        if prefer_mft && ancestors.is_empty() {
            start_provider("ntfs-mft", &mut on_event)?;
            let mut emitted = false;
            let result = ntfs::scan_staged(root, worker_limit, staging_directory, |event| {
                emitted |= !matches!(event, ScanEvent::MftProgress { .. });
                on_event(event)
            });
            match result {
                Ok(scan) => {
                    if on_event(ScanEvent::Provider("ntfs-mft")).is_break() {
                        return Err(io::Error::new(
                            io::ErrorKind::Interrupted,
                            "filesystem scan cancelled",
                        ));
                    }
                    return Ok(scan);
                }
                Err(error) if !emitted && error.kind() != io::ErrorKind::Interrupted => {
                    report_mft_fallback(&error, &mut on_event)?;
                }
                Err(error) => return Err(error),
            }
        }
        start_provider("walk", &mut on_event)?;
        let scan = self.scan_walk_staged(
            root,
            ancestors,
            worker_limit,
            staging_directory,
            &mut on_event,
        )?;
        publish_provider(scan, "walk", &mut on_event)
    }

    pub(crate) fn scan_walk_staged(
        &self,
        root: &Path,
        ancestors: &[Entry],
        worker_limit: usize,
        staging_directory: &Path,
        mut on_event: impl FnMut(ScanEvent<'_>) -> ControlFlow<()>,
    ) -> io::Result<StagedScan> {
        if !telemetry::enabled() {
            return self.scan_walk_staged_impl(
                root,
                ancestors,
                worker_limit,
                staging_directory,
                on_event,
            );
        }
        let (operation_name, scope) = if ancestors.is_empty() {
            ("scan", "root")
        } else {
            ("scan.subtree", "subtree")
        };
        let operation = telemetry::operation(operation_name);
        let attached = operation.attach();
        let started = Instant::now();
        let mut counts = [0_u64; 4];
        let mut issue_count = 0;
        let mut partial = false;
        let mut cancelled = false;
        let result =
            self.scan_walk_staged_impl(root, ancestors, worker_limit, staging_directory, |event| {
                match &event {
                    ScanEvent::Observed(observation) => {
                        let index = match observation.kind {
                            EntryKind::File => 0,
                            EntryKind::Directory => 1,
                            EntryKind::Symlink => 2,
                            EntryKind::Other => 3,
                        };
                        counts[index] += 1;
                    }
                    ScanEvent::Issue(_) => {
                        issue_count += 1;
                        partial = true;
                    }
                    ScanEvent::DirectoryFinished { coverage, .. }
                        if *coverage != Coverage::Complete =>
                    {
                        partial = true
                    }
                    _ => {}
                }
                let flow = on_event(event);
                cancelled |= flow.is_break();
                flow
            });
        let scope = KeyValue::new("scan.scope", scope);
        let elapsed = started.elapsed().as_secs_f64();
        for (kind, count) in ["file", "directory", "symlink", "other"]
            .into_iter()
            .zip(counts)
        {
            ENTRIES.add(count, &[scope.clone(), KeyValue::new("entry.kind", kind)]);
        }
        if elapsed > 0.0 {
            THROUGHPUT.record(
                counts.iter().sum::<u64>() as f64 / elapsed,
                std::slice::from_ref(&scope),
            );
        }
        if let Ok(scan) = &result {
            issue_count = scan.issues.len() as u64;
        }
        if partial {
            PARTIAL.add(1, std::slice::from_ref(&scope));
            operation.event(
                Severity::Warn,
                "scan incomplete",
                std::slice::from_ref(&scope),
            );
        }
        ISSUES.add(issue_count, &[scope]);
        drop(attached);
        operation.finish(if cancelled {
            Outcome::Cancelled
        } else if result.is_ok() {
            Outcome::Success
        } else {
            Outcome::Error
        });
        result
    }

    fn scan_walk_staged_impl(
        &self,
        root: &Path,
        ancestors: &[Entry],
        worker_limit: usize,
        staging_directory: &Path,
        mut on_event: impl FnMut(ScanEvent<'_>) -> ControlFlow<()>,
    ) -> io::Result<StagedScan> {
        let started_at = SystemTime::now();
        let root = absolute_root(root)?;
        for ancestor in ancestors {
            check_directory(ancestor)?;
        }
        let mut scan = Scan::new(&mut on_event);
        scan.enclosing = ancestors;
        scan.stage = Some(DiskTree::new(staging_directory)?);
        scan.emit(ScanEvent::Started(&root));
        let mut root_error = None;
        if !scan.cancelled {
            match native::observe(&root) {
                Ok((observation, issues)) => {
                    scan.add(None, observation, issues);
                    scan.walk(worker_limit)?;
                    scan.emit(ScanEvent::DiscoveryFinished);
                    scan.emit(ScanEvent::TraversalFinished);
                }
                Err(error) => {
                    scan.issue(&root, &error);
                    root_error = Some(error);
                }
            }
        }
        if scan.cancelled {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "filesystem scan cancelled",
            ));
        }
        let stage = scan.stage.take().expect("staged scan owns a disk stage");
        if root_error.is_none() && stage.find(&root)?.is_none() {
            return Err(io::Error::other("scan staging is missing its root"));
        }
        for ancestor in ancestors {
            check_directory(ancestor)?;
        }
        let finished_at = SystemTime::now();
        Ok(StagedScan {
            stage,
            issues: scan.issues,
            failed_paths: scan.failed_paths,
            root_error,
            times: SnapshotTimes {
                started_at,
                finished_at,
                reference_at: finished_at,
            },
        })
    }

    /// Prefer raw NTFS records and fall back to ordinary traversal when the
    /// selected volume cannot be opened or decoded safely.
    pub fn scan_with_ntfs(
        &self,
        root: &Path,
        previous: Option<&Snapshot>,
        mut on_event: impl FnMut(ScanEvent<'_>) -> ControlFlow<()>,
    ) -> io::Result<Snapshot> {
        if !telemetry::enabled() {
            return self.scan_with_ntfs_impl(root, previous, on_event);
        }
        let operation = telemetry::operation("scan.ntfs");
        let attached = operation.attach();
        let started = Instant::now();
        let mut provider = "unknown";
        let mut fallback = false;
        let mut fallback_reason = "unknown";
        let mut cancelled = false;
        let mut counts = [0u64; 4];
        let mut issues = 0u64;
        let result = self.scan_with_ntfs_impl(root, previous, |event| {
            match event {
                ScanEvent::ProviderStarting(name) | ScanEvent::Provider(name) => provider = name,
                ScanEvent::Fallback => fallback = true,
                ScanEvent::FallbackReason(reason) => fallback_reason = reason,
                ScanEvent::Observed(observation) => {
                    let index = match observation.kind {
                        EntryKind::File => 0,
                        EntryKind::Directory => 1,
                        EntryKind::Symlink => 2,
                        EntryKind::Other => 3,
                    };
                    counts[index] += 1;
                }
                ScanEvent::Issue(_) => issues += 1,
                _ => {}
            }
            let flow = on_event(event);
            cancelled |= flow.is_break();
            flow
        });
        if provider == "unknown" && fallback && result.is_ok() {
            provider = "walk";
        }
        let outcome = if cancelled
            || result
                .as_ref()
                .is_err_and(|error| error.kind() == io::ErrorKind::Interrupted)
        {
            "cancelled"
        } else if result.is_ok() {
            "success"
        } else {
            "error"
        };
        let attributes = [
            KeyValue::new("scan.provider", provider),
            KeyValue::new("scan.outcome", outcome),
        ];
        NTFS_ATTEMPTS.add(1, &attributes);
        NTFS_DURATION.record(started.elapsed().as_secs_f64(), &attributes);
        if fallback {
            NTFS_FALLBACKS.add(
                1,
                &[
                    KeyValue::new("scan.provider", provider),
                    KeyValue::new("scan.outcome", outcome),
                    KeyValue::new("scan.fallback_reason", fallback_reason),
                ],
            );
        }
        for (kind, count) in ["file", "directory", "symlink", "other"]
            .into_iter()
            .zip(counts)
        {
            NTFS_ENTRIES.add(
                count,
                &[
                    attributes[0].clone(),
                    attributes[1].clone(),
                    KeyValue::new("entry.kind", kind),
                ],
            );
        }
        NTFS_ISSUES.add(issues, &attributes);
        drop(attached);
        operation.finish(match outcome {
            "cancelled" => Outcome::Cancelled,
            "success" => Outcome::Success,
            _ => Outcome::Error,
        });
        result
    }

    fn scan_with_ntfs_impl(
        &self,
        root: &Path,
        previous: Option<&Snapshot>,
        mut on_event: impl FnMut(ScanEvent<'_>) -> ControlFlow<()>,
    ) -> io::Result<Snapshot> {
        start_provider("ntfs-mft", &mut on_event)?;
        let mut emitted = false;
        let result = ntfs::scan(root, previous, MAX_WORKERS, |event| {
            emitted |= !matches!(
                event,
                ScanEvent::MftProgress { .. }
                    | ScanEvent::Started(_)
                    | ScanEvent::Discovering
                    | ScanEvent::FileFound
            );
            on_event(event)
        });
        match result {
            Err(error) if !emitted && error.kind() != io::ErrorKind::Interrupted => {
                report_mft_fallback(&error, &mut on_event)?;
                #[cfg(windows)]
                {
                    start_provider("windows-directory", &mut on_event)?;
                    let mut published = false;
                    let mut callback = |event: ScanEvent<'_>| {
                        published |= !matches!(
                            event,
                            ScanEvent::Started(_)
                                | ScanEvent::Discovering
                                | ScanEvent::FileFound
                                | ScanEvent::MftProgress { .. }
                        );
                        on_event(event)
                    };
                    let workers = thread::available_parallelism()
                        .map_or(1, |value| value.get().saturating_mul(2))
                        .min(32);
                    let fast = if workers > 1 {
                        windows_dirscan_parallel::scan(root, previous, workers, &mut callback)
                    } else {
                        windows_dirscan::scan(root, previous, &mut callback)
                    };
                    match fast {
                        Ok(tree) => {
                            return publish_provider(
                                tree.snapshot,
                                "windows-directory",
                                &mut on_event,
                            );
                        }
                        Err(error) if published || error.kind() == io::ErrorKind::Interrupted => {
                            return Err(error);
                        }
                        Err(_) => {
                            if on_event(ScanEvent::Fallback).is_break() {
                                return Err(io::Error::new(
                                    io::ErrorKind::Interrupted,
                                    "filesystem scan cancelled",
                                ));
                            }
                        }
                    }
                }
                start_provider("walk", &mut on_event)?;
                let mut cancelled = false;
                let snapshot = self.scan(root, previous, |event| {
                    let result = on_event(event);
                    cancelled |= result.is_break();
                    result
                })?;
                if cancelled {
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "filesystem scan cancelled",
                    ));
                }
                publish_provider(snapshot, "walk", &mut on_event)
            }
            Ok(tree) => publish_provider(tree.snapshot, "ntfs-mft", &mut on_event),
            Err(error) => Err(error),
        }
    }

    /// Stream provisional observations and freeze the result. Breaking from the callback
    /// stops all further callbacks. An interrupted traversal records an Interrupted issue
    /// in the returned snapshot if the root is available.
    /// Pass a prior snapshot of the same root to preserve IDs and recover stale entries.
    pub fn scan(
        &self,
        root: &Path,
        previous: Option<&Snapshot>,
        on_event: impl FnMut(ScanEvent<'_>) -> ControlFlow<()>,
    ) -> io::Result<Snapshot> {
        self.scan_with_ancestors(
            root,
            PriorSnapshot::Ready(previous),
            &[],
            MAX_WORKERS,
            None,
            on_event,
        )
        .map(|tree| tree.snapshot)
    }

    /// Scan `root` while stopping directory recursion once `max_depth` levels
    /// below `root` have been reached (`None` recurses to unlimited depth).
    pub fn scan_with_max_depth(
        &self,
        root: &Path,
        max_depth: Option<usize>,
        on_event: impl FnMut(ScanEvent<'_>) -> ControlFlow<()>,
    ) -> io::Result<Snapshot> {
        self.scan_impl(
            root,
            PriorSnapshot::Ready(None),
            &[],
            MAX_WORKERS,
            None,
            max_depth,
            on_event,
        )
        .map(|tree| tree.snapshot)
    }

    pub(crate) fn scan_with_ancestors(
        &self,
        root: &Path,
        previous: PriorSnapshot<'_>,
        ancestors: &[Entry],
        worker_limit: usize,
        staging_directory: Option<&Path>,
        mut on_event: impl FnMut(ScanEvent<'_>) -> ControlFlow<()>,
    ) -> io::Result<ScanTree> {
        if !telemetry::enabled() {
            return self.scan_impl(
                root,
                previous,
                ancestors,
                worker_limit,
                staging_directory,
                None,
                on_event,
            );
        }
        let (operation, scope) = if ancestors.is_empty() {
            ("scan", "root")
        } else {
            ("scan.subtree", "subtree")
        };
        let operation = telemetry::operation(operation);
        let attached = operation.attach();
        let started = Instant::now();
        let mut counts = [0_u64; 4];
        let mut issue_count = 0;
        let mut cancelled = false;
        let result = self.scan_impl(
            root,
            previous,
            ancestors,
            worker_limit,
            staging_directory,
            None,
            |event| {
                match &event {
                    ScanEvent::Observed(observation) => {
                        let index = match observation.kind {
                            EntryKind::File => 0,
                            EntryKind::Directory => 1,
                            EntryKind::Symlink => 2,
                            EntryKind::Other => 3,
                        };
                        counts[index] += 1;
                    }
                    ScanEvent::Issue(_) => issue_count += 1,
                    _ => {}
                }
                let flow = on_event(event);
                cancelled |= flow.is_break();
                flow
            },
        );
        record_scan_metrics(
            &operation,
            scope,
            counts,
            issue_count,
            started.elapsed(),
            result.as_ref().ok().map(|tree| &tree.snapshot),
        );
        drop(attached);
        operation.finish(if cancelled {
            Outcome::Cancelled
        } else if result.is_ok() {
            Outcome::Success
        } else {
            Outcome::Error
        });
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn scan_impl(
        &self,
        root: &Path,
        previous: PriorSnapshot<'_>,
        ancestors: &[Entry],
        worker_limit: usize,
        staging_directory: Option<&Path>,
        max_depth: Option<usize>,
        mut on_event: impl FnMut(ScanEvent<'_>) -> ControlFlow<()>,
    ) -> io::Result<ScanTree> {
        let started_at = SystemTime::now();
        let root = absolute_root(root)?;
        if matches!(&previous, PriorSnapshot::Ready(Some(snapshot)) if snapshot.root().path != root)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "previous snapshot is for a different scan root",
            ));
        }
        for ancestor in ancestors {
            check_directory(ancestor)?;
        }
        let mut scan = Scan::new(&mut on_event);
        scan.enclosing = ancestors;
        scan.max_depth = max_depth;
        scan.stage = staging_directory.map(DiskTree::new).transpose()?;
        scan.emit(ScanEvent::Started(&root));
        let mut root_error = None;
        if !scan.cancelled {
            match native::observe(&root) {
                Ok((observation, issues)) => {
                    scan.add(None, observation, issues);
                    scan.walk(worker_limit)?;
                    scan.emit(ScanEvent::DiscoveryFinished);
                    scan.emit(ScanEvent::TraversalFinished);
                }
                Err(error) => {
                    scan.issue(&root, &error);
                    root_error = Some(error);
                }
            }
        }
        if scan.cancelled {
            let error = io::Error::new(io::ErrorKind::Interrupted, "filesystem scan cancelled");
            if staging_directory.is_some() {
                return Err(error);
            }
            scan.issue(&root, &error);
            root_error = Some(error);
        }
        if root_error.is_none()
            && let Some(stage) = &scan.stage
            && stage.find(&root)?.is_none()
        {
            return Err(io::Error::other("scan staging is missing its root"));
        }
        let previous = previous.load()?;
        if previous.is_none()
            && let Some(error) = root_error
            && (!scan.cancelled || scan.nodes.is_empty())
        {
            return Err(error);
        }
        for ancestor in ancestors {
            check_directory(ancestor)?;
        }
        scan.finish(previous.as_deref(), started_at)
    }
}

fn absolute_root(root: &Path) -> io::Result<PathBuf> {
    if root.as_os_str().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "empty scan root",
        ));
    }
    // Preserve native names and parent components. Remove trailing separators
    // so observing a symlink root has the same no-follow behavior as a child.
    Ok(std::path::absolute(root)?.components().collect())
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct Node {
    pub(crate) entry: Entry,
    pub(crate) links: Option<u64>,
    pub(crate) parent: Option<usize>,
    pub(crate) retain_missing: bool,
}

impl Node {
    pub(crate) fn path(&self) -> &Path {
        &self.entry.path
    }
}

type StatResult = (PathBuf, bool, io::Result<(Observation, Vec<io::Error>)>);

pub(super) struct DirectoryChild {
    name: std::ffi::OsString,
    is_file: Option<bool>,
    metadata: Option<fs::Metadata>,
}

impl DirectoryChild {
    fn from_entry(entry: fs::DirEntry) -> Self {
        // Windows directory enumeration already supplies metadata for ordinary
        // entries; reuse it instead of repeating the path lookup in a worker.
        #[cfg(windows)]
        let metadata = entry.metadata().ok();
        #[cfg(not(windows))]
        let metadata = None;
        Self {
            is_file: entry.file_type().ok().map(|kind| kind.is_file()),
            name: entry.file_name(),
            metadata,
        }
    }
}

/// Enumerate paths for resumable scans using the same Windows backup-access
/// fallback as the foreground scanner. Keep the ordinary path lazy and avoid
/// prefetching metadata, since the service observes each child separately.
pub(crate) fn directory_paths(
    path: &Path,
) -> io::Result<Box<dyn Iterator<Item = io::Result<PathBuf>>>> {
    // Listing an empty directory can succeed with read permission alone on
    // Unix. Require search permission before treating it as fully observed.
    #[cfg(unix)]
    fs::metadata(path.join("."))?;
    match fs::read_dir(path) {
        Ok(entries) => Ok(Box::new(
            entries.map(|entry| entry.map(|entry| entry.path())),
        )),
        #[cfg(windows)]
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            let parent = path.to_owned();
            Ok(Box::new(native::read_dir(path)?.map(move |child| {
                child.map(|child| parent.join(child.name))
            })))
        }
        Err(error) => Err(error),
    }
}

/// Check that a Windows scan root can actually be enumerated under the
/// effective token, including the scanner's backup-privilege retry.
#[cfg(windows)]
pub fn check_directory_access(path: &Path) -> io::Result<()> {
    let mut entries = directory_paths(path)?;
    if let Some(entry) = entries.next() {
        entry?;
    }
    Ok(())
}

struct Scan<'a, F> {
    on_event: &'a mut F,
    enclosing: &'a [Entry],
    max_depth: Option<usize>,
    cancelled: bool,
    nodes: Vec<Node>,
    stage: Option<DiskTree>,
    stage_error: Option<io::Error>,
    directories: VecDeque<usize>,
    issues: Vec<ScanIssue>,
    failed_paths: HashSet<PathBuf>,
}

impl<'a, F: FnMut(ScanEvent<'_>) -> ControlFlow<()>> Scan<'a, F> {
    fn new(on_event: &'a mut F) -> Self {
        Self {
            on_event,
            enclosing: &[],
            max_depth: None,
            cancelled: false,
            nodes: Vec::new(),
            stage: None,
            stage_error: None,
            directories: VecDeque::new(),
            issues: Vec::new(),
            failed_paths: HashSet::new(),
        }
    }

    fn node_depth(&self, mut parent: Option<usize>) -> io::Result<usize> {
        let mut depth = 0usize;
        while let Some(index) = parent {
            depth = depth.saturating_add(1);
            parent = match &self.stage {
                Some(stage) => stage.get(index)?.parent,
                None => self.nodes[index].parent,
            };
        }
        Ok(depth)
    }

    fn emit(&mut self, event: ScanEvent<'_>) {
        if !self.cancelled {
            self.cancelled = (self.on_event)(event).is_break();
        }
    }

    fn issue(&mut self, path: &Path, error: &io::Error) {
        let issue = ScanIssue {
            path: path.to_owned(),
            kind: error.kind(),
            message: error.to_string(),
        };
        self.emit(ScanEvent::Issue(&issue));
        self.issues.push(issue);
    }

    fn add(&mut self, parent: Option<usize>, observation: Observation, issues: Vec<io::Error>) {
        self.emit(ScanEvent::Observed(&observation));
        for issue in issues {
            self.issue(&observation.path, &issue);
        }
        let mut entry = Entry {
            id: EntryId(0),
            parent: None,
            path: observation.path,
            kind: observation.kind,
            object: observation.object,
            observed_bytes: observation.bytes,
            subtree_bytes: ZERO,
            descendants: Counts::default(),
            observed_at: Some(observation.observed_at),
            modified_at: observation.modified_at,
            created_at: observation.created_at,
            coverage: Coverage::Complete,
            stale: false,
        };
        let mut retain_missing = false;
        let mut pending = false;
        if entry.kind == EntryKind::Directory {
            entry.coverage = Coverage::Unobserved;
            let depth_capped = match self.max_depth {
                Some(limit) => match self.node_depth(parent) {
                    Ok(depth) => depth >= limit,
                    Err(error) => {
                        self.stage_error = Some(error);
                        self.cancelled = true;
                        return;
                    }
                },
                None => false,
            };
            if depth_capped {
                self.emit(ScanEvent::DirectoryFinished {
                    path: &entry.path,
                    coverage: Coverage::Unobserved,
                });
            } else {
                let reason = match self.directory_boundary(parent, entry.object) {
                    Ok(reason) => reason,
                    Err(error) => {
                        self.stage_error = Some(error);
                        self.cancelled = true;
                        return;
                    }
                };
                if let Some(reason) = reason {
                    self.issue(&entry.path, &io::Error::other(reason));
                    self.emit(ScanEvent::DirectoryFinished {
                        path: &entry.path,
                        coverage: Coverage::Unobserved,
                    });
                } else {
                    retain_missing = true;
                    pending = true;
                }
            }
        }
        let node = Node {
            entry,
            links: observation.links,
            parent,
            retain_missing,
        };
        if let Some(stage) = &mut self.stage {
            if !self.cancelled
                && let Err(error) = stage.append(&node, pending)
            {
                self.stage_error = Some(error);
                self.cancelled = true;
            }
        } else {
            if pending {
                self.directories.push_back(self.nodes.len());
            }
            self.nodes.push(node);
        }
    }

    fn node(&self, index: usize) -> io::Result<Node> {
        match &self.stage {
            Some(stage) => stage.get(index),
            None => Ok(self.nodes[index].clone()),
        }
    }

    fn next_directory(&mut self) -> io::Result<Option<(usize, Node)>> {
        match &self.stage {
            Some(stage) => stage.next_directory(),
            None => Ok(self
                .directories
                .pop_front()
                .map(|index| (index, self.nodes[index].clone()))),
        }
    }

    fn directory_boundary(
        &self,
        mut parent: Option<usize>,
        object: Option<ObjectId>,
    ) -> io::Result<Option<&'static str>> {
        let Some(object) = object else {
            return Ok(None);
        };
        let root_object = match self.enclosing.first() {
            Some(root) => root.object,
            None if self.stage.is_none() => self.nodes.first().and_then(|node| node.entry.object),
            None if self.stage.as_ref().map_or(self.nodes.len(), DiskTree::len) > 0 => {
                self.node(0)?.entry.object
            }
            None => None,
        };
        if root_object.is_some_and(|root| root.volume != object.volume) {
            return Ok(Some("directory is on a different filesystem"));
        }
        if self
            .enclosing
            .iter()
            .any(|entry| entry.object == Some(object))
        {
            return Ok(Some("directory repeats an ancestor filesystem object"));
        }
        while let Some(index) = parent {
            let ancestor = match &self.stage {
                Some(stage) => Cow::Owned(stage.get(index)?),
                None => Cow::Borrowed(&self.nodes[index]),
            };
            if ancestor.entry.object == Some(object) {
                return Ok(Some("directory repeats an ancestor filesystem object"));
            }
            parent = ancestor.parent;
        }
        Ok(None)
    }

    fn walk(&mut self, worker_limit: usize) -> io::Result<()> {
        if self.cancelled {
            return self.stage_error.take().map_or(Ok(()), Err);
        }
        if self.stage.is_none() {
            return parallel::walk(self, worker_limit);
        }
        let workers = thread::available_parallelism().map_or(1, |count| count.get());
        // One batch at a time bounds both queues and amortizes worker wakeups.
        let (send_paths, paths) = mpsc::channel::<(PathBuf, bool, Option<fs::Metadata>)>();
        let paths = Mutex::new(paths);
        let paths = &paths;
        let (results, read_results) = mpsc::channel();
        let worker_token = native::worker_token()?;
        thread::scope(move |scope| {
            for _ in 0..workers.min(MAX_WORKERS).min(worker_limit) {
                let results = results.clone();
                let token = worker_token.clone();
                scope.spawn(move || {
                    let identity_error = native::apply_worker_token(&token)
                        .err()
                        .map(|error| (error.kind(), error.to_string()));
                    loop {
                        let path = paths.lock().unwrap().recv();
                        let Ok((path, found, metadata)) = path else {
                            break;
                        };
                        let result = match &identity_error {
                            Some((kind, message)) => Err(io::Error::new(*kind, message.clone())),
                            None => native::observe_with_metadata(&path, metadata),
                        };
                        if results.send((path, found, result)).is_err() {
                            break;
                        }
                    }
                });
            }
            drop(results);
            while !self.cancelled {
                let Some((index, mut node)) = self.next_directory()? else {
                    break;
                };
                let path = node.entry.path.clone();
                let first_child = self.stage.as_ref().map_or(self.nodes.len(), DiskTree::len);
                let queued = self.directories.len();
                let status = self.read_directory(index, &node.entry, &send_paths, &read_results);
                if let Some(error) = self.stage_error.take() {
                    return Err(error);
                }
                let (coverage, retain_missing) = match status {
                    Ok(status) => status,
                    Err(error) => {
                        // Children from an invalidated enumeration were provisional.
                        if let Some(stage) = &mut self.stage {
                            stage.rewind(first_child)?;
                        } else {
                            self.nodes.truncate(first_child);
                            self.directories.truncate(queued);
                        }
                        node.entry.stale = true;
                        self.issue(&path, &error);
                        (Coverage::Unobserved, true)
                    }
                };
                node.retain_missing = retain_missing;
                node.entry.coverage = coverage;
                if let Some(stage) = &self.stage {
                    stage.finish_directory(index, &node)?;
                } else {
                    self.nodes[index] = node;
                }
                self.emit(ScanEvent::DirectoryFinished {
                    path: &path,
                    coverage,
                });
            }
            Ok(())
        })
    }

    fn read_directory(
        &mut self,
        parent: usize,
        directory: &Entry,
        send_paths: &mpsc::Sender<(PathBuf, bool, Option<fs::Metadata>)>,
        results: &mpsc::Receiver<StatResult>,
    ) -> io::Result<(Coverage, bool)> {
        let path = directory.path.as_path();
        check_directory(directory)?;
        // POSIX can list names with read permission alone. Resolve "." using
        // the effective credentials so an empty directory without search
        // permission cannot be mistaken for a completely observed one.
        #[cfg(unix)]
        fs::metadata(path.join("."))?;
        #[cfg(windows)]
        let listing = native::read_dir(path);
        #[cfg(not(windows))]
        let listing = fs::read_dir(path).map(|entries| {
            Box::new(entries.map(|entry| entry.map(DirectoryChild::from_entry)))
                as Box<dyn Iterator<Item = io::Result<DirectoryChild>>>
        });
        let mut children = match listing {
            Ok(children) => children,
            Err(error) => {
                check_directory(directory)?;
                self.issue(path, &error);
                return Ok((Coverage::Unobserved, true));
            }
        };
        let mut paths = Vec::with_capacity(BATCH_SIZE);
        let mut batch = Vec::with_capacity(BATCH_SIZE);
        let mut coverage = Coverage::Complete;
        let mut retain_missing = false;
        let mut reached_end = false;
        while !reached_end && !self.cancelled {
            for _ in 0..BATCH_SIZE {
                match children.next() {
                    Some(Ok(child)) => {
                        let child_path = path.join(&child.name);
                        if self
                            .stage
                            .as_ref()
                            .is_some_and(|stage| stage.owns_path(&child_path))
                        {
                            continue;
                        }
                        let found = child.is_file == Some(true);
                        if found {
                            self.emit(ScanEvent::FileFound);
                        }
                        paths.push((child_path, found, child.metadata));
                    }
                    Some(Err(error)) => {
                        coverage = Coverage::Partial;
                        retain_missing = true;
                        self.issue(path, &error);
                        if self.cancelled {
                            break;
                        }
                    }
                    None => {
                        reached_end = true;
                        break;
                    }
                }
            }
            // read_dir owns its enumeration handle, but workers resolve each child
            // by path. Validate the directory before scheduling and after collecting
            // the whole batch, before any result can reach a callback or the snapshot.
            check_directory(directory)?;
            if !self.cancelled && !paths.is_empty() {
                let pending = paths.len();
                for path in paths.drain(..) {
                    send_paths.send(path).unwrap();
                }
                batch.extend((0..pending).map(|_| results.recv().unwrap()));
                check_directory(directory)?;
            }
            for result in batch.drain(..) {
                if self.cancelled {
                    break;
                }
                if !self.record_child(parent, result) {
                    coverage = Coverage::Partial;
                }
            }
        }
        // A callback can change the directory after the final batch was validated.
        check_directory(directory)?;
        if self.cancelled {
            Ok((Coverage::Partial, true))
        } else {
            Ok((coverage, retain_missing))
        }
    }

    fn record_child(&mut self, parent: usize, (path, found, result): StatResult) -> bool {
        match result {
            Ok((observation, issues)) => {
                if !found && observation.kind == EntryKind::File {
                    self.emit(ScanEvent::FileFound);
                }
                let denied = issues
                    .iter()
                    .any(|error| error.kind() == io::ErrorKind::PermissionDenied);
                self.add(Some(parent), observation, issues);
                !denied
            }
            Err(error) => {
                self.issue(&path, &error);
                self.failed_paths.insert(path);
                false
            }
        }
    }

    fn finish(self, previous: Option<&Snapshot>, started_at: SystemTime) -> io::Result<ScanTree> {
        self.finish_inner(previous, started_at, false)
    }

    #[cfg(any(windows, test))]
    fn finish_with_observations(
        self,
        previous: Option<&Snapshot>,
        started_at: SystemTime,
    ) -> io::Result<ScanTree> {
        self.finish_inner(previous, started_at, true)
    }

    fn finish_inner(
        mut self,
        previous: Option<&Snapshot>,
        started_at: SystemTime,
        include_observations: bool,
    ) -> io::Result<ScanTree> {
        let staged = self.stage.is_some();
        if let Some(stage) = self.stage.take() {
            self.nodes = stage.into_snapshot_nodes()?;
        }
        if let Some(previous) = previous {
            self.retain(previous);
        }
        assign_ids(&mut self.nodes, previous)?;
        let observations = if staged || include_observations {
            self.nodes
                .iter()
                .filter(|node| !node.entry.stale)
                .map(|node| (node.entry.id, (node.entry.coverage, node.links)))
                .collect()
        } else {
            HashMap::new()
        };
        account(&mut self.nodes);
        let finished_at = SystemTime::now();
        let root = self.nodes[0].entry.id;
        let snapshot = Snapshot::new(
            root,
            self.nodes.into_iter().map(|node| node.entry),
            SnapshotTimes {
                started_at,
                finished_at,
                reference_at: finished_at,
            },
            ByteAttribution::OncePerObject,
            self.issues,
        )
        .map_err(io::Error::other)?;
        Ok(ScanTree {
            snapshot,
            observations,
        })
    }

    fn retain(&mut self, previous: &Snapshot) {
        let mut current: HashMap<_, _> = self
            .nodes
            .iter()
            .enumerate()
            .map(|(index, node)| (node.entry.path.clone(), index))
            .collect();
        let mut old_entries: Vec<_> = previous.entries().collect();
        old_entries.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        for entry in old_entries {
            if current.contains_key(&entry.path) {
                continue;
            }
            let parent = if let Some(old_parent) = entry.parent.and_then(|id| previous.entry(id)) {
                let Some(&parent) = current.get(&old_parent.path) else {
                    continue;
                };
                let node = &self.nodes[parent];
                if node.entry.kind != EntryKind::Directory
                    || !compatible_object(old_parent.object, node.entry.object)
                    || !(node.retain_missing || self.failed_paths.contains(&entry.path))
                {
                    continue;
                }
                Some(parent)
            } else {
                None
            };
            let mut entry = entry.clone();
            entry.stale = true;
            entry.coverage = Coverage::Unobserved;
            current.insert(entry.path.clone(), self.nodes.len());
            self.nodes.push(Node {
                entry,
                links: None,
                parent,
                retain_missing: true,
            });
        }
    }
}

fn compatible_object(old: Option<ObjectId>, new: Option<ObjectId>) -> bool {
    old.zip(new).is_none_or(|(old, new)| old == new)
}

pub(crate) fn check_directory(entry: &Entry) -> io::Result<()> {
    let (current, issues) = native::observe(&entry.path)?;
    if let Some(denied) = issues
        .into_iter()
        .find(|error| error.kind() == io::ErrorKind::PermissionDenied)
    {
        return Err(denied);
    }
    let same_directory = match (entry.object, current.object) {
        (Some(before), Some(after)) => before == after,
        (None, None) => {
            entry.created_at == current.created_at && entry.modified_at == current.modified_at
        }
        _ => false,
    };
    if current.kind != EntryKind::Directory || !same_directory {
        return Err(io::Error::other("directory changed during scan"));
    }
    Ok(())
}

pub(crate) fn assign_ids(nodes: &mut [Node], previous: Option<&Snapshot>) -> io::Result<()> {
    let previous_ids: HashMap<_, _> = previous
        .into_iter()
        .flat_map(Snapshot::entries)
        .map(|entry| (entry.path.as_path(), entry.id))
        .collect();
    let mut next_id = previous_ids.values().map(|id| id.0).max().unwrap_or(0);
    let mut new_entries = Vec::new();
    for (index, node) in nodes.iter_mut().enumerate() {
        if let Some(&id) = previous_ids.get(node.entry.path.as_path()) {
            node.entry.id = id;
        } else {
            new_entries.push(index);
        }
    }
    // Assign IDs by native path without reordering the parent-first traversal nodes.
    order_new_entries(nodes, &mut new_entries);
    for index in new_entries {
        next_id = next_id
            .checked_add(1)
            .ok_or_else(|| io::Error::other("entry ID exhausted"))?;
        nodes[index].entry.id = EntryId(next_id);
    }
    for index in 0..nodes.len() {
        nodes[index].entry.parent = nodes[index].parent.map(|parent| nodes[parent].entry.id);
    }
    Ok(())
}

/// A preorder traversal with siblings sorted by native filename has the same
/// order as sorting complete paths. Compare short sibling names instead of
/// repeatedly parsing their shared path prefixes. If a producer supplies an
/// unexpected tree shape, preserve the original full-path ordering.
fn order_new_entries(nodes: &[Node], new_entries: &mut Vec<usize>) {
    if new_entries.len() < 2 {
        return;
    }
    // A refresh with few new entries is cheaper to sort directly than to
    // build an index of the entire existing tree.
    if new_entries.len() <= 64 || new_entries.len().saturating_mul(8) < nodes.len() {
        new_entries.sort_unstable_by(|&a, &b| nodes[a].entry.path.cmp(&nodes[b].entry.path));
        return;
    }
    let mut children = vec![Vec::<(usize, &std::ffi::OsStr)>::new(); nodes.len()];
    let mut valid_tree = true;
    for (index, node) in nodes.iter().enumerate() {
        if index == 0 && node.parent.is_none() {
            continue;
        }
        let Some(parent) = node.parent.filter(|&parent| parent < index) else {
            valid_tree = false;
            break;
        };
        let Some(name) = node.entry.path.file_name() else {
            valid_tree = false;
            break;
        };
        if nodes[parent].entry.kind != EntryKind::Directory
            || node.entry.path.parent() != Some(nodes[parent].entry.path.as_path())
        {
            valid_tree = false;
            break;
        }
        children[parent].push((index, name));
    }
    if !valid_tree {
        new_entries.sort_unstable_by(|&a, &b| nodes[a].entry.path.cmp(&nodes[b].entry.path));
        return;
    }
    for siblings in &mut children {
        if siblings.len() > 1 {
            siblings.sort_unstable_by(|a, b| a.1.cmp(b.1));
        }
    }
    let mut is_new = vec![false; nodes.len()];
    for &index in new_entries.iter() {
        is_new[index] = true;
    }
    new_entries.clear();
    let mut stack = vec![0];
    while let Some(index) = stack.pop() {
        if is_new[index] {
            new_entries.push(index);
        }
        if nodes[index].entry.kind == EntryKind::Directory {
            let siblings = &children[index];
            stack.extend(siblings.iter().rev().map(|&(child, _)| child));
        }
    }
}

pub(crate) fn account(nodes: &mut [Node]) {
    // NOTE: zdirstat attributes each hard-linked filesystem object once
    // (`ByteAttribution::OncePerObject`) so shared hard links are not
    // double-counted in subtree totals. WinDirStat 2.9.3 has a bug where it
    // counts hard-linked paths multiple times, inflating totals on trees with
    // hard links (e.g. ~0.6 GiB higher on ~/src/ascii-chat).
    // TODO: Fix hard-link deduplication in WinDirStat and send them a pull request.
    let mut owners: rustc_hash::FxHashMap<ObjectId, usize> =
        rustc_hash::FxHashMap::with_capacity_and_hasher(nodes.len(), rustc_hash::FxBuildHasher);
    for (index, node) in nodes.iter().enumerate() {
        let entry = &node.entry;
        if let (EntryKind::File, Some(object)) = (entry.kind, entry.object) {
            let owner = owners.entry(object).or_insert(index);
            let current = &nodes[*owner].entry;
            if (entry.stale, &entry.path) < (current.stale, &current.path) {
                *owner = index;
            }
        }
    }
    // Ownership is fixed now. Mark the selected nodes so aggregation does not
    // hash every file identity a second time, and release the map early.
    let mut charged = vec![false; nodes.len()];
    for &index in owners.values() {
        charged[index] = true;
    }
    drop(owners);
    // A subtree with no chargeable files makes no contribution to its parent.
    // An actual file with a measured zero is a contribution.
    let mut totals = vec![None; nodes.len()];
    for node in nodes.iter_mut() {
        node.entry.descendants = Counts::default();
    }
    for index in (0..nodes.len()).rev() {
        let (ancestors, rest) = nodes.split_at_mut(index);
        let node = &mut rest[0];
        let entry = &mut node.entry;
        if entry.kind == EntryKind::File {
            totals[index] = match entry.object {
                Some(_) if charged[index] => Some(entry.observed_bytes),
                None => Some(incomplete(entry.observed_bytes)),
                _ => None,
            };
        }
        let contribution = totals[index].map(|total| {
            if entry.coverage == Coverage::Complete {
                total
            } else {
                incomplete(total)
            }
        });
        entry.subtree_bytes = contribution.unwrap_or(if entry.coverage == Coverage::Complete {
            ZERO
        } else {
            ByteSizes {
                apparent: Bytes::Unknown,
                allocated: Bytes::Unknown,
            }
        });
        let Some(parent_index) = node.parent else {
            continue;
        };
        let parent = &mut ancestors[parent_index].entry;
        parent.descendants.files +=
            entry.descendants.files + u64::from(entry.kind == EntryKind::File);
        parent.descendants.directories +=
            entry.descendants.directories + u64::from(entry.kind == EntryKind::Directory);
        if let Some(bytes) = contribution {
            totals[parent_index] = Some(totals[parent_index].map_or(bytes, |total| ByteSizes {
                apparent: sum(total.apparent, bytes.apparent),
                allocated: sum(total.allocated, bytes.allocated),
            }));
        }
        if entry.coverage != Coverage::Complete && parent.coverage == Coverage::Complete {
            parent.coverage = Coverage::Partial;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelling_provider_notification_discards_the_result() {
        let mut cancel = |event: ScanEvent<'_>| match event {
            ScanEvent::Provider("ntfs-mft") => ControlFlow::Break(()),
            _ => ControlFlow::Continue(()),
        };
        assert_eq!(
            publish_provider((), "ntfs-mft", &mut cancel)
                .unwrap_err()
                .kind(),
            io::ErrorKind::Interrupted
        );
        let mut continue_scan = |_: ScanEvent<'_>| ControlFlow::Continue(());
        assert_eq!(
            publish_provider(7, "ntfs-mft", &mut continue_scan).unwrap(),
            7
        );
    }

    #[test]
    fn fallback_reason_is_bounded_and_cancellable() {
        let error = io::Error::new(io::ErrorKind::PermissionDenied, "private path");
        let mut reason = None;
        report_mft_fallback(&error, &mut |event| {
            if let ScanEvent::FallbackReason(value) = event {
                reason = Some(value);
            }
            ControlFlow::Continue(())
        })
        .unwrap();
        assert_eq!(reason, Some("raw volume access was denied"));
        let error = io::Error::new(io::ErrorKind::Unsupported, "unsupported filesystem");
        report_mft_fallback(&error, &mut |event| {
            if let ScanEvent::FallbackReason(value) = event {
                reason = Some(value);
            }
            ControlFlow::Continue(())
        })
        .unwrap();
        assert_eq!(reason, Some("volume or capability is unsupported"));
        let stopped = report_mft_fallback(&error, &mut |event| {
            if matches!(event, ScanEvent::FallbackReason(_)) {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        });
        assert_eq!(stopped.unwrap_err().kind(), io::ErrorKind::Interrupted);
    }

    #[test]
    fn cancelling_provider_start_stops_before_observations() {
        let root = tempfile::tempdir().unwrap();
        let stage = tempfile::tempdir().unwrap();
        let mut observations = 0;
        let error = NativeSnapshotProvider
            .scan_index_staged(root.path(), &[], 1, true, stage.path(), |event| {
                if matches!(event, ScanEvent::Observed(_)) {
                    observations += 1;
                }
                if matches!(event, ScanEvent::ProviderStarting("ntfs-mft")) {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            })
            .err()
            .unwrap();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert_eq!(observations, 0);
    }

    #[cfg(unix)]
    #[test]
    fn cancelling_first_fallback_walk_observation_stops_all_callbacks() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("file"), b"data").unwrap();
        let mut fallback = false;
        let mut stopped = false;
        let mut after_stop = 0;
        let result = NativeSnapshotProvider.scan_with_ntfs(root.path(), None, |event| {
            if stopped {
                after_stop += 1;
                return ControlFlow::Continue(());
            }
            fallback |= matches!(event, ScanEvent::Fallback);
            if matches!(event, ScanEvent::Observed(_)) {
                stopped = true;
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        });
        assert!(fallback && stopped);
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
        assert_eq!(after_stop, 0);
    }

    #[cfg(windows)]
    #[test]
    fn staged_walk_provider_is_announced_before_observations() {
        let root = tempfile::tempdir().unwrap();
        let stage = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("file"), b"data").unwrap();
        let mut started = false;
        let mut completed = false;
        NativeSnapshotProvider
            .scan_index_staged(root.path(), &[], 1, true, stage.path(), |event| {
                match event {
                    ScanEvent::ProviderStarting("walk") => started = true,
                    ScanEvent::Observed(_) => assert!(started),
                    ScanEvent::Provider("walk") => completed = true,
                    _ => {}
                }
                ControlFlow::Continue(())
            })
            .unwrap();
        assert!(started && completed);
    }

    fn observation(path: PathBuf, kind: EntryKind, object: Option<ObjectId>) -> Observation {
        Observation {
            path,
            object,
            kind,
            links: None,
            bytes: ZERO,
            observed_at: SystemTime::now(),
            modified_at: None,
            created_at: None,
        }
    }

    #[test]
    fn hard_link_accounting_prefers_fresh_then_lexical_path() {
        let mut callback = |_: ScanEvent<'_>| ControlFlow::Continue(());
        let mut scan = Scan::new(&mut callback);
        scan.add(
            None,
            observation(PathBuf::from("root"), EntryKind::Directory, None),
            vec![],
        );
        let object = Some(ObjectId { volume: 1, file: 7 });
        for name in ["a", "z", "b"] {
            let mut file = observation(PathBuf::from("root").join(name), EntryKind::File, object);
            file.bytes = ByteSizes {
                apparent: Bytes::Known(13),
                allocated: Bytes::Known(8),
            };
            scan.add(Some(0), file, vec![]);
        }
        scan.nodes[1].entry.stale = true;
        let snapshot = scan.finish(None, SystemTime::now()).unwrap().snapshot;
        let bytes = |name: &str| {
            snapshot
                .entries()
                .find(|entry| entry.path == PathBuf::from("root").join(name))
                .unwrap()
                .subtree_bytes
                .apparent
        };
        assert_eq!(bytes("a"), Bytes::Known(0));
        assert_eq!(bytes("z"), Bytes::Known(0));
        assert_eq!(bytes("b"), Bytes::Known(13));
    }

    #[test]
    fn finish_can_preserve_direct_coverage_and_link_counts() {
        let mut on_event = |_: ScanEvent<'_>| ControlFlow::Continue(());
        let mut scan = Scan::new(&mut on_event);
        scan.add(
            None,
            observation(PathBuf::from("root"), EntryKind::Directory, None),
            vec![],
        );
        scan.nodes[0].entry.coverage = Coverage::Partial;
        let mut child = observation(PathBuf::from("root/file"), EntryKind::File, None);
        child.links = Some(2);
        scan.add(Some(0), child, vec![]);
        let tree = scan
            .finish_with_observations(None, SystemTime::now())
            .unwrap();
        let root = tree.snapshot.root();
        let file = tree
            .snapshot
            .entries()
            .find(|entry| entry.kind == EntryKind::File)
            .unwrap();
        assert_eq!(tree.observations[&root.id], (Coverage::Partial, None));
        assert_eq!(tree.observations[&file.id], (Coverage::Complete, Some(2)));
    }

    #[test]
    fn disk_stage_visits_ordered_pages_and_propagates_cancellation() {
        let dir = tempfile::tempdir().unwrap();
        let mut on_event = |_: ScanEvent<'_>| ControlFlow::Continue(());
        let mut scan = Scan::new(&mut on_event);
        scan.stage = Some(DiskTree::new(dir.path()).unwrap());
        for index in 0..2050 {
            scan.add(
                None,
                observation(
                    PathBuf::from(format!("file-{index}")),
                    EntryKind::File,
                    None,
                ),
                vec![],
            );
        }
        let stage = scan.stage.as_ref().unwrap();
        let mut count = 0;
        stage
            .visit_nodes(|node| {
                assert_eq!(node.entry.path, PathBuf::from(format!("file-{count}")));
                count += 1;
                Ok(())
            })
            .unwrap();
        assert_eq!(count, 2050);
        assert_eq!(stage.find(Path::new("file-1025")).unwrap().unwrap().0, 1025);
        assert!(stage.find(Path::new("missing")).unwrap().is_none());
        let mut visited = 0;
        let error = stage
            .visit_nodes(|_| {
                visited += 1;
                if visited == 1100 {
                    return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
                }
                Ok(())
            })
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert_eq!(visited, 1100);
        let stage = scan.stage.as_mut().unwrap();
        stage.rewind(1024).unwrap();
        assert!(stage.find(Path::new("file-1025")).unwrap().is_none());
        let mut replacement = stage.get(0).unwrap();
        replacement.entry.path = PathBuf::from("file-1025");
        stage.append(&replacement, false).unwrap();
        assert_eq!(stage.find(Path::new("file-1025")).unwrap().unwrap().0, 1024);
    }

    #[test]
    fn staged_walk_keeps_observations_and_parents_without_a_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("sub/file"), b"data").unwrap();
        std::fs::create_dir_all(root.join("sub-")).unwrap();
        std::fs::write(root.join("sub-/other"), b"x").unwrap();
        let root = std::fs::canonicalize(root).unwrap();
        let scan = NativeSnapshotProvider
            .scan_walk_staged(&root, &[], 2, dir.path(), |_| ControlFlow::Continue(()))
            .unwrap();
        assert!(scan.root_error.is_none());
        assert!(scan.issues.is_empty());
        let (_, file) = scan.stage.find(&root.join("sub/file")).unwrap().unwrap();
        let parent = scan.stage.get(file.parent.unwrap()).unwrap();
        assert_eq!(parent.path(), root.join("sub"));
        assert_eq!(file.entry.observed_bytes.apparent, Bytes::Known(4));
        let mut paths = Vec::new();
        scan.stage
            .visit_nodes_by_path::<io::Error>(|node| {
                paths.push(node.entry.path);
                Ok(())
            })
            .unwrap();
        let mut sorted = paths.clone();
        sorted.sort();
        assert_eq!(paths, sorted);
    }

    #[test]
    fn staged_walk_excludes_only_its_own_database_and_journal() {
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        let user_file = root.join("zdirstat-scan-user.sqlite");
        let user_staging = root.join("nested").join("staging");
        std::fs::write(&user_file, b"keep").unwrap();
        std::fs::create_dir_all(&user_staging).unwrap();
        let scan = NativeSnapshotProvider
            .scan_walk_staged(&root, &[], 2, &root, |_| ControlFlow::Continue(()))
            .unwrap();
        assert!(scan.stage.find(&user_file).unwrap().is_some());
        assert!(scan.stage.find(&user_staging).unwrap().is_some());
        let mut paths = Vec::new();
        scan.stage
            .visit_nodes(|node| {
                paths.push(node.entry.path);
                Ok(())
            })
            .unwrap();
        assert_eq!(paths.len(), 4, "unexpected staged entries: {paths:?}");
    }

    #[test]
    fn entry_ids_follow_native_paths_independent_of_worker_order() {
        let make_snapshot = |siblings: &[&str], previous: Option<&Snapshot>| {
            let mut on_event = |_: ScanEvent<'_>| ControlFlow::Continue(());
            let mut scan = Scan::new(&mut on_event);
            let root = PathBuf::from("test-root");
            scan.add(
                None,
                observation(root.clone(), EntryKind::Directory, None),
                vec![],
            );
            for name in siblings {
                let parent = scan.nodes.len();
                let path = root.join(name);
                scan.add(
                    Some(0),
                    observation(path.clone(), EntryKind::Directory, None),
                    vec![],
                );
                scan.add(
                    Some(parent),
                    observation(path.join("file"), EntryKind::File, None),
                    vec![],
                );
            }
            for node in &mut scan.nodes {
                node.entry.coverage = Coverage::Complete;
                node.retain_missing = false;
            }
            scan.finish(previous, SystemTime::now()).unwrap().snapshot
        };
        let forward = make_snapshot(&["a", "z"], None);
        let backward = make_snapshot(&["z", "a"], None);
        for entry in forward.entries() {
            let reordered = backward.entry(entry.id).unwrap();
            assert_eq!(reordered.path, entry.path);
            assert_eq!(reordered.parent, entry.parent);
        }
        assert_eq!(
            backward.root().descendants,
            Counts {
                files: 2,
                directories: 2
            }
        );
        let refreshed = make_snapshot(&["z", "0", "a"], Some(&backward));
        for entry in backward.entries() {
            assert_eq!(refreshed.entry(entry.id).unwrap().path, entry.path);
        }
        let max_previous = backward.entries().map(|entry| entry.id).max().unwrap();
        let new_dir = refreshed
            .entries()
            .find(|entry| entry.path.ends_with("0"))
            .unwrap();
        assert!(new_dir.id > max_previous);
        assert_eq!(new_dir.parent, Some(refreshed.root().id));
        assert_eq!(new_dir.descendants.files, 1);
        let new_file = refreshed
            .entries()
            .find(|entry| entry.path == new_dir.path.join("file"))
            .unwrap();
        assert_eq!(new_file.id.0, new_dir.id.0 + 1);
    }

    #[test]
    fn tree_order_matches_native_full_path_sort_and_falls_back_for_invalid_parents() {
        let mut on_event = |_: ScanEvent<'_>| ControlFlow::Continue(());
        let mut scan = Scan::new(&mut on_event);
        let root = PathBuf::from("test-root");
        scan.add(
            None,
            observation(root.clone(), EntryKind::Directory, None),
            vec![],
        );
        for directory in ["z", "a", "a-", "a.", "Ω", "é", "aa"] {
            let parent = scan.nodes.len();
            let path = root.join(directory);
            scan.add(
                Some(0),
                observation(path.clone(), EntryKind::Directory, None),
                vec![],
            );
            for number in (0..64).rev() {
                scan.add(
                    Some(parent),
                    observation(
                        path.join(format!("item-{number:03}")),
                        EntryKind::File,
                        None,
                    ),
                    vec![],
                );
            }
        }
        // A file whose name extends a directory name sorts after that
        // directory's descendants under Path's component-wise ordering.
        scan.add(
            Some(0),
            observation(root.join("a.txt"), EntryKind::File, None),
            vec![],
        );
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            let name = std::ffi::OsString::from_vec(vec![b'x', 0xff]);
            scan.add(
                Some(0),
                observation(root.join(name), EntryKind::File, None),
                vec![],
            );
        }
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStringExt;
            let name = std::ffi::OsString::from_wide(&[b'x' as u16, 0xd800]);
            scan.add(
                Some(0),
                observation(root.join(name), EntryKind::File, None),
                vec![],
            );
        }
        let check_order = |nodes: &[Node]| {
            let mut expected: Vec<_> = (0..nodes.len()).collect();
            expected.sort_unstable_by(|&a, &b| nodes[a].entry.path.cmp(&nodes[b].entry.path));
            let mut actual: Vec<_> = (0..nodes.len()).collect();
            order_new_entries(nodes, &mut actual);
            assert_eq!(actual, expected);
        };
        check_order(&scan.nodes);
        assign_ids(&mut scan.nodes, None).unwrap();
        let mut paths: Vec<_> = scan.nodes.iter().map(|node| &node.entry.path).collect();
        paths.sort_unstable();
        for node in &scan.nodes {
            let position = paths.binary_search(&&node.entry.path).unwrap();
            assert_eq!(node.entry.id, EntryId(position as u64 + 1));
        }
        drop(paths);
        // An inconsistent parent must use the full-path sort, preserving the
        // old behavior before snapshot validation reports the invalid tree.
        scan.nodes[2].parent = Some(0);
        check_order(&scan.nodes);
    }

    #[test]
    fn tree_order_matches_full_path_sort_for_generated_trees_and_subsets() {
        for seed in 1_u64..=20 {
            let mut on_event = |_: ScanEvent<'_>| ControlFlow::Continue(());
            let mut scan = Scan::new(&mut on_event);
            scan.add(
                None,
                observation(PathBuf::from("generated-root"), EntryKind::Directory, None),
                vec![],
            );
            let mut directories = vec![0];
            let mut random = seed;
            for number in 0..300 {
                random ^= random << 13;
                random ^= random >> 7;
                random ^= random << 17;
                let parent = directories[random as usize % directories.len()];
                let name = format!("{}-{number:04}", ["a", "a.", "Ω", "🦀"][number % 4]);
                let path = scan.nodes[parent].entry.path.join(name);
                let kind = if number % 4 == 0 {
                    EntryKind::Directory
                } else {
                    EntryKind::File
                };
                let index = scan.nodes.len();
                scan.add(Some(parent), observation(path, kind, None), vec![]);
                if kind == EntryKind::Directory {
                    directories.push(index);
                }
            }
            for stride in [1, 3, 40] {
                let mut expected: Vec<_> = (0..scan.nodes.len())
                    .filter(|index| index % stride == 0)
                    .collect();
                expected.sort_unstable_by(|&a, &b| {
                    scan.nodes[a].entry.path.cmp(&scan.nodes[b].entry.path)
                });
                let mut actual: Vec<_> = (0..scan.nodes.len())
                    .filter(|index| index % stride == 0)
                    .collect();
                order_new_entries(&scan.nodes, &mut actual);
                assert_eq!(actual, expected, "seed {seed}, stride {stride}");
            }
        }
    }

    #[test]
    fn volume_boundaries_and_ancestor_cycles_are_reported_without_descending() {
        let root = PathBuf::from("test-root");
        let object = ObjectId { volume: 1, file: 2 };
        let foreign = ObjectId { volume: 3, file: 4 };
        let mut completed = Vec::new();
        let mut on_event = |event: ScanEvent<'_>| {
            if let ScanEvent::DirectoryFinished { path, coverage } = event {
                completed.push((path.to_owned(), coverage));
            }
            ControlFlow::Continue(())
        };
        let mut scan = Scan::new(&mut on_event);
        scan.add(
            None,
            observation(root.clone(), EntryKind::Directory, Some(object)),
            vec![],
        );
        let mount = root.join("other-volume");
        let cycle = root.join("cycle");
        scan.add(
            Some(0),
            observation(mount.clone(), EntryKind::Directory, Some(foreign)),
            vec![],
        );
        scan.add(
            Some(0),
            observation(cycle.clone(), EntryKind::Directory, Some(object)),
            vec![],
        );
        assert_eq!(scan.directories, [0]);
        scan.nodes[0].entry.coverage = Coverage::Complete;
        let snapshot = scan.finish(None, SystemTime::now()).unwrap().snapshot;
        assert_eq!(
            completed,
            [
                (mount.clone(), Coverage::Unobserved),
                (cycle.clone(), Coverage::Unobserved)
            ]
        );
        assert_eq!(snapshot.root().coverage, Coverage::Partial);
        assert_eq!(snapshot.root().descendants.directories, 2);
        assert_eq!(snapshot.root().subtree_bytes.allocated, Bytes::Unknown);
        assert_eq!(snapshot.issues()[0].path, mount);
        assert!(
            snapshot.issues()[0]
                .message
                .contains("different filesystem")
        );
        assert_eq!(snapshot.issues()[1].path, cycle);
        assert!(snapshot.issues()[1].message.contains("ancestor"));
    }

    #[test]
    fn scoped_root_respects_enclosing_volume_and_ancestor_identity() {
        let root = PathBuf::from("test-root");
        let object = ObjectId { volume: 1, file: 2 };
        let mut on_event = |_: ScanEvent<'_>| ControlFlow::Continue(());
        let mut root_scan = Scan::new(&mut on_event);
        root_scan.add(
            None,
            observation(root.clone(), EntryKind::Directory, Some(object)),
            vec![],
        );
        let enclosing = [root_scan.nodes.remove(0).entry];
        for other in [object, ObjectId { volume: 2, file: 3 }] {
            let mut on_event = |_: ScanEvent<'_>| ControlFlow::Continue(());
            let mut branch = Scan::new(&mut on_event);
            branch.enclosing = &enclosing;
            branch.add(
                None,
                observation(root.join("branch"), EntryKind::Directory, Some(other)),
                vec![],
            );
            assert!(branch.directories.is_empty());
            assert_eq!(branch.nodes[0].entry.coverage, Coverage::Unobserved);
            assert_eq!(branch.issues.len(), 1);
        }
    }

    #[test]
    fn unavailable_native_fields_do_not_turn_into_known_zero_or_fresh_times() {
        let mut on_event = |_: ScanEvent<'_>| ControlFlow::Continue(());
        let mut scan = Scan::new(&mut on_event);
        scan.add(
            None,
            Observation {
                path: PathBuf::from("unavailable-metadata"),
                kind: EntryKind::File,
                object: None,
                links: None,
                bytes: ByteSizes {
                    apparent: Bytes::Known(7),
                    allocated: Bytes::Unknown,
                },
                observed_at: SystemTime::now(),
                modified_at: None,
                created_at: None,
            },
            vec![],
        );
        let snapshot = scan.finish(None, SystemTime::now()).unwrap().snapshot;
        let entry = snapshot.root();
        assert_eq!(entry.coverage, Coverage::Complete);
        assert_eq!(entry.subtree_bytes.apparent, Bytes::Partial(7));
        assert_eq!(entry.subtree_bytes.allocated, Bytes::Unknown);
        assert!(entry.modified_at.is_none());
        assert!(entry.created_at.is_none());
        assert!(entry.observed_at.is_some());
    }

    #[test]
    fn denied_file_metadata_marks_directory_coverage_partial() {
        let mut on_event = |_: ScanEvent<'_>| ControlFlow::Continue(());
        let mut scan = Scan::new(&mut on_event);
        let root = PathBuf::from("test-root");
        scan.add(
            None,
            observation(root.clone(), EntryKind::Directory, None),
            vec![],
        );
        let file = root.join("protected");
        let mut child = observation(file.clone(), EntryKind::File, None);
        child.bytes.apparent = Bytes::Known(7);
        assert!(!scan.record_child(
            0,
            (
                file,
                true,
                Ok((
                    child,
                    vec![io::Error::new(io::ErrorKind::PermissionDenied, "denied")]
                ))
            )
        ));
        scan.nodes[0].entry.coverage = Coverage::Partial;
        let snapshot = scan.finish(None, SystemTime::now()).unwrap().snapshot;
        assert_eq!(snapshot.root().coverage, Coverage::Partial);
        assert_eq!(snapshot.root().subtree_bytes.apparent, Bytes::Partial(7));
    }

    #[test]
    fn a_file_vanishing_between_listing_and_metadata_emits_its_native_path() {
        let root = std::env::temp_dir().join(format!("zdirstat-stat-race-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let file = root.join("vanishing");
        fs::write(&file, b"test").unwrap();
        let previous = NativeSnapshotProvider.open(&root).unwrap();
        let listed = fs::read_dir(&root).unwrap().next().unwrap().unwrap().path();
        fs::remove_file(&file).unwrap();
        let (observation, issues) = native::observe(&root).unwrap();
        let result = native::observe(&listed);
        fs::remove_dir(&root).unwrap();

        let mut events = Vec::new();
        let mut on_event = |event: ScanEvent<'_>| {
            if let ScanEvent::Issue(issue) = event {
                events.push((issue.path.clone(), issue.kind));
            }
            ControlFlow::Continue(())
        };
        let mut scan = Scan::new(&mut on_event);
        scan.add(None, observation, issues);
        assert!(!scan.record_child(0, (listed.clone(), true, result)));
        scan.nodes[0].entry.coverage = Coverage::Partial;
        scan.nodes[0].retain_missing = false;
        let snapshot = scan
            .finish(Some(&previous), SystemTime::now())
            .unwrap()
            .snapshot;
        assert!(events.contains(&(listed.clone(), io::ErrorKind::NotFound)));
        let entry = snapshot
            .entries()
            .find(|entry| entry.path == listed)
            .unwrap();
        assert!(entry.stale);
        assert_eq!(snapshot.root().subtree_bytes.apparent, Bytes::Partial(4));
    }

    #[test]
    fn byte_sums_preserve_unavailability_and_flag_overflow() {
        assert_eq!(sum(Bytes::Known(0), Bytes::Unknown), Bytes::Partial(0));
        assert_eq!(sum(Bytes::Known(8), Bytes::Unknown), Bytes::Partial(8));
        assert_eq!(sum(Bytes::Known(8), Bytes::Partial(4)), Bytes::Partial(12));
        assert_eq!(
            sum(Bytes::Known(u64::MAX), Bytes::Known(1)),
            Bytes::Partial(u64::MAX)
        );
    }
}
