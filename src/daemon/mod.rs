//! Managed index refresh. The listener reads durable snapshots independently
//! of the worker and submits a catch-up hint through `RefreshHandle`.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    io,
    num::{NonZeroU32, NonZeroUsize},
    ops::ControlFlow,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, SyncSender, TrySendError},
    },
    thread::{self, JoinHandle, ScopedJoinHandle, Thread},
    time::{Duration, Instant, SystemTime},
};

use notify::{
    Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher,
    event::{CreateKind, MetadataKind, ModifyKind, RemoveKind},
};

use crate::{
    api::ReconcileCompletion,
    index::{
        Change, Commit, Error, Index, IndexWriter, Read, Revision, RevisionIndexWriter, Submission,
        Update,
    },
    operation_metrics::{Count, Distribution, InFlight, Level, measured},
    scan::{
        ScanEvent, check_directory, observe_file,
        preview::{IncrementalSnapshotSource, ProgressiveSnapshot},
    },
    snapshot::{Coverage, EntryKind, ObjectId, Snapshot},
    telemetry::{self, Context, KeyValue, Operation, Outcome},
};

mod hint_gate;
mod initial;
#[cfg(windows)]
pub(crate) mod ntfs_journal;
pub mod service;
use service::RunResult;

const IDLE_WAIT: Duration = Duration::from_millis(100);
const WATCH_CHECK: Duration = Duration::from_secs(2);
#[cfg(target_os = "linux")]
const PARTIAL_WATCH_RETRY: Duration = Duration::from_secs(300);
const DEBOUNCE: Duration = Duration::from_millis(200);
const MAX_DIRTY_BRANCHES: usize = 64;
const PREVIEW_INTERVAL: Duration = Duration::from_millis(500);
const MANAGED_CHANGE_BATCH_INTERVAL: Duration = Duration::from_millis(500);
const PREVIEW_ENTRY_LIMIT: usize = 20_000;
const MAX_WATCH_FENCES: usize = 16;
const WATCH_FENCE_TTL: Duration = Duration::from_secs(300);
static PREVIEW_GENERATION: AtomicU64 = AtomicU64::new(1);
static WATCH_FENCE_GENERATION: AtomicU64 = AtomicU64::new(1);
static QUEUE_DEPTH: Level = Level::new("zdirstat.daemon.queue.depth", "{job}");
pub(crate) static QUEUE_WAIT: Distribution = Distribution::seconds("zdirstat.refresh.queue.wait");
static DEBOUNCE_DURATION: Distribution = Distribution::seconds("zdirstat.daemon.debounce.duration");
static FRESHNESS: Level = Level::new("zdirstat.index.freshness", "s");
static RETRIES: Count = Count::new("zdirstat.daemon.retries", "{job}");
static COALESCED: Count = Count::new("zdirstat.daemon.coalesced", "{job}");
static SCHEDULED: Count = Count::new("zdirstat.daemon.jobs", "{job}");
static WATCHED: Count = Count::new("zdirstat.daemon.watcher.events", "{event}");
static DROPPED: Count = Count::new("zdirstat.daemon.watcher.dropped", "{event}");
static OBSERVATIONS: Count = Count::new("zdirstat.daemon.observations", "{observation}");
static ACTIVE: InFlight = InFlight::new("zdirstat.daemon.active", "{job}");

#[cfg(any(windows, test))]
pub(crate) fn initial_rate_for_slots(slots: u64) -> NonZeroU32 {
    let per_second = slots.div_ceil(90 * 60).clamp(1, u64::from(u32::MAX));
    NonZeroU32::new(per_second as u32).unwrap()
}

#[derive(Debug, Clone)]
pub struct Settings {
    pub roots: Vec<PathBuf>,
    /// Prefer NTFS MFT scans and the USN journal where available.
    pub ntfs_mft: bool,
    pub reconcile_interval: Duration,
    pub observations_per_second: NonZeroU32,
    /// Estimate an initial full-volume walk rate from the Windows MFT when no
    /// observation rate was explicitly configured.
    pub estimate_initial_walk_rate: bool,
    /// Resume an interrupted managed walk scan from its committed queue.
    pub resumable_initial_walk: bool,
    /// The daemon's own state (journal, logs, and control files) should not
    /// schedule further refreshes when it is under a watched root.
    pub state_directory: Option<PathBuf>,
    /// Index files can be outside the state directory, including under a root.
    pub index_file: Option<PathBuf>,
    /// Maximum allowed SQLite database size in bytes before halting indexing.
    pub database_size_max: Option<u64>,
}

/// Registers service-owned storage and log paths as internal for scanning.
/// Returns `None` if a configured root is itself inside one of those
/// directories, where excluding the directory would hide the requested root.
pub struct ServiceInternalPaths {
    _paths: Vec<crate::scan::internal_paths::InternalDirectory>,
}

impl ServiceInternalPaths {
    pub fn register(
        data_dir: &Path,
        log_dir: &Path,
        database: &Path,
        roots: &[PathBuf],
    ) -> io::Result<Option<Self>> {
        let data_dir = dunce::canonicalize(data_dir)?;
        let log_dir = dunce::canonicalize(log_dir)?;
        for root in roots {
            // An unresolved alias could point inside an excluded directory.
            // Leave it to the walk backend instead of hiding requested data.
            let Ok(root) = dunce::canonicalize(root) else {
                return Ok(None);
            };
            if root.starts_with(&data_dir) || root.starts_with(&log_dir) {
                return Ok(None);
            }
        }
        let mut paths = vec![
            crate::scan::internal_paths::InternalDirectory::register(&data_dir)?,
            crate::scan::internal_paths::InternalDirectory::register(&log_dir)?,
        ];
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let mut path = database.as_os_str().to_owned();
            path.push(suffix);
            paths.push(
                crate::scan::internal_paths::InternalDirectory::register_file(Path::new(&path))?,
            );
        }
        Ok(Some(Self { _paths: paths }))
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            roots: Vec::new(),
            ntfs_mft: cfg!(any(windows, target_os = "linux", target_os = "macos")),
            reconcile_interval: Duration::from_secs(15 * 60),
            observations_per_second: NonZeroU32::new(1000).unwrap(),
            estimate_initial_walk_rate: false,
            resumable_initial_walk: false,
            state_directory: None,
            index_file: None,
            database_size_max: Some(crate::index::DEFAULT_DATABASE_SIZE_MAX),
        }
    }
}

fn is_internal_path(
    path: &Path,
    state_directory: Option<&Path>,
    index_file: Option<&Path>,
) -> bool {
    if crate::scan::internal_paths::contains(path) {
        return true;
    }
    let path = dunce::simplified(path);
    if state_directory.is_some_and(|directory| path.starts_with(dunce::simplified(directory))) {
        return true;
    }
    let Some(database) = index_file else {
        return false;
    };
    let database = dunce::simplified(database);
    if path == database {
        return true;
    }
    ["-wal", "-shm", "-journal"].iter().any(|suffix| {
        let mut name = database.as_os_str().to_os_string();
        name.push(suffix);
        path == Path::new(&name)
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshRequest {
    Queued,
    AlreadyPending,
    Fresh,
    UnknownRoot,
    Stopping,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScopeSyncState {
    pub fresh: bool,
    pub watched: bool,
    pub dirty_paths: Vec<PathBuf>,
}

#[derive(Debug, Clone, Default)]
pub struct Progress {
    pub root: PathBuf,
    pub path: PathBuf,
    pub active: bool,
    pub committing: bool,
    pub observed: u64,
    pub issues: u64,
    pub last_completed: Option<SystemTime>,
    pub error: Option<String>,
    /// Bounded examples of nonfatal issues observed during an active scan.
    pub issue_examples: Option<String>,
    /// A resumed initial walk is revisiting previously scanned directories.
    pub catch_up: bool,
    pub loading: Option<crate::loading::LoadingProgress>,
    pub fallback_reason: Option<&'static str>,
    pub provider: Option<&'static str>,
}

/// A temporary scan view. It is never an index revision or cleanup authority.
#[derive(Debug, Clone)]
pub enum Preview {
    /// An ephemeral disk-backed view; it does not advance the committed index.
    Paged(crate::index::preview::PreviewHandle),
    /// Metadata for a paged view owned by a separate authenticated indexer.
    RemotePaged {
        generation: u64,
        base: crate::index::Revision,
        root: PathBuf,
        paged: crate::api::PreviewDescriptor,
    },
    Snapshot {
        generation: u64,
        base: crate::index::Revision,
        root: PathBuf,
        snapshot: Snapshot,
    },
    Clear {
        generation: u64,
    },
    Failed {
        generation: u64,
        base: crate::index::Revision,
        root: PathBuf,
        message: String,
    },
}

struct RootState {
    configured: bool,
    seed_chain: Vec<(Revision, Revision)>,
    pending: BTreeSet<PathBuf>,
    initial_file_hints: BTreeMap<PathBuf, u64>,
    initial_hint_sequence: u64,
    initial_hint_overflow: bool,
    initial_hint_gate: Option<Instant>,
    initial_hint_backoff: BTreeMap<PathBuf, Instant>,
    retries: BTreeMap<PathBuf, Instant>,
    ready_at: Instant,
    reconcile_at: Instant,
    active: bool,
    active_path: Option<PathBuf>,
    active_generation: Option<u64>,
    watch_complete: bool,
    last_completed: Option<SystemTime>,
    queued_reconcile: Option<ReconcileRequest>,
    active_reconcile: Option<ReconcileCompletion>,
    request_parent: Option<Context>,
    on_demand: bool,
    managed_initial_pending: bool,
    initial_retry_attempts: u32,
    managed_change_gate: Option<Instant>,
    managed_batch: BTreeSet<PathBuf>,
}

struct ReconcileRequest {
    path: PathBuf,
    completion: ReconcileCompletion,
    generation: Option<u64>,
    queued_at: Instant,
    parent: Option<Context>,
}

impl RootState {
    fn note_initial_hint(&mut self, root: &Path, path: &Path) {
        if !self.managed_initial_pending || path == root || !path.starts_with(root) {
            return;
        }
        if self.initial_file_hints.len() >= MAX_DIRTY_BRANCHES
            && !self.initial_file_hints.contains_key(path)
        {
            if !self.initial_hint_overflow {
                self.initial_hint_overflow = true;
                eprintln!(
                    "initial scan file-hint limit reached for {root:?}; remaining changes await reconciliation"
                );
            }
            return;
        }
        let Some(sequence) = self.initial_hint_sequence.checked_add(1) else {
            self.initial_file_hints.clear();
            if !self.initial_hint_overflow {
                self.initial_hint_overflow = true;
                eprintln!(
                    "initial scan file-hint sequence exhausted for {root:?}; changes await reconciliation"
                );
            }
            return;
        };
        self.initial_hint_sequence = sequence;
        self.initial_file_hints.insert(path.to_owned(), sequence);
    }

    fn claim_initial_hint(&mut self, path: &Path, sequence: u64) {
        if self.initial_file_hints.get(path) == Some(&sequence) {
            self.initial_file_hints.remove(path);
        }
    }

    fn initial_hint_ready(&self, path: &Path, now: Instant) -> bool {
        hint_gate::ready(
            path,
            now,
            self.initial_hint_gate,
            &self.initial_hint_backoff,
        )
    }

    fn initial_retry_delay(&mut self, base: Duration) -> Duration {
        let limit = Duration::from_secs(600);
        let mut delay = base.min(limit);
        for _ in 0..self.initial_retry_attempts.min(64) {
            delay = delay.saturating_mul(2).min(limit);
            if delay == limit {
                break;
            }
        }
        self.initial_retry_attempts = self.initial_retry_attempts.saturating_add(1);
        delay
    }

    fn finish_managed(&mut self, root_scan: bool, now: Instant) {
        if root_scan {
            let first = self.managed_initial_pending;
            self.managed_initial_pending = false;
            self.initial_file_hints.clear();
            self.initial_hint_sequence = 0;
            self.initial_hint_overflow = false;
            self.initial_hint_gate = None;
            self.initial_hint_backoff.clear();
            self.managed_change_gate = Some(if first {
                now
            } else {
                now + MANAGED_CHANGE_BATCH_INTERVAL
            });
        } else if !self.managed_initial_pending && self.managed_batch.is_empty() {
            self.managed_change_gate = Some(now + MANAGED_CHANGE_BATCH_INTERVAL);
        }
    }

    fn enqueue(&mut self, root: &Path, branch: PathBuf, now: Instant) {
        if self.pending.iter().any(|path| branch.starts_with(path)) {
            COALESCED.add(1, &[KeyValue::new("daemon.reason", "covered")]);
            return;
        }
        if self.pending.is_empty() {
            self.ready_at = now + DEBOUNCE;
            DEBOUNCE_DURATION.record(DEBOUNCE.as_secs_f64(), &[]);
        }
        let before = self.pending.len();
        self.pending.retain(|path| !path.starts_with(&branch));
        let removed = before - self.pending.len();
        if removed > 0 {
            COALESCED.add(
                removed as u64,
                &[KeyValue::new("daemon.reason", "ancestor")],
            );
        }
        if self.pending.len() >= MAX_DIRTY_BRANCHES {
            COALESCED.add(
                self.pending.len() as u64,
                &[KeyValue::new("daemon.reason", "queue_limit")],
            );
            self.pending.clear();
            self.pending.insert(root.to_path_buf());
        } else {
            self.pending.insert(branch);
        }
    }

    fn retry(&mut self, root: &Path, mut branch: PathBuf, at: Instant) {
        if self.retries.keys().any(|path| branch.starts_with(path)) {
            return;
        }
        if self.retries.len() >= MAX_DIRTY_BRANCHES {
            branch = root.to_path_buf();
        }
        self.retries.retain(|path, _| !path.starts_with(&branch));
        self.retries.insert(branch, at);
        RETRIES.add(1, &[]);
    }
}

struct Shared {
    roots: Mutex<BTreeMap<PathBuf, RootState>>,
    retirements: Mutex<Retirements>,
    client_ingests: Mutex<VecDeque<ClientIngestRequest>>,
    stop: Arc<AtomicBool>,
    worker: Mutex<Option<Thread>>,
    managed_walk: AtomicBool,
    halted_by_size_cap: AtomicBool,
    #[cfg(test)]
    test_forced_scan_locks: std::sync::atomic::AtomicUsize,
}

/// Verified local observations pushed by a loopback CLI client to write back into the index DB.
#[derive(Debug)]
pub enum ClientIngestKind {
    PrepareWatch {
        root: PathBuf,
    },
    Delta {
        scope: PathBuf,
        changes: Vec<crate::index::Change>,
    },
    FullRoot {
        root: PathBuf,
        entries: Vec<(crate::scan::Observation, Coverage)>,
        watch_fence: Option<u64>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientIngestReport {
    pub accepted: bool,
    pub committed_changes: usize,
    pub revision: Option<Revision>,
    pub watching: bool,
    pub deferred: bool,
    pub watch_fence: Option<u64>,
}

struct ClientIngestRequest {
    kind: ClientIngestKind,
    completion: tokio::sync::oneshot::Sender<Result<ClientIngestReport, String>>,
}

struct Retirement {
    root: PathBuf,
    guard: PathBuf,
    expected: Revision,
    cancelled: Arc<AtomicBool>,
    source_guard: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    completion: tokio::sync::oneshot::Sender<Result<Revision, String>>,
}

#[derive(Default)]
struct Retirements {
    queue: VecDeque<Retirement>,
    active: BTreeSet<PathBuf>,
}

impl Shared {
    fn active_preview_generation(&self, root: &Path) -> Option<u64> {
        self.roots
            .lock()
            .unwrap()
            .get(root)
            .filter(|state| state.active)
            .and_then(|state| state.active_generation)
    }

    fn wake(&self) {
        if let Some(worker) = &*self.worker.lock().unwrap() {
            worker.unpark();
        }
    }

    fn stopping(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    /// Only a contiguous chain of our own subtree seed commits may advance
    /// an in-flight scan's root revision. Any other writer keeps the conflict.
    fn permits_seed_rebase(&self, root: &Path, start: Revision, latest: Revision) -> bool {
        let states = self.roots.lock().unwrap();
        let Some(state) = states.get(root).filter(|state| state.active) else {
            return false;
        };
        let mut revision = start;
        for &(before, after) in &state.seed_chain {
            if revision == before {
                revision = after;
            }
            if revision == latest {
                return true;
            }
        }
        false
    }
}

#[derive(Clone)]
pub struct RefreshHandle(Arc<Shared>);

impl RefreshHandle {
    pub fn new(mut roots: Vec<PathBuf>) -> io::Result<Self> {
        Self::new_with_mode(&mut roots, false)
    }

    /// Keep foreground API path spelling and defer a new root's first scan
    /// until a client asks for it. Subsequent changes are watched normally.
    pub fn new_on_demand(mut roots: Vec<PathBuf>) -> io::Result<Self> {
        Self::new_with_mode(&mut roots, true)
    }

    fn new_with_mode(roots: &mut Vec<PathBuf>, on_demand: bool) -> io::Result<Self> {
        for root in roots.iter_mut() {
            *root = crate::util::path::clean_path(root).into_owned();
            if !root.is_absolute() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("daemon root {root:?} must be absolute"),
                ));
            }
            // Keep the recorded path of an offline/removable root. Existing
            // roots are resolved once so watches and the index agree on identity.
            let resolved = if on_demand {
                std::fs::canonicalize(&*root)
            } else {
                dunce::canonicalize(&*root)
            };
            match resolved {
                Ok(resolved) if resolved.is_dir() => *root = resolved,
                Ok(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("daemon root {root:?} must be a directory"),
                    ));
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
                    ) => {}
                Err(error) => return Err(error),
            }
            *root = root.components().collect();
        }
        let now = Instant::now();
        let roots = std::mem::take(roots)
            .into_iter()
            .map(|root| {
                let state = RootState {
                    configured: true,
                    seed_chain: Vec::new(),
                    pending: BTreeSet::new(),
                    initial_file_hints: BTreeMap::new(),
                    initial_hint_sequence: 0,
                    initial_hint_overflow: false,
                    initial_hint_gate: None,
                    initial_hint_backoff: BTreeMap::new(),
                    retries: BTreeMap::new(),
                    ready_at: now,
                    reconcile_at: if on_demand {
                        now + Duration::from_secs(365 * 24 * 3600)
                    } else {
                        now
                    },
                    active: false,
                    active_path: None,
                    active_generation: None,
                    watch_complete: false,
                    last_completed: None,
                    queued_reconcile: None,
                    active_reconcile: None,
                    request_parent: None,
                    on_demand,
                    managed_initial_pending: false,
                    initial_retry_attempts: 0,
                    managed_change_gate: None,
                    managed_batch: BTreeSet::new(),
                };
                (root, state)
            })
            .collect();
        Ok(Self(Arc::new(Shared {
            roots: Mutex::new(roots),
            retirements: Mutex::new(Retirements::default()),
            client_ingests: Mutex::new(VecDeque::new()),
            stop: Arc::new(AtomicBool::new(false)),
            worker: Mutex::new(None),
            managed_walk: AtomicBool::new(false),
            halted_by_size_cap: AtomicBool::new(false),
            #[cfg(test)]
            test_forced_scan_locks: std::sync::atomic::AtomicUsize::new(0),
        })))
    }

    pub fn roots(&self) -> Vec<PathBuf> {
        self.0
            .roots
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, state)| state.configured)
            .map(|(root, _)| root.clone())
            .collect()
    }

    /// Queue an exact legacy-root retirement on the same thread that commits
    /// and publishes walk-index updates. The receiver may be dropped before
    /// execution to cancel a queued retirement.
    pub fn retire_root(
        &self,
        root: PathBuf,
        expected: Revision,
    ) -> io::Result<tokio::sync::oneshot::Receiver<Result<Revision, String>>> {
        self.retire_root_cancellable(root, expected, Arc::clone(&self.0.stop))
    }

    /// The caller must set `cancelled` on shutdown or if its source becomes
    /// invalid. An in-progress SQLite transaction observes it and rolls back.
    pub fn retire_root_cancellable(
        &self,
        root: PathBuf,
        expected: Revision,
        cancelled: Arc<AtomicBool>,
    ) -> io::Result<tokio::sync::oneshot::Receiver<Result<Revision, String>>> {
        self.retire_root_guarded(root, expected, cancelled, None)
    }

    /// Also checks a synchronous source guard during the retirement transaction.
    pub fn retire_root_guarded(
        &self,
        root: PathBuf,
        expected: Revision,
        cancelled: Arc<AtomicBool>,
        source_guard: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    ) -> io::Result<tokio::sync::oneshot::Receiver<Result<Revision, String>>> {
        if !root.is_absolute()
            || root
                .components()
                .any(|part| matches!(part, std::path::Component::ParentDir))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid retirement root",
            ));
        }
        if self.0.stopping() {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "refresh worker is stopping",
            ));
        }
        if self
            .0
            .worker
            .lock()
            .map_err(|_| io::Error::other("refresh worker lock unavailable"))?
            .is_none()
        {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "refresh worker is not running",
            ));
        }
        let guard = dunce::canonicalize(&root)?
            .components()
            .collect::<PathBuf>();
        let roots = self
            .0
            .roots
            .lock()
            .map_err(|_| io::Error::other("refresh roots lock unavailable"))?;
        if roots.keys().any(|root| dunce::simplified(root) == guard) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cannot retire an active walk root",
            ));
        }
        let (completion, receiver) = tokio::sync::oneshot::channel();
        let mut pending = self
            .0
            .retirements
            .lock()
            .map_err(|_| io::Error::other("retirement queue unavailable"))?;
        if self.0.stopping() {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "refresh worker is stopping",
            ));
        }
        if pending.active.len() >= 16 || pending.active.contains(&guard) {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "retirement queue is full or root is pending",
            ));
        }
        pending.active.insert(guard.clone());
        pending.queue.push_back(Retirement {
            root,
            guard,
            expected,
            cancelled,
            source_guard,
            completion,
        });
        drop(pending);
        drop(roots);
        self.0.wake();
        Ok(receiver)
    }

    /// Add a newly classified walk root to the running writer. Existing roots
    /// are unchanged and a new root starts with a full reconciliation.
    pub fn add_root(&self, root: PathBuf) -> io::Result<bool> {
        self.add_root_with_mode(root, false)
    }

    /// Admit a foreground root without scheduling its first walk until asked.
    pub fn add_root_on_demand(&self, root: PathBuf) -> io::Result<bool> {
        self.add_root_with_mode(root, true)
    }

    fn add_root_with_mode(&self, root: PathBuf, on_demand: bool) -> io::Result<bool> {
        if !root.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "daemon root must be absolute",
            ));
        }
        let resolved = if on_demand {
            std::fs::canonicalize(&root)
        } else {
            dunce::canonicalize(&root)
        };
        let root = match resolved {
            Ok(root) if root.is_dir() => root,
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "daemon root must be a directory",
                ));
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
                ) =>
            {
                root
            }
            Err(error) => return Err(error),
        }
        .components()
        .collect::<PathBuf>();
        let now = Instant::now();
        let mut roots = self
            .0
            .roots
            .lock()
            .map_err(|_| io::Error::other("refresh roots lock unavailable"))?;
        if self.0.stopping() {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "refresh worker is stopping",
            ));
        }
        if self
            .0
            .retirements
            .lock()
            .map_err(|_| io::Error::other("retirement queue unavailable"))?
            .active
            .contains(dunce::simplified(&root))
        {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "root retirement is in progress",
            ));
        }
        if roots.contains_key(&root) {
            return Ok(false);
        }
        roots.insert(
            root,
            RootState {
                configured: true,
                seed_chain: Vec::new(),
                pending: BTreeSet::new(),
                initial_file_hints: BTreeMap::new(),
                initial_hint_sequence: 0,
                initial_hint_overflow: false,
                initial_hint_gate: None,
                initial_hint_backoff: BTreeMap::new(),
                retries: BTreeMap::new(),
                ready_at: now,
                reconcile_at: if on_demand {
                    now + Duration::from_secs(365 * 24 * 3600)
                } else {
                    now
                },
                active: false,
                active_path: None,
                active_generation: None,
                watch_complete: false,
                last_completed: None,
                queued_reconcile: None,
                active_reconcile: None,
                request_parent: None,
                on_demand,
                managed_initial_pending: self.0.managed_walk.load(Ordering::Acquire),
                initial_retry_attempts: 0,
                managed_change_gate: None,
                managed_batch: BTreeSet::new(),
            },
        );
        drop(roots);
        self.0.wake();
        Ok(true)
    }

    /// Transfer a root to another backend before this handle's writer starts.
    /// Lock ordering matches `Runtime::start_internal`; accepted work is never
    /// silently discarded during backend classification.
    pub fn exclude_root_before_start(&self, root: &Path) -> io::Result<bool> {
        let worker = self
            .0
            .worker
            .lock()
            .map_err(|_| io::Error::other("refresh worker lock unavailable"))?;
        if worker.is_some() || self.0.stopping() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "refresh worker already started or stopped",
            ));
        }
        let mut roots = self
            .0
            .roots
            .lock()
            .map_err(|_| io::Error::other("refresh roots lock unavailable"))?;
        let Some(state) = roots.get(root) else {
            return Ok(false);
        };
        if state.active
            || !state.pending.is_empty()
            || !state.managed_batch.is_empty()
            || !state.retries.is_empty()
            || state.queued_reconcile.is_some()
            || state.active_reconcile.is_some()
        {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "refresh work is already queued for this root",
            ));
        }
        roots.remove(root);
        Ok(true)
    }

    pub fn request_refresh(&self, root: &Path) -> RefreshRequest {
        if self.0.stopping() {
            return RefreshRequest::Stopping;
        }
        let mut states = self.0.roots.lock().unwrap();
        if !states.contains_key(root) {
            let enclosing = states
                .iter()
                .filter(|(configured, state)| {
                    state.configured
                        && crate::api::mutation_path_in_scope(
                            dunce::simplified(configured),
                            dunce::simplified(root),
                        )
                })
                .max_by_key(|(configured, _)| configured.components().count())
                .map(|(configured, _)| configured.clone());
            if enclosing.is_none() {
                return RefreshRequest::UnknownRoot;
            }
            if states.values().filter(|state| !state.configured).count() >= MAX_DIRTY_BRANCHES {
                let idle = states
                    .iter()
                    .find(|(_, state)| {
                        !state.configured
                            && !state.active
                            && state.pending.is_empty()
                            && state.retries.is_empty()
                            && state.queued_reconcile.is_none()
                    })
                    .map(|(path, _)| path.clone());
                let Some(idle) = idle else {
                    return RefreshRequest::Stopping;
                };
                // The durable cache stays readable. A later request re-admits it
                // and verifies it again before trusting it as fresh.
                states.remove(&idle);
            }
            let enclosing = enclosing.unwrap();
            if resolved_root(root).is_err() || !same_filesystem(&enclosing, root) {
                return RefreshRequest::UnknownRoot;
            }
            // A separately committed subtree can finish while the configured root's
            // initial traversal is still running. It is not an additional access root.
            let now = Instant::now();
            states.insert(
                root.to_path_buf(),
                RootState {
                    configured: false,
                    seed_chain: Vec::new(),
                    pending: BTreeSet::new(),
                    initial_file_hints: BTreeMap::new(),
                    initial_hint_sequence: 0,
                    initial_hint_overflow: false,
                    initial_hint_gate: None,
                    initial_hint_backoff: BTreeMap::new(),
                    managed_initial_pending: false,
                    initial_retry_attempts: 0,
                    managed_change_gate: None,
                    managed_batch: BTreeSet::new(),
                    retries: BTreeMap::new(),
                    ready_at: now,
                    reconcile_at: now + Duration::from_secs(365 * 24 * 3600),
                    active: false,
                    active_path: None,
                    active_generation: None,
                    watch_complete: false,
                    last_completed: None,
                    queued_reconcile: None,
                    active_reconcile: None,
                    request_parent: None,
                    on_demand: true,
                },
            );
        }
        let state = states.get_mut(root).expect("refresh root exists");
        if state.active
            || state.queued_reconcile.is_some()
            || (state.last_completed.is_none() && !state.on_demand)
            || !state.retries.is_empty()
            || !state.pending.is_empty()
            || !state.managed_batch.is_empty()
        {
            return RefreshRequest::AlreadyPending;
        }
        let now = Instant::now();
        if state.on_demand {
            state.enqueue(root, root.to_path_buf(), now);
            state.ready_at = now;
            state.request_parent = telemetry::enabled().then(Context::current);
            drop(states);
            self.0.wake();
            return RefreshRequest::Queued;
        }
        if state.reconcile_at > now {
            return RefreshRequest::Fresh;
        }
        state.enqueue(root, root.to_path_buf(), now);
        state.ready_at = now;
        state.request_parent = telemetry::enabled().then(Context::current);
        drop(states);
        self.0.wake();
        RefreshRequest::Queued
    }

    /// Queue a reconciliation that starts after this request, including if an
    /// earlier scan is still traversing or committing this root.
    pub fn reconcile_after_mutation(&self, root: &Path, completion: ReconcileCompletion) -> bool {
        self.enqueue_mutation(root, root, completion, false).is_ok()
    }

    /// Queue a fresh full-root scan and reserve the generation used by its preview.
    pub fn force_refresh(&self, root: &Path, completion: ReconcileCompletion) -> Option<u64> {
        self.enqueue_mutation(root, root, completion, true)
            .ok()
            .flatten()
    }

    pub fn reconcile_path_after_mutation(
        &self,
        root: &Path,
        path: &Path,
        completion: ReconcileCompletion,
    ) -> bool {
        crate::api::mutation_path_in_scope(root, path)
            && self.enqueue_mutation(root, path, completion, false).is_ok()
    }

    fn enqueue_mutation(
        &self,
        root: &Path,
        path: &Path,
        completion: ReconcileCompletion,
        reserve_generation: bool,
    ) -> Result<Option<u64>, ()> {
        if self.0.stopping() {
            return Err(());
        }
        let mut states = self.0.roots.lock().unwrap();
        let Some(state) = states.get_mut(root) else {
            return Err(());
        };
        if state.queued_reconcile.is_some() {
            return Err(());
        }
        // Reserve while holding the root-state lock that admits this request.
        let generation =
            reserve_generation.then(|| PREVIEW_GENERATION.fetch_add(1, Ordering::Relaxed));
        state.queued_reconcile = Some(ReconcileRequest {
            path: path.into(),
            completion,
            generation,
            queued_at: Instant::now(),
            parent: telemetry::enabled().then(Context::current),
        });
        drop(states);
        self.0.wake();
        Ok(generation)
    }

    /// Queue verified client observations for race-free, single-writer upsert on the
    /// daemon's worker thread.
    pub fn ingest_client_update(
        &self,
        kind: ClientIngestKind,
    ) -> io::Result<tokio::sync::oneshot::Receiver<Result<ClientIngestReport, String>>> {
        const MAX_CLIENT_INGESTS: usize = 32;
        if self.0.stopping() {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "refresh worker is stopping",
            ));
        }
        if self
            .0
            .worker
            .lock()
            .map_err(|_| io::Error::other("refresh worker lock unavailable"))?
            .is_none()
        {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "refresh worker is not running",
            ));
        }
        let mut queue = self
            .0
            .client_ingests
            .lock()
            .map_err(|_| io::Error::other("client ingest queue unavailable"))?;
        if queue.len() >= MAX_CLIENT_INGESTS {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "client ingest queue is full",
            ));
        }
        let (completion, receiver) = tokio::sync::oneshot::channel();
        queue.push_back(ClientIngestRequest { kind, completion });
        drop(queue);
        self.0.wake();
        Ok(receiver)
    }

    pub fn scope_sync_state(&self, root: &Path, scope: &Path) -> Option<ScopeSyncState> {
        const MAX_DIRTY_PATHS: usize = 512;
        let (watch_complete, initial_done, reconcile_at, on_demand, mut dirty_paths) = {
            let states = self.0.roots.lock().unwrap();
            let state = states.get(root).or_else(|| {
                let simplified = dunce::simplified(root);
                states
                    .iter()
                    .find(|(candidate, _)| dunce::simplified(candidate) == simplified)
                    .map(|(_, state)| state)
            })?;
            let mut dirty_paths = Vec::new();
            let mut record = |path: &Path| {
                let p_simple = dunce::simplified(path);
                let s_simple = dunce::simplified(scope);
                if s_simple.starts_with(p_simple) {
                    dirty_paths.push(scope.to_path_buf());
                } else if let Ok(relative) = p_simple.strip_prefix(s_simple) {
                    if path.starts_with(scope) {
                        dirty_paths.push(path.to_path_buf());
                    } else {
                        dirty_paths.push(scope.join(relative));
                    }
                }
            };
            for path in &state.pending {
                record(path);
            }
            for path in state.retries.keys() {
                record(path);
            }
            for path in &state.managed_batch {
                record(path);
            }
            for path in state.initial_file_hints.keys() {
                record(path);
            }
            if let Some(reconcile) = &state.queued_reconcile {
                record(&reconcile.path);
            }
            if state.active
                && let Some(active_path) = &state.active_path
            {
                record(active_path);
            }
            (
                state.watch_complete,
                !state.managed_initial_pending && state.last_completed.is_some(),
                state.reconcile_at,
                state.on_demand,
                dirty_paths,
            )
        };
        dirty_paths.sort();
        let mut coalesced: Vec<PathBuf> = Vec::with_capacity(dirty_paths.len());
        for path in dirty_paths {
            if coalesced
                .last()
                .is_some_and(|ancestor| path.starts_with(ancestor))
            {
                continue;
            }
            coalesced.push(path);
        }
        let mut dirty_paths = coalesced;
        let readonly = is_readonly_mount(scope);
        let mut watched = (watch_complete && initial_done) || readonly;
        if dirty_paths.len() > MAX_DIRTY_PATHS {
            dirty_paths.clear();
            watched = false;
        }
        let in_window = readonly || reconcile_at > Instant::now();
        let fresh = watched && initial_done && in_window && dirty_paths.is_empty() && !on_demand;
        Some(ScopeSyncState {
            fresh,
            watched,
            dirty_paths,
        })
    }
}

#[cfg(unix)]
fn is_readonly_mount(path: &Path) -> bool {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};
    let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: c_path is NUL-terminated and stat points to valid writable storage.
    if unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) } != 0 {
        return false;
    }
    (stat.f_flag & libc::ST_RDONLY) != 0
}

#[cfg(not(unix))]
fn is_readonly_mount(_path: &Path) -> bool {
    false
}

fn set_watch_complete(shared: &Shared, watch_path: &Path, complete: bool) {
    let mut states = shared.roots.lock().unwrap();
    for (root, state) in states.iter_mut() {
        if root == watch_path
            || (!state.configured
                && dunce::simplified(root).starts_with(dunce::simplified(watch_path)))
        {
            state.watch_complete = complete;
        }
    }
}

fn same_filesystem(root: &Path, requested: &Path) -> bool {
    let root = dunce::simplified(root);
    let requested = dunce::simplified(requested);
    let Ok((base, _)) = observe_file(root) else {
        return false;
    };
    for path in requested.ancestors().take_while(|path| *path != root) {
        let Ok((entry, _)) = observe_file(path) else {
            return false;
        };
        if entry.kind != EntryKind::Directory
            || base
                .object
                .zip(entry.object)
                .is_some_and(|(base, entry)| base.volume != entry.volume)
        {
            return false;
        }
    }
    true
}

/// Owns the worker. Dropping it cancels scans, drains any completed update
/// admitted to the writer, and joins the thread.
pub struct Runtime {
    handle: RefreshHandle,
    worker: Option<JoinHandle<()>>,
    watch_ready: tokio::sync::watch::Receiver<bool>,
}

fn resumable_walk_supported(settings: &Settings) -> bool {
    settings.resumable_initial_walk
        && (!settings.ntfs_mft || cfg!(any(target_os = "linux", target_os = "macos")))
}

fn root_prefers_resumable_walk(settings: &Settings, root: &Path) -> bool {
    if !settings.resumable_initial_walk {
        return false;
    }
    if !settings.ntfs_mft {
        return true;
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        !crate::scan::ntfs::is_ntfs_path(root) || crate::scan::ntfs::probe(root).is_err()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = root;
        false
    }
}

impl Runtime {
    pub fn start(
        index: Index,
        settings: Settings,
        handle: RefreshHandle,
        publish: impl Fn(&[Commit]) -> RunResult + Send + 'static,
        progress: impl Fn(Progress) + Send + Sync + 'static,
    ) -> io::Result<Self> {
        Self::start_internal(
            index,
            settings,
            handle,
            Publication::Full(Box::new(publish)),
            progress,
            |_| {},
            false,
            || false,
        )
    }

    pub fn start_with_preview(
        index: Index,
        settings: Settings,
        handle: RefreshHandle,
        publish: impl Fn(&[Commit]) -> RunResult + Send + 'static,
        progress: impl Fn(Progress) + Send + Sync + 'static,
        preview: impl Fn(Preview) + Send + Sync + 'static,
    ) -> io::Result<Self> {
        Self::start_internal(
            index,
            settings,
            handle,
            Publication::Full(Box::new(publish)),
            progress,
            preview,
            true,
            || true,
        )
    }

    /// Start a preview-enabled worker publishing only durable revision watermarks.
    pub fn start_revisions_with_preview(
        index: Index,
        settings: Settings,
        handle: RefreshHandle,
        publish: impl Fn(&[Revision]) -> RunResult + Send + 'static,
        progress: impl Fn(Progress) + Send + Sync + 'static,
        preview: impl Fn(Preview) + Send + Sync + 'static,
    ) -> io::Result<Self> {
        Self::start_revisions_with_conditional_preview(
            index,
            settings,
            handle,
            publish,
            progress,
            preview,
            || true,
        )
    }

    /// Start a preview-enabled worker that only materializes temporary walk
    /// preview databases while `preview_wanted()` returns true.
    pub fn start_revisions_with_conditional_preview(
        index: Index,
        settings: Settings,
        handle: RefreshHandle,
        publish: impl Fn(&[Revision]) -> RunResult + Send + 'static,
        progress: impl Fn(Progress) + Send + Sync + 'static,
        preview: impl Fn(Preview) + Send + Sync + 'static,
        preview_wanted: impl Fn() -> bool + Send + Sync + 'static,
    ) -> io::Result<Self> {
        Self::start_internal(
            index,
            settings,
            handle,
            Publication::Revisions(Box::new(publish)),
            progress,
            preview,
            true,
            preview_wanted,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Worker configuration, callbacks, and preview demand gate"
    )]
    fn start_internal(
        index: Index,
        settings: Settings,
        handle: RefreshHandle,
        publish: Publication,
        progress: impl Fn(Progress) + Send + Sync + 'static,
        preview: impl Fn(Preview) + Send + Sync + 'static,
        preview_enabled: bool,
        preview_wanted: impl Fn() -> bool + Send + Sync + 'static,
    ) -> io::Result<Self> {
        if settings.reconcile_interval.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "reconciliation interval must be positive",
            ));
        }
        let mut registration = handle.0.worker.lock().unwrap();
        if registration.is_some() || handle.0.stopping() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "refresh handle is already in use",
            ));
        }
        let read = index.read().map_err(io::Error::other)?;
        {
            let mut states = handle.0.roots.lock().unwrap();
            handle
                .0
                .managed_walk
                .store(resumable_walk_supported(&settings), Ordering::Release);
            for (root, state) in &mut *states {
                state.managed_initial_pending = root_prefers_resumable_walk(&settings, root);
                state.last_completed = read
                    .completed_scan(root)
                    .map_err(io::Error::other)?
                    .map(|scan| scan.times.finished_at);
                if state.on_demand && state.last_completed.is_some() {
                    state.reconcile_at = Instant::now();
                }
            }
        }
        drop(read);
        let shared = Arc::clone(&handle.0);
        let (watch_ready_tx, watch_ready) = tokio::sync::watch::channel(false);
        let worker = thread::Builder::new()
            .name("zdirstat-refresh".into())
            .spawn(move || {
                work(
                    &index,
                    &settings,
                    &shared,
                    publish,
                    progress,
                    preview,
                    preview_enabled,
                    preview_wanted,
                    watch_ready_tx,
                )
            })?;
        *registration = Some(worker.thread().clone());
        drop(registration);
        Ok(Self {
            handle,
            worker: Some(worker),
            watch_ready,
        })
    }

    /// Wait until the first watcher setup pass has completed before advertising roots.
    pub async fn wait_for_initial_watch_setup(&self) -> io::Result<()> {
        let mut ready = self.watch_ready.clone();
        while !*ready.borrow_and_update() {
            ready
                .changed()
                .await
                .map_err(|_| io::Error::other("index watcher stopped during startup"))?;
        }
        Ok(())
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        self.handle.0.stop.store(true, Ordering::Release);
        self.handle.0.wake();
        if let Some(worker) = self.worker.take()
            && worker.join().is_err()
        {
            eprintln!("zdirstat refresh worker panicked");
        }
    }
}

struct WatchFence {
    id: u64,
    root_object: Option<ObjectId>,
    created_at: Instant,
    dirty_paths: BTreeSet<PathBuf>,
}

impl WatchFence {
    fn record_dirty(&mut self, root: &Path, branch: &Path) {
        if self.dirty_paths.iter().any(|path| branch.starts_with(path)) {
            return;
        }
        self.dirty_paths.retain(|path| !path.starts_with(branch));
        if self.dirty_paths.len() >= MAX_DIRTY_BRANCHES {
            self.dirty_paths.clear();
            self.dirty_paths.insert(root.to_path_buf());
        } else {
            self.dirty_paths.insert(branch.to_path_buf());
        }
    }
}

struct RootWatch {
    path: PathBuf,
    current: Option<(Option<ObjectId>, WatchBackend)>,
    overflow: Arc<AtomicBool>,
    dropped: Arc<AtomicU64>,
    reported_error: bool,
    initialized: bool,
    fences: Vec<WatchFence>,
    #[cfg(target_os = "linux")]
    partial_retry_at: Option<Instant>,
    #[cfg(target_os = "linux")]
    partial_paths: Option<BTreeSet<PathBuf>>,
    #[cfg(target_os = "linux")]
    partial_exclusions: (Option<PathBuf>, Option<PathBuf>),
}

enum WatchBackend {
    Notify {
        _watcher: RecommendedWatcher,
    },
    #[cfg(windows)]
    Journal(Box<ntfs_journal::JournalWatch>),
}

// A single inaccessible directory can make inotify's recursive registration
// fail for the entire root. Keep a bounded, best-effort set of nonrecursive
// watches on readable directories; normal reconciliation still covers gaps.
#[cfg(target_os = "linux")]
fn is_linux_mount_root(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Some(parent) = path.parent() else {
        return true;
    };
    let (Ok(meta), Ok(parent_meta)) = (
        std::fs::symlink_metadata(path),
        std::fs::symlink_metadata(parent),
    ) else {
        return false;
    };
    meta.dev() != parent_meta.dev()
}

#[cfg(target_os = "linux")]
fn partial_watch(
    watcher: &mut RecommendedWatcher,
    directory: &Path,
    state_directory: Option<&Path>,
    index_file: Option<&Path>,
    watched: &mut BTreeSet<PathBuf>,
    max_entries: usize,
) -> notify::Result<()> {
    use std::os::unix::fs::MetadataExt;
    const MAX_DIRECTORIES: usize = 1024;
    if watched.contains(directory) || watched.len() >= MAX_DIRECTORIES {
        return Ok(());
    }
    let Ok(root_metadata) = std::fs::symlink_metadata(directory) else {
        return Ok(());
    };
    if !root_metadata.file_type().is_dir() {
        return Ok(());
    }
    let root_dev = root_metadata.dev();
    watcher.watch(directory, RecursiveMode::NonRecursive)?;
    watched.insert(directory.to_owned());
    let mut directories = VecDeque::from([directory.to_owned()]);
    let mut inspected = 0;
    while let Some(directory) = directories.pop_front() {
        let Ok(entries) = std::fs::read_dir(directory) else {
            continue;
        };
        for entry in entries {
            inspected += 1;
            if inspected > max_entries {
                return Ok(());
            }
            let Ok(entry) = entry else { continue };
            let path = entry.path();
            if is_internal_path(&path, state_directory, index_file)
                || !entry.file_type().is_ok_and(|kind| kind.is_dir())
                || !std::fs::symlink_metadata(&path)
                    .is_ok_and(|metadata| metadata.dev() == root_dev)
            {
                continue;
            }
            if watched.len() >= MAX_DIRECTORIES {
                return Ok(());
            }
            if !watched.contains(&path) && watcher.watch(&path, RecursiveMode::NonRecursive).is_ok()
            {
                watched.insert(path.clone());
                directories.push_back(path);
            }
        }
    }
    Ok(())
}

impl RootWatch {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            current: None,
            overflow: Arc::new(AtomicBool::new(false)),
            dropped: Arc::new(AtomicU64::new(0)),
            reported_error: false,
            initialized: false,
            fences: Vec::new(),
            #[cfg(target_os = "linux")]
            partial_retry_at: None,
            #[cfg(target_os = "linux")]
            partial_paths: None,
            #[cfg(target_os = "linux")]
            partial_exclusions: (None, None),
        }
    }

    fn prune_expired_fences(&mut self, now: Instant) {
        self.fences
            .retain(|fence| now.saturating_duration_since(fence.created_at) <= WATCH_FENCE_TTL);
    }

    fn has_active_fences(&mut self, now: Instant) -> bool {
        self.prune_expired_fences(now);
        !self.fences.is_empty()
    }

    fn invalidate_fences(&mut self) {
        self.fences.clear();
    }

    fn issue_fence(&mut self, root_object: Option<ObjectId>, now: Instant) -> Option<u64> {
        self.prune_expired_fences(now);
        if !self.is_complete()
            || self.current.as_ref().map(|(object, _)| *object) != Some(root_object)
        {
            self.invalidate_fences();
            return None;
        }
        if self.fences.len() >= MAX_WATCH_FENCES {
            self.fences.remove(0);
        }
        let id = WATCH_FENCE_GENERATION.fetch_add(1, Ordering::Relaxed);
        self.fences.push(WatchFence {
            id,
            root_object,
            created_at: now,
            dirty_paths: BTreeSet::new(),
        });
        Some(id)
    }

    fn take_valid_fence(
        &mut self,
        fence_id: u64,
        root_object: Option<ObjectId>,
        now: Instant,
    ) -> Option<WatchFence> {
        self.prune_expired_fences(now);
        if !self.is_complete()
            || self.current.as_ref().map(|(object, _)| *object) != Some(root_object)
        {
            self.invalidate_fences();
            return None;
        }
        let pos = self.fences.iter().position(|fence| fence.id == fence_id)?;
        let fence = self.fences.remove(pos);
        (fence.root_object == root_object).then_some(fence)
    }

    fn discard_fence(&mut self, fence_id: u64) {
        self.fences.retain(|fence| fence.id != fence_id);
    }

    fn is_complete(&self) -> bool {
        #[cfg(target_os = "linux")]
        let partial = self.partial_paths.is_some();
        #[cfg(not(target_os = "linux"))]
        let partial = false;
        self.current.is_some()
            && !self.overflow.load(Ordering::Acquire)
            && self.dropped.load(Ordering::Relaxed) == 0
            && !partial
    }

    fn sync_watch_complete(&self, shared: &Shared) {
        set_watch_complete(shared, &self.path, self.is_complete());
    }

    fn check(
        &mut self,
        sender: &SyncSender<(usize, Event)>,
        root_id: usize,
        shared: &Arc<Shared>,
        state_directory: Option<&Path>,
        index_file: Option<&Path>,
        ntfs_mft: bool,
    ) {
        let identity = resolved_root(&self.path)
            .and_then(|()| observe_file(&self.path))
            .ok()
            .filter(|(entry, _)| entry.kind == EntryKind::Directory)
            .map(|(entry, _)| entry.object);
        let initialized = std::mem::replace(&mut self.initialized, true);
        #[cfg(target_os = "linux")]
        let retry_partial = self.partial_retry_at.is_some_and(|at| Instant::now() >= at);
        #[cfg(not(target_os = "linux"))]
        let retry_partial = false;
        let same_identity = self.current.as_ref().map(|(identity, _)| *identity) == identity;
        let overflowed = self.overflow.load(Ordering::Acquire);
        if same_identity && !overflowed && !retry_partial {
            self.sync_watch_complete(shared);
            return;
        }
        // A live notify watcher continues delivering events after a burst or
        // queue overflow; tearing down and reinstalling bounded watches on
        // every overflow causes continuous CPU churn. Record the drop and
        // schedule reconciliation instead of rebuilding the watcher.
        if same_identity
            && overflowed
            && !retry_partial
            && matches!(self.current, Some((_, WatchBackend::Notify { .. })))
        {
            self.invalidate_fences();
            self.overflow.store(false, Ordering::Release);
            let dropped = self.dropped.swap(0, Ordering::Relaxed);
            if dropped > 0 {
                DROPPED.add(dropped, &[]);
            }
            if initialized {
                self.enqueue(shared, self.path.clone(), Instant::now());
            }
            self.sync_watch_complete(shared);
            return;
        }

        self.invalidate_fences();
        self.current = None;
        set_watch_complete(shared, &self.path, false);
        #[cfg(target_os = "linux")]
        {
            self.partial_retry_at = None;
            self.partial_paths = None;
        }
        self.overflow.store(false, Ordering::Release);
        let dropped = self.dropped.swap(0, Ordering::Relaxed);
        if dropped > 0 {
            DROPPED.add(dropped, &[]);
        }
        if let Some(identity) = identity {
            let sender = sender.clone();
            let callback_shared = Arc::clone(shared);
            let watch_path = self.path.clone();
            let overflow = Arc::clone(&self.overflow);
            let dropped = Arc::clone(&self.dropped);
            let state_directory = state_directory.map(Path::to_path_buf);
            let index_file = index_file.map(Path::to_path_buf);
            #[cfg(target_os = "linux")]
            let partial_exclusions = (state_directory.clone(), index_file.clone());
            #[cfg(windows)]
            let journal = (ntfs_mft && self.path.parent().is_none())
                .then(|| ntfs_journal::JournalWatch::open(&self.path))
                .transpose()
                .ok()
                .flatten()
                .map(|journal| WatchBackend::Journal(Box::new(journal)));
            #[cfg(not(windows))]
            let journal: Option<WatchBackend> = None;
            #[cfg(not(windows))]
            let _ = ntfs_mft;
            let watch = journal.map_or_else(
                || {
                    notify::recommended_watcher(move |event: notify::Result<Event>| {
                        match event {
                            Ok(mut event) if !event.need_rescan() => {
                                if matches!(
                                    event.kind,
                                    EventKind::Access(_)
                                        | EventKind::Modify(ModifyKind::Metadata(
                                            MetadataKind::AccessTime
                                        ))
                                ) {
                                    return;
                                }
                                if !event.paths.is_empty() {
                                    event.paths.retain(|path| {
                                        !is_internal_path(
                                            path,
                                            state_directory.as_deref(),
                                            index_file.as_deref(),
                                        )
                                    });
                                    if event.paths.is_empty() {
                                        return;
                                    }
                                }
                                if matches!(
                                    sender.try_send((root_id, event)),
                                    Err(TrySendError::Full(_) | TrySendError::Disconnected(_))
                                ) {
                                    dropped.fetch_add(1, Ordering::Relaxed);
                                    overflow.store(true, Ordering::Release);
                                    set_watch_complete(&callback_shared, &watch_path, false);
                                }
                            }
                            _ => {
                                dropped.fetch_add(1, Ordering::Relaxed);
                                overflow.store(true, Ordering::Release);
                                set_watch_complete(&callback_shared, &watch_path, false);
                            }
                        }
                        callback_shared.wake();
                    })
                    .and_then(|mut watcher| {
                        #[cfg(target_os = "linux")]
                        if is_linux_mount_root(&self.path) {
                            // Recursive inotify on a filesystem/mount root (such as `/`
                            // or a mounted `/home` volume) walks every directory without
                            // bounds or pacing and can exhaust system watch limits. Use
                            // bounded same-volume watches and periodic reconciliation.
                            let mut paths = BTreeSet::new();
                            partial_watch(
                                &mut watcher,
                                &self.path,
                                partial_exclusions.0.as_deref(),
                                partial_exclusions.1.as_deref(),
                                &mut paths,
                                16_384,
                            )?;
                            if paths.is_empty() {
                                return Err(notify::Error::generic(
                                    "partial watcher root is unavailable",
                                ));
                            }
                            let count = paths.len();
                            self.partial_paths = Some(paths);
                            self.partial_exclusions = partial_exclusions;
                            eprintln!(
                                "watching mount root {:?} with bounded same-volume watches ({count} directories) and reconciliation",
                                self.path
                            );
                        } else if let Err(error) = watcher.watch(&self.path, RecursiveMode::Recursive) {
                                // The failed recursive registration may have
                                // installed watches before reaching the error.
                                // Remove them before building a bounded set.
                                let _ = watcher.unwatch(&self.path);
                                let mut paths = BTreeSet::new();
                                partial_watch(&mut watcher, &self.path, partial_exclusions.0.as_deref(), partial_exclusions.1.as_deref(), &mut paths, 16_384)?;
                                if paths.is_empty() {
                                    return Err(notify::Error::generic("partial watcher root is unavailable"));
                                }
                                self.partial_paths = Some(paths);
                                self.partial_exclusions = partial_exclusions;
                                eprintln!("cannot watch {:?} recursively; using bounded partial watches and reconciliation: {error}", self.path);
                                self.partial_retry_at = Some(Instant::now() + PARTIAL_WATCH_RETRY);
                        }
                        #[cfg(not(target_os = "linux"))]
                        watcher.watch(&self.path, RecursiveMode::Recursive)?;
                        Ok(WatchBackend::Notify { _watcher: watcher })
                    })
                },
                Ok,
            );
            match watch {
                Ok(watcher) => {
                    self.current = Some((identity, watcher));
                    self.reported_error = false;
                }
                Err(error) if !self.reported_error => {
                    eprintln!(
                        "cannot watch {:?}; using reconciliation: {error}",
                        self.path
                    );
                    self.reported_error = true;
                }
                Err(_) => {
                    self.sync_watch_complete(shared);
                    return;
                }
            }
        }
        if initialized {
            self.enqueue(shared, self.path.clone(), Instant::now());
        }
        self.sync_watch_complete(shared);
    }

    #[cfg(windows)]
    fn poll_journal(
        &mut self,
        sender: &SyncSender<(usize, Event)>,
        root_id: usize,
        shared: &Shared,
        state_directory: Option<&Path>,
        index_file: Option<&Path>,
    ) {
        let Some((_, WatchBackend::Journal(journal))) = &mut self.current else {
            return;
        };
        let result = journal.poll(
            |path| is_internal_path(path, state_directory, index_file),
            |mut event| {
                if !event.paths.iter().any(|path| path.starts_with(&self.path)) {
                    return;
                }
                if !event.paths.is_empty() {
                    event
                        .paths
                        .retain(|path| !is_internal_path(path, state_directory, index_file));
                    if event.paths.is_empty() {
                        return;
                    }
                }
                if matches!(
                    sender.try_send((root_id, event)),
                    Err(TrySendError::Full(_) | TrySendError::Disconnected(_))
                ) {
                    self.dropped.fetch_add(1, Ordering::Relaxed);
                    self.overflow.store(true, Ordering::Release);
                    set_watch_complete(shared, &self.path, false);
                }
                shared.wake();
            },
        );
        if result.is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            self.overflow.store(true, Ordering::Release);
            set_watch_complete(shared, &self.path, false);
            shared.wake();
        }
    }

    fn enqueue(&mut self, shared: &Shared, branch: PathBuf, now: Instant) {
        for fence in &mut self.fences {
            fence.record_dirty(&self.path, &branch);
        }
        let mut states = shared.roots.lock().unwrap();
        for (root, state) in states.iter_mut() {
            if root == &self.path
                || (!state.configured
                    && dunce::simplified(root).starts_with(dunce::simplified(&self.path)))
            {
                let affected = if let Ok(relative) =
                    dunce::simplified(&branch).strip_prefix(dunce::simplified(root))
                {
                    Some(root.join(relative))
                } else if dunce::simplified(root).starts_with(dunce::simplified(&branch)) {
                    Some(root.clone())
                } else {
                    None
                };
                if let Some(affected) = affected {
                    state.enqueue(root, affected, now);
                }
            }
        }
    }

    fn record(&mut self, event: Event, shared: &Shared, read: Option<&Read>) {
        #[cfg(target_os = "linux")]
        if let (Some(paths), Some((_, WatchBackend::Notify { _watcher }))) =
            (&mut self.partial_paths, &mut self.current)
        {
            let state_directory = self.partial_exclusions.0.as_deref();
            let index_file = self.partial_exclusions.1.as_deref();
            if matches!(
                event.kind,
                EventKind::Create(_)
                    | EventKind::Remove(_)
                    | EventKind::Modify(ModifyKind::Name(_))
            ) {
                // A path can be deleted and recreated before the event is
                // handled. Rebind its watches even if a directory is already
                // present at the same name.
                let obsolete: Vec<_> = paths
                    .iter()
                    .filter(|watched| event.paths.iter().any(|path| watched.starts_with(path)))
                    .cloned()
                    .collect();
                for path in obsolete {
                    let _ = _watcher.unwatch(&path);
                    paths.remove(&path);
                }
            }
            if matches!(
                event.kind,
                EventKind::Create(_)
                    | EventKind::Modify(ModifyKind::Name(_) | ModifyKind::Metadata(_))
            ) {
                for path in &event.paths {
                    if path.starts_with(&self.path)
                        && !is_internal_path(path, state_directory, index_file)
                    {
                        // The original event still goes through reconciliation;
                        // registration can race with file creation.
                        let _ =
                            partial_watch(_watcher, path, state_directory, index_file, paths, 1024);
                    }
                }
            }
        }
        let now = Instant::now();
        {
            let mut states = shared.roots.lock().unwrap();
            if let Some(state) = states.get_mut(&self.path)
                && state.managed_initial_pending
            {
                for path in &event.paths {
                    state.note_initial_hint(&self.path, path);
                }
            }
        }
        #[cfg(windows)]
        if let Some((object, links)) = ntfs_journal::object_hint(&event) {
            if let Some(paths) =
                read.and_then(|read| self.verified_external_aliases(&event, read, object, links))
            {
                for path in paths {
                    self.enqueue(shared, path, now);
                }
            } else {
                self.enqueue(shared, self.path.clone(), now);
            }
            return;
        }
        if event.paths.is_empty() {
            self.enqueue(shared, self.path.clone(), now);
        }
        if matches!(event.kind, EventKind::Modify(ModifyKind::Name(_))) {
            // Reconcile the common ancestor in one update when the backend
            // supplies both sides. An unpaired notification cannot identify
            // the other branch, so reconcile the root atomically.
            let ancestor = if let [from, to] = event.paths.as_slice() {
                from.parent().and_then(|parent| {
                    parent
                        .ancestors()
                        .find(|path| to.starts_with(path) && path.starts_with(&self.path))
                })
            } else {
                None
            };
            self.enqueue(shared, ancestor.unwrap_or(&self.path).to_path_buf(), now);
            return;
        }
        for path in event.paths {
            if !path.starts_with(&self.path) {
                continue;
            }
            if cfg!(windows)
                && event.kind == EventKind::Modify(ModifyKind::Any)
                && let Some(Ok(previous)) = read.map(|read| read.by_path(&self.path, &path))
                && previous
                    .as_ref()
                    .is_none_or(|entry| entry.entry.kind == EntryKind::Directory)
                && let Ok((current, issues)) = observe_file(&path)
                && issues.is_empty()
                && current.kind == EntryKind::Directory
                && previous.is_none_or(|entry| {
                    entry.entry.kind == EntryKind::Directory
                        && current.object == entry.entry.object
                        && current.modified_at == entry.entry.modified_at
                        && current.created_at == entry.entry.created_at
                })
            {
                // Windows can emit directory attribute notifications during
                // enumeration, including before a first scan has committed.
                // Creation and real child changes have their own events.
                continue;
            }
            // FSEvents can coalesce a file's creation and later writes into
            // one notification. An exact file hint still checks its indexed
            // identity before deciding whether to scan the parent.
            if matches!(
                event.kind,
                EventKind::Modify(_)
                    | EventKind::Create(CreateKind::File)
                    | EventKind::Remove(RemoveKind::File | RemoveKind::Folder)
            ) {
                self.enqueue(shared, path, now);
                continue;
            }
            // The parent observes deletions and both sides of a rename. Resolve
            // it against the committed index when the worker starts the scan.
            let branch = path.parent().filter(|path| path.starts_with(&self.path));
            self.enqueue(shared, branch.unwrap_or(&self.path).to_path_buf(), now);
        }
    }

    #[cfg(windows)]
    fn verified_external_aliases(
        &self,
        event: &Event,
        read: &Read,
        object: ObjectId,
        links: u64,
    ) -> Option<Vec<PathBuf>> {
        let [root, outside] = event.paths.as_slice() else {
            return None;
        };
        if root != &self.path || outside.starts_with(root) || links < 2 {
            return None;
        }
        let indexed_root = read.by_path(root, root).ok()??;
        let expected_root = indexed_root.entry.object?;
        let (current_root, issues) = observe_file(root).ok()?;
        if !issues.is_empty()
            || current_root.kind != EntryKind::Directory
            || current_root.object != Some(expected_root)
            || expected_root.volume != object.volume
        {
            return None;
        }
        let paths = read
            .paths_for_object(root, object, MAX_DIRTY_BRANCHES as u32)
            .ok()?;
        if u64::try_from(paths.len()).ok()?.checked_add(1)? != links {
            return None;
        }
        let matches = |path: &Path| {
            ntfs_journal::JournalWatch::verified_link_count(path, object.file, Some(object.volume))
                == Some((object.volume, links))
        };
        if !matches(outside)
            || paths
                .iter()
                .any(|path| !path.starts_with(root) || !matches(path))
            || !matches(outside)
        {
            return None;
        }
        Some(paths)
    }
}

#[derive(Clone, Copy)]
enum ScanClass {
    Reconcile,
    Changed,
    Demand,
}

struct ScanOutcome {
    status: Progress,
    retries: BTreeSet<PathBuf>,
    update: Result<Update, Error>,
}

/// Traversals share one observation budget, including the demand slot used
/// when both background slots are occupied.
struct Pacer {
    state: Mutex<PacerState>,
}

struct PacerState {
    next: Instant,
    base_rate: NonZeroU32,
    overrides: BTreeMap<u64, NonZeroU32>,
    #[cfg(any(windows, test))]
    next_id: u64,
}

#[cfg(any(windows, test))]
struct PacerOverride<'a> {
    pacer: &'a Pacer,
    id: u64,
}

#[cfg(any(windows, test))]
impl Drop for PacerOverride<'_> {
    fn drop(&mut self) {
        self.pacer.state.lock().unwrap().overrides.remove(&self.id);
    }
}

impl Pacer {
    fn new(rate: NonZeroU32) -> Self {
        Self {
            state: Mutex::new(PacerState {
                next: Instant::now(),
                base_rate: rate,
                overrides: BTreeMap::new(),
                #[cfg(any(windows, test))]
                next_id: 0,
            }),
        }
    }

    #[cfg(any(windows, test))]
    fn raise_limit(&self, rate: NonZeroU32) -> PacerOverride<'_> {
        let mut state = self.state.lock().unwrap();
        let id = state.next_id;
        state.next_id = state
            .next_id
            .checked_add(1)
            .expect("pacer override identifiers exhausted");
        state.overrides.insert(id, rate);
        PacerOverride { pacer: self, id }
    }

    fn wait(&self, shared: &Shared) -> ControlFlow<()> {
        if shared.stopping() {
            return ControlFlow::Break(());
        }
        let deadline = self.reserve(Instant::now());
        while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
            if shared.stopping() {
                return ControlFlow::Break(());
            }
            thread::park_timeout(remaining.min(IDLE_WAIT));
        }
        if shared.stopping() {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    }

    fn reserve(&self, now: Instant) -> Instant {
        let mut state = self.state.lock().unwrap();
        let rate = state
            .overrides
            .values()
            .copied()
            .max()
            .unwrap_or(state.base_rate)
            .max(state.base_rate);
        let deadline = state.next.max(now);
        state.next =
            deadline + Duration::from_nanos(1_000_000_000_u64.div_ceil(u64::from(rate.get())));
        deadline
    }
}

type CommitPublication = Box<dyn Fn(&[Commit]) -> RunResult + Send>;
type RevisionPublication = Box<dyn Fn(&[Revision]) -> RunResult + Send>;

enum Publication {
    Full(CommitPublication),
    Revisions(RevisionPublication),
}

enum RuntimeWriter {
    Full(IndexWriter),
    Revisions(RevisionIndexWriter),
}

impl RuntimeWriter {
    fn new(index: Index, publication: &Publication) -> Self {
        match publication {
            Publication::Full(_) => Self::Full(IndexWriter::new(
                index,
                NonZeroUsize::MIN,
                NonZeroUsize::MIN,
            )),
            Publication::Revisions(_) => Self::Revisions(RevisionIndexWriter::new(
                index,
                NonZeroUsize::MIN,
                NonZeroUsize::MIN,
            )),
        }
    }
    fn try_push(
        &mut self,
        submission: Submission,
        now: Instant,
    ) -> Result<(), crate::utils::batcher::PushError<Submission>> {
        match self {
            Self::Full(writer) => writer.try_push(submission, now),
            Self::Revisions(writer) => writer.try_push(submission, now),
        }
    }
    fn next_deadline(&self) -> Option<Instant> {
        match self {
            Self::Full(writer) => writer.next_deadline(),
            Self::Revisions(writer) => writer.next_deadline(),
        }
    }
    fn close(&mut self) {
        match self {
            Self::Full(writer) => writer.close(),
            Self::Revisions(writer) => writer.close(),
        }
    }
    fn is_finished(&self) -> bool {
        match self {
            Self::Full(writer) => writer.is_finished(),
            Self::Revisions(writer) => writer.is_finished(),
        }
    }
    fn discard_uncommitted(&mut self) {
        match self {
            Self::Full(writer) => writer.discard_uncommitted(),
            Self::Revisions(writer) => writer.discard_uncommitted(),
        }
    }
    fn drive(
        &mut self,
        publication: &Publication,
        cancelled: Option<Arc<AtomicBool>>,
        activity: Option<Arc<std::sync::atomic::AtomicU64>>,
    ) -> crate::index::WriterResult<service::RunError> {
        match (self, publication) {
            (Self::Full(writer), Publication::Full(publish)) => {
                writer.drive_with_activity(Instant::now, publish, cancelled, activity)
            }
            (Self::Revisions(writer), Publication::Revisions(publish)) => {
                writer.drive_with_activity(Instant::now, publish, cancelled, activity)
            }
            _ => unreachable!("writer and publication modes match"),
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "Worker state, publication and startup signal"
)]
fn work(
    index: &Index,
    settings: &Settings,
    shared: &Arc<Shared>,
    publish: Publication,
    progress: impl Fn(Progress) + Sync,
    preview: impl Fn(Preview) + Sync,
    preview_enabled: bool,
    preview_wanted: impl Fn() -> bool + Sync,
    watch_ready: tokio::sync::watch::Sender<bool>,
) {
    let last_progress = std::sync::Mutex::new(BTreeMap::<PathBuf, Progress>::new());
    let report_progress = |status: Progress| {
        last_progress
            .lock()
            .unwrap()
            .insert(status.root.clone(), status.clone());
        progress(status);
    };
    let progress = report_progress;
    index.set_max_database_bytes(settings.database_size_max);
    if let Err(error) = index.check_database_size_limit()
        && !shared.halted_by_size_cap.swap(true, Ordering::AcqRel)
    {
        let message = error.to_string();
        eprintln!("{message}");
        let roots: Vec<PathBuf> = shared
            .roots
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, state)| state.configured)
            .map(|(root, _)| root.clone())
            .collect();
        for root in roots {
            progress(Progress {
                root: root.clone(),
                path: root,
                error: Some(message.clone()),
                ..Progress::default()
            });
        }
    }
    let checkpoint_directory = if resumable_walk_supported(settings) {
        crate::index::initial_scan::lease_directory(index.database_path())
            .and_then(|path| {
                if shared
                    .roots
                    .lock()
                    .unwrap()
                    .keys()
                    .any(|root| root.starts_with(&path))
                {
                    return Err(Error::Invalid(
                        "configured root is inside the checkpoint directory",
                    ));
                }
                std::fs::create_dir_all(&path)?;
                Ok(path)
            })
            .and_then(|path| {
                Ok(crate::scan::internal_paths::InternalDirectory::register(
                    &path,
                )?)
            })
            .map_err(|error| eprintln!("resumable walk unavailable: {error}"))
            .ok()
    } else {
        None
    };
    let mut watches: Vec<_> = shared
        .roots
        .lock()
        .unwrap()
        .keys()
        .cloned()
        .map(RootWatch::new)
        .collect();
    let (sender, events) = mpsc::sync_channel(256);
    let (initial_sender, initial_commits) = mpsc::sync_channel::<initial::CommitRequest>(2);
    let mut writer = RuntimeWriter::new(index.clone(), &publish);
    let pacer = Pacer::new(settings.observations_per_second);
    let mut watch_at = Instant::now();
    thread::scope(|scope| {
        type Task<'scope> = (Progress, Operation, ScopedJoinHandle<'scope, ScanOutcome>);
        let mut active: [Option<Task<'_>>; 3] = [None, None, None];
        let mut last_roots = [None, None, None];
        loop {
            while let Ok(mut request) = initial_commits.try_recv() {
                let status = last_progress.lock().unwrap().get(&request.root).cloned();
                let result = index
                    .read()
                    .and_then(|read| read.root_revision(&request.root))
                    .map(|revision| request.update(revision))
                    .map_err(|error| error.to_string())
                    .and_then(|update| {
                        if let Some(mut status) = status {
                            status.committing = true;
                            progress(status.clone());
                            let result = submit_reporting(
                                &mut writer,
                                update,
                                shared,
                                &publish,
                                &progress,
                                &status,
                            );
                            status.committing = false;
                            progress(status);
                            result.map_err(|error| error.to_string())
                        } else {
                            submit(&mut writer, update, shared, &publish, None, None)
                                .map_err(|error| error.to_string())
                        }
                    });
                let _ = request.reply.send(result);
            }
            for slot in &mut active {
                if slot.as_ref().is_some_and(|(_, _, task)| task.is_finished()) {
                    let (started, operation, task) = slot.take().unwrap();
                    let outcome = task.join().unwrap_or_else(|_| ScanOutcome {
                        status: started,
                        retries: BTreeSet::new(),
                        update: Err(Error::Invalid("index refresh worker panicked")),
                    });
                    let attached = operation.attach();
                    let result = finish_scan(
                        outcome,
                        index,
                        settings,
                        shared,
                        &mut writer,
                        &publish,
                        &progress,
                    );
                    drop(attached);
                    operation.finish(result);
                }
            }
            if shared.stopping() {
                if active.iter().all(Option::is_none) {
                    cancel_retirements(shared);
                    cancel_client_ingests(shared);
                    break;
                }
                thread::park_timeout(IDLE_WAIT);
                continue;
            }
            let retirement = shared.retirements.lock().unwrap().queue.pop_front();
            if let Some(retirement) = retirement {
                process_retirement(index, shared, &publish, retirement);
            }
            while let Some(ingest) = shared.client_ingests.lock().unwrap().pop_front() {
                process_client_ingest(
                    index,
                    settings,
                    shared,
                    &mut writer,
                    &mut watches,
                    &sender,
                    &events,
                    &publish,
                    ingest,
                );
            }
            let now = Instant::now();
            // Watch IDs remain stable for queued events; roots are only
            // appended after startup and are never reordered or removed.
            let new_roots: Vec<_> = shared
                .roots
                .lock()
                .unwrap()
                .iter()
                .filter(|(root, state)| {
                    state.configured && !watches.iter().any(|watch| &watch.path == *root)
                })
                .map(|(root, _)| root.clone())
                .collect();
            if !new_roots.is_empty() {
                watches.extend(new_roots.into_iter().map(RootWatch::new));
                watch_at = now;
            }
            if now >= watch_at || watches.iter().any(|w| w.overflow.load(Ordering::Acquire)) {
                for (id, watch) in watches.iter_mut().enumerate() {
                    let tracked = shared.roots.lock().unwrap().contains_key(&watch.path);
                    if !tracked && !watch.has_active_fences(now) {
                        watch.current = None;
                        watch.initialized = false;
                        continue;
                    }
                    let use_mft = settings.ntfs_mft && crate::scan::ntfs::is_ntfs_path(&watch.path);
                    watch.check(
                        &sender,
                        id,
                        shared,
                        settings.state_directory.as_deref(),
                        settings.index_file.as_deref(),
                        use_mft,
                    );
                }
                sample_state(shared, now);
                watch_at = now + WATCH_CHECK;
                watch_ready.send_if_modified(|ready| {
                    if *ready {
                        false
                    } else {
                        *ready = true;
                        true
                    }
                });
            }
            if !shared.halted_by_size_cap.load(Ordering::Acquire) {
                #[cfg(windows)]
                for (id, watch) in watches.iter_mut().enumerate() {
                    watch.poll_journal(
                        &sender,
                        id,
                        shared,
                        settings.state_directory.as_deref(),
                        settings.index_file.as_deref(),
                    );
                }
                apply_events(index, &events, &mut watches, shared);
            }
            for (slot, class) in [ScanClass::Reconcile, ScanClass::Changed, ScanClass::Demand]
                .into_iter()
                .enumerate()
            {
                if active[slot].is_some() || shared.halted_by_size_cap.load(Ordering::Acquire) {
                    continue;
                }
                let Some((started, parent, generation)) = take_job(
                    shared,
                    last_roots[slot].as_deref(),
                    now,
                    class,
                    Some(&watches),
                ) else {
                    continue;
                };
                last_roots[slot] = Some(started.root.clone());
                progress(started.clone());
                let mut status = started.clone();
                let pacer = &pacer;
                let initial_sender = &initial_sender;
                let resumable = checkpoint_directory.is_some()
                    && generation.is_none()
                    && started.path == started.root
                    && root_prefers_resumable_walk(settings, &started.root);
                let defer_unindexed_branch = started.path != started.root
                    && shared
                        .roots
                        .lock()
                        .unwrap()
                        .get(&started.root)
                        .is_some_and(|state| state.managed_initial_pending);
                let progress = &progress;
                let preview = &preview;
                let preview_wanted = &preview_wanted;
                let operation = telemetry::operation_with_parent("daemon.refresh", &parent);
                let context = operation.context().clone();
                let task = scope.spawn(move || {
                    let _active = ACTIVE.enter();
                    let _attached = context.attach();
                    let mut retries = BTreeSet::new();
                    let initial_result = if resumable {
                        match inspect_root(&status.root) {
                            Err(_) => Ok(false),
                            Ok(object) => (|| {
                                let previous = index.read()?.by_path(&status.root, &status.root)?;
                                if let Some(expected) =
                                    previous.and_then(|entry| entry.entry.object)
                                    && object
                                        .is_none_or(|current| current.volume != expected.volume)
                                {
                                    // The normal refresh path records the unavailable
                                    // root as stale while retaining its data.
                                    return Ok(false);
                                }
                                let root = status.root.clone();
                                initial::run(
                                    (index, &root, object),
                                    (shared, pacer, pacer, initial_sender, settings),
                                    &mut status,
                                    progress,
                                    (preview, preview_enabled, preview_wanted),
                                )
                            })(),
                        }
                    } else {
                        Ok(false)
                    };
                    let update = match initial_result {
                        Ok(true) => index
                            .read()
                            .and_then(|read| read.root_revision(&status.root))
                            .map(|revision| {
                                Update::changes(status.root.clone(), revision, Vec::new())
                            }),
                        Ok(false) => {
                            let initial_status = status.clone();
                            let preview_touched = std::cell::Cell::new(false);
                            let guarded_preview = |event| {
                                preview_touched.set(true);
                                preview(event);
                            };
                            retry_transient_scan(shared, |retry| {
                                if retry {
                                    // A published attempt clears or fails its
                                    // provisional generation. Keep the last
                                    // committed view rather than republish it.
                                    status = initial_status.clone();
                                    retries.clear();
                                    progress(status.clone());
                                }
                                let use_mft = settings.ntfs_mft
                                    && crate::scan::ntfs::is_ntfs_path(&status.root);
                                let result = refresh(
                                    index,
                                    pacer,
                                    shared,
                                    &mut status,
                                    &mut retries,
                                    progress,
                                    &guarded_preview,
                                    defer_unindexed_branch,
                                    (
                                        inspect_root,
                                        use_mft,
                                        preview_enabled && !preview_touched.get(),
                                        generation,
                                        PREVIEW_ENTRY_LIMIT,
                                    ),
                                );
                                #[cfg(test)]
                                if result.is_ok()
                                    && generation.is_some()
                                    && shared
                                        .test_forced_scan_locks
                                        .try_update(
                                            Ordering::AcqRel,
                                            Ordering::Acquire,
                                            |remaining| remaining.checked_sub(1),
                                        )
                                        .is_ok()
                                {
                                    return Err(Error::Database(rusqlite::Error::SqliteFailure(
                                        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                                        None,
                                    )));
                                }
                                result
                            })
                        }
                        Err(error) => Err(error),
                    };
                    shared.wake();
                    ScanOutcome {
                        status,
                        retries,
                        update,
                    }
                });
                active[slot] = Some((started, operation, task));
            }
            thread::park_timeout(IDLE_WAIT);
        }
    });
    let result = measured("daemon.writer.drain", || {
        drain_writer(&mut writer, &publish)
    });
    if let Err(error) = result {
        eprintln!("could not drain index writer: {error}");
    }
}

fn cancel_retirements(shared: &Shared) {
    let requests = {
        let mut pending = shared.retirements.lock().unwrap();
        pending.active.clear();
        pending.queue.drain(..).collect::<Vec<_>>()
    };
    for request in requests {
        let _ = request
            .completion
            .send(Err("refresh worker is stopping".into()));
    }
}

fn cancel_client_ingests(shared: &Shared) {
    let requests = shared
        .client_ingests
        .lock()
        .unwrap()
        .drain(..)
        .collect::<Vec<_>>();
    for request in requests {
        let _ = request
            .completion
            .send(Err("refresh worker is stopping".into()));
    }
}

#[allow(clippy::too_many_arguments)]
fn process_client_ingest(
    index: &Index,
    settings: &Settings,
    shared: &Arc<Shared>,
    writer: &mut RuntimeWriter,
    watches: &mut Vec<RootWatch>,
    watch_sender: &mpsc::SyncSender<(usize, Event)>,
    events: &mpsc::Receiver<(usize, Event)>,
    publish: &Publication,
    request: ClientIngestRequest,
) {
    let ClientIngestRequest { kind, completion } = request;
    if completion.is_closed() || shared.stopping() {
        return;
    }
    if shared.halted_by_size_cap.load(Ordering::Acquire) {
        let _ = completion.send(Ok(ClientIngestReport {
            accepted: false,
            committed_changes: 0,
            revision: None,
            watching: false,
            deferred: true,
            watch_fence: None,
        }));
        return;
    }
    // Drain any in-flight kernel watcher events before validating/upserting so we never
    // clear or overwrite newer filesystem activity.
    apply_events(index, events, watches, shared);

    let result = match kind {
        ClientIngestKind::PrepareWatch { root } => {
            prepare_watch_fence(index, settings, shared, watches, watch_sender, events, root)
        }
        ClientIngestKind::Delta { scope, changes } => {
            ingest_delta(index, settings, shared, writer, publish, &scope, changes)
        }
        ClientIngestKind::FullRoot {
            root,
            entries,
            watch_fence,
        } => ingest_full_root(
            index,
            settings,
            shared,
            writer,
            watches,
            watch_sender,
            events,
            publish,
            root,
            entries,
            watch_fence,
        ),
    };
    let _ = completion.send(result);
}

fn ingest_delta(
    index: &Index,
    settings: &Settings,
    shared: &Shared,
    writer: &mut RuntimeWriter,
    publish: &Publication,
    scope: &Path,
    changes: Vec<crate::index::Change>,
) -> Result<ClientIngestReport, String> {
    let read = index.read().map_err(|error| error.to_string())?;
    let indexed_root = read
        .roots()
        .map_err(|error| error.to_string())?
        .into_iter()
        .filter(|candidate| {
            dunce::simplified(candidate) == dunce::simplified(scope)
                || dunce::simplified(scope).starts_with(dunce::simplified(candidate))
        })
        .max_by_key(|candidate| candidate.components().count());
    let Some(root) = indexed_root else {
        return Ok(ClientIngestReport {
            accepted: false,
            committed_changes: 0,
            revision: None,
            watching: false,
            deferred: false,
            watch_fence: None,
        });
    };

    // Race guard #1: defer if the daemon is actively scanning this root so we never
    // cause an expected-revision Conflict on an in-flight background scan.
    let (active_or_pending, watched) = {
        let states = shared.roots.lock().unwrap();
        let state = states.get(&root).or_else(|| {
            let simplified = dunce::simplified(&root);
            states
                .iter()
                .find(|(candidate, _)| dunce::simplified(candidate) == simplified)
                .map(|(_, state)| state)
        });
        match state {
            Some(state) => (
                state.active || state.managed_initial_pending,
                state.watch_complete || is_readonly_mount(&root),
            ),
            None => (false, is_readonly_mount(&root)),
        }
    };
    if active_or_pending {
        return Ok(ClientIngestReport {
            accepted: false,
            committed_changes: 0,
            revision: None,
            watching: watched,
            deferred: true,
            watch_fence: None,
        });
    }

    // Race guard #2: verify local root identity with 1 stat syscall.
    let Some(db_root) = read
        .by_path(&root, &root)
        .map_err(|error| error.to_string())?
    else {
        return Ok(ClientIngestReport {
            accepted: false,
            committed_changes: 0,
            revision: None,
            watching: watched,
            deferred: false,
            watch_fence: None,
        });
    };
    let Ok((live_root, live_issues)) = observe_file(&root) else {
        return Ok(ClientIngestReport {
            accepted: false,
            committed_changes: 0,
            revision: None,
            watching: watched,
            deferred: false,
            watch_fence: None,
        });
    };
    if !live_issues.is_empty()
        || live_root.kind != EntryKind::Directory
        || live_root.object != db_root.entry.object
    {
        return Ok(ClientIngestReport {
            accepted: false,
            committed_changes: 0,
            revision: None,
            watching: watched,
            deferred: false,
            watch_fence: None,
        });
    }

    // Race guard #3: safe per-change timestamp upsert filtering against current SQLite state.
    let expected = read
        .root_revision(&root)
        .map_err(|error| error.to_string())?;
    let mut removes = Vec::new();
    let mut puts = Vec::new();
    for change in changes {
        match change {
            crate::index::Change::Remove { path, at } => removes.push((path, at)),
            crate::index::Change::Put {
                observation,
                coverage,
            } => puts.push((observation, coverage)),
            _ => {}
        }
    }
    removes.sort_by_key(|(path, _)| path.components().count());
    puts.sort_by_key(|(obs, _)| obs.path.components().count());

    let mut filtered: Vec<crate::index::Change> = Vec::new();
    let mut ensured_dirs: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    let mut verified_puts: Vec<crate::scan::Observation> = Vec::new();
    let mut verified_removes: Vec<PathBuf> = Vec::new();

    for (path, at) in removes {
        if !path.is_absolute()
            || path
                .components()
                .any(|part| matches!(part, std::path::Component::ParentDir))
            || !dunce::simplified(&path).starts_with(dunce::simplified(&root))
            || dunce::simplified(&path) == dunce::simplified(&root)
        {
            continue;
        }
        let Ok(Some(current)) = read.by_path(&root, &path) else {
            continue;
        };
        if current.entry.observed_at.is_some_and(|t| t >= at) {
            continue;
        }
        verified_removes.push(path.clone());
        filtered.push(crate::index::Change::Remove { path, at });
    }

    for (observation, coverage) in puts {
        if !observation.path.is_absolute()
            || observation
                .path
                .components()
                .any(|part| matches!(part, std::path::Component::ParentDir))
            || !dunce::simplified(&observation.path).starts_with(dunce::simplified(&root))
        {
            continue;
        }
        if let Ok(Some(current)) = read.by_path(&root, &observation.path)
            && current
                .entry
                .observed_at
                .is_some_and(|t| t >= observation.observed_at)
        {
            if current.entry.kind == EntryKind::Directory {
                ensured_dirs.insert(observation.path.clone());
            }
            continue;
        }
        if dunce::simplified(&observation.path) != dunce::simplified(&root) {
            let Some(parent) = observation.path.parent() else {
                continue;
            };
            let parent_ok = ensured_dirs.contains(parent)
                || read
                    .by_path(&root, parent)
                    .ok()
                    .flatten()
                    .is_some_and(|entry| entry.entry.kind == EntryKind::Directory);
            if !parent_ok {
                continue;
            }
        }
        if observation.kind == EntryKind::Directory {
            ensured_dirs.insert(observation.path.clone());
        }
        verified_puts.push(observation.clone());
        filtered.push(crate::index::Change::Put {
            observation,
            coverage,
        });
    }
    drop(read);

    if filtered.is_empty() {
        return Ok(ClientIngestReport {
            accepted: true,
            committed_changes: 0,
            revision: Some(expected),
            watching: watched,
            deferred: false,
            watch_fence: None,
        });
    }

    let change_count = filtered.len();
    let batch_update = Update::changes(root.clone(), expected, filtered.clone());
    let _ = submit(writer, batch_update, shared, publish, None, None);

    let after_rev = index
        .read()
        .and_then(|r| r.root_revision(&root))
        .map_err(|error| error.to_string())?;
    let mut committed = if after_rev > expected {
        change_count
    } else {
        // Fallback: if a single racing clock tombstone rolled back the batch,
        // apply surviving changes individually so non-stale entries still land.
        let mut applied = 0usize;
        for single in filtered {
            let rev = index
                .read()
                .and_then(|r| r.root_revision(&root))
                .map_err(|error| error.to_string())?;
            let update = Update::changes(root.clone(), rev, vec![single]);
            let _ = submit(writer, update, shared, publish, None, None);
            let next_rev = index
                .read()
                .and_then(|r| r.root_revision(&root))
                .map_err(|error| error.to_string())?;
            if next_rev > rev {
                applied += 1;
            }
        }
        applied
    };

    let final_rev = index
        .read()
        .and_then(|r| r.root_revision(&root))
        .map_err(|error| error.to_string())?;

    // Race guard #4: only clear dirty paths that STILL match the filesystem right now.
    if committed > 0 {
        let mut clean_paths: Vec<PathBuf> = Vec::new();
        for obs in &verified_puts {
            if let Ok((live, issues)) = observe_file(&obs.path)
                && issues.is_empty()
                && live.kind == obs.kind
                && live.object == obs.object
                && live.modified_at == obs.modified_at
                && live.bytes == obs.bytes
            {
                clean_paths.push(obs.path.clone());
            }
        }
        for path in &verified_removes {
            if matches!(observe_file(path), Err(error) if error.kind() == io::ErrorKind::NotFound) {
                clean_paths.push(path.clone());
            }
        }
        let now = Instant::now();
        let mut states = shared.roots.lock().unwrap();
        let state_key = if states.contains_key(&root) {
            Some(root.clone())
        } else {
            let simplified = dunce::simplified(&root);
            states
                .keys()
                .find(|candidate| dunce::simplified(candidate) == simplified)
                .cloned()
        };
        if let Some(state) = state_key.and_then(|key| states.get_mut(&key)) {
            for path in &clean_paths {
                state.pending.remove(path);
                state.managed_batch.remove(path);
                state.retries.remove(path);
                state.initial_file_hints.remove(path);
            }
            if state.watch_complete
                && state.pending.is_empty()
                && state.managed_batch.is_empty()
                && state.retries.is_empty()
                && state.last_completed.is_some()
            {
                state.last_completed = Some(SystemTime::now());
                state.reconcile_at = now + settings.reconcile_interval;
            }
        }
    } else {
        committed = 0;
    }

    Ok(ClientIngestReport {
        accepted: true,
        committed_changes: committed,
        revision: Some(final_rev),
        watching: watched,
        deferred: false,
        watch_fence: None,
    })
}

fn prepare_watch_fence(
    index: &Index,
    settings: &Settings,
    shared: &Arc<Shared>,
    watches: &mut Vec<RootWatch>,
    watch_sender: &mpsc::SyncSender<(usize, Event)>,
    events: &mpsc::Receiver<(usize, Event)>,
    raw_root: PathBuf,
) -> Result<ClientIngestReport, String> {
    if !raw_root.is_absolute()
        || raw_root
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
    {
        return Ok(ClientIngestReport {
            accepted: false,
            committed_changes: 0,
            revision: None,
            watching: false,
            deferred: false,
            watch_fence: None,
        });
    }
    let root = dunce::canonicalize(&raw_root)
        .unwrap_or(raw_root)
        .components()
        .collect::<PathBuf>();
    let Ok((live_root, live_issues)) = observe_file(&root) else {
        return Ok(ClientIngestReport {
            accepted: false,
            committed_changes: 0,
            revision: None,
            watching: false,
            deferred: false,
            watch_fence: None,
        });
    };
    if !live_issues.is_empty() || live_root.kind != EntryKind::Directory {
        return Ok(ClientIngestReport {
            accepted: false,
            committed_changes: 0,
            revision: None,
            watching: false,
            deferred: false,
            watch_fence: None,
        });
    }

    // Do not pre-attach a new root watch if an existing indexed root already covers it.
    {
        let read = index.read().map_err(|error| error.to_string())?;
        let existing_roots = read.roots().map_err(|error| error.to_string())?;
        if let Some(existing) = existing_roots.iter().find(|candidate| {
            dunce::simplified(candidate) == dunce::simplified(&root)
                || dunce::simplified(&root).starts_with(dunce::simplified(candidate))
        }) {
            let rev = read
                .root_revision(existing)
                .map_err(|error| error.to_string())?;
            if rev > Revision(0) {
                let watching = shared
                    .roots
                    .lock()
                    .unwrap()
                    .get(existing)
                    .is_some_and(|s| s.watch_complete);
                return Ok(ClientIngestReport {
                    accepted: false,
                    committed_changes: 0,
                    revision: Some(rev),
                    watching,
                    deferred: false,
                    watch_fence: None,
                });
            }
        }
    }

    if shared
        .roots
        .lock()
        .unwrap()
        .get(&root)
        .is_some_and(|state| state.active || state.managed_initial_pending)
    {
        return Ok(ClientIngestReport {
            accepted: false,
            committed_changes: 0,
            revision: None,
            watching: false,
            deferred: true,
            watch_fence: None,
        });
    }

    let watch_id = match watches.iter().position(|w| w.path == root) {
        Some(id) => id,
        None => {
            watches.push(RootWatch::new(root.clone()));
            watches.len() - 1
        }
    };
    let use_mft = settings.ntfs_mft && crate::scan::ntfs::is_ntfs_path(&root);
    watches[watch_id].check(
        watch_sender,
        watch_id,
        shared,
        settings.state_directory.as_deref(),
        settings.index_file.as_deref(),
        use_mft,
    );
    #[cfg(windows)]
    watches[watch_id].poll_journal(
        watch_sender,
        watch_id,
        shared,
        settings.state_directory.as_deref(),
        settings.index_file.as_deref(),
    );
    apply_events(index, events, watches, shared);
    let fence = watches[watch_id].issue_fence(live_root.object, Instant::now());
    Ok(ClientIngestReport {
        accepted: fence.is_some(),
        committed_changes: 0,
        revision: None,
        watching: fence.is_some(),
        deferred: false,
        watch_fence: fence,
    })
}

#[allow(clippy::too_many_arguments)]
fn ingest_full_root(
    index: &Index,
    settings: &Settings,
    shared: &Arc<Shared>,
    writer: &mut RuntimeWriter,
    watches: &mut Vec<RootWatch>,
    watch_sender: &mpsc::SyncSender<(usize, Event)>,
    events: &mpsc::Receiver<(usize, Event)>,
    publish: &Publication,
    raw_root: PathBuf,
    mut entries: Vec<(crate::scan::Observation, Coverage)>,
    watch_fence: Option<u64>,
) -> Result<ClientIngestReport, String> {
    if !raw_root.is_absolute()
        || raw_root
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
        || entries.is_empty()
    {
        return Ok(ClientIngestReport {
            accepted: false,
            committed_changes: 0,
            revision: None,
            watching: false,
            deferred: false,
            watch_fence: None,
        });
    }
    let root = dunce::canonicalize(&raw_root)
        .unwrap_or(raw_root)
        .components()
        .collect::<PathBuf>();
    let discard_fence = |watches: &mut [RootWatch], root: &Path, fence_id: Option<u64>| {
        if let Some(fence_id) = fence_id
            && let Some(watch) = watches.iter_mut().find(|w| w.path == root)
        {
            watch.discard_fence(fence_id);
        }
    };
    let Ok((live_root, live_issues)) = observe_file(&root) else {
        discard_fence(watches, &root, watch_fence);
        return Ok(ClientIngestReport {
            accepted: false,
            committed_changes: 0,
            revision: None,
            watching: false,
            deferred: false,
            watch_fence: None,
        });
    };
    if !live_issues.is_empty() || live_root.kind != EntryKind::Directory {
        discard_fence(watches, &root, watch_fence);
        return Ok(ClientIngestReport {
            accepted: false,
            committed_changes: 0,
            revision: None,
            watching: false,
            deferred: false,
            watch_fence: None,
        });
    }

    // Check if an existing indexed root already covers or equals this root.
    {
        let read = index.read().map_err(|error| error.to_string())?;
        let existing_roots = read.roots().map_err(|error| error.to_string())?;
        if let Some(existing) = existing_roots.iter().find(|candidate| {
            dunce::simplified(candidate) == dunce::simplified(&root)
                || dunce::simplified(&root).starts_with(dunce::simplified(candidate))
        }) {
            let rev = read
                .root_revision(existing)
                .map_err(|error| error.to_string())?;
            if rev > Revision(0) {
                discard_fence(watches, &root, watch_fence);
                let watching = shared
                    .roots
                    .lock()
                    .unwrap()
                    .get(existing)
                    .is_some_and(|s| s.watch_complete);
                return Ok(ClientIngestReport {
                    accepted: true,
                    committed_changes: 0,
                    revision: Some(rev),
                    watching,
                    deferred: false,
                    watch_fence: None,
                });
            }
        }
    }

    // Race guard: do not collide with an already-active scan on this root.
    if shared
        .roots
        .lock()
        .unwrap()
        .get(&root)
        .is_some_and(|state| state.active || state.managed_initial_pending)
    {
        discard_fence(watches, &root, watch_fence);
        return Ok(ClientIngestReport {
            accepted: false,
            committed_changes: 0,
            revision: None,
            watching: false,
            deferred: true,
            watch_fence: None,
        });
    }

    entries.sort_by_key(|(obs, _)| obs.path.components().count());
    let Some((first_obs, _)) = entries.first() else {
        discard_fence(watches, &root, watch_fence);
        return Ok(ClientIngestReport {
            accepted: false,
            committed_changes: 0,
            revision: None,
            watching: false,
            deferred: false,
            watch_fence: None,
        });
    };
    if dunce::simplified(&first_obs.path) != dunce::simplified(&root)
        || first_obs.kind != EntryKind::Directory
        || first_obs.object != live_root.object
    {
        discard_fence(watches, &root, watch_fence);
        return Ok(ClientIngestReport {
            accepted: false,
            committed_changes: 0,
            revision: None,
            watching: false,
            deferred: false,
            watch_fence: None,
        });
    }
    let scanned_root_mtime = first_obs.modified_at;

    // Drain any buffered events BEFORE checking/consuming the pre-scan watch fence
    // so an overflow or nested-file mutation during the client's scan is never missed.
    if let Some(existing_watch_id) = watches.iter().position(|w| w.path == root) {
        #[cfg(windows)]
        watches[existing_watch_id].poll_journal(
            watch_sender,
            existing_watch_id,
            shared,
            settings.state_directory.as_deref(),
            settings.index_file.as_deref(),
        );
        let _ = existing_watch_id;
    }
    apply_events(index, events, watches, shared);

    let now = Instant::now();
    let valid_fence = watch_fence.and_then(|fence_id| {
        let watch_id = watches.iter().position(|w| w.path == root)?;
        watches[watch_id].take_valid_fence(fence_id, live_root.object, now)
    });

    // Step 1: Register the root in Shared and attach a live RootWatch BEFORE committing
    // so any concurrent FS mutation during commit is captured by the kernel watcher.
    {
        let mut states = shared.roots.lock().unwrap();
        states.entry(root.clone()).or_insert_with(|| RootState {
            configured: true,
            seed_chain: Vec::new(),
            pending: BTreeSet::new(),
            initial_file_hints: BTreeMap::new(),
            initial_hint_sequence: 0,
            initial_hint_overflow: false,
            initial_hint_gate: None,
            initial_hint_backoff: BTreeMap::new(),
            retries: BTreeMap::new(),
            ready_at: now,
            reconcile_at: now + settings.reconcile_interval,
            active: false,
            active_path: None,
            active_generation: None,
            watch_complete: false,
            last_completed: None,
            queued_reconcile: None,
            active_reconcile: None,
            request_parent: None,
            on_demand: false,
            managed_initial_pending: false,
            initial_retry_attempts: 0,
            managed_change_gate: None,
            managed_batch: BTreeSet::new(),
        });
    }
    let watch_id = match watches.iter().position(|w| w.path == root) {
        Some(id) => id,
        None => {
            watches.push(RootWatch::new(root.clone()));
            watches.len() - 1
        }
    };
    let use_mft = settings.ntfs_mft && crate::scan::ntfs::is_ntfs_path(&root);
    watches[watch_id].check(
        watch_sender,
        watch_id,
        shared,
        settings.state_directory.as_deref(),
        settings.index_file.as_deref(),
        use_mft,
    );

    // Step 2: Commit all scanned entries in one ordered Update::changes transaction.
    let changes: Vec<crate::index::Change> = entries
        .into_iter()
        .filter(|(obs, _)| {
            obs.path.is_absolute()
                && !obs
                    .path
                    .components()
                    .any(|part| matches!(part, std::path::Component::ParentDir))
                && dunce::simplified(&obs.path).starts_with(dunce::simplified(&root))
        })
        .map(|(observation, coverage)| crate::index::Change::Put {
            observation,
            coverage,
        })
        .collect();
    let count = changes.len();
    let expected = index
        .read()
        .and_then(|r| r.root_revision(&root))
        .map_err(|error| error.to_string())?;
    submit(
        writer,
        Update::changes(root.clone(), expected, changes),
        shared,
        publish,
        None,
        None,
    )
    .map_err(|error| error.to_string())?;

    let final_rev = index
        .read()
        .and_then(|r| r.root_revision(&root))
        .map_err(|error| error.to_string())?;

    // Step 3: Drain any watch events and decide freshness.
    // Only declare the ingested root fresh if a complete watcher was already fenced BEFORE
    // the client started scanning and stayed unbroken through commit. Otherwise a nested
    // descendant could have changed between scan and watcher attachment without changing
    // the root directory's mtime, so require reconciliation before marking fresh.
    #[cfg(windows)]
    watches[watch_id].poll_journal(
        watch_sender,
        watch_id,
        shared,
        settings.state_directory.as_deref(),
        settings.index_file.as_deref(),
    );
    apply_events(index, events, watches, shared);
    let watch_still_complete = watches[watch_id].is_complete();
    let post_unchanged = observe_file(&root).is_ok_and(|(post, post_issues)| {
        post_issues.is_empty()
            && post.kind == EntryKind::Directory
            && post.object == live_root.object
            && post.modified_at == scanned_root_mtime
    });
    let watching = {
        let mut states = shared.roots.lock().unwrap();
        if let Some(state) = states.get_mut(&root) {
            let now = Instant::now();
            if let Some(fence) = valid_fence
                && watch_still_complete
            {
                state.last_completed = Some(SystemTime::now());
                state.reconcile_at = now + settings.reconcile_interval;
                for dirty in fence.dirty_paths {
                    state.enqueue(&root, dirty, now);
                }
                if !post_unchanged {
                    state.enqueue(&root, root.clone(), now);
                }
            } else {
                // Watcher was not fenced prior to scan (or lost completeness/overflowed).
                // Keep `last_completed = None` and immediately schedule reconciliation of
                // all descendants before advertising the root as fresh.
                state.last_completed = None;
                state.reconcile_at = now;
                state.enqueue(&root, root.clone(), now);
            }
            state.watch_complete
        } else {
            false
        }
    };

    Ok(ClientIngestReport {
        accepted: true,
        committed_changes: if final_rev > expected { count } else { 0 },
        revision: Some(final_rev),
        watching,
        deferred: false,
        watch_fence: None,
    })
}

fn process_retirement(
    index: &Index,
    shared: &Shared,
    publication: &Publication,
    request: Retirement,
) {
    let Retirement {
        root,
        guard,
        expected,
        cancelled,
        source_guard,
        completion,
    } = request;
    let result = if completion.is_closed() || shared.stopping() || cancelled.load(Ordering::Acquire)
    {
        Err("root retirement was cancelled".to_owned())
    } else if let Publication::Revisions(publish) = publication {
        match index.retire_root_guarded(&root, expected, cancelled, source_guard) {
            Ok(revision) => {
                let mut delay = Duration::from_millis(200);
                loop {
                    match publish(&[revision]) {
                        Ok(()) => break Ok(revision),
                        Err(error) if !shared.stopping() => {
                            eprintln!("could not publish index retirement; retrying: {error}");
                            let until = Instant::now() + delay;
                            while !shared.stopping() && Instant::now() < until {
                                thread::park_timeout(
                                    until
                                        .saturating_duration_since(Instant::now())
                                        .min(IDLE_WAIT),
                                );
                            }
                            delay = (delay * 2).min(Duration::from_secs(5));
                        }
                        Err(error) => break Err(error.to_string()),
                    }
                }
            }
            Err(error) => Err(error.to_string()),
        }
    } else {
        Err("root retirement requires revision publication".into())
    };
    shared.retirements.lock().unwrap().active.remove(&guard);
    let _ = completion.send(result);
}

fn drain_writer(writer: &mut RuntimeWriter, publish: &Publication) -> RunResult {
    writer.close();
    while !writer.is_finished() {
        drive(writer, publish, None, None)?;
    }
    Ok(())
}

fn reconcile_ready(state: &RootState, now: Instant) -> bool {
    !state.active && (state.queued_reconcile.is_some() || state.reconcile_at <= now)
}

fn reconcile_class(requested: bool) -> &'static str {
    if requested { "requested" } else { "reconcile" }
}

fn sample_state(shared: &Shared, now: Instant) {
    if !telemetry::enabled() {
        return;
    }
    let states = shared.roots.lock().unwrap();
    let pending = states
        .values()
        .map(|state| (state.pending.len() + state.managed_batch.len()) as u64)
        .sum();
    let retry = states
        .values()
        .map(|state| state.retries.len() as u64)
        .sum();
    let reconciliation = states
        .values()
        .filter(|state| reconcile_ready(state, now))
        .count() as u64;
    QUEUE_DEPTH.record(pending, &[KeyValue::new("queue.kind", "pending")]);
    QUEUE_DEPTH.record(retry, &[KeyValue::new("queue.kind", "retry")]);
    QUEUE_DEPTH.record(reconciliation, &[KeyValue::new("queue.kind", "reconcile")]);
    if let Some(oldest) = states
        .values()
        .filter_map(|state| state.last_completed)
        .min()
        && let Ok(age) = SystemTime::now().duration_since(oldest)
    {
        FRESHNESS.record(age.as_secs(), &[]);
    }
}

fn transient_index_lock(error: &Error) -> bool {
    matches!(
        error,
        Error::Database(rusqlite::Error::SqliteFailure(code, _))
            if matches!(code.code, rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
    )
}

/// Retry a transient SQLite lock before resolving a waiting refresh request.
/// Each attempt owns and discards its own staged scan; the caller is told when
/// a prior preview generation must no longer be published.
fn retry_transient_scan<T>(
    shared: &Shared,
    mut attempt: impl FnMut(bool) -> Result<T, Error>,
) -> Result<T, Error> {
    let mut deadline = None;
    let mut retry = false;
    loop {
        if shared.stopping() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "refresh cancelled").into());
        }
        match attempt(retry) {
            Err(error) if transient_index_lock(&error) => {
                let until =
                    *deadline.get_or_insert_with(|| Instant::now() + Duration::from_secs(5));
                if Instant::now() >= until {
                    return Err(error);
                }
                retry = true;
                let remaining = until.saturating_duration_since(Instant::now());
                thread::park_timeout(remaining.min(Duration::from_millis(50)));
            }
            result => return result,
        }
    }
}

fn finish_scan(
    outcome: ScanOutcome,
    index: &Index,
    settings: &Settings,
    shared: &Shared,
    writer: &mut RuntimeWriter,
    publish: &Publication,
    progress: &(impl Fn(Progress) + Sync),
) -> Outcome {
    let ScanOutcome {
        mut status,
        mut retries,
        update,
    } = outcome;
    let cancelled = matches!(&update, Err(Error::Scan(error)) if error.kind() == io::ErrorKind::Interrupted)
        && shared.stopping();
    let transient_lock = update.as_ref().err().is_some_and(transient_index_lock);
    let result = update.map_err(service::RunError::from).and_then(|update| {
        status.committing = true;
        progress(status.clone());
        submit_reporting(writer, update, shared, publish, progress, &status)
    });
    let committed = result.is_ok();
    if committed && status.error.is_none() && !shared.stopping() {
        seed_active_parent(index, shared, writer, publish, &status.root);
    }
    status.active = false;
    status.committing = false;
    let now = Instant::now();
    let mut emit_error = true;
    if let Err(error) = result {
        if matches!(
            error.downcast_ref::<Error>(),
            Some(Error::DatabaseSizeLimitExceeded { .. })
        ) {
            emit_error = !shared.halted_by_size_cap.swap(true, Ordering::AcqRel);
        }
        status.error = Some(error.to_string());
        retries.insert(status.path.clone());
    } else if status.error.is_none() {
        status.last_completed = Some(SystemTime::now());
    }
    if emit_error
        && let Some(error) = &status.error
        && !shared.stopping()
    {
        eprintln!("refresh of {:?} failed: {error}", status.path);
    }
    let completion = {
        let mut states = shared.roots.lock().unwrap();
        let state = states.get_mut(&status.root).unwrap();
        state.active = false;
        state.active_path = None;
        state.active_generation = None;
        state.last_completed = status.last_completed;
        if root_prefers_resumable_walk(settings, &status.root)
            && (!state.managed_initial_pending || (status.error.is_none() && status.issues == 0))
        {
            state.finish_managed(status.path == status.root, now);
        }
        let base_retry = settings.reconcile_interval.min(if transient_lock {
            Duration::from_secs(2)
        } else {
            Duration::from_secs(30)
        });
        let initial_failure = root_prefers_resumable_walk(settings, &status.root)
            && state.managed_initial_pending
            && status.path == status.root
            && status.error.is_some();
        let retry_delay = if initial_failure {
            if state.managed_change_gate.is_none() {
                state.managed_change_gate = Some(now);
            }
            state.initial_retry_delay(base_retry)
        } else {
            if !state.managed_initial_pending {
                state.initial_retry_attempts = 0;
            }
            base_retry
        };
        if !state.configured && status.error.is_none() {
            state.on_demand = false;
        }
        if status.path == status.root && state.queued_reconcile.is_none() {
            state.reconcile_at = now + settings.reconcile_interval.max(retry_delay);
        }
        if state.managed_initial_pending
            && state.initial_retry_attempts > 0
            && status.path != status.root
        {
            state.initial_hint_gate = Some(now + MANAGED_CHANGE_BATCH_INTERVAL);
        }
        let retry_at = now + retry_delay;
        if state.managed_initial_pending && status.path != status.root {
            state.initial_hint_backoff.retain(|_, until| *until > now);
            if status.error.is_some()
                && (state.initial_hint_backoff.len() < MAX_DIRTY_BRANCHES
                    || state.initial_hint_backoff.contains_key(&status.path))
            {
                state
                    .initial_hint_backoff
                    .insert(status.path.clone(), retry_at);
            }
            for path in &retries {
                if path != &status.root
                    && (state.initial_hint_backoff.len() < MAX_DIRTY_BRANCHES
                        || state.initial_hint_backoff.contains_key(path))
                {
                    state.initial_hint_backoff.insert(path.clone(), retry_at);
                }
            }
            if status.error.is_none() && retries.is_empty() {
                state
                    .initial_hint_backoff
                    .retain(|path, _| !path.starts_with(&status.path));
            }
            let deferred: Vec<_> = state
                .managed_batch
                .iter()
                .filter(|path| {
                    state
                        .initial_hint_backoff
                        .iter()
                        .any(|(failed, until)| path.starts_with(failed) && *until > now)
                })
                .cloned()
                .collect();
            for path in deferred {
                state.managed_batch.remove(&path);
                state.note_initial_hint(&status.root, &path);
            }
            if state.initial_retry_attempts > 0 && state.managed_batch.is_empty() {
                state.managed_change_gate = Some(
                    now + if status.error.is_some() {
                        Duration::from_secs(600)
                    } else {
                        MANAGED_CHANGE_BATCH_INTERVAL
                    },
                );
            }
        }
        for path in retries {
            if state.managed_initial_pending
                && path != status.root
                && state.retries.contains_key(&status.root)
            {
                // A pending root retry covers this path, but retain the event so
                // it can be retried as a branch after its batching gate opens.
                state.enqueue(&status.root, path, now);
            } else {
                state.retry(&status.root, path, retry_at);
            }
        }
        state.active_reconcile.take()
    };
    OBSERVATIONS.add(
        status.observed,
        &[KeyValue::new("observation.kind", "observed")],
    );
    OBSERVATIONS.add(status.issues, &[KeyValue::new("observation.kind", "issue")]);
    let outcome = if cancelled {
        Outcome::Cancelled
    } else if status.error.is_some() {
        Outcome::Error
    } else {
        Outcome::Success
    };
    let reply = status.error.clone().map_or(Ok(()), Err);
    progress(status);
    if let Some(completion) = completion {
        let _ = completion.send(reply);
    }
    outcome
}

fn seed_active_parent(
    index: &Index,
    shared: &Shared,
    writer: &mut RuntimeWriter,
    publish: &Publication,
    source: &Path,
) {
    let parent = {
        let states = shared.roots.lock().unwrap();
        if states.get(source).is_none_or(|state| state.configured) {
            return;
        }
        states
            .iter()
            .filter(|(root, state)| {
                state.configured
                    && state.active
                    && crate::api::mutation_path_in_scope(
                        dunce::simplified(root),
                        dunce::simplified(source),
                    )
            })
            .max_by_key(|(root, _)| root.components().count())
            .map(|(root, _)| root.clone())
    };
    let Some(parent) = parent else {
        return;
    };
    let result = (|| -> RunResult {
        let Some(seed) = index.prepare_cached_seed(&parent, source, &|| shared.stopping())? else {
            return Ok(());
        };
        let before = seed.expected_revision();
        let watermark = index.read()?.watermark();
        submit(writer, seed, shared, publish, None, None)?;
        let after = index.read()?.root_revision(&parent)?;
        if after.0 == watermark.0.saturating_add(1) && after != before {
            let mut states = shared.roots.lock().unwrap();
            if let Some(state) = states.get_mut(&parent).filter(|state| state.active) {
                // Losing the history only forces an ordinary conflict and retry.
                if state.seed_chain.len() >= 4096 {
                    state.seed_chain.clear();
                }
                state.seed_chain.push((before, after));
            }
        }
        Ok(())
    })();
    if let Err(error) = result
        && !shared.stopping()
    {
        eprintln!("could not seed requested subtree {source:?} into {parent:?}: {error}");
    }
}

fn apply_events(
    index: &Index,
    events: &Receiver<(usize, Event)>,
    watches: &mut [RootWatch],
    shared: &Shared,
) {
    static SAMPLE: AtomicU64 = AtomicU64::new(0);
    // Keep making progress toward a scan during a sustained event burst.
    let mut batch = events.try_iter().take(256).peekable();
    if batch.peek().is_none() {
        return;
    }
    let total = telemetry::sample_tracing(&SAMPLE, 20, || {
        let read = if cfg!(windows) {
            index.read().ok()
        } else {
            None
        };
        let mut total = 0;
        for (id, event) in batch {
            total += 1;
            watches[id].record(event, shared, read.as_ref());
        }
        total
    });
    if total > 0 {
        WATCHED.add(total, &[]);
    }
}

fn take_job(
    shared: &Shared,
    last_root: Option<&Path>,
    now: Instant,
    class: ScanClass,
    watches: Option<&[RootWatch]>,
) -> Option<(Progress, Context, Option<u64>)> {
    let mut states = shared.roots.lock().unwrap();
    let demand_ready = |state: &RootState| {
        !state.active
            && !state.configured
            && state.queued_reconcile.is_none()
            && !state.pending.is_empty()
            && state.ready_at <= now
    };
    let eligible = |root: &PathBuf, state: &RootState| {
        !state.active
            && match class {
                ScanClass::Reconcile => {
                    state.queued_reconcile.is_some() || state.reconcile_at <= now
                }
                ScanClass::Demand => false,
                ScanClass::Changed => {
                    state.queued_reconcile.is_none()
                        && if state.managed_initial_pending {
                            let root_retry_due = state
                                .retries
                                .get(root)
                                .is_some_and(|deadline| *deadline <= now);
                            let branch_ready = state.initial_retry_attempts > 0
                                && (!state.managed_batch.is_empty()
                                    || state
                                        .initial_file_hints
                                        .keys()
                                        .any(|path| state.initial_hint_ready(path, now))
                                    || (state.managed_change_gate.is_none_or(|gate| gate <= now)
                                        && ((!state.pending.is_empty()
                                            && !state.pending.contains(root)
                                            && state.ready_at <= now)
                                            || state.retries.iter().any(|(path, deadline)| {
                                                path != root && *deadline <= now
                                            }))));
                            root_retry_due || branch_ready
                        } else {
                            !state.managed_batch.is_empty()
                                || (state.managed_change_gate.is_none_or(|gate| gate <= now)
                                    && ((!state.pending.is_empty() && state.ready_at <= now)
                                        || state.retries.values().any(|deadline| *deadline <= now)))
                        }
                }
            }
    };
    let watched_or_requested = |root: &PathBuf, state: &RootState| {
        watches.is_none_or(|watches| watches.iter().any(|watch| watch.path == **root))
            || (matches!(class, ScanClass::Reconcile)
                && !state.configured
                && state.queued_reconcile.is_some())
    };
    let root = states
        .iter()
        .find(|(_, state)| demand_ready(state))
        .or_else(|| {
            states.iter().find(|(root, state)| {
                last_root.is_none_or(|last| root.as_path() > last)
                    && eligible(root, state)
                    && watched_or_requested(root, state)
            })
        })
        .or_else(|| {
            states
                .iter()
                .find(|(root, state)| eligible(root, state) && watched_or_requested(root, state))
        })?
        .0
        .clone();
    let state = states.get_mut(&root).unwrap();
    let mut generation = None;
    let (path, ready_at, kind) = if demand_ready(state) {
        (
            state.pending.pop_first().unwrap(),
            state.ready_at,
            "requested",
        )
    } else {
        match class {
            ScanClass::Reconcile => {
                let mut path = root.clone();
                let mut ready_at = state.reconcile_at;
                let kind = reconcile_class(state.queued_reconcile.is_some());
                if let Some(request) = state.queued_reconcile.take() {
                    generation = request.generation;
                    state.active_reconcile = Some(request.completion);
                    state.request_parent = request.parent;
                    ready_at = request.queued_at;
                    if state.reconcile_at > now {
                        // Coalesce overlapping watcher work without dropping an unrelated branch.
                        path = state
                            .pending
                            .iter()
                            .find(|pending| request.path.starts_with(pending))
                            .cloned()
                            .unwrap_or(request.path);
                    }
                }
                state.pending.retain(|pending| !pending.starts_with(&path));
                state
                    .managed_batch
                    .retain(|pending| !pending.starts_with(&path));
                (path, ready_at, kind)
            }
            ScanClass::Changed
                if state.managed_initial_pending
                    && state
                        .retries
                        .get(&root)
                        .is_some_and(|deadline| *deadline <= now) =>
            {
                let ready_at = *state.retries.get(&root)?;
                (root.clone(), ready_at, "retry")
            }
            ScanClass::Changed if state.managed_change_gate.is_some() => {
                if state.managed_batch.is_empty() {
                    if state.managed_initial_pending && state.initial_retry_attempts > 0 {
                        // A root-level hint still requires a full retry, but it
                        // must not hide later exact paths while that retry waits.
                        let ready = hint_gate::ready_paths(
                            &state.initial_file_hints,
                            now,
                            state.initial_hint_gate,
                            &state.initial_hint_backoff,
                        );
                        for path in ready {
                            state.initial_file_hints.remove(&path);
                            state.managed_batch.insert(path);
                        }
                    }
                    if state.managed_change_gate.is_none_or(|gate| gate <= now)
                        && state.ready_at <= now
                        && (!state.managed_initial_pending || !state.pending.contains(&root))
                    {
                        state.managed_batch.append(&mut state.pending);
                    }
                    let due: Vec<_> = state
                        .retries
                        .iter()
                        .filter_map(|(path, deadline)| {
                            (*deadline <= now
                                && state.managed_change_gate.is_none_or(|gate| gate <= now)
                                && (!state.managed_initial_pending || path != &root))
                                .then_some(path.clone())
                        })
                        .collect();
                    for path in due {
                        state.retries.remove(&path);
                        state.managed_batch.insert(path);
                    }
                }
                if state.managed_initial_pending {
                    let deferred: Vec<_> = state
                        .managed_batch
                        .iter()
                        .filter(|path| {
                            state
                                .initial_hint_backoff
                                .iter()
                                .any(|(failed, until)| path.starts_with(failed) && *until > now)
                        })
                        .cloned()
                        .collect();
                    for path in deferred {
                        state.managed_batch.remove(&path);
                        state.note_initial_hint(&root, &path);
                    }
                }
                let path = state.managed_batch.pop_first()?;
                state
                    .managed_batch
                    .retain(|branch| !branch.starts_with(&path));
                (path, now, "changed")
            }
            ScanClass::Changed if state.ready_at <= now && !state.pending.is_empty() => (
                state.pending.pop_first().unwrap(),
                state.ready_at,
                "changed",
            ),
            ScanClass::Changed => state
                .retries
                .iter()
                .find(|(_, deadline)| **deadline <= now)
                .map(|(path, ready_at)| (path.clone(), *ready_at, "retry"))?,
            ScanClass::Demand => unreachable!("demand jobs have a pending path"),
        }
    };
    state.retries.retain(|branch, _| !branch.starts_with(&path));
    state.seed_chain.clear();
    state.active_generation =
        Some(generation.unwrap_or_else(|| PREVIEW_GENERATION.fetch_add(1, Ordering::Relaxed)));
    state.active_path = Some(path.clone());
    state.active = true;
    let labels = [
        KeyValue::new("refresh.runtime", "daemon"),
        KeyValue::new("refresh.class", kind),
    ];
    SCHEDULED.add(1, &labels);
    QUEUE_WAIT.record(
        now.saturating_duration_since(ready_at).as_secs_f64(),
        &labels,
    );
    Some((
        Progress {
            root,
            path,
            active: true,
            committing: false,
            observed: 0,
            issues: 0,
            last_completed: state.last_completed,
            error: None,
            issue_examples: None,
            catch_up: false,
            loading: None,
            fallback_reason: None,
            provider: None,
        },
        state.request_parent.take().unwrap_or_default(),
        generation,
    ))
}

#[expect(
    clippy::too_many_arguments,
    reason = "scan inputs and the provisional sink are independent"
)]
fn refresh(
    index: &Index,
    pacer: &Pacer,
    shared: &Shared,
    status: &mut Progress,
    retries: &mut BTreeSet<PathBuf>,
    report: &impl Fn(Progress),
    preview: &impl Fn(Preview),
    defer_unindexed_branch: bool,
    options: (
        impl Fn(&Path) -> io::Result<Option<ObjectId>>,
        bool,
        bool,
        Option<u64>,
        usize,
    ),
) -> Result<Update, Error> {
    let (inspect, ntfs_mft, preview_enabled, forced_generation, preview_limit) = options;
    let read = index.read()?;
    let previous = read.by_path(&status.root, &status.root)?;
    let first_scan = previous.is_none();
    let previous_object = previous.as_ref().and_then(|entry| entry.entry.object);
    let current = inspect(&status.root).and_then(|current| {
        if let Some(expected) = previous_object
            && current.is_none_or(|current| current.volume != expected.volume)
        {
            return Err(io::Error::other(
                "indexed volume is unavailable at its configured path",
            ));
        }
        Ok(current)
    });
    let current = match current {
        Ok(current) => current,
        Err(error) if previous.is_some() => {
            let revision = read.root_revision(&status.root)?;
            status.path = status.root.clone();
            status.issues = 1;
            status.error = Some(error.to_string());
            retries.insert(status.root.clone());
            return Ok(Update::changes(
                status.root.clone(),
                revision,
                vec![Change::MarkStale {
                    path: status.root.clone(),
                    at: SystemTime::now(),
                }],
            ));
        }
        Err(error) => return Err(error.into()),
    };
    if current == previous_object
        && let Some(update) = refresh_file_change(&read, status, pacer, shared)?
    {
        return Ok(update);
    }
    let mut subtree = None;
    let mut scanned_path = status.root.clone();
    for path in status
        .path
        .ancestors()
        .take_while(|path| *path != status.root && current == previous_object)
    {
        if let Some(entry) = read.by_path(&status.root, path)?
            && entry.entry.kind == EntryKind::Directory
        {
            subtree = Some(entry.entry.id);
            scanned_path = path.to_path_buf();
            break;
        }
    }
    if defer_unindexed_branch && status.path != status.root && subtree.is_none() {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "changed path is not yet under an indexed directory; waiting for the initial scan",
        )
        .into());
    }
    let base = read.watermark();
    drop(read);
    status.path = scanned_path;
    let mut last_report = Instant::now();
    let mut scan_counts = crate::loading::ScanCounts::default();
    let mut issue_examples = initial::IssueExamples::default();
    let root = status.root.clone();
    let mut changed = false;
    let generation = shared
        .active_preview_generation(&root)
        .or(forced_generation)
        .unwrap_or_else(|| PREVIEW_GENERATION.fetch_add(1, Ordering::Relaxed));
    let new_paged = || {
        if preview_enabled && subtree.is_none() {
            match crate::index::preview::PreviewIndex::new_in(
                root.clone(),
                index.staging_directory(),
            ) {
                Ok(builder) => Some(builder),
                Err(error) => {
                    eprintln!("zdirstat paged scan preview unavailable for {root:?}: {error}");
                    None
                }
            }
        } else {
            None
        }
    };
    let mut paged_builder = new_paged();
    let preview_previous = if paged_builder.is_none()
        && preview_enabled
        && forced_generation.is_none()
        && subtree.is_none()
        && previous.as_ref().is_some_and(|entry| {
            entry
                .entry
                .descendants
                .files
                .saturating_add(entry.entry.descendants.directories)
                < preview_limit as u64
        }) {
        let read = index.read()?;
        if read.watermark() == base {
            read.snapshot(&root)
                .ok()
                .flatten()
                .filter(|snapshot| snapshot.entries().len() <= preview_limit)
        } else {
            None
        }
    } else {
        None
    };
    let new_builder = |paged_available: bool| {
        if !preview_enabled || subtree.is_some() || paged_available {
            // Every full-root scan uses bounded disk-backed pages when
            // available, including ordinary refreshes. A full snapshot can
            // otherwise outgrow the bridge or WebSocket before its entry cap.
            None
        } else if forced_generation.is_some() {
            Some(ProgressiveSnapshot::new(preview_limit))
        } else if let Some(previous) = &preview_previous {
            Some(ProgressiveSnapshot::with_previous(
                preview_limit,
                previous.clone(),
            ))
        } else {
            first_scan.then(|| ProgressiveSnapshot::new(preview_limit))
        }
    };
    let mut builder = new_builder(paged_builder.is_some());
    let mut paged_published = false;
    let mut paged_root_observed = false;
    let mut next_paged = Instant::now();
    let mut next_preview = Instant::now();
    let mut preview_failed = preview_enabled && subtree.is_none() && builder.is_none();
    if preview_failed && paged_builder.is_none() {
        preview(Preview::Failed {
            generation,
            base,
            root: root.clone(),
            message:
                "Live preview unavailable: the committed map exceeds its limit or could not be read"
                    .into(),
        });
    }
    let update = index.prepare_scan_mode_with_seed_rebase(&root, subtree, 1, ntfs_mft, |start, latest| shared.permits_seed_rebase(&root, start, latest), |event| {
        if shared.stopping() {
            return ControlFlow::Break(());
        }
        if let Some(loading) = scan_counts.observe(&event) {
            status.loading = Some(loading);
        }
        if let ScanEvent::Observed(observation) = &event
            && observation.path == root
            && current.is_some_and(|expected| observation.object != Some(expected))
        {
            changed = true;
            return ControlFlow::Break(());
        }
        if let ScanEvent::Issue(issue) = &event {
            status.issues += 1;
            issue_examples.observe(
                &issue.path,
                format_args!("{:?}: {}", issue.kind, issue.message),
                status,
                report,
            );
            if retryable_scan_issue(issue) && !retries.contains(&root) {
                if retries.len() >= MAX_DIRTY_BRANCHES {
                    retries.clear();
                    retries.insert(root.clone());
                } else {
                    let branch = issue
                        .path
                        .parent()
                        .filter(|path| path.starts_with(&root))
                        .unwrap_or(&root);
                    retries.insert(branch.to_path_buf());
                }
            }
        }
        if matches!(event, ScanEvent::Fallback) {
            status.provider = None;
            preview(Preview::Clear { generation });
            paged_builder = new_paged();
            builder = new_builder(paged_builder.is_some());
            paged_published = false;
            paged_root_observed = false;
            next_paged = Instant::now();
            preview_failed = preview_enabled && subtree.is_none() && builder.is_none();
        }
        if let ScanEvent::FallbackReason(reason) = event {
            status.fallback_reason = Some(reason);
            report(status.clone());
        }
        if let ScanEvent::ProviderStarting(provider) | ScanEvent::Provider(provider) = event {
            status.provider = Some(provider);
            report(status.clone());
        }
        if let Some(current) = &mut builder {
            if let Err(error) = current.accept(event) {
                eprintln!("zdirstat live scan preview stopped for {root:?}: {error}");
                if paged_builder.is_none() {
                    preview(Preview::Failed {
                        generation,
                        base,
                        root: root.clone(),
                        message: error.to_string(),
                    });
                }
                preview_failed = true;
                builder = None;
            } else if Instant::now() >= next_preview {
                match current.snapshot() {
                    Ok(Some(snapshot)) => {
                        preview(Preview::Snapshot {
                            generation,
                            base,
                            root: root.clone(),
                            snapshot,
                        });
                        next_preview = Instant::now() + PREVIEW_INTERVAL;
                    }
                    Ok(None) => {}
                    Err(error) => {
                        eprintln!("zdirstat live scan preview stopped for {root:?}: {error}");
                        if paged_builder.is_none() {
                            preview(Preview::Failed {
                                generation,
                                base,
                                root: root.clone(),
                                message: error.to_string(),
                            });
                        }
                        preview_failed = true;
                        builder = None;
                    }
                }
            }
        }
        if !matches!(event, ScanEvent::Fallback)
            && let Some(current) = &mut paged_builder
        {
            if let Err(error) = current.accept(event) {
                eprintln!("zdirstat paged scan preview stopped for {root:?}: {error}");
                if preview_failed {
                    preview(Preview::Failed {
                        generation,
                        base,
                        root: root.clone(),
                        message: error.to_string(),
                    });
                }
                paged_builder = None;
            } else {
                paged_root_observed |=
                    matches!(&event, ScanEvent::Observed(observation) if observation.path == root);
            }
            if preview_failed
                && paged_root_observed
                && paged_builder.is_some()
                && Instant::now() >= next_paged
            {
                let current = paged_builder.as_mut().expect("paged builder checked above");
                match current.publish(generation, base) {
                    Ok(handle) => {
                        preview(Preview::Paged(handle));
                        paged_published = true;
                        next_paged = Instant::now() + PREVIEW_INTERVAL;
                    }
                    Err(error) => {
                        eprintln!("zdirstat paged scan preview stopped for {root:?}: {error}");
                        preview(Preview::Failed {
                            generation,
                            base,
                            root: root.clone(),
                            message: error.to_string(),
                        });
                        paged_builder = None;
                    }
                }
            }
        }
        if matches!(event, ScanEvent::Observed(_) | ScanEvent::Issue(_)) {
            status.observed += u64::from(matches!(event, ScanEvent::Observed(_)));
            pacer.wait(shared)?;
        }
        if last_report.elapsed() >= IDLE_WAIT {
            report(status.clone());
            last_report = Instant::now();
        }
        ControlFlow::Continue(())
    });
    if !preview_failed || paged_published {
        preview(Preview::Clear { generation });
    }
    if changed || (!shared.stopping() && inspect(&root).ok() != Some(current)) {
        return Err(io::Error::other(
            "configured root changed during refresh; retaining the committed snapshot",
        )
        .into());
    }
    update
}

fn refresh_file_change(
    read: &Read,
    status: &mut Progress,
    pacer: &Pacer,
    shared: &Shared,
) -> Result<Option<Update>, Error> {
    if status.path == status.root {
        return Ok(None);
    }
    let previous = read.by_path(&status.root, &status.path)?;
    let anchor = match &previous {
        Some(entry) if !entry.entry.stale && entry.entry.object.is_some() => entry.entry.id,
        None => {
            let Some(parent) = status.path.parent() else {
                return Ok(None);
            };
            let Some(parent) = read.by_path(&status.root, parent)? else {
                return Ok(None);
            };
            if parent.entry.kind != EntryKind::Directory || parent.entry.stale {
                return Ok(None);
            }
            parent.entry.id
        }
        _ => return Ok(None),
    };
    let ancestry = read.ancestry(&status.root, anchor)?;
    let stable_ancestors = || {
        ancestry
            .iter()
            .skip(usize::from(previous.is_some()))
            .rev()
            .all(|ancestor| !ancestor.entry.stale && check_directory(&ancestor.entry).is_ok())
    };
    if !stable_ancestors() {
        return Ok(None);
    }
    if pacer.wait(shared).is_break() || shared.stopping() {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "index refresh cancelled").into());
    }
    let refresh_parent = |changes: &mut Vec<Change>| {
        if let Some(parent_indexed) = ancestry.get(usize::from(previous.is_some()))
            && let Ok((parent_obs, parent_issues)) = observe_file(&parent_indexed.entry.path)
            && parent_issues.is_empty()
            && parent_obs.kind == EntryKind::Directory
            && parent_obs.object == parent_indexed.entry.object
            && (parent_obs.modified_at != parent_indexed.entry.modified_at
                || parent_obs.bytes != parent_indexed.entry.observed_bytes)
        {
            changes.push(Change::Put {
                observation: parent_obs,
                coverage: parent_indexed.direct_coverage,
            });
        }
    };
    let (observation, issues) = match observe_file(&status.path) {
        Ok(result) => result,
        Err(error)
            if error.kind() == io::ErrorKind::NotFound
                && previous.is_some()
                && stable_ancestors() =>
        {
            status.observed = 1;
            let mut changes = vec![Change::Remove {
                path: status.path.clone(),
                at: SystemTime::now(),
            }];
            refresh_parent(&mut changes);
            return Ok(Some(Update::changes(
                status.root.clone(),
                read.root_revision(&status.root)?,
                changes,
            )));
        }
        Err(_) => return Ok(None),
    };
    if !issues.is_empty()
        || observation.kind != EntryKind::File
        || observation.object.is_none()
        || !stable_ancestors()
    {
        return Ok(None);
    }
    status.observed = 1;
    let mut changes = vec![Change::Put {
        observation,
        coverage: Coverage::Complete,
    }];
    refresh_parent(&mut changes);
    Ok(Some(Update::changes(
        status.root.clone(),
        read.root_revision(&status.root)?,
        changes,
    )))
}

fn inspect_root(root: &Path) -> io::Result<Option<ObjectId>> {
    resolved_root(root)?;
    let (entry, _) = observe_file(root)?;
    if entry.kind != EntryKind::Directory {
        return Err(io::Error::new(
            io::ErrorKind::NotADirectory,
            "configured root is not a directory",
        ));
    }
    Ok(entry.object)
}

fn retryable_scan_issue(issue: &crate::snapshot::ScanIssue) -> bool {
    !(issue.kind == io::ErrorKind::Unsupported && issue.message == crate::scan::UNFENCED_NTFS_ISSUE)
}

fn resolved_root(root: &Path) -> io::Result<()> {
    if dunce::canonicalize(root)? != dunce::simplified(root) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "configured root no longer resolves to its indexed path",
        ));
    }
    Ok(())
}

fn drive(
    writer: &mut RuntimeWriter,
    publish: &Publication,
    cancelled: Option<Arc<AtomicBool>>,
    activity: Option<Arc<std::sync::atomic::AtomicU64>>,
) -> RunResult {
    if let Some(deadline) = writer.next_deadline() {
        thread::sleep(deadline.saturating_duration_since(Instant::now()));
    }
    let result = writer.drive(publish, cancelled, activity);
    if let Some(result) = result.stages.commit {
        result?;
    }
    if let Some(rejected) = result.rejected.into_iter().next() {
        return Err(rejected.error.into());
    }
    if let Some(result) = result.stages.publish {
        result?;
    }
    Ok(())
}

fn submit(
    writer: &mut RuntimeWriter,
    update: crate::index::Update,
    shared: &Shared,
    publish: &Publication,
    activity: Option<Arc<std::sync::atomic::AtomicU64>>,
    retry: Option<&dyn Fn(&service::RunError)>,
) -> RunResult {
    if writer
        .try_push(Submission { ticket: 0, update }, Instant::now())
        .is_err()
    {
        return Err(Error::Invalid("index writer still has a pending update").into());
    }
    // Write failures retain the batch. Retry transient storage errors with a
    // backoff, leaving the previous snapshot visible throughout.
    let mut delay = Duration::from_millis(200);
    while writer.next_deadline().is_some() {
        match drive(
            writer,
            publish,
            Some(Arc::clone(&shared.stop)),
            activity.clone(),
        ) {
            Ok(()) => {}
            Err(error)
                if matches!(
                    error.downcast_ref::<crate::index::Error>(),
                    Some(crate::index::Error::DatabaseSizeLimitExceeded { .. })
                ) =>
            {
                writer.discard_uncommitted();
                return Err(error);
            }
            Err(error) if writer.next_deadline().is_some() && !shared.stopping() => {
                eprintln!("index commit failed, retrying: {error}");
                if let Some(retry) = retry {
                    retry(&error);
                }
                let until = Instant::now() + delay;
                while !shared.stopping() && Instant::now() < until {
                    thread::park_timeout(
                        until
                            .saturating_duration_since(Instant::now())
                            .min(IDLE_WAIT),
                    );
                }
                delay = (delay * 2).min(Duration::from_secs(5));
            }
            Err(error) => {
                if shared.stopping()
                    && matches!(error.downcast_ref::<crate::index::Error>(), Some(crate::index::Error::Scan(cause)) if cause.kind() == io::ErrorKind::Interrupted)
                {
                    writer.discard_uncommitted();
                }
                return Err(error);
            }
        }
    }
    Ok(())
}

fn submit_reporting(
    writer: &mut RuntimeWriter,
    update: crate::index::Update,
    shared: &Shared,
    publish: &Publication,
    progress: &(impl Fn(Progress) + Sync),
    status: &Progress,
) -> RunResult {
    let activity = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let retry_error = std::sync::Mutex::new(None::<String>);
    thread::scope(|scope| {
        let (stop, stopped) = std::sync::mpsc::channel::<()>();
        let counter = Arc::clone(&activity);
        let mut report = status.clone();
        let retry_error_ref = &retry_error;
        scope.spawn(move || {
            let mut last = 0;
            while matches!(
                stopped.recv_timeout(Duration::from_millis(500)),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            ) {
                let current = counter.load(Ordering::Relaxed);
                if current != last {
                    last = current;
                    let retry = retry_error_ref.lock().unwrap();
                    if let Some(error) = retry.as_ref() {
                        report.error = Some(error.clone());
                    }
                    report.loading = Some(crate::loading::LoadingProgress {
                        kind: crate::loading::LoadingKind::SavingIndex,
                        completed: current,
                        total: None,
                    });
                    progress(report.clone());
                }
            }
        });
        let on_retry = |error: &service::RunError| {
            let mut retry = retry_error.lock().unwrap();
            let retry_detail = format!("Index commit retrying: {}", initial::bounded_reason(error));
            let detail = status.error.as_ref().map_or_else(
                || retry_detail.clone(),
                |previous| format!("{previous}. {retry_detail}"),
            );
            *retry = Some(detail.clone());
            let mut report = status.clone();
            report.error = Some(detail);
            progress(report);
        };
        let result = submit(
            writer,
            update,
            shared,
            publish,
            Some(activity),
            Some(&on_retry),
        );
        let _ = stop.send(());
        result
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn transient_scan_lock_retries_with_a_terminal_preview_and_stops_on_shutdown() {
        use super::*;
        let temp = tempfile::tempdir().unwrap();
        let handle = RefreshHandle::new(vec![temp.path().to_owned()]).unwrap();
        let busy = || {
            Error::Database(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                None,
            ))
        };
        let mut attempts = Vec::new();
        let result = retry_transient_scan(&handle.0, |retry| {
            attempts.push(retry);
            if retry { Ok(7) } else { Err(busy()) }
        })
        .unwrap();
        assert_eq!(result, 7);
        assert_eq!(attempts, [false, true]);

        let mut attempts = 0;
        assert!(
            retry_transient_scan::<()>(&handle.0, |_| {
                attempts += 1;
                Err(Error::Invalid("nontransient fixture"))
            })
            .is_err()
        );
        assert_eq!(attempts, 1);

        let result = retry_transient_scan::<()>(&handle.0, |_| {
            handle.0.stop.store(true, Ordering::Release);
            Err(busy())
        });
        assert!(
            matches!(result, Err(Error::Scan(error)) if error.kind() == io::ErrorKind::Interrupted)
        );
    }

    #[test]
    fn transient_sqlite_lock_retries_promptly_without_accelerating_other_failures() {
        use super::*;
        for (code, expected) in [
            (Some(rusqlite::ffi::SQLITE_BUSY), Duration::from_secs(2)),
            (Some(rusqlite::ffi::SQLITE_LOCKED), Duration::from_secs(2)),
            (
                Some(rusqlite::ffi::SQLITE_BUSY | (2 << 8)),
                Duration::from_secs(2),
            ),
            (None, Duration::from_secs(30)),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().join("root");
            std::fs::create_dir(&root).unwrap();
            let handle = RefreshHandle::new(vec![root]).unwrap();
            let root = handle.roots()[0].clone();
            let index = Index::open(temp.path().join("index.sqlite")).unwrap();
            let publication = Publication::Revisions(Box::new(|_| Ok(())));
            let mut writer = RuntimeWriter::new(index.clone(), &publication);
            let settings = Settings {
                resumable_initial_walk: false,
                reconcile_interval: Duration::from_secs(300),
                ..Settings::default()
            };
            let status = Progress {
                root: root.clone(),
                path: root.clone(),
                active: true,
                committing: false,
                observed: 0,
                issues: 0,
                last_completed: None,
                error: None,
                issue_examples: None,
                catch_up: false,
                loading: None,
                fallback_reason: None,
                provider: None,
            };
            let error = if let Some(code) = code {
                Error::Database(rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error::new(code),
                    None,
                ))
            } else {
                Error::Invalid("nontransient fixture")
            };
            let before = Instant::now();
            finish_scan(
                ScanOutcome {
                    status,
                    retries: BTreeSet::new(),
                    update: Err(error),
                },
                &index,
                &settings,
                &handle.0,
                &mut writer,
                &publication,
                &|_| {},
            );
            let after = Instant::now();
            let states = handle.0.roots.lock().unwrap();
            let retry = *states.get(&root).unwrap().retries.get(&root).unwrap();
            assert!(retry >= before + expected && retry <= after + expected);
        }
    }

    #[cfg(windows)]
    #[test]
    fn mft_fallback_is_reported_in_daemon_progress() {
        use super::*;
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("child"), b"data").unwrap();
        let handle = RefreshHandle::new(vec![root]).unwrap();
        let root = handle.roots()[0].clone();
        let index = Index::open(fixture.path().join("index.sqlite3")).unwrap();
        let mut status = Progress {
            root: root.clone(),
            path: root.clone(),
            active: true,
            committing: false,
            observed: 0,
            issues: 0,
            last_completed: None,
            error: None,
            issue_examples: None,
            catch_up: false,
            loading: None,
            fallback_reason: None,
            provider: None,
        };
        let mut retries = BTreeSet::new();
        let reports = std::sync::Mutex::new(Vec::new());
        let update = refresh(
            &index,
            &Pacer::new(Settings::default().observations_per_second),
            &handle.0,
            &mut status,
            &mut retries,
            &|value| reports.lock().unwrap().push(value),
            &|_| {},
            false,
            (inspect_root, true, false, None, PREVIEW_ENTRY_LIMIT),
        )
        .unwrap();
        assert!(
            matches!(
                status.fallback_reason,
                Some("raw volume access was denied" | "volume or capability is unsupported")
            ),
            "{status:?}"
        );
        assert_eq!(status.provider, Some("walk"));
        assert!(
            reports
                .lock()
                .unwrap()
                .iter()
                .any(|value| value.fallback_reason == status.fallback_reason)
        );
        index.commit_revision(&[update]).unwrap();
    }

    #[test]
    fn locked_commit_reports_retry_and_recovers_after_lock_release() {
        use super::*;
        use std::{ops::ControlFlow, sync::mpsc};

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("file"), b"data").unwrap();
        let handle = RefreshHandle::new(vec![root]).unwrap();
        let root = handle.roots()[0].clone();
        let database = temp.path().join("index.sqlite");
        let index = Index::open(&database).unwrap();
        let update = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        let lock = rusqlite::Connection::open(&database).unwrap();
        lock.execute_batch("BEGIN IMMEDIATE").unwrap();
        let (updates, received) = mpsc::channel();
        let worker_index = index.clone();
        let worker_root = root.clone();
        let worker = std::thread::spawn(move || {
            let publication = Publication::Revisions(Box::new(|_| Ok(())));
            let mut writer = RuntimeWriter::new(worker_index, &publication);
            let status = Progress {
                root: worker_root.clone(),
                path: worker_root,
                active: true,
                committing: true,
                observed: 1,
                issues: 0,
                last_completed: None,
                error: Some("earlier scan failure".into()),
                issue_examples: None,
                catch_up: false,
                loading: None,
                fallback_reason: None,
                provider: None,
            };
            submit_reporting(
                &mut writer,
                update,
                &handle.0,
                &publication,
                &|status| {
                    let _ = updates.send(status);
                },
                &status,
            )
        });
        let deadline = Instant::now() + Duration::from_secs(8);
        let reported = loop {
            let status = received
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("retry was not reported");
            if status
                .error
                .as_deref()
                .is_some_and(|message| message.contains("Index commit retrying:"))
            {
                break status;
            }
        };
        let message = reported.error.as_ref().expect("retry detail was missing");
        assert!(message.contains("earlier scan failure"), "{message}");
        assert!(message.contains("Index commit retrying:"), "{message}");
        assert_eq!(
            crate::api::Progress::from(reported).phase,
            crate::api::RefreshPhase::Committing
        );
        lock.execute_batch("ROLLBACK").unwrap();
        worker.join().unwrap().unwrap();
        assert!(index.read().unwrap().snapshot(&root).unwrap().is_some());
    }

    #[test]
    fn stopping_cancels_uncommitted_writer_work_and_allows_drain() {
        use super::*;
        use std::ops::ControlFlow;
        for full in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().join("root");
            std::fs::create_dir(&root).unwrap();
            std::fs::write(root.join("file"), b"data").unwrap();
            let handle = RefreshHandle::new(vec![root]).unwrap();
            let root = handle.roots()[0].clone();
            let index = Index::open(temp.path().join("index.sqlite")).unwrap();
            let update = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
            let publication = if full {
                Publication::Full(Box::new(|_| Ok(())))
            } else {
                Publication::Revisions(Box::new(|_| Ok(())))
            };
            let mut writer = RuntimeWriter::new(index.clone(), &publication);
            handle.0.stop.store(true, Ordering::Release);
            let error =
                submit(&mut writer, update, &handle.0, &publication, None, None).unwrap_err();
            assert!(
                matches!(error.downcast_ref::<crate::index::Error>(), Some(crate::index::Error::Scan(cause)) if cause.kind() == io::ErrorKind::Interrupted)
            );
            drain_writer(&mut writer, &publication).unwrap();
            assert!(writer.is_finished());
            assert!(index.read().unwrap().snapshot(&root).unwrap().is_none());
        }
    }

    #[tokio::test]
    async fn initial_watch_setup_catches_an_immediate_change() {
        use super::*;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let handle = RefreshHandle::new(vec![root]).unwrap();
        let root = handle.roots()[0].clone();
        let index = Index::open(temp.path().join("index.sqlite3")).unwrap();
        let settings = Settings {
            roots: vec![root.clone()],
            ntfs_mft: false,
            resumable_initial_walk: true,
            reconcile_interval: Duration::from_secs(3600),
            observations_per_second: NonZeroU32::new(100_000).unwrap(),
            ..Settings::default()
        };
        let runtime = Runtime::start_revisions_with_preview(
            index.clone(),
            settings,
            handle,
            |_| Ok(()),
            |_| {},
            |_| {},
        )
        .unwrap();
        tokio::time::timeout(
            Duration::from_secs(5),
            runtime.wait_for_initial_watch_setup(),
        )
        .await
        .unwrap()
        .unwrap();
        let path = root.join("immediate.txt");
        std::fs::write(&path, b"watcher").unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if index
                    .read()
                    .unwrap()
                    .by_path(&root, &path)
                    .unwrap()
                    .is_some()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("change after watcher setup must be indexed");
        drop(runtime);
    }

    #[cfg(unix)]
    #[test]
    fn reconciliation_reports_unreadable_paths_in_status() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: geteuid reads the process identity.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("root");
        let blocked = root.join("blocked");
        std::fs::create_dir_all(&blocked).unwrap();
        std::fs::write(blocked.join("retained"), b"data").unwrap();
        let handle = RefreshHandle::new(vec![root]).unwrap();
        let root = handle.roots()[0].clone();
        let blocked = root.join("blocked");
        let index = Index::open(fixture.path().join("index.sqlite")).unwrap();
        let initial = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        index.commit_revision(&[initial]).unwrap();
        struct Restore(PathBuf);
        impl Drop for Restore {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o700));
            }
        }
        let _restore = Restore(blocked.clone());
        std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let mut status = Progress {
            root: root.clone(),
            path: root.clone(),
            active: true,
            committing: false,
            observed: 0,
            issues: 0,
            last_completed: None,
            error: None,
            issue_examples: None,
            catch_up: false,
            loading: None,
            fallback_reason: None,
            provider: None,
        };
        let reports = Mutex::new(Vec::new());
        let update = refresh(
            &index,
            &Pacer::new(NonZeroU32::new(100_000).unwrap()),
            &handle.0,
            &mut status,
            &mut BTreeSet::new(),
            &|progress| reports.lock().unwrap().push(progress),
            &|_| {},
            false,
            (inspect_root, false, false, None, PREVIEW_ENTRY_LIMIT),
        )
        .unwrap();
        assert!(status.issues > 0);
        let message = crate::api::Progress::from(status.clone()).message.unwrap();
        assert!(
            message.contains("blocked") && message.contains("PermissionDenied"),
            "{message}"
        );
        assert!(
            reports
                .lock()
                .unwrap()
                .iter()
                .any(|progress| progress.issue_examples.is_some())
        );
        index.commit_revision(&[update]).unwrap();
        let entry = index
            .read()
            .unwrap()
            .by_path(&root, &blocked)
            .unwrap()
            .unwrap();
        assert_ne!(entry.entry.coverage, crate::snapshot::Coverage::Complete);
        let retained = index
            .read()
            .unwrap()
            .by_path(&root, &blocked.join("retained"))
            .unwrap()
            .unwrap();
        assert!(retained.entry.stale);
    }

    #[cfg(unix)]
    #[test]
    fn live_change_is_indexed_while_another_initial_branch_is_unreadable() {
        use super::*;
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: geteuid reads the process identity.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let blocked = root.join("blocked");
        let healthy = root.join("healthy");
        std::fs::create_dir_all(&blocked).unwrap();
        std::fs::create_dir_all(&healthy).unwrap();
        std::fs::write(blocked.join("retained"), b"blocked").unwrap();
        std::fs::write(healthy.join("file"), b"old").unwrap();
        let database = temp.path().join("index.sqlite");
        let index = Index::open(&database).unwrap();
        let handle = RefreshHandle::new(vec![root]).unwrap();
        let root = handle.roots()[0].clone();
        let blocked = root.join("blocked");
        let file = root.join("healthy").join("file");
        let scan = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        index.commit_revision(&[scan]).unwrap();
        struct Restore(PathBuf);
        impl Drop for Restore {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o700));
            }
        }
        let _restore = Restore(blocked.clone());
        std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o0)).unwrap();
        let (sender, receiver) = mpsc::channel();
        let runtime = Runtime::start_revisions_with_preview(
            index.clone(),
            Settings {
                roots: vec![root.clone()],
                ntfs_mft: false,
                resumable_initial_walk: true,
                reconcile_interval: Duration::from_secs(10),
                observations_per_second: NonZeroU32::new(100_000).unwrap(),
                index_file: Some(database),
                ..Settings::default()
            },
            handle.clone(),
            |_| Ok(()),
            move |status| {
                if !status.active {
                    let _ = sender.send(status);
                }
            },
            |_| {},
        )
        .unwrap();
        let failure = receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("initial scan did not finish");
        assert!(failure.error.is_some());
        std::fs::write(&file, b"updated data").unwrap();
        {
            let mut states = handle.0.roots.lock().unwrap();
            let state = states.get_mut(&root).unwrap();
            assert!(state.managed_initial_pending);
            state.pending.clear();
            // A coalesced ambiguous notification must stay queued for the
            // root retry without hiding the exact, independently safe hint.
            state.enqueue(&root, root.clone(), Instant::now());
            state.note_initial_hint(&root, &file);
            state.enqueue(&root, file.clone(), Instant::now());
            state.ready_at = Instant::now();
        }
        handle.0.wake();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let entry = index
                .read()
                .unwrap()
                .by_path(&root, &file)
                .unwrap()
                .unwrap();
            if entry.entry.observed_bytes.apparent == crate::snapshot::Bytes::Known(12)
                && !entry.entry.stale
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "changed file was not indexed while the initial scan was incomplete"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            handle
                .0
                .roots
                .lock()
                .unwrap()
                .get(&root)
                .unwrap()
                .managed_initial_pending
        );
        drop(runtime);
    }

    #[test]
    fn ambiguous_root_change_waits_for_initial_retry() {
        use super::*;
        let temp = tempfile::tempdir().unwrap();
        let handle = RefreshHandle::new(vec![temp.path().to_owned()]).unwrap();
        let root = handle.roots()[0].clone();
        let now = Instant::now();
        {
            let mut states = handle.0.roots.lock().unwrap();
            let state = states.get_mut(&root).unwrap();
            state.managed_initial_pending = true;
            state.initial_retry_attempts = 1;
            state.managed_change_gate = Some(now);
            state.retry(&root, root.clone(), now + Duration::from_secs(30));
            state.enqueue(&root, root.clone(), now);
            state.ready_at = now;
        }
        assert!(take_job(&handle.0, None, now, ScanClass::Changed, None).is_none());
        assert_eq!(
            take_job(
                &handle.0,
                None,
                now + Duration::from_secs(30),
                ScanClass::Changed,
                None
            )
            .unwrap()
            .0
            .path,
            root
        );
    }

    #[test]
    fn initial_retry_schedules_exact_hints_even_when_root_is_pending() {
        use super::*;
        let temp = tempfile::tempdir().unwrap();
        let handle = RefreshHandle::new(vec![temp.path().to_owned()]).unwrap();
        let root = handle.roots()[0].clone();
        let file = root.join("file");
        let now = Instant::now();
        {
            let mut states = handle.0.roots.lock().unwrap();
            let state = states.get_mut(&root).unwrap();
            state.managed_initial_pending = true;
            state.initial_retry_attempts = 1;
            state.managed_change_gate = Some(now);
            state.retry(&root, root.clone(), now + Duration::from_secs(30));
            state.enqueue(&root, root.clone(), now);
            state.note_initial_hint(&root, &file);
        }
        let (job, _, _) = take_job(&handle.0, None, now, ScanClass::Changed, None).unwrap();
        assert_eq!(job.path, file);
        let states = handle.0.roots.lock().unwrap();
        let state = states.get(&root).unwrap();
        assert!(state.pending.contains(&root));
        assert!(state.retries.contains_key(&root));
        assert!(state.initial_file_hints.is_empty());
    }

    #[test]
    fn failed_initial_scan_allows_batched_changes_without_losing_root_retry() {
        use super::*;
        let temp = tempfile::tempdir().unwrap();
        let handle = RefreshHandle::new(vec![temp.path().to_owned()]).unwrap();
        let root = handle.roots()[0].clone();
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let publication = Publication::Revisions(Box::new(|_| Ok(())));
        let mut writer = RuntimeWriter::new(index.clone(), &publication);
        let settings = Settings {
            roots: vec![root.clone()],
            ntfs_mft: false,
            resumable_initial_walk: true,
            reconcile_interval: Duration::from_secs(300),
            ..Settings::default()
        };
        let now = Instant::now();
        {
            let mut states = handle.0.roots.lock().unwrap();
            let state = states.get_mut(&root).unwrap();
            state.managed_initial_pending = true;
            state.initial_retry_attempts = 1;
            state.managed_change_gate = Some(now);
            state.retry(&root, root.clone(), now + Duration::from_secs(300));
            state.enqueue(&root, root.join("a"), now);
            state.enqueue(&root, root.join("b"), now);
            state.ready_at = now;
            state.reconcile_at = now + Duration::from_secs(300);
        }
        for name in ["a", "b"] {
            let (status, _, _) = take_job(&handle.0, None, now, ScanClass::Changed, None).unwrap();
            assert_eq!(status.path, root.join(name));
            finish_scan(
                ScanOutcome {
                    status,
                    retries: BTreeSet::new(),
                    update: Err(Error::Invalid("branch fixture")),
                },
                &index,
                &settings,
                &handle.0,
                &mut writer,
                &publication,
                &|_| {},
            );
        }
        let gate = {
            let states = handle.0.roots.lock().unwrap();
            let state = states.get(&root).unwrap();
            assert!(state.managed_initial_pending);
            assert!(state.retries.contains_key(&root));
            assert!(state.pending.contains(&root.join("a")));
            assert!(state.pending.contains(&root.join("b")));
            state.managed_change_gate.unwrap()
        };
        assert!(gate >= now + Duration::from_secs(600));
        {
            let mut states = handle.0.roots.lock().unwrap();
            let state = states.get_mut(&root).unwrap();
            state.note_initial_hint(&root, &root.join("a"));
            state.note_initial_hint(&root, &root.join("healthy"));
        }
        let later = now + Duration::from_secs(1);
        let (healthy, _, _) = take_job(&handle.0, None, later, ScanClass::Changed, None).unwrap();
        assert_eq!(healthy.path, root.join("healthy"));
        {
            let mut states = handle.0.roots.lock().unwrap();
            let state = states.get_mut(&root).unwrap();
            state.active = false;
            assert!(state.initial_file_hints.contains_key(&root.join("a")));
        }
        assert!(take_job(&handle.0, None, later, ScanClass::Changed, None).is_none());
        let (retry, _, _) = take_job(
            &handle.0,
            None,
            now + Duration::from_secs(300),
            ScanClass::Changed,
            None,
        )
        .unwrap();
        assert_eq!(retry.path, root);
    }

    #[test]
    fn successful_branch_during_initial_retry_does_not_delay_new_changes() {
        use super::*;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let handle = RefreshHandle::new(vec![root]).unwrap();
        let root = handle.roots()[0].clone();
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let initial = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        index.commit_revision(&[initial]).unwrap();
        let revision = index.read().unwrap().root_revision(&root).unwrap();
        let publication = Publication::Revisions(Box::new(|_| Ok(())));
        let mut writer = RuntimeWriter::new(index.clone(), &publication);
        let settings = Settings {
            roots: vec![root.clone()],
            ntfs_mft: false,
            resumable_initial_walk: true,
            ..Settings::default()
        };
        let now = Instant::now();
        {
            let mut states = handle.0.roots.lock().unwrap();
            let state = states.get_mut(&root).unwrap();
            state.managed_initial_pending = true;
            state.initial_retry_attempts = 1;
            state.managed_change_gate = Some(now);
            state.retry(&root, root.clone(), now + Duration::from_secs(300));
            state.enqueue(&root, root.join("a"), now);
            state.ready_at = now;
        }
        let (status, _, _) = take_job(&handle.0, None, now, ScanClass::Changed, None).unwrap();
        finish_scan(
            ScanOutcome {
                status,
                retries: BTreeSet::new(),
                update: Ok(Update::changes(root.clone(), revision, Vec::new())),
            },
            &index,
            &settings,
            &handle.0,
            &mut writer,
            &publication,
            &|_| {},
        );
        let gate = {
            let mut states = handle.0.roots.lock().unwrap();
            let state = states.get_mut(&root).unwrap();
            assert!(state.managed_initial_pending);
            assert!(state.retries.contains_key(&root));
            state.enqueue(&root, root.join("b"), now);
            state.ready_at = now;
            state.managed_change_gate.unwrap()
        };
        assert!(gate < now + Duration::from_secs(5));
        let (next, _, _) = take_job(&handle.0, None, gate, ScanClass::Changed, None).unwrap();
        assert_eq!(next.path, root.join("b"));
    }

    #[test]
    fn unindexed_initial_branch_does_not_escalate_to_a_root_scan() {
        use super::*;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let handle = RefreshHandle::new(vec![root]).unwrap();
        let root = handle.roots()[0].clone();
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let scan = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        index.commit_revision(&[scan]).unwrap();
        let before = index.read().unwrap().watermark();
        let mut status = Progress {
            root: root.clone(),
            path: root.join("new").join("file"),
            active: true,
            committing: false,
            observed: 0,
            issues: 0,
            last_completed: None,
            error: None,
            issue_examples: None,
            catch_up: false,
            loading: None,
            fallback_reason: None,
            provider: None,
        };
        let error = refresh(
            &index,
            &Pacer::new(NonZeroU32::new(100_000).unwrap()),
            &handle.0,
            &mut status,
            &mut BTreeSet::new(),
            &|_| {},
            &|_| {},
            true,
            (inspect_root, false, false, None, PREVIEW_ENTRY_LIMIT),
        )
        .expect_err("unindexed branch must wait");
        assert!(
            error
                .to_string()
                .contains("not yet under an indexed directory")
        );
        assert_eq!(index.read().unwrap().watermark(), before);
        assert_ne!(status.path, root);
    }

    #[test]
    fn initial_failures_back_off_and_success_resets_retry_delay() {
        use super::*;
        let temp = tempfile::tempdir().unwrap();
        let handle = RefreshHandle::new(vec![temp.path().to_owned()]).unwrap();
        let root = handle.roots()[0].clone();
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let publication = Publication::Revisions(Box::new(|_| Ok(())));
        let mut writer = RuntimeWriter::new(index.clone(), &publication);
        let settings = Settings {
            roots: vec![root.clone()],
            ntfs_mft: false,
            resumable_initial_walk: true,
            reconcile_interval: Duration::from_secs(30),
            ..Settings::default()
        };
        let status = || Progress {
            root: root.clone(),
            path: root.clone(),
            active: true,
            committing: false,
            observed: 0,
            issues: 0,
            last_completed: None,
            error: None,
            issue_examples: None,
            catch_up: false,
            loading: None,
            fallback_reason: None,
            provider: None,
        };
        handle
            .0
            .roots
            .lock()
            .unwrap()
            .get_mut(&root)
            .unwrap()
            .managed_initial_pending = true;
        for seconds in [30, 60, 120, 240, 480, 600, 600] {
            handle
                .0
                .roots
                .lock()
                .unwrap()
                .get_mut(&root)
                .unwrap()
                .retries
                .clear();
            let before = Instant::now();
            finish_scan(
                ScanOutcome {
                    status: status(),
                    retries: BTreeSet::new(),
                    update: Err(Error::Invalid("incomplete fixture")),
                },
                &index,
                &settings,
                &handle.0,
                &mut writer,
                &publication,
                &|_| {},
            );
            let after = Instant::now();
            let states = handle.0.roots.lock().unwrap();
            let state = states.get(&root).unwrap();
            let deadline = *state.retries.get(&root).unwrap();
            assert!(deadline >= before + Duration::from_secs(seconds));
            assert!(deadline <= after + Duration::from_secs(seconds));
            assert!(state.reconcile_at >= deadline);
        }
        let (completion, _receiver) = tokio::sync::oneshot::channel();
        let generation = handle.force_refresh(&root, completion).unwrap();
        let (_, _, selected) =
            take_job(&handle.0, None, Instant::now(), ScanClass::Reconcile, None).unwrap();
        assert_eq!(
            selected,
            Some(generation),
            "explicit refresh bypasses retry backoff"
        );
        {
            let mut states = handle.0.roots.lock().unwrap();
            let state = states.get_mut(&root).unwrap();
            state.active = false;
            drop(state.active_reconcile.take());
        }
        handle
            .0
            .roots
            .lock()
            .unwrap()
            .get_mut(&root)
            .unwrap()
            .retries
            .clear();
        let revision = index.read().unwrap().root_revision(&root).unwrap();
        finish_scan(
            ScanOutcome {
                status: status(),
                retries: BTreeSet::new(),
                update: Ok(Update::changes(root.clone(), revision, Vec::new())),
            },
            &index,
            &settings,
            &handle.0,
            &mut writer,
            &publication,
            &|_| {},
        );
        let states = handle.0.roots.lock().unwrap();
        let state = states.get(&root).unwrap();
        assert!(!state.managed_initial_pending);
        assert_eq!(state.initial_retry_attempts, 0);
    }

    #[test]
    fn managed_watcher_resumes_promptly_after_a_full_refresh() {
        use super::*;
        let temp = tempfile::tempdir().unwrap();
        let handle = RefreshHandle::new(vec![temp.path().to_path_buf()]).unwrap();
        let root = handle.roots()[0].clone();
        let now = Instant::now();
        {
            let mut states = handle.0.roots.lock().unwrap();
            let state = states.get_mut(&root).unwrap();
            state.finish_managed(true, now);
            state.enqueue(&root, root.join("changed"), now);
        }
        assert!(take_job(&handle.0, None, now, ScanClass::Changed, None).is_none());
        let (job, _, _) = take_job(
            &handle.0,
            None,
            now + MANAGED_CHANGE_BATCH_INTERVAL,
            ScanClass::Changed,
            None,
        )
        .unwrap();
        assert_eq!(job.path, root.join("changed"));
    }

    #[test]
    fn managed_batch_excludes_events_arriving_while_it_runs() {
        use super::*;
        let temp = tempfile::tempdir().unwrap();
        let handle = RefreshHandle::new(vec![temp.path().to_path_buf()]).unwrap();
        let root = handle.roots()[0].clone();
        let now = Instant::now();
        {
            let mut states = handle.0.roots.lock().unwrap();
            let state = states.get_mut(&root).unwrap();
            state.managed_change_gate = Some(now);
            state.enqueue(&root, root.join("a"), now);
            state.enqueue(&root, root.join("b"), now);
            state.ready_at = now;
        }
        let (first, _, _) = take_job(&handle.0, None, now, ScanClass::Changed, None).unwrap();
        assert_eq!(first.path, root.join("a"));
        {
            let mut states = handle.0.roots.lock().unwrap();
            let state = states.get_mut(&root).unwrap();
            state.enqueue(&root, root.join("c"), now);
            state.ready_at = now;
            state.active = false;
            state.finish_managed(false, now);
        }
        let (second, _, _) = take_job(&handle.0, None, now, ScanClass::Changed, None).unwrap();
        assert_eq!(second.path, root.join("b"));
        {
            let mut states = handle.0.roots.lock().unwrap();
            let state = states.get_mut(&root).unwrap();
            state.active = false;
            state.finish_managed(false, now);
        }
        assert!(
            take_job(
                &handle.0,
                None,
                now + MANAGED_CHANGE_BATCH_INTERVAL - Duration::from_millis(1),
                ScanClass::Changed,
                None
            )
            .is_none()
        );
        let (next, _, _) = take_job(
            &handle.0,
            None,
            now + MANAGED_CHANGE_BATCH_INTERVAL,
            ScanClass::Changed,
            None,
        )
        .unwrap();
        assert_eq!(next.path, root.join("c"));
    }

    #[test]
    fn managed_watcher_batches_wait_for_initial_scan_and_do_not_block_forced_refresh() {
        use super::*;
        let temp = tempfile::tempdir().unwrap();
        let handle = RefreshHandle::new(vec![temp.path().to_path_buf()]).unwrap();
        let root = handle.roots()[0].clone();
        let now = Instant::now();
        {
            let mut states = handle.0.roots.lock().unwrap();
            let state = states.get_mut(&root).unwrap();
            state.managed_initial_pending = true;
            state.enqueue(&root, root.join("first"), now);
            state.ready_at = now;
        }
        assert!(take_job(&handle.0, None, now, ScanClass::Changed, None).is_none());
        {
            let mut states = handle.0.roots.lock().unwrap();
            states
                .get_mut(&root)
                .unwrap()
                .retry(&root, root.clone(), now);
        }
        let (retry, _, _) = take_job(&handle.0, None, now, ScanClass::Changed, None).unwrap();
        assert_eq!(retry.path, root);
        {
            let mut states = handle.0.roots.lock().unwrap();
            let state = states.get_mut(&root).unwrap();
            state.active = false;
            state.managed_initial_pending = false;
            state.managed_change_gate = Some(now);
        }
        let (first, _, _) = take_job(&handle.0, None, now, ScanClass::Changed, None).unwrap();
        assert_eq!(first.path, root.join("first"));
        {
            let mut states = handle.0.roots.lock().unwrap();
            let state = states.get_mut(&root).unwrap();
            state.active = false;
            state.enqueue(&root, root.join("second"), now);
            state.ready_at = now;
            state.managed_change_gate = Some(now + Duration::from_secs(600));
        }
        assert!(
            take_job(
                &handle.0,
                None,
                now + Duration::from_secs(599),
                ScanClass::Changed,
                None
            )
            .is_none()
        );
        let (completion, _receiver) = tokio::sync::oneshot::channel();
        let generation = handle.force_refresh(&root, completion).unwrap();
        let (_, _, selected) = take_job(&handle.0, None, now, ScanClass::Reconcile, None).unwrap();
        assert_eq!(selected, Some(generation));
        {
            let mut states = handle.0.roots.lock().unwrap();
            let state = states.get_mut(&root).unwrap();
            state.active = false;
            state.enqueue(&root, root.join("second"), now);
            state.ready_at = now;
        }
        let (second, _, _) = take_job(
            &handle.0,
            None,
            now + Duration::from_secs(600),
            ScanClass::Changed,
            None,
        )
        .unwrap();
        assert_eq!(second.path, root.join("second"));
    }

    #[test]
    fn initial_file_hints_survive_root_coalescing_and_remain_bounded() {
        let temp = tempfile::tempdir().unwrap();
        let handle = RefreshHandle::new(vec![temp.path().to_path_buf()]).unwrap();
        let root = handle.roots()[0].clone();
        handle
            .0
            .roots
            .lock()
            .unwrap()
            .get_mut(&root)
            .unwrap()
            .managed_initial_pending = true;
        let mut watch = RootWatch::new(root.clone());
        watch.record(
            Event::new(EventKind::Any).add_path(root.clone()),
            &handle.0,
            None,
        );
        for number in 0..=MAX_DIRTY_BRANCHES {
            watch.record(
                Event::new(EventKind::Modify(ModifyKind::Any))
                    .add_path(root.join(format!("{number}.txt"))),
                &handle.0,
                None,
            );
        }
        let mut states = handle.0.roots.lock().unwrap();
        let state = states.get_mut(&root).unwrap();
        assert_eq!(state.pending, BTreeSet::from([root.clone()]));
        assert_eq!(state.initial_file_hints.len(), MAX_DIRTY_BRANCHES);
        assert!(state.initial_file_hints.contains_key(&root.join("0.txt")));
        assert!(state.initial_hint_overflow);
        let path = root.join("0.txt");
        let old = state.initial_file_hints[&path];
        state.note_initial_hint(&root, &path);
        let newer = state.initial_file_hints[&path];
        assert!(newer > old);
        state.claim_initial_hint(&path, old);
        assert_eq!(state.initial_file_hints.get(&path), Some(&newer));
        state.claim_initial_hint(&path, newer);
        assert!(!state.initial_file_hints.contains_key(&path));
        state.note_initial_hint(&root, &root.join("later.txt"));
        assert!(
            state
                .initial_file_hints
                .contains_key(&root.join("later.txt"))
        );
        assert_eq!(state.pending, BTreeSet::from([root.clone()]));
    }

    #[test]
    fn slow_managed_walk_publishes_partial_files_before_completion() {
        use super::*;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        for number in 0..20 {
            std::fs::write(root.join(format!("{number}.txt")), b"data").unwrap();
        }
        let database = temp.path().join("index.sqlite");
        let index = Index::open(&database).unwrap();
        let handle = RefreshHandle::new(vec![root]).unwrap();
        let root = handle.roots()[0].clone();
        let settings = Settings {
            roots: vec![root.clone()],
            ntfs_mft: false,
            resumable_initial_walk: true,
            index_file: Some(database),
            observations_per_second: NonZeroU32::new(20).unwrap(),
            ..Settings::default()
        };
        let (sender, receiver) = mpsc::channel();
        let (resume, continue_scan) = mpsc::sync_channel(1);
        let continue_scan = Mutex::new(continue_scan);
        let paused = AtomicBool::new(false);
        let runtime = Runtime::start_revisions_with_preview(
            index.clone(),
            settings,
            handle.clone(),
            |_| Ok(()),
            move |progress| {
                if progress.active && progress.observed >= 8 && !paused.swap(true, Ordering::AcqRel)
                {
                    let _ = sender.send(progress.loading);
                    let _ = continue_scan
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(10));
                }
            },
            |_| {},
        )
        .unwrap();
        let loading = receiver
            .recv_timeout(Duration::from_secs(10))
            .unwrap()
            .unwrap();
        assert_eq!(loading.kind, crate::loading::LoadingKind::Files);
        assert!(
            loading.completed > 0
                && loading
                    .total
                    .is_some_and(|total| total >= loading.completed)
        );
        let read = index.read().unwrap();
        let visible = (0..20)
            .filter(|number| {
                read.by_path(&root, &root.join(format!("{number}.txt")))
                    .unwrap()
                    .is_some()
            })
            .count();
        assert!(
            visible > 0 && visible < 20,
            "visible files during scan: {visible}"
        );
        drop(read);
        resume.send(()).unwrap();
        drop(runtime);
    }

    #[test]
    fn managed_walk_updates_an_already_seen_file_before_initial_scan_finishes() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        for number in 0..60 {
            std::fs::write(root.join(format!("{number:03}.txt")), b"old").unwrap();
        }
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let handle = RefreshHandle::new(vec![root]).unwrap();
        let root = handle.roots()[0].clone();
        let (paused_tx, paused_rx) = mpsc::channel();
        let (resume_tx, resume_rx) = mpsc::sync_channel(1);
        let resume_rx = Mutex::new(resume_rx);
        let paused = AtomicBool::new(false);
        let done = Arc::new(AtomicBool::new(false));
        let progress_done = done.clone();
        let runtime = Runtime::start_revisions_with_preview(
            index.clone(),
            Settings {
                roots: vec![root.clone()],
                ntfs_mft: false,
                resumable_initial_walk: true,
                observations_per_second: NonZeroU32::new(20).unwrap(),
                ..Settings::default()
            },
            handle.clone(),
            |_| Ok(()),
            move |progress| {
                if progress.active && progress.observed >= 8 && !paused.swap(true, Ordering::AcqRel)
                {
                    let _ = paused_tx.send(());
                    let _ = resume_rx
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(8));
                }
                if !progress.active {
                    progress_done.store(true, Ordering::Release);
                }
            },
            |_| {},
        )
        .unwrap();
        paused_rx.recv_timeout(Duration::from_secs(8)).unwrap();
        let read = index.read().unwrap();
        let target = (0..60)
            .map(|number| root.join(format!("{number:03}.txt")))
            .find(|path| {
                read.by_path(&root, path)
                    .unwrap()
                    .is_some_and(|entry| entry.links == Some(1) && entry.entry.object.is_some())
            })
            .expect("initial scan did not commit a file");
        drop(read);
        std::fs::write(&target, b"a much longer updated file").unwrap();
        let deadline = Instant::now() + Duration::from_secs(4);
        loop {
            if handle
                .0
                .roots
                .lock()
                .unwrap()
                .get(&root)
                .unwrap()
                .initial_file_hints
                .contains_key(&target)
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "watcher did not report the changed file"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        resume_tx.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(4);
        loop {
            let entry = index
                .read()
                .unwrap()
                .by_path(&root, &target)
                .unwrap()
                .unwrap();
            if entry.entry.observed_bytes.apparent == crate::snapshot::Bytes::Known(26) {
                break;
            }
            assert!(
                !done.load(Ordering::Acquire),
                "initial scan finished before the file was updated"
            );
            assert!(
                Instant::now() < deadline,
                "changed file remained stale during the initial scan"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!done.load(Ordering::Acquire));
        let deadline = Instant::now() + Duration::from_secs(8);
        while !done.load(Ordering::Acquire) {
            assert!(Instant::now() < deadline, "initial scan did not finish");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(
            index
                .read()
                .unwrap()
                .by_path(&root, &target)
                .unwrap()
                .unwrap()
                .entry
                .observed_bytes
                .apparent,
            crate::snapshot::Bytes::Known(26),
            "an older traversal observation overwrote the live change"
        );
        drop(runtime);
    }

    #[test]
    fn unavailable_managed_walk_root_retains_stale_entries() {
        use super::*;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("retained.txt"), b"data").unwrap();
        let handle = RefreshHandle::new(vec![root.clone()]).unwrap();
        let root = handle.roots()[0].clone();
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let update = index
            .scan_with_method(&root, false, |_| ControlFlow::Continue(()))
            .unwrap();
        index.commit_revision(&[update]).unwrap();
        std::fs::rename(&root, temp.path().join("moved")).unwrap();
        let settings = Settings {
            roots: vec![root.clone()],
            ntfs_mft: false,
            resumable_initial_walk: true,
            ..Settings::default()
        };
        let (sender, receiver) = mpsc::channel();
        let runtime = Runtime::start_revisions_with_preview(
            index.clone(),
            settings,
            handle,
            |_| Ok(()),
            move |progress| {
                if !progress.active {
                    let _ = sender.send(progress);
                }
            },
            |_| {},
        )
        .unwrap();
        let progress = receiver.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(progress.error.is_some());
        let read = index.read().unwrap();
        assert!(
            read.by_path(&root, &root.join("retained.txt"))
                .unwrap()
                .unwrap()
                .entry
                .stale
        );
        drop(read);
        drop(runtime);
    }

    #[test]
    fn forced_refresh_waits_for_managed_startup_and_emits_its_own_preview() {
        use super::*;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        for number in 0..15 {
            std::fs::write(root.join(format!("{number}.txt")), b"data").unwrap();
        }
        let database = temp.path().join("index.sqlite");
        let index = Index::open(&database).unwrap();
        let handle = RefreshHandle::new(vec![root]).unwrap();
        let root = handle.roots()[0].clone();
        let settings = Settings {
            roots: vec![root.clone()],
            ntfs_mft: false,
            resumable_initial_walk: true,
            index_file: Some(database),
            observations_per_second: NonZeroU32::new(100).unwrap(),
            ..Settings::default()
        };
        let (progress_tx, progress_rx) = mpsc::channel();
        let (preview_tx, preview_rx) = mpsc::channel();
        let runtime = Runtime::start_revisions_with_preview(
            index,
            settings,
            handle.clone(),
            |_| Ok(()),
            move |progress| {
                if progress.active && progress.observed > 0 {
                    let _ = progress_tx.send(());
                }
            },
            move |preview| {
                let _ = preview_tx.send(preview);
            },
        )
        .unwrap();
        progress_rx.recv_timeout(Duration::from_secs(30)).unwrap();
        std::fs::remove_file(root.join("0.txt")).unwrap();
        std::fs::write(root.join("fresh.txt"), b"fresh").unwrap();
        let (completion, mut result) = tokio::sync::oneshot::channel();
        let generation = handle.force_refresh(&root, completion).unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match result.try_recv() {
                Ok(result) => {
                    assert!(result.is_ok(), "{result:?}");
                    break;
                }
                Err(tokio::sync::oneshot::error::TryRecvError::Empty)
                    if Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(10))
                }
                Err(error) => panic!("forced refresh did not finish: {error}"),
            }
        }
        let events: Vec<_> = preview_rx.try_iter().collect();
        assert!(
            events.iter().any(
                |event| matches!(event, Preview::Paged(page) if page.generation == generation)
            )
        );
        for event in &events {
            if let Preview::Paged(page) = event
                && page.generation == generation
            {
                let page = page.directory(None, None, None, 50).unwrap().unwrap();
                assert!(
                    !page
                        .children
                        .iter()
                        .any(|entry| entry.entry.path == root.join("0.txt"))
                );
            }
        }
        drop(runtime);
    }

    #[test]
    fn forced_refresh_retries_a_lock_after_preview_without_committing_failed_attempt() {
        use super::*;
        use std::ops::ControlFlow;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("old.txt"), b"old").unwrap();
        let handle = RefreshHandle::new_on_demand(vec![root]).unwrap();
        let root = handle.roots()[0].clone();
        let database = temp.path().join("index.sqlite");
        let index = Index::open(&database).unwrap();
        let scan = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        index.commit_revision(&[scan]).unwrap();
        let baseline = index.read().unwrap().watermark();
        std::fs::write(root.join("new.txt"), b"new").unwrap();
        let (preview_tx, preview_rx) = mpsc::channel();
        let runtime = Runtime::start_revisions_with_preview(
            index.clone(),
            Settings {
                roots: vec![root.clone()],
                ntfs_mft: false,
                resumable_initial_walk: false,
                index_file: Some(database),
                reconcile_interval: Duration::from_secs(3600),
                observations_per_second: NonZeroU32::new(100_000).unwrap(),
                ..Settings::default()
            },
            handle.clone(),
            |_| Ok(()),
            |_| {},
            move |event| {
                let _ = preview_tx.send(event);
            },
        )
        .unwrap();
        handle.0.test_forced_scan_locks.store(1, Ordering::Release);
        let (completion, mut result) = tokio::sync::oneshot::channel();
        let generation = handle.force_refresh(&root, completion).unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match result.try_recv() {
                Ok(result) => {
                    assert!(result.is_ok(), "{result:?}");
                    break;
                }
                Err(tokio::sync::oneshot::error::TryRecvError::Empty)
                    if Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("forced refresh did not finish: {error}"),
            }
        }
        assert_eq!(handle.0.test_forced_scan_locks.load(Ordering::Acquire), 0);
        let read = index.read().unwrap();
        assert_eq!(
            read.watermark().0,
            baseline.0 + 1,
            "failed attempt was committed"
        );
        assert!(
            read.by_path(&root, &root.join("new.txt"))
                .unwrap()
                .is_some()
        );
        drop(read);
        let mut published = false;
        let mut terminal = false;
        for event in preview_rx.try_iter() {
            match event {
                Preview::Paged(page) if page.generation == generation => {
                    assert!(!terminal, "terminal generation was republished");
                    published = true;
                }
                Preview::Snapshot {
                    generation: current,
                    ..
                } if current == generation => {
                    assert!(!terminal, "terminal generation was republished");
                    published = true;
                }
                Preview::Clear {
                    generation: current,
                }
                | Preview::Failed {
                    generation: current,
                    ..
                } if current == generation => {
                    terminal = true;
                }
                _ => {}
            }
        }
        assert!(
            published && terminal,
            "first generation was not published and cleared"
        );
        drop(runtime);
    }

    #[test]
    fn managed_walk_resumes_after_interruption() {
        use super::*;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        for number in 0..20 {
            std::fs::write(root.join(format!("{number}.txt")), b"data").unwrap();
        }
        let database = temp.path().join("index.sqlite");
        let index = Index::open(&database).unwrap();
        let handle = RefreshHandle::new(vec![root]).unwrap();
        let root = handle.roots()[0].clone();
        let settings = Settings {
            roots: vec![root.clone()],
            ntfs_mft: false,
            resumable_initial_walk: true,
            index_file: Some(database),
            observations_per_second: NonZeroU32::new(20).unwrap(),
            ..Settings::default()
        };
        let (sender, receiver) = mpsc::channel();
        let runtime = Runtime::start_revisions_with_preview(
            index.clone(),
            settings.clone(),
            handle,
            |_| Ok(()),
            move |progress| {
                if progress.active && progress.observed > 0 {
                    let _ = sender.send(());
                }
            },
            |_| {},
        )
        .unwrap();
        receiver.recv_timeout(Duration::from_secs(10)).unwrap();
        drop(runtime);
        let checkpoint = index
            .initial_scan(&root, inspect_root(&root).unwrap())
            .unwrap();
        assert!(!checkpoint.is_complete().unwrap());
        assert!(checkpoint.has_pending().unwrap());
        drop(checkpoint);

        let handle = RefreshHandle::new(vec![root.clone()]).unwrap();
        let (sender, receiver) = mpsc::channel();
        let (preview_sender, preview_receiver) = mpsc::channel();
        let resumed = Runtime::start_revisions_with_preview(
            index.clone(),
            Settings {
                observations_per_second: NonZeroU32::new(30).unwrap(),
                ..settings
            },
            handle.clone(),
            |_| Ok(()),
            move |progress| {
                if !progress.active {
                    let _ = sender.send(progress);
                }
            },
            move |event| {
                if let Preview::Paged(page) = event {
                    let entries = page
                        .directory(None, None, None, 50)
                        .unwrap()
                        .unwrap()
                        .children
                        .len();
                    let _ = preview_sender.send((
                        page.epoch,
                        page.files_sized,
                        page.files_found,
                        entries,
                    ));
                }
            },
        )
        .unwrap();
        let progress = receiver.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(progress.error.is_none(), "{:?}", progress.error);
        let previews: Vec<_> = preview_receiver.try_iter().collect();
        assert!(
            previews.windows(2).any(|pair| {
                pair[0].2 > 0
                    && pair[1].0 != pair[0].0
                    && pair[1].1 == 0
                    && pair[1].2 == 0
                    && pair[1].3 > 0
            }),
            "catch-up did not reset preview progress while preserving entries: {previews:?}"
        );
        {
            let states = handle.0.roots.lock().unwrap();
            let state = states.get(&root).unwrap();
            assert!(!state.managed_initial_pending);
            assert!(state.managed_change_gate.is_some());
        }
        let read = index.read().unwrap();
        for number in 0..20 {
            assert!(
                read.by_path(&root, &root.join(format!("{number}.txt")))
                    .unwrap()
                    .is_some()
            );
        }
        drop(read);
        drop(resumed);
        let checkpoint = index
            .initial_scan(&root, inspect_root(&root).unwrap())
            .unwrap();
        assert!(checkpoint.is_complete().unwrap());
    }

    #[test]
    fn managed_walk_commits_incrementally_without_indexing_its_checkpoint_directory() {
        use super::*;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("file.txt"), b"hello").unwrap();
        let database = root.join("index.sqlite");
        let index = Index::open(&database).unwrap();
        let handle = RefreshHandle::new(vec![root]).unwrap();
        let root = handle.roots()[0].clone();
        let settings = Settings {
            roots: vec![root.clone()],
            ntfs_mft: false,
            resumable_initial_walk: true,
            index_file: Some(database.clone()),
            observations_per_second: NonZeroU32::new(100_000).unwrap(),
            ..Settings::default()
        };
        let (sender, receiver) = mpsc::channel();
        let runtime = Runtime::start_revisions_with_preview(
            index.clone(),
            settings,
            handle,
            |_| Ok(()),
            move |progress| {
                if !progress.active {
                    let _ = sender.send(progress);
                }
            },
            |_| {},
        )
        .unwrap();
        let progress = receiver.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(progress.error.is_none(), "{:?}", progress.error);
        let read = index.read().unwrap();
        assert!(
            read.by_path(&root, &root.join("file.txt"))
                .unwrap()
                .is_some()
        );
        let checkpoint = crate::index::initial_scan::lease_directory(&database).unwrap();
        assert!(checkpoint.exists());
        assert!(read.by_path(&root, &checkpoint).unwrap().is_none());
        drop(read);
        drop(runtime);
        let scan = index
            .initial_scan(&root, inspect_root(&root).unwrap())
            .unwrap();
        assert!(scan.is_complete().unwrap());
    }

    #[test]
    fn fresh_managed_empty_root_publishes_preview() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("empty");
        std::fs::create_dir(&root).unwrap();
        let handle = RefreshHandle::new(vec![root]).unwrap();
        let root = handle.roots()[0].clone();
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let (sender, receiver) = mpsc::channel();
        let expected_root = root.clone();
        let runtime = Runtime::start_revisions_with_preview(
            index,
            Settings {
                roots: vec![root],
                ntfs_mft: false,
                resumable_initial_walk: true,
                observations_per_second: NonZeroU32::new(100_000).unwrap(),
                ..Settings::default()
            },
            handle,
            |_| Ok(()),
            |_| {},
            move |event| {
                if let Preview::Paged(page) = event {
                    let page = page.directory(None, None, None, 10).unwrap().unwrap();
                    let _ = sender.send((page.directory.entry.path, page.children.len()));
                }
            },
        )
        .unwrap();
        let (path, children) = receiver.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(path, expected_root);
        assert_eq!(children, 0);
        drop(runtime);
    }

    #[test]
    fn fresh_managed_walk_publishes_file_before_its_commit() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("file.txt"), b"hello").unwrap();
        let handle = RefreshHandle::new(vec![root]).unwrap();
        let root = handle.roots()[0].clone();
        let private = crate::index::preview::PreviewIndex::new(root.clone()).unwrap();
        let index = Index::open(private.database().parent().unwrap().join("index.sqlite")).unwrap();
        let settings = Settings {
            roots: vec![root.clone()],
            ntfs_mft: false,
            resumable_initial_walk: true,
            observations_per_second: NonZeroU32::new(20).unwrap(),
            ..Settings::default()
        };
        let (sender, receiver) = mpsc::channel();
        let observed_index = index.clone();
        let observed_root = root.clone();
        let runtime = Runtime::start_revisions_with_preview(
            index,
            settings,
            handle,
            |_| Ok(()),
            |_| {},
            move |event| {
                if let Preview::Paged(page) = event
                    && page.files_sized > 0
                {
                    let provisional = page.directory(None, None, None, 10).unwrap().unwrap();
                    let in_preview = provisional
                        .children
                        .iter()
                        .any(|entry| entry.entry.path == observed_root.join("file.txt"));
                    let committed = observed_index
                        .read()
                        .unwrap()
                        .by_path(&observed_root, &observed_root.join("file.txt"))
                        .unwrap()
                        .is_some();
                    let _ = sender.send((in_preview, committed));
                }
            },
        )
        .unwrap();
        assert_eq!(
            receiver.recv_timeout(Duration::from_secs(10)).unwrap(),
            (true, false)
        );
        drop(runtime);
    }

    #[test]
    fn resumed_managed_walk_previews_existing_and_uncommitted_entries() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("old.txt"), b"old").unwrap();
        let handle = RefreshHandle::new(vec![root]).unwrap();
        let root = handle.roots()[0].clone();
        let private = crate::index::preview::PreviewIndex::new(root.clone()).unwrap();
        let index = Index::open(private.database().parent().unwrap().join("index.sqlite")).unwrap();
        let scan = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        index.commit_revision(&[scan]).unwrap();
        std::fs::write(root.join("new.txt"), b"new").unwrap();
        let settings = Settings {
            roots: vec![root.clone()],
            ntfs_mft: false,
            resumable_initial_walk: true,
            observations_per_second: NonZeroU32::new(1).unwrap(),
            ..Settings::default()
        };
        let (sender, receiver) = mpsc::channel();
        let observed_index = index.clone();
        let observed_root = root.clone();
        let runtime = Runtime::start_revisions_with_preview(
            index,
            settings,
            handle,
            |_| Ok(()),
            |_| {},
            move |event| {
                if let Preview::Paged(page) = event {
                    let view = page.directory(None, None, None, 10).unwrap().unwrap();
                    let old = view
                        .children
                        .iter()
                        .any(|entry| entry.entry.path == observed_root.join("old.txt"));
                    let new = view
                        .children
                        .iter()
                        .any(|entry| entry.entry.path == observed_root.join("new.txt"));
                    if new {
                        let committed = observed_index
                            .read()
                            .unwrap()
                            .by_path(&observed_root, &observed_root.join("new.txt"))
                            .unwrap()
                            .is_some();
                        let _ = sender.send((old, committed));
                    }
                }
            },
        )
        .unwrap();
        assert_eq!(
            receiver.recv_timeout(Duration::from_secs(10)).unwrap(),
            (true, false)
        );
        drop(runtime);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn resumed_managed_preview_reaches_a_websocket_client_before_commit() {
        managed_preview_reaches_a_websocket_client_before_commit(true).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fresh_managed_preview_reaches_a_websocket_client_before_commit() {
        managed_preview_reaches_a_websocket_client_before_commit(false).await;
    }

    async fn managed_preview_reaches_a_websocket_client_before_commit(resumed: bool) {
        use crate::api::{self, StreamEvent};
        struct NoRoots;
        impl api::Refresh for NoRoots {
            fn roots(&self) -> Vec<PathBuf> {
                Vec::new()
            }
            fn request(&self, _: &Path) -> api::RefreshReply {
                api::RefreshReply::Busy
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        if resumed {
            std::fs::write(root.join("old.txt"), b"old").unwrap();
        }
        let handle = RefreshHandle::new(vec![root]).unwrap();
        let root = handle.roots()[0].clone();
        let private = crate::index::preview::PreviewIndex::new(root.clone()).unwrap();
        let index = Index::open(private.database().parent().unwrap().join("index.sqlite")).unwrap();
        if resumed {
            let scan = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
            index.commit_revision(&[scan]).unwrap();
        }
        let base = index.read().unwrap().watermark();
        std::fs::write(root.join("new.txt"), b"new").unwrap();
        let api = api::Api::new(index.clone(), Arc::new(NoRoots)).unwrap();
        let bound = api::ListenerConfig {
            port: 0,
            ..Default::default()
        }
        .bind(api.clone())
        .await
        .unwrap();
        let address = bound.addresses()[0];
        let server = tokio::spawn(bound.serve(std::future::pending()));
        let client = api::Client::new(&format!("http://{address}"), None, None).unwrap();
        let mut stream = client.subscribe_preview(base).await.unwrap();
        assert!(matches!(
            stream.recv().await.unwrap(),
            StreamEvent::Ready { .. }
        ));
        let (release, wait) = mpsc::sync_channel::<()>(1);
        let wait = Mutex::new(wait);
        let blocked = std::sync::atomic::AtomicBool::new(false);
        let preview_api = api.clone();
        let publish_api = api.clone();
        let observed_root = root.clone();
        let runtime = Runtime::start_revisions_with_preview(
            index.clone(),
            Settings {
                roots: vec![root.clone()],
                ntfs_mft: false,
                resumable_initial_walk: true,
                observations_per_second: NonZeroU32::new(1).unwrap(),
                ..Settings::default()
            },
            handle,
            move |revisions| {
                publish_api.publish_revisions(revisions)?;
                Ok(())
            },
            |_| {},
            move |event| {
                let has_new = match &event {
                    Preview::Paged(page) => page
                        .directory(None, None, None, 10)
                        .unwrap()
                        .unwrap()
                        .children
                        .iter()
                        .any(|entry| entry.entry.path == observed_root.join("new.txt")),
                    _ => false,
                };
                preview_api.preview(event);
                if has_new && !blocked.swap(true, Ordering::SeqCst) {
                    let _ = wait.lock().unwrap().recv_timeout(Duration::from_secs(8));
                }
            },
        )
        .unwrap();
        let request = tokio::time::timeout(Duration::from_secs(6), async {
            loop {
                if let StreamEvent::Preview {
                    instance,
                    root: source,
                    generation,
                    paged: Some(page),
                    ..
                } = stream.recv().await.unwrap()
                    && source == root
                    && page.files_sized > 0
                {
                    let request = api::PreviewDirectoryRequest {
                        instance,
                        root: source,
                        generation,
                        epoch: page.epoch,
                        revision: page.revision,
                        directory: None,
                        after: None,
                        before: None,
                        limit: 10,
                    };
                    if let Ok(view) = client.preview_directory(&request).await
                        && view
                            .page
                            .children
                            .iter()
                            .any(|entry| entry.entry.path == root.join("new.txt"))
                    {
                        break (request, view);
                    }
                }
            }
        })
        .await
        .expect("managed preview did not reach the WebSocket client");
        assert_eq!(
            request
                .1
                .page
                .children
                .iter()
                .any(|entry| entry.entry.path == root.join("old.txt")),
            resumed
        );
        assert!(
            index
                .read()
                .unwrap()
                .by_path(&root, &root.join("new.txt"))
                .unwrap()
                .is_none()
        );
        release.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(6), async {
            loop {
                if let StreamEvent::Commit { commit } = stream.recv().await.unwrap()
                    && commit.roots.iter().any(|delta| delta.root == root && delta.entries.iter().any(|entry|
                        matches!(entry, crate::index::EntryDelta::Upsert(value) if value.entry.path == root.join("new.txt"))))
                {
                    break;
                }
            }
        }).await.expect("committed file did not reach the WebSocket client");
        tokio::time::timeout(Duration::from_secs(6), async {
            while client.preview_directory(&request.0).await.is_ok() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("completed preview remained readable");
        drop(runtime);
        server.abort();
    }

    #[test]
    fn pacing_stops_even_when_a_permit_is_immediately_available() {
        use super::*;
        let handle = RefreshHandle::new(Vec::new()).unwrap();
        handle.0.stop.store(true, Ordering::Release);
        let pacer = Pacer::new(NonZeroU32::new(10).unwrap());
        assert!(pacer.wait(&handle.0).is_break());
    }

    #[test]
    fn pacing_starts_immediately_without_accumulating_idle_credit() {
        use super::*;
        let pacer = Pacer::new(NonZeroU32::new(10).unwrap());
        let start = Instant::now() + Duration::from_secs(1);
        assert_eq!(pacer.reserve(start), start);
        assert_eq!(pacer.reserve(start), start + Duration::from_millis(100));
        assert_eq!(pacer.reserve(start), start + Duration::from_millis(200));
        let later = start + Duration::from_secs(5);
        assert_eq!(pacer.reserve(later), later);
        assert_eq!(pacer.reserve(later), later + Duration::from_millis(100));
    }

    #[test]
    fn initial_pacer_overrides_share_and_restore_the_observation_budget() {
        let pacer = Pacer::new(NonZeroU32::new(1000).unwrap());
        let start = Instant::now() + Duration::from_secs(1);
        let first = pacer.raise_limit(NonZeroU32::new(2000).unwrap());
        assert_eq!(pacer.reserve(start), start);
        assert_eq!(pacer.reserve(start), start + Duration::from_micros(500));
        let second = pacer.raise_limit(NonZeroU32::new(4000).unwrap());
        assert_eq!(pacer.reserve(start), start + Duration::from_micros(1000));
        drop(second);
        assert_eq!(pacer.reserve(start), start + Duration::from_micros(1250));
        drop(first);
        assert_eq!(pacer.reserve(start), start + Duration::from_micros(1750));
        assert_eq!(pacer.reserve(start), start + Duration::from_micros(2750));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn retirement_is_serialized_with_publication_and_cancels_queued_work() {
        use super::*;
        use crate::api::{self, Gap, StreamEvent};
        struct NoRoots;
        impl api::Refresh for NoRoots {
            fn roots(&self) -> Vec<PathBuf> {
                Vec::new()
            }
            fn request(&self, _: &Path) -> api::RefreshReply {
                api::RefreshReply::Busy
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let first = temp.path().join("first");
        let second = temp.path().join("second");
        std::fs::create_dir(&first).unwrap();
        std::fs::create_dir(&second).unwrap();
        std::fs::write(first.join("old"), b"old").unwrap();
        std::fs::write(second.join("keep"), b"keep").unwrap();
        let first = dunce::canonicalize(first).unwrap();
        let second = dunce::canonicalize(second).unwrap();
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let a = index.scan(&first, |_| ControlFlow::Continue(())).unwrap();
        let b = index.scan(&second, |_| ControlFlow::Continue(())).unwrap();
        index.commit(&[a, b]).unwrap();
        let read = index.read().unwrap();
        let first_revision = read.root_revision(&first).unwrap();
        let second_revision = read.root_revision(&second).unwrap();
        let watermark = read.watermark();
        drop(read);
        let api = api::Api::new(index.clone(), Arc::new(NoRoots)).unwrap();
        let client = api::Client::in_process(api.clone());
        let mut stream = client.subscribe(watermark).await.unwrap();
        assert!(matches!(
            stream.recv().await.unwrap(),
            StreamEvent::Ready { .. }
        ));
        let handle = RefreshHandle::new(Vec::new()).unwrap();
        let (entered, entered_rx) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel();
        let release_rx = Mutex::new(release_rx);
        let runtime = Runtime::start_revisions_with_preview(
            index.clone(),
            Settings::default(),
            handle.clone(),
            move |revisions| {
                entered.send(()).unwrap();
                release_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5))?;
                api.publish_revisions(revisions)?;
                Ok(())
            },
            |_| {},
            |_| {},
        )
        .unwrap();
        let retirement = handle.retire_root(first.clone(), first_revision).unwrap();
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(
            handle.add_root(first.clone()).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        let cancelled = handle.retire_root(second.clone(), second_revision).unwrap();
        drop(cancelled);
        release.send(()).unwrap();
        let reset = tokio::time::timeout(Duration::from_secs(5), retirement)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let event = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let event = stream.recv().await.unwrap();
                if matches!(event, StreamEvent::Resnapshot { .. }) {
                    break event;
                }
            }
        })
        .await
        .unwrap();
        assert!(
            matches!(event, StreamEvent::Resnapshot { watermark, reason: Gap::Missing } if watermark == reset)
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while handle
            .0
            .retirements
            .lock()
            .unwrap()
            .active
            .contains(&second)
        {
            assert!(Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let read = index.read().unwrap();
        assert!(read.by_path(&first, &first.join("old")).unwrap().is_none());
        assert!(
            read.by_path(&second, &second.join("keep"))
                .unwrap()
                .is_some()
        );
        drop(read);
        drop(runtime);
    }

    #[test]
    fn service_internal_paths_are_exact_and_reject_overlapping_roots() {
        use super::*;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let data = root.join("state");
        let logs = root.join("logs");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&logs).unwrap();
        let db = root.join("custom.sqlite");
        let guard = ServiceInternalPaths::register(&data, &logs, &db, std::slice::from_ref(&root))
            .unwrap()
            .unwrap();
        assert!(crate::scan::internal_paths::contains(
            &data.join("index.sqlite")
        ));
        assert!(crate::scan::internal_paths::contains(
            &logs.join("service.log")
        ));
        assert!(crate::scan::internal_paths::contains(
            &root.join("custom.sqlite-wal")
        ));
        assert!(!crate::scan::internal_paths::contains(
            &root.join("custom.sqlite-backup")
        ));
        drop(guard);
        assert!(!crate::scan::internal_paths::contains(
            &data.join("index.sqlite")
        ));
        assert!(
            ServiceInternalPaths::register(&data, &logs, &db, std::slice::from_ref(&data))
                .unwrap()
                .is_none()
        );
        assert!(
            ServiceInternalPaths::register(&data, &logs, &db, &[root.join("missing")])
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn direct_root_handoff_preserves_queued_work_and_requires_an_unstarted_writer() {
        use super::*;
        let temp = tempfile::tempdir().unwrap();
        let first = temp.path().join("first");
        let second = temp.path().join("second");
        std::fs::create_dir(&first).unwrap();
        std::fs::create_dir(&second).unwrap();
        let handle = RefreshHandle::new(vec![first, second]).unwrap();
        let roots = handle.roots();
        let (completion, _receiver) = tokio::sync::oneshot::channel();
        assert!(handle.force_refresh(&roots[0], completion).is_some());
        assert_eq!(
            handle
                .exclude_root_before_start(&roots[0])
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        assert!(handle.exclude_root_before_start(&roots[1]).unwrap());
        assert!(!handle.exclude_root_before_start(&roots[1]).unwrap());
        assert_eq!(handle.roots(), vec![roots[0].clone()]);
        // Remove the queued root only in a separate handle; then verify the
        // real runtime closes the handoff boundary even with no roots.
        let empty = RefreshHandle::new(Vec::new()).unwrap();
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let runtime = Runtime::start(
            index,
            Settings::default(),
            empty.clone(),
            |_| Ok(()),
            |_| {},
        )
        .unwrap();
        assert_eq!(
            empty
                .exclude_root_before_start(&roots[1])
                .unwrap_err()
                .kind(),
            io::ErrorKind::AlreadyExists
        );
        drop(runtime);
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires ZDIRSTAT_NTFS_TEST_MOUNT and raw-device access"]
    fn cancelled_mft_refresh_clears_preview_and_preserves_index() {
        use super::*;
        let mount = PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_MOUNT").unwrap());
        let root = mount.join("sample");
        let handle = RefreshHandle::new(vec![root]).unwrap();
        let root = handle.roots()[0].clone();
        let mut mft_used = false;
        crate::scan::NativeSnapshotProvider
            .scan_with_ntfs(&root, None, |event| {
                mft_used |= matches!(event, ScanEvent::Provider("ntfs-mft"));
                ControlFlow::Continue(())
            })
            .unwrap();
        assert!(mft_used, "fixture did not use the MFT provider");
        let fixture = tempfile::tempdir().unwrap();
        let index = Index::open(fixture.path().join("index.sqlite3")).unwrap();
        let before = index.read().unwrap().watermark();
        let mut status = Progress {
            root: root.clone(),
            path: root.clone(),
            active: true,
            committing: false,
            observed: 0,
            issues: 0,
            last_completed: None,
            error: None,
            issue_examples: None,
            catch_up: false,
            loading: None,
            fallback_reason: None,
            provider: None,
        };
        let mut retries = BTreeSet::new();
        let events = std::sync::Mutex::new(Vec::new());
        let preview = |event: Preview| {
            if matches!(event, Preview::Paged(_)) {
                handle.0.stop.store(true, Ordering::Release);
            }
            events.lock().unwrap().push(event);
        };
        let result = refresh(
            &index,
            &Pacer::new(Settings::default().observations_per_second),
            &handle.0,
            &mut status,
            &mut retries,
            &|_| {},
            &preview,
            false,
            (inspect_root, true, true, Some(43), PREVIEW_ENTRY_LIMIT),
        );
        assert!(result.is_err());
        let events = events.lock().unwrap();
        assert!(
            events
                .iter()
                .any(|event| matches!(event, Preview::Paged(page) if page.generation == 43))
        );
        assert!(matches!(
            events.last(),
            Some(Preview::Clear { generation: 43 })
        ));
        let read = index.read().unwrap();
        assert_eq!(read.watermark(), before);
        assert!(read.snapshot(&root).unwrap().is_none());
    }
    #[test]
    fn initial_walk_starts_with_a_usable_paged_preview() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("file"), b"data").unwrap();
        let handle = RefreshHandle::new(vec![root]).unwrap();
        let root = handle.roots()[0].clone();
        let index = Index::open(fixture.path().join("index.sqlite3")).unwrap();
        let mut status = Progress {
            root: root.clone(),
            path: root.clone(),
            active: true,
            committing: false,
            observed: 0,
            issues: 0,
            last_completed: None,
            error: None,
            issue_examples: None,
            catch_up: false,
            loading: None,
            fallback_reason: None,
            provider: None,
        };
        let events = Mutex::new(Vec::new());
        let preview = |event: Preview| {
            match &event {
                Preview::Paged(page) => {
                    let page = page
                        .directory(None, None, None, 50)
                        .unwrap()
                        .expect("root page must exist");
                    assert_eq!(page.directory.entry.path, root);
                }
                Preview::Snapshot { .. } => panic!("initial scan should use bounded pages"),
                _ => {}
            }
            events.lock().unwrap().push(event);
        };
        refresh(
            &index,
            &Pacer::new(NonZeroU32::new(100_000).unwrap()),
            &handle.0,
            &mut status,
            &mut BTreeSet::new(),
            &|_| {},
            &preview,
            false,
            (inspect_root, false, true, None, 3),
        )
        .unwrap();
        let events = events.lock().unwrap();
        assert!(
            events
                .iter()
                .any(|event| matches!(event, Preview::Paged(_)))
        );
        assert!(matches!(events.last(), Some(Preview::Clear { .. })));
    }

    #[test]
    fn forced_refresh_starts_with_paged_preview_without_old_entries() {
        refresh_starts_with_paged_preview_without_old_entries(Some(42));
    }

    #[test]
    fn ordinary_refresh_starts_with_paged_preview_without_old_entries() {
        refresh_starts_with_paged_preview_without_old_entries(None);
    }

    fn refresh_starts_with_paged_preview_without_old_entries(forced: Option<u64>) {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("old"), b"old").unwrap();
        let handle = RefreshHandle::new(vec![root]).unwrap();
        let root = handle.roots()[0].clone();
        let index = Index::open(fixture.path().join("index.sqlite3")).unwrap();
        let previous = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        index.commit_revision(&[previous]).unwrap();
        std::fs::remove_file(root.join("old")).unwrap();
        for number in 0..8 {
            std::fs::write(root.join(format!("fresh-{number}")), b"new").unwrap();
        }
        let mut status = Progress {
            root: root.clone(),
            path: root.clone(),
            active: true,
            committing: false,
            observed: 0,
            issues: 0,
            last_completed: None,
            error: None,
            issue_examples: None,
            catch_up: false,
            loading: None,
            fallback_reason: None,
            provider: None,
        };
        let events = Mutex::new(Vec::new());
        let preview = |event: Preview| match event {
            Preview::Snapshot { snapshot, .. } => {
                assert!(
                    snapshot
                        .entries()
                        .all(|entry| entry.path != root.join("old"))
                );
                events
                    .lock()
                    .unwrap()
                    .push(("snapshot", snapshot.entries().len()));
            }
            Preview::Paged(page) => {
                let page = page.directory(None, None, None, 50).unwrap().unwrap();
                assert!(
                    page.children
                        .iter()
                        .all(|entry| entry.entry.path != root.join("old"))
                );
                events.lock().unwrap().push(("paged", page.children.len()));
            }
            Preview::Clear { .. } => events.lock().unwrap().push(("clear", 0)),
            Preview::Failed { message, .. } => panic!("preview failed: {message}"),
            Preview::RemotePaged { .. } => panic!("unexpected remote preview"),
        };
        let update = refresh(
            &index,
            &Pacer::new(NonZeroU32::new(100_000).unwrap()),
            &handle.0,
            &mut status,
            &mut BTreeSet::new(),
            &|_| {},
            &preview,
            false,
            (inspect_root, false, true, forced, 3),
        )
        .unwrap();
        let events = events.lock().unwrap();
        assert!(events.iter().any(|(kind, _)| *kind == "paged"));
        assert!(events.iter().all(|(kind, _)| *kind != "snapshot"));
        assert_eq!(events.last(), Some(&("clear", 0)));
        drop(events);
        index.commit_revision(&[update]).unwrap();
        let snapshot = index.read().unwrap().snapshot(&root).unwrap().unwrap();
        assert_eq!(snapshot.entries().len(), 9);
        assert!(
            snapshot
                .entries()
                .all(|entry| entry.path != root.join("old"))
        );
    }

    #[test]
    fn failed_refresh_clears_preview_and_does_not_commit() {
        use super::*;
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("child"), b"data").unwrap();
        let handle = RefreshHandle::new(vec![root]).unwrap();
        let root = handle.roots()[0].clone();
        let index = Index::open(fixture.path().join("index.sqlite3")).unwrap();
        let before = index.read().unwrap().watermark();
        let mut status = Progress {
            root: root.clone(),
            path: root.clone(),
            active: true,
            committing: false,
            observed: 0,
            issues: 0,
            last_completed: None,
            error: None,
            issue_examples: None,
            catch_up: false,
            loading: None,
            fallback_reason: None,
            provider: None,
        };
        let mut retries = BTreeSet::new();
        let events = std::sync::Mutex::new(Vec::new());
        let preview = |event: Preview| {
            if matches!(event, Preview::Paged(_)) {
                handle.0.stop.store(true, Ordering::Release);
            }
            events.lock().unwrap().push(event);
        };
        let result = refresh(
            &index,
            &Pacer::new(Settings::default().observations_per_second),
            &handle.0,
            &mut status,
            &mut retries,
            &|_| {},
            &preview,
            false,
            (inspect_root, false, true, Some(42), PREVIEW_ENTRY_LIMIT),
        );
        assert!(result.is_err());
        let events = events.lock().unwrap();
        assert!(
            events
                .iter()
                .any(|event| matches!(event, Preview::Paged(page) if page.generation == 42))
        );
        assert!(matches!(
            events.last(),
            Some(Preview::Clear { generation: 42 })
        ));
        assert_eq!(index.read().unwrap().watermark(), before);
        assert!(index.read().unwrap().snapshot(&root).unwrap().is_none());
    }

    #[test]
    fn root_revalidation_failure_clears_preview_and_preserves_committed_index() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("previous"), b"data").unwrap();
        let handle = RefreshHandle::new(vec![root]).unwrap();
        let root = handle.roots()[0].clone();
        let index = Index::open(fixture.path().join("index.sqlite3")).unwrap();
        let initial = index
            .prepare_scan_mode(&root, None, 1, false, |_| ControlFlow::Continue(()))
            .unwrap();
        index.commit(&[initial]).unwrap().unwrap();
        let before = index.read().unwrap().watermark();
        std::fs::write(root.join("new"), b"new data").unwrap();
        let (_, _, forced) =
            take_job(&handle.0, None, Instant::now(), ScanClass::Reconcile, None).unwrap();
        assert!(forced.is_none());
        let generation = handle.0.active_preview_generation(&root).unwrap();
        let (completion, _receiver) = tokio::sync::oneshot::channel();
        assert!(handle.force_refresh(&root, completion).unwrap() > generation);
        let mut status = Progress {
            root: root.clone(),
            path: root.clone(),
            active: true,
            committing: false,
            observed: 0,
            issues: 0,
            last_completed: None,
            error: None,
            issue_examples: None,
            catch_up: false,
            loading: None,
            fallback_reason: None,
            provider: None,
        };
        let mut retries = BTreeSet::new();
        let events = std::sync::Mutex::new(Vec::new());
        let inspections = std::sync::atomic::AtomicUsize::new(0);
        let result = refresh(
            &index,
            &Pacer::new(Settings::default().observations_per_second),
            &handle.0,
            &mut status,
            &mut retries,
            &|_| {},
            &|event| events.lock().unwrap().push(event),
            false,
            (
                |path| {
                    if inspections.fetch_add(1, Ordering::Relaxed) == 0 {
                        inspect_root(path)
                    } else {
                        Err(io::Error::other("injected root change after scan"))
                    }
                },
                false,
                true,
                None,
                PREVIEW_ENTRY_LIMIT,
            ),
        );
        assert!(result.is_err());
        assert_eq!(inspections.load(Ordering::Relaxed), 2);
        let events = events.lock().unwrap();
        assert!(
            events.iter().any(
                |event| matches!(event, Preview::Paged(page) if page.generation == generation)
            )
        );
        assert!(matches!(
            events.last(),
            Some(Preview::Clear { generation: actual }) if *actual == generation
        ));
        let read = index.read().unwrap();
        assert_eq!(read.watermark(), before);
        assert!(
            read.by_path(&root, &root.join("previous"))
                .unwrap()
                .is_some()
        );
        assert!(read.by_path(&root, &root.join("new")).unwrap().is_none());
    }

    #[test]
    fn unfenced_ntfs_issue_does_not_schedule_repeated_scans() {
        let mut issue = crate::snapshot::ScanIssue {
            path: std::path::PathBuf::from("root"),
            kind: std::io::ErrorKind::Unsupported,
            message: crate::scan::UNFENCED_NTFS_ISSUE.into(),
        };
        assert!(!super::retryable_scan_issue(&issue));
        issue.message = "another unsupported condition".into();
        assert!(super::retryable_scan_issue(&issue));
        issue.kind = std::io::ErrorKind::PermissionDenied;
        issue.message = crate::scan::UNFENCED_NTFS_ISSUE.into();
        assert!(super::retryable_scan_issue(&issue));
    }

    use super::*;

    #[test]
    fn ignores_only_index_files_and_state_directory() {
        let state = Path::new("/state");
        let db = Path::new("/tree/my.sqlite3");
        for path in [
            "/state/log",
            "/tree/my.sqlite3",
            "/tree/my.sqlite3-wal",
            "/tree/my.sqlite3-shm",
            "/tree/my.sqlite3-journal",
        ] {
            assert!(
                is_internal_path(Path::new(path), Some(state), Some(db)),
                "{path}"
            );
        }
        for path in ["/tree/other", "/tree/my.sqlite3-backup", "/stateful/file"] {
            assert!(
                !is_internal_path(Path::new(path), Some(state), Some(db)),
                "{path}"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn internal_filter_accepts_equivalent_verbatim_windows_paths() {
        let state = Path::new(r"C:\state");
        let db = Path::new(r"C:\other\index.sqlite3");
        assert!(is_internal_path(
            Path::new(r"\\?\C:\state\log"),
            Some(state),
            Some(db)
        ));
        assert!(is_internal_path(
            Path::new(r"\\?\C:\other\index.sqlite3-wal"),
            Some(state),
            Some(db)
        ));
        assert!(!is_internal_path(
            Path::new(r"\\?\C:\other\index.sqlite3-backup"),
            Some(state),
            Some(db)
        ));
    }

    #[cfg(windows)]
    #[test]
    fn external_hard_link_changes_target_only_verified_indexed_aliases() {
        use std::ops::ControlFlow;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let inside = root.join("inside");
        let outside = dunce::canonicalize(temp.path()).unwrap().join("outside");
        std::fs::write(&outside, b"data").unwrap();
        std::fs::hard_link(&outside, &inside).unwrap();
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let scan = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        index.commit(&[scan]).unwrap().unwrap();
        let read = index.read().unwrap();
        let object = read
            .by_path(&root, &inside)
            .unwrap()
            .unwrap()
            .entry
            .object
            .unwrap();
        let mut watch = RootWatch::new(root.clone());
        let event = Event::new(EventKind::Modify(ModifyKind::Name(
            notify::event::RenameMode::Any,
        )))
        .add_path(root.clone())
        .add_path(outside.clone())
        .set_info(&format!(
            "zdirstat-usn-object-v1:{:x}:{:x}:2",
            object.volume, object.file
        ));
        assert_eq!(
            watch.verified_external_aliases(&event, &read, object, 2),
            Some(vec![inside.clone()])
        );
        let handle = RefreshHandle::new(vec![root.clone()]).unwrap();
        watch.record(event.clone(), &handle.0, Some(&read));
        {
            let mut states = handle.0.roots.lock().unwrap();
            let state = states.get_mut(&root).unwrap();
            assert_eq!(state.pending, BTreeSet::from([inside.clone()]));
            state.pending.clear();
        }
        std::fs::write(&outside, b"changed through outside link").unwrap();
        let mut status = Progress {
            root: root.clone(),
            path: inside.clone(),
            active: true,
            committing: false,
            observed: 0,
            issues: 0,
            last_completed: None,
            error: None,
            issue_examples: None,
            catch_up: false,
            loading: None,
            fallback_reason: None,
            provider: None,
        };
        let pacer = Pacer::new(NonZeroU32::new(100_000).unwrap());
        let update = refresh_file_change(&read, &mut status, &pacer, &handle.0)
            .unwrap()
            .unwrap();
        assert_eq!(status.observed, 1);
        index.commit(&[update]).unwrap().unwrap();
        let updated = index
            .read()
            .unwrap()
            .by_path(&root, &inside)
            .unwrap()
            .unwrap();
        assert_eq!(
            updated.entry.observed_bytes.apparent,
            crate::snapshot::Bytes::Known(28)
        );
        assert!(
            watch
                .verified_external_aliases(&event, &read, object, 3)
                .is_none()
        );
        let extra = root.join("not-yet-indexed");
        std::fs::hard_link(&outside, &extra).unwrap();
        assert!(
            watch
                .verified_external_aliases(&event, &read, object, 3)
                .is_none()
        );
        let scan = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        index.commit(&[scan]).unwrap().unwrap();
        let current = index.read().unwrap();
        let event_three = Event::new(EventKind::Modify(ModifyKind::Name(
            notify::event::RenameMode::Any,
        )))
        .add_path(root.clone())
        .add_path(outside.clone())
        .set_info(&format!(
            "zdirstat-usn-object-v1:{:x}:{:x}:3",
            object.volume, object.file
        ));
        watch.record(event_three, &handle.0, Some(&current));
        {
            let mut states = handle.0.roots.lock().unwrap();
            let state = states.get_mut(&root).unwrap();
            assert_eq!(
                state.pending,
                BTreeSet::from([inside.clone(), extra.clone()])
            );
            state.pending.clear();
        }
        drop(current);
        std::fs::remove_file(extra).unwrap();
        std::fs::remove_file(&inside).unwrap();
        std::fs::write(&inside, b"replacement").unwrap();
        assert!(
            watch
                .verified_external_aliases(&event, &read, object, 2)
                .is_none()
        );
        watch.record(event, &handle.0, Some(&read));
        assert_eq!(
            handle.0.roots.lock().unwrap().get(&root).unwrap().pending,
            BTreeSet::from([root.clone()])
        );
        std::fs::remove_file(&inside).unwrap();
        std::fs::hard_link(&outside, &inside).unwrap();
        let event = Event::new(EventKind::Modify(ModifyKind::Name(
            notify::event::RenameMode::Any,
        )))
        .add_path(root.clone())
        .add_path(outside.clone());
        assert!(
            watch
                .verified_external_aliases(&event, &read, object, 2)
                .is_some()
        );
        std::fs::rename(&root, temp.path().join("old-root")).unwrap();
        std::fs::create_dir(&root).unwrap();
        assert!(
            watch
                .verified_external_aliases(&event, &read, object, 2)
                .is_none()
        );
    }

    #[test]
    fn forced_refresh_reserves_a_generation_and_waits_for_active_work() {
        let temp = tempfile::tempdir().unwrap();
        let handle = RefreshHandle::new(vec![temp.path().to_owned()]).unwrap();
        let root = handle.roots().remove(0);
        let (first, _first_receiver) = tokio::sync::oneshot::channel();
        let first_generation = handle.force_refresh(&root, first).unwrap();
        let (busy, _busy_receiver) = tokio::sync::oneshot::channel();
        assert!(handle.force_refresh(&root, busy).is_none());
        let (job, _, generation) =
            take_job(&handle.0, None, Instant::now(), ScanClass::Reconcile, None).unwrap();
        assert_eq!(job.path, root);
        assert_eq!(generation, Some(first_generation));
        let (second, _second_receiver) = tokio::sync::oneshot::channel();
        let second_generation = handle.force_refresh(&root, second).unwrap();
        assert_ne!(first_generation, second_generation);
        assert!(take_job(&handle.0, None, Instant::now(), ScanClass::Reconcile, None).is_none());
        let mut roots = handle.0.roots.lock().unwrap();
        let state = roots.get_mut(&root).unwrap();
        state.active = false;
        state.active_reconcile.take();
        drop(roots);
        let (job, _, generation) =
            take_job(&handle.0, None, Instant::now(), ScanClass::Reconcile, None).unwrap();
        assert_eq!(job.path, root);
        assert_eq!(generation, Some(second_generation));
    }

    #[test]
    fn automatic_job_remains_distinct_from_queued_forced_refresh() {
        let temp = tempfile::tempdir().unwrap();
        let handle = RefreshHandle::new(vec![temp.path().to_owned()]).unwrap();
        let root = handle.roots().remove(0);
        let (_, _, automatic) =
            take_job(&handle.0, None, Instant::now(), ScanClass::Reconcile, None).unwrap();
        let automatic_generation = handle.0.active_preview_generation(&root).unwrap();
        let (completion, _receiver) = tokio::sync::oneshot::channel();
        let forced = handle.force_refresh(&root, completion).unwrap();
        assert_eq!(automatic, None, "automatic jobs must remain resumable");
        assert!(automatic_generation < forced);
        assert!(take_job(&handle.0, None, Instant::now(), ScanClass::Reconcile, None).is_none());
        handle
            .0
            .roots
            .lock()
            .unwrap()
            .get_mut(&root)
            .unwrap()
            .active = false;
        assert!(handle.0.active_preview_generation(&root).is_none());
        let (_, _, selected) =
            take_job(&handle.0, None, Instant::now(), ScanClass::Reconcile, None).unwrap();
        assert_eq!(selected, Some(forced));
        assert_eq!(handle.0.active_preview_generation(&root), Some(forced));
    }

    #[test]
    fn queued_forced_refresh_precedes_unstarted_on_demand_generation() {
        let temp = tempfile::tempdir().unwrap();
        let child = temp.path().join("child");
        std::fs::create_dir(&child).unwrap();
        let handle = RefreshHandle::new_on_demand(vec![temp.path().to_owned()]).unwrap();
        let watches = [RootWatch::new(handle.roots().remove(0))];
        let child = dunce::canonicalize(child).unwrap();
        assert_eq!(handle.request_refresh(&child), RefreshRequest::Queued);
        handle
            .0
            .roots
            .lock()
            .unwrap()
            .get_mut(&child)
            .unwrap()
            .seed_chain
            .push((Revision(1), Revision(2)));
        let (completion, _receiver) = tokio::sync::oneshot::channel();
        let forced = handle.force_refresh(&child, completion).unwrap();
        let now = Instant::now();
        assert!(take_job(&handle.0, None, now, ScanClass::Demand, Some(&watches)).is_none());
        assert!(take_job(&handle.0, None, now, ScanClass::Changed, Some(&watches)).is_none());
        let (job, _, selected) =
            take_job(&handle.0, None, now, ScanClass::Reconcile, Some(&watches)).unwrap();
        assert_eq!(job.root, child);
        assert_eq!(selected, Some(forced));
        assert_eq!(handle.0.active_preview_generation(&child), Some(forced));
        assert!(handle.0.roots.lock().unwrap()[&child].seed_chain.is_empty());
    }

    #[test]
    fn explicit_reconciliation_exports_queue_depth_and_requested_class() {
        use opentelemetry_proto::tonic::{
            collector::metrics::v1::ExportMetricsServiceRequest,
            common::v1::any_value::Value,
            metrics::v1::{metric, number_data_point},
        };
        use prost::Message;
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;

        const CHILD: &str = "ZDIRSTAT_TEST_RECONCILE_METRICS_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let runtime = telemetry::initialize(
                telemetry::Mode::Daemon,
                &crate::util::env::Environment::capture(),
            );
            assert!(runtime.is_some());
            let fixture = tempfile::tempdir().unwrap();
            let handle = RefreshHandle::new(vec![fixture.path().canonicalize().unwrap()]).unwrap();
            let root = handle.roots().remove(0);
            let now = Instant::now();
            handle
                .0
                .roots
                .lock()
                .unwrap()
                .get_mut(&root)
                .unwrap()
                .reconcile_at = now + Duration::from_secs(3600);
            let (completion, _receiver) = tokio::sync::oneshot::channel();
            assert!(handle.reconcile_after_mutation(&root, completion));
            sample_state(&handle.0, now);
            assert!(take_job(&handle.0, None, now, ScanClass::Reconcile, None).is_some());
            telemetry::shutdown(runtime);
            return;
        }

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let worker = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            let stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(
                            Instant::now() < deadline,
                            "timed out waiting for OTLP export"
                        );
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("OTLP collector accept failed: {error}"),
                }
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert!(line.starts_with("POST /v1/metrics "));
            let mut length = None;
            loop {
                line.clear();
                assert_ne!(
                    reader.read_line(&mut line).unwrap(),
                    0,
                    "incomplete OTLP headers"
                );
                if line == "\r\n" {
                    break;
                }
                if let Some((name, value)) = line.split_once(':')
                    && name.eq_ignore_ascii_case("content-length")
                {
                    length = Some(value.trim().parse::<usize>().unwrap());
                }
            }
            let mut body = vec![0; length.unwrap()];
            reader.read_exact(&mut body).unwrap();
            reader
                .get_mut()
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .unwrap();
            ExportMetricsServiceRequest::decode(&body[..]).unwrap()
        });
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        for (name, _) in std::env::vars_os() {
            if name
                .to_string_lossy()
                .to_ascii_uppercase()
                .starts_with("OTEL_")
            {
                command.env_remove(name);
            }
        }
        let output = command
            .args([
                "--exact",
                "daemon::tests::explicit_reconciliation_exports_queue_depth_and_requested_class",
            ])
            .env(CHILD, "1")
            .env("OTEL_EXPORTER_OTLP_ENDPOINT", format!("http://{address}"))
            .env("OTEL_TRACES_EXPORTER", "none")
            .env("OTEL_LOGS_EXPORTER", "none")
            .env("NO_PROXY", "*")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let metrics = worker
            .join()
            .unwrap()
            .resource_metrics
            .into_iter()
            .flat_map(|batch| batch.scope_metrics)
            .flat_map(|scope| scope.metrics)
            .collect::<Vec<_>>();
        let has_attribute = |attributes: &[opentelemetry_proto::tonic::common::v1::KeyValue],
                             name: &str,
                             expected: &str| {
            attributes.iter().any(|item| item.key == name
                && matches!(item.value.as_ref().and_then(|value| value.value.as_ref()), Some(Value::StringValue(value)) if value == expected))
        };
        assert!(metrics.iter().any(|metric| metric.name == "zdirstat.daemon.queue.depth"
            && matches!(&metric.data, Some(metric::Data::Gauge(gauge)) if gauge.data_points.iter().any(|point|
                has_attribute(&point.attributes, "queue.kind", "reconcile")
                    && point.value == Some(number_data_point::Value::AsInt(1))))));
        assert!(metrics.iter().any(|metric| metric.name == "zdirstat.daemon.jobs"
            && matches!(&metric.data, Some(metric::Data::Sum(sum)) if sum.data_points.iter().any(|point|
                has_attribute(&point.attributes, "refresh.runtime", "daemon")
                    && has_attribute(&point.attributes, "refresh.class", "requested")
                    && point.value == Some(number_data_point::Value::AsInt(1))))));
    }

    #[test]
    fn explicit_reconciliation_is_counted_before_the_periodic_deadline() {
        let fixture = tempfile::tempdir().unwrap();
        let handle = RefreshHandle::new(vec![fixture.path().canonicalize().unwrap()]).unwrap();
        let root = handle.roots().remove(0);
        let now = Instant::now();
        {
            let mut states = handle.0.roots.lock().unwrap();
            let state = states.get_mut(&root).unwrap();
            state.reconcile_at = now + Duration::from_secs(3600);
            assert!(!reconcile_ready(state, now));
        }
        let (completion, _receiver) = tokio::sync::oneshot::channel();
        assert!(handle.reconcile_after_mutation(&root, completion));
        let states = handle.0.roots.lock().unwrap();
        assert!(reconcile_ready(states.get(&root).unwrap(), now));
    }

    #[test]
    fn requested_reconciliation_has_its_own_metric_class() {
        assert_eq!(reconcile_class(true), "requested");
        assert_eq!(reconcile_class(false), "reconcile");
    }

    #[test]
    fn file_create_and_delete_update_the_index_without_scanning_siblings() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let handle = RefreshHandle::new(vec![root]).unwrap();
        let root = handle.roots()[0].clone();
        let index = Index::open(fixture.path().join("index.sqlite3")).unwrap();
        index
            .commit(&[index.scan(&root, |_| ControlFlow::Continue(())).unwrap()])
            .unwrap();
        let file = root.join("new.txt");
        std::fs::write(&file, b"hello").unwrap();
        let mut status = Progress {
            root: root.clone(),
            path: file.clone(),
            active: true,
            committing: false,
            observed: 0,
            issues: 0,
            last_completed: None,
            error: None,
            issue_examples: None,
            catch_up: false,
            loading: None,
            fallback_reason: None,
            provider: None,
        };
        let pacer = Pacer::new(NonZeroU32::new(100_000).unwrap());
        let update = refresh_file_change(&index.read().unwrap(), &mut status, &pacer, &handle.0)
            .unwrap()
            .unwrap();
        index.commit(&[update]).unwrap();
        assert!(
            index
                .read()
                .unwrap()
                .by_path(&root, &file)
                .unwrap()
                .is_some()
        );
        std::fs::remove_file(&file).unwrap();
        let update = refresh_file_change(&index.read().unwrap(), &mut status, &pacer, &handle.0)
            .unwrap()
            .unwrap();
        index.commit(&[update]).unwrap();
        assert!(
            index
                .read()
                .unwrap()
                .by_path(&root, &file)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn restart_preserves_offline_volume_then_reconciles_the_returning_volume() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("mount");
        std::fs::create_dir(&root).unwrap();
        let handle = RefreshHandle::new(vec![root]).unwrap();
        let root = &handle.roots()[0];
        let marker = root.join("on the volume");
        std::fs::write(&marker, b"previously committed").unwrap();
        let database = fixture.path().join("index.sqlite3");
        let index = Index::open(&database).unwrap();
        index
            .commit(&[index.scan(root, |_| ControlFlow::Continue(())).unwrap()])
            .unwrap();
        let mounted = inspect_root(root).unwrap().unwrap();

        // Simulate exposing an underlying mountpoint with a different volume
        // identity while the process was down. Leave a real path there so a
        // scan that started anyway would replace the committed contents.
        std::fs::remove_file(&marker).unwrap();
        let underlying = root.join("underlying directory contents");
        std::fs::write(&underlying, b"must not be indexed").unwrap();
        let index = Index::open(&database).unwrap();
        let pacer = Pacer::new(Settings::default().observations_per_second);
        let mut status = Progress {
            root: root.clone(),
            path: root.clone(),
            active: true,
            committing: false,
            observed: 0,
            issues: 0,
            last_completed: None,
            error: None,
            issue_examples: None,
            catch_up: false,
            loading: None,
            fallback_reason: None,
            provider: None,
        };
        let mut retries = BTreeSet::new();
        let refresh_offline = refresh(
            &index,
            &pacer,
            &handle.0,
            &mut status,
            &mut retries,
            &|_| {},
            &|_| {},
            false,
            (
                |_| {
                    Ok(Some(ObjectId {
                        volume: mounted.volume ^ 1,
                        file: mounted.file,
                    }))
                },
                false,
                false,
                None,
                PREVIEW_ENTRY_LIMIT,
            ),
        )
        .unwrap();
        assert!(
            status
                .error
                .as_deref()
                .unwrap()
                .contains("volume is unavailable")
        );
        assert_eq!(retries, BTreeSet::from([root.clone()]));
        index.commit(&[refresh_offline]).unwrap();
        let read = index.read().unwrap();
        let retained = read.by_path(root, &marker).unwrap().unwrap().entry;
        assert!(retained.stale);
        assert!(read.by_path(root, &underlying).unwrap().is_none());
        drop(read);

        std::fs::remove_file(underlying).unwrap();
        std::fs::write(&marker, b"changed offline").unwrap();
        let update = refresh(
            &index,
            &pacer,
            &handle.0,
            &mut status,
            &mut BTreeSet::new(),
            &|_| {},
            &|_| {},
            false,
            (inspect_root, false, false, None, PREVIEW_ENTRY_LIMIT),
        )
        .unwrap();
        index.commit(&[update]).unwrap();
        let entry = index
            .read()
            .unwrap()
            .by_path(root, &marker)
            .unwrap()
            .unwrap()
            .entry;
        assert_eq!(entry.id, retained.id);
        assert!(!entry.stale);
        assert_ne!(entry.subtree_bytes, retained.subtree_bytes);

        // A new directory on the same device is an ordinary path
        // replacement, and it gets reconciled.
        std::fs::rename(root, fixture.path().join("previous-root")).unwrap();
        std::fs::create_dir(root).unwrap();
        let replacement = root.join("replacement");
        std::fs::write(&replacement, b"ordinary replacement").unwrap();
        let update = refresh(
            &index,
            &pacer,
            &handle.0,
            &mut status,
            &mut BTreeSet::new(),
            &|_| {},
            &|_| {},
            false,
            (inspect_root, false, false, None, PREVIEW_ENTRY_LIMIT),
        )
        .unwrap();
        index.commit(&[update]).unwrap();
        let read = index.read().unwrap();
        assert!(read.by_path(root, &marker).unwrap().is_none());
        assert!(read.by_path(root, &replacement).unwrap().is_some());
    }

    #[test]
    fn database_size_cap_errors_once_and_halts_indexing_until_restart() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("index.sqlite3");
        let root = dir.path().join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("a.txt"), b"hello").unwrap();

        let index = Index::open(&db_path).unwrap();
        let handle = RefreshHandle::new(vec![root.clone()]).unwrap();
        let (tx, rx) = mpsc::channel();
        let settings = Settings {
            roots: vec![root.clone()],
            ntfs_mft: false,
            resumable_initial_walk: false,
            index_file: Some(db_path.clone()),
            database_size_max: Some(1024),
            reconcile_interval: Duration::from_millis(20),
            ..Settings::default()
        };
        let runtime = Runtime::start_revisions_with_preview(
            index,
            settings,
            handle.clone(),
            |_| Ok(()),
            move |p| {
                let _ = tx.send(p);
            },
            |_| {},
        )
        .unwrap();

        let first_err = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(
            first_err
                .error
                .as_deref()
                .is_some_and(|msg| msg.contains("--database-size-max")),
            "expected database size limit error, got {first_err:?}"
        );
        assert!(handle.0.halted_by_size_cap.load(Ordering::Acquire));

        // Additional reconcile ticks must not spam more errors while halted.
        std::thread::sleep(Duration::from_millis(100));
        let extra: Vec<_> = rx.try_iter().collect();
        assert!(
            extra.is_empty(),
            "expected no repeated errors after halting, got {extra:?}"
        );
        drop(runtime);

        // Removing the oversized sqlite file and restarting resumes indexing.
        std::fs::remove_file(&db_path).unwrap();
        let fresh_index = Index::open(&db_path).unwrap();
        let fresh_handle = RefreshHandle::new(vec![root.clone()]).unwrap();
        let (ok_tx, ok_rx) = mpsc::channel();
        let resumed = Runtime::start_revisions_with_preview(
            fresh_index.clone(),
            Settings {
                roots: vec![root.clone()],
                ntfs_mft: false,
                resumable_initial_walk: false,
                index_file: Some(db_path),
                database_size_max: Some(crate::index::DEFAULT_DATABASE_SIZE_MAX),
                ..Settings::default()
            },
            fresh_handle,
            |_| Ok(()),
            move |p| {
                if p.last_completed.is_some() {
                    let _ = ok_tx.send(p);
                }
            },
            |_| {},
        )
        .unwrap();
        let completed = ok_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(completed.error.is_none());
        assert!(fresh_index.read().unwrap().watermark().0 >= 1);
        drop(resumed);
    }

    #[test]
    fn default_settings_enable_ntfs_mft_on_supported_platforms() {
        assert_eq!(
            Settings::default().ntfs_mft,
            cfg!(any(windows, target_os = "linux", target_os = "macos"))
        );
    }

    #[test]
    fn scope_sync_state_reports_fresh_unwatched_dirty_and_overlapping_scopes() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let sub = root.join("sub");
        let other = root.join("other");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let handle = RefreshHandle::new(vec![root]).unwrap();
        let root = handle.roots().remove(0);
        let sub = root.join("sub");
        let other = root.join("other");

        assert!(
            handle
                .scope_sync_state(&temp.path().join("unknown"), &sub)
                .is_none()
        );

        // Initially unwatched and never completed.
        let initial = handle.scope_sync_state(&root, &sub).unwrap();
        assert!(!initial.fresh);
        assert!(!initial.watched);
        assert!(initial.dirty_paths.is_empty());

        // Mark watched, completed, and inside reconcile window -> fresh.
        {
            let mut states = handle.0.roots.lock().unwrap();
            let state = states.get_mut(&root).unwrap();
            state.watch_complete = true;
            state.last_completed = Some(SystemTime::now());
            state.reconcile_at = Instant::now() + Duration::from_secs(600);
        }
        assert_eq!(
            handle.scope_sync_state(&root, &sub),
            Some(ScopeSyncState {
                fresh: true,
                watched: true,
                dirty_paths: Vec::new(),
            })
        );

        // Dirty path in a disjoint sibling branch leaves `sub` fresh.
        {
            let mut states = handle.0.roots.lock().unwrap();
            let state = states.get_mut(&root).unwrap();
            state.pending.insert(other.join("changed"));
        }
        assert_eq!(
            handle.scope_sync_state(&root, &sub),
            Some(ScopeSyncState {
                fresh: true,
                watched: true,
                dirty_paths: Vec::new(),
            })
        );

        // Descendant dirty paths coalesce nested children and mark scope non-fresh.
        {
            let mut states = handle.0.roots.lock().unwrap();
            let state = states.get_mut(&root).unwrap();
            state.pending.insert(sub.join("a"));
            state.pending.insert(sub.join("a").join("deep"));
            state.retries.insert(sub.join("b"), Instant::now());
            state.active = true;
            state.active_path = Some(sub.join("c"));
        }
        assert_eq!(
            handle.scope_sync_state(&root, &sub),
            Some(ScopeSyncState {
                fresh: false,
                watched: true,
                dirty_paths: vec![sub.join("a"), sub.join("b"), sub.join("c")],
            })
        );

        // Clearing active stops reporting active_path.
        {
            let mut states = handle.0.roots.lock().unwrap();
            let state = states.get_mut(&root).unwrap();
            state.active = false;
        }
        assert_eq!(
            handle.scope_sync_state(&root, &sub),
            Some(ScopeSyncState {
                fresh: false,
                watched: true,
                dirty_paths: vec![sub.join("a"), sub.join("b")],
            })
        );

        // An ancestor dirty path clamps to the requested scope and subsumes children.
        {
            let mut states = handle.0.roots.lock().unwrap();
            let state = states.get_mut(&root).unwrap();
            state.managed_batch.insert(root.clone());
        }
        assert_eq!(
            handle.scope_sync_state(&root, &sub),
            Some(ScopeSyncState {
                fresh: false,
                watched: true,
                dirty_paths: vec![sub.clone()],
            })
        );

        // Exceeding 512 disjoint dirty paths clears the list and drops watched.
        {
            let mut states = handle.0.roots.lock().unwrap();
            let state = states.get_mut(&root).unwrap();
            state.pending.clear();
            state.retries.clear();
            state.managed_batch.clear();
            for index in 0..513 {
                state.pending.insert(sub.join(format!("item-{index:04}")));
            }
        }
        assert_eq!(
            handle.scope_sync_state(&root, &sub),
            Some(ScopeSyncState {
                fresh: false,
                watched: false,
                dirty_paths: Vec::new(),
            })
        );
    }

    #[test]
    fn unfenced_full_root_ingest_does_not_mark_fresh_when_nested_file_changes_before_watch_attach()
    {
        use crate::{
            scan::{
                NativeSnapshotProvider,
                reconcile::{ReconcileHints, reconcile_snapshot, snapshot_to_entries},
            },
            snapshot::Bytes,
        };

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let subdir = root.join("subdir");
        let file = subdir.join("file.bin");
        std::fs::create_dir_all(&subdir).unwrap();
        std::fs::write(&file, vec![b'a'; 100]).unwrap();
        let root = dunce::canonicalize(&root).unwrap();
        let subdir = root.join("subdir");
        let file = subdir.join("file.bin");

        // Capture client snapshot BEFORE any watcher is attached.
        let client_snapshot = NativeSnapshotProvider
            .scan(&root, None, |_| ControlFlow::Continue(()))
            .unwrap();
        let entries = snapshot_to_entries(&client_snapshot);
        let root_mtime_before = std::fs::metadata(&root).unwrap().modified().unwrap();

        // Mutate nested root/subdir/file in place after the snapshot and before watcher attach;
        // root directory's mtime stays unchanged.
        std::fs::write(&file, vec![b'b'; 4096]).unwrap();
        let root_mtime_after = std::fs::metadata(&root).unwrap().modified().unwrap();
        assert_eq!(root_mtime_before, root_mtime_after);

        let anchor = temp.path().join("anchor");
        std::fs::create_dir(&anchor).unwrap();
        let handle = RefreshHandle::new(vec![anchor]).unwrap();
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let publication = Publication::Revisions(Box::new(|_| Ok(())));
        let mut writer = RuntimeWriter::new(index.clone(), &publication);
        let settings = Settings {
            resumable_initial_walk: false,
            reconcile_interval: Duration::from_secs(3600),
            ..Settings::default()
        };
        let mut watches = Vec::new();
        let (watch_sender, events) = mpsc::sync_channel(64);

        let report = ingest_full_root(
            &index,
            &settings,
            &handle.0,
            &mut writer,
            &mut watches,
            &watch_sender,
            &events,
            &publication,
            root.clone(),
            entries,
            None,
        )
        .unwrap();
        assert!(report.accepted);
        assert!(report.committed_changes > 0);

        // Must NOT be declared fresh until reconciliation verifies descendants.
        let sync = handle.scope_sync_state(&root, &root).unwrap();
        assert!(!sync.fresh, "unfenced ingest must not be declared fresh");
        assert!(
            !sync.watched,
            "unfenced ingest must not claim watched baseline before reconciliation"
        );
        assert_eq!(sync.dirty_paths, vec![root.clone()]);
        {
            let states = handle.0.roots.lock().unwrap();
            let state = states.get(&root).unwrap();
            assert!(state.last_completed.is_none());
            assert!(state.reconcile_at <= Instant::now());
        }

        // An immediate client reconciliation using this sync state must inspect
        // root/subdir/file and observe the updated 4096-byte size.
        let committed = index.read().unwrap().snapshot(&root).unwrap().unwrap();
        let hints = ReconcileHints {
            fresh: sync.fresh,
            watched: sync.watched,
            dirty_paths: &sync.dirty_paths,
            incomplete_dirs: &[],
        };
        let reconciled = reconcile_snapshot(committed, &hints, false).unwrap();
        assert_eq!(
            reconciled.snapshot.root().subtree_bytes.apparent,
            Bytes::Known(4096)
        );
    }

    #[test]
    fn fenced_full_root_ingest_tracks_nested_mutation_and_stays_fresh_when_clean() {
        use crate::{
            scan::{
                NativeSnapshotProvider,
                reconcile::{ReconcileHints, reconcile_snapshot, snapshot_to_entries},
            },
            snapshot::Bytes,
        };
        use notify::event::DataChange;

        let temp = tempfile::tempdir().unwrap();
        let anchor = temp.path().join("anchor");
        std::fs::create_dir(&anchor).unwrap();
        let handle = RefreshHandle::new(vec![anchor]).unwrap();
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let publication = Publication::Revisions(Box::new(|_| Ok(())));
        let mut writer = RuntimeWriter::new(index.clone(), &publication);
        let settings = Settings {
            resumable_initial_walk: false,
            reconcile_interval: Duration::from_secs(3600),
            ..Settings::default()
        };
        let mut watches = Vec::new();
        let (watch_sender, events) = mpsc::sync_channel(64);

        // Part A: Clean fenced ingest is immediately fresh.
        let clean_root = temp.path().join("clean");
        let clean_sub = clean_root.join("subdir");
        let clean_file = clean_sub.join("file.bin");
        std::fs::create_dir_all(&clean_sub).unwrap();
        std::fs::write(&clean_file, vec![b'c'; 256]).unwrap();
        let clean_root = dunce::canonicalize(&clean_root).unwrap();

        let prep = prepare_watch_fence(
            &index,
            &settings,
            &handle.0,
            &mut watches,
            &watch_sender,
            &events,
            clean_root.clone(),
        )
        .unwrap();
        assert!(prep.accepted);
        let fence_id = prep.watch_fence.expect("complete watch issues a fence");

        let clean_snap = NativeSnapshotProvider
            .scan(&clean_root, None, |_| ControlFlow::Continue(()))
            .unwrap();
        let clean_entries = snapshot_to_entries(&clean_snap);
        let report = ingest_full_root(
            &index,
            &settings,
            &handle.0,
            &mut writer,
            &mut watches,
            &watch_sender,
            &events,
            &publication,
            clean_root.clone(),
            clean_entries,
            Some(fence_id),
        )
        .unwrap();
        assert!(report.accepted);
        assert!(report.committed_changes > 0);
        assert_eq!(
            handle.scope_sync_state(&clean_root, &clean_root),
            Some(ScopeSyncState {
                fresh: true,
                watched: true,
                dirty_paths: Vec::new(),
            })
        );

        // Part B: Fenced ingest with a nested file mutation during scan records the dirty
        // descendant so the root is NOT declared fresh until reconciled.
        let dirty_root = temp.path().join("dirty");
        let dirty_sub = dirty_root.join("subdir");
        let dirty_file = dirty_sub.join("file.bin");
        std::fs::create_dir_all(&dirty_sub).unwrap();
        std::fs::write(&dirty_file, vec![b'd'; 100]).unwrap();
        let dirty_root = dunce::canonicalize(&dirty_root).unwrap();
        let dirty_file = dirty_root.join("subdir").join("file.bin");

        let prep = prepare_watch_fence(
            &index,
            &settings,
            &handle.0,
            &mut watches,
            &watch_sender,
            &events,
            dirty_root.clone(),
        )
        .unwrap();
        let fence_id = prep.watch_fence.expect("complete watch issues a fence");
        let dirty_watch_id = watches
            .iter()
            .position(|watch| watch.path == dirty_root)
            .unwrap();

        let dirty_snap = NativeSnapshotProvider
            .scan(&dirty_root, None, |_| ControlFlow::Continue(()))
            .unwrap();
        let dirty_entries = snapshot_to_entries(&dirty_snap);
        let root_mtime_before = std::fs::metadata(&dirty_root).unwrap().modified().unwrap();

        // Mutate nested file while fence is active (root mtime stays unchanged).
        std::fs::write(&dirty_file, vec![b'e'; 4096]).unwrap();
        assert_eq!(
            std::fs::metadata(&dirty_root).unwrap().modified().unwrap(),
            root_mtime_before
        );
        // Deliver the fenced watcher event deterministically before ingest.
        watch_sender
            .send((
                dirty_watch_id,
                Event::new(EventKind::Modify(ModifyKind::Data(DataChange::Content)))
                    .add_path(dirty_file.clone()),
            ))
            .unwrap();

        let report = ingest_full_root(
            &index,
            &settings,
            &handle.0,
            &mut writer,
            &mut watches,
            &watch_sender,
            &events,
            &publication,
            dirty_root.clone(),
            dirty_entries,
            Some(fence_id),
        )
        .unwrap();
        assert!(report.accepted);
        assert!(report.committed_changes > 0);

        let sync = handle.scope_sync_state(&dirty_root, &dirty_root).unwrap();
        assert!(
            !sync.fresh,
            "mutated fenced root must not be declared fresh"
        );
        assert!(sync.watched);
        assert!(
            sync.dirty_paths
                .iter()
                .any(|path| dirty_file.starts_with(path)),
            "expected dirty_paths to cover {dirty_file:?}, got {:?}",
            sync.dirty_paths
        );

        let committed = index
            .read()
            .unwrap()
            .snapshot(&dirty_root)
            .unwrap()
            .unwrap();
        let hints = ReconcileHints {
            fresh: sync.fresh,
            watched: sync.watched,
            dirty_paths: &sync.dirty_paths,
            incomplete_dirs: &[],
        };
        let reconciled = reconcile_snapshot(committed, &hints, false).unwrap();
        assert_eq!(
            reconciled.snapshot.root().subtree_bytes.apparent,
            Bytes::Known(4096)
        );
    }

    #[test]
    fn unfenced_full_root_ingest_background_reconcile_updates_nested_file_and_reaches_fresh() {
        use crate::{
            scan::{NativeSnapshotProvider, reconcile::snapshot_to_entries},
            snapshot::Bytes,
        };

        let temp = tempfile::tempdir().unwrap();
        let anchor = temp.path().join("anchor");
        let target = temp.path().join("target");
        let subdir = target.join("subdir");
        let file = subdir.join("file.bin");
        std::fs::create_dir_all(&anchor).unwrap();
        std::fs::create_dir_all(&subdir).unwrap();
        std::fs::write(&file, vec![b'a'; 100]).unwrap();
        let target = dunce::canonicalize(&target).unwrap();
        let file = target.join("subdir").join("file.bin");

        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let handle = RefreshHandle::new(vec![anchor]).unwrap();
        let settings = Settings {
            resumable_initial_walk: false,
            reconcile_interval: Duration::from_secs(3600),
            ..Settings::default()
        };
        let _runtime = Runtime::start_revisions_with_preview(
            index.clone(),
            settings,
            handle.clone(),
            |_| Ok(()),
            |_| {},
            |_| {},
        )
        .unwrap();

        // Snapshot target BEFORE watcher attachment, then mutate target/subdir/file in place.
        let client_snapshot = NativeSnapshotProvider
            .scan(&target, None, |_| ControlFlow::Continue(()))
            .unwrap();
        let entries = snapshot_to_entries(&client_snapshot);
        let root_mtime_before = std::fs::metadata(&target).unwrap().modified().unwrap();
        std::fs::write(&file, vec![b'z'; 4096]).unwrap();
        assert_eq!(
            std::fs::metadata(&target).unwrap().modified().unwrap(),
            root_mtime_before
        );

        let rx = handle
            .ingest_client_update(ClientIngestKind::FullRoot {
                root: target.clone(),
                entries,
                watch_fence: None,
            })
            .unwrap();
        let report = rx.blocking_recv().unwrap().unwrap();
        assert!(report.accepted);
        assert!(report.committed_changes > 0);

        // Wait until background reconciliation completes and marks the root fresh.
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let sync = handle.scope_sync_state(&target, &target);
            if sync.as_ref().is_some_and(|state| state.fresh) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "unfenced ingested root did not finish reconciling to fresh: {sync:?}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }

        let read = index.read().unwrap();
        let indexed_root = read.by_path(&target, &target).unwrap().unwrap();
        let indexed_file = read.by_path(&target, &file).unwrap().unwrap();
        assert_eq!(
            indexed_file.entry.observed_bytes.apparent,
            Bytes::Known(4096)
        );
        assert_eq!(
            indexed_root.entry.subtree_bytes.apparent,
            Bytes::Known(4096)
        );
    }
}
