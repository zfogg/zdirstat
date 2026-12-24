//! Best-effort invalidation for provisional direct filesystem views.
//!
//! This watcher does not establish journal continuity or an atomic snapshot:
//! OS notifications can be delayed or coalesced. It is useful only to revoke
//! provisional views sooner when a change is observed. Consumers must also
//! validate the pinned volume, scope, and whatever stronger continuity proof
//! their API requires. A watcher error or overflow permanently fails the signal.

use notify::{
    Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher,
    event::{AccessKind, AccessMode, MetadataKind, ModifyKind},
};
use std::{
    collections::HashSet,
    io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
    },
};

const MAX_PRIORITY_PATHS: usize = 8192;
const MAX_PRIORITY_BYTES: usize = 4 * 1024 * 1024;

/// Bounded hints for ordering a replacement traversal. These are never proof
/// of completeness and never remove the need to traverse the remaining root.
pub(super) struct ChangeHints {
    pub(super) directories: HashSet<PathBuf>,
    /// Exact paths reported by the watcher, distinct from priority ancestors.
    pub(super) paths: HashSet<PathBuf>,
    /// All observed events were single-path content or write-time candidates.
    /// This is a hint only: identity, scope and continuity still need proof;
    /// an empty batch does not establish that no changes occurred.
    pub(super) file_updates_only: bool,
}

impl Default for ChangeHints {
    fn default() -> Self {
        Self {
            directories: HashSet::new(),
            paths: HashSet::new(),
            file_updates_only: true,
        }
    }
}

impl ChangeHints {
    pub(super) fn merge(mut self, other: Self) -> Option<Self> {
        self.file_updates_only &= other.file_updates_only;
        self.directories.extend(other.directories);
        self.paths.extend(other.paths);
        if self.directories.len().saturating_add(self.paths.len()) > MAX_PRIORITY_PATHS {
            return None;
        }
        let mut bytes = 0usize;
        for path in self.directories.iter().chain(&self.paths) {
            bytes = bytes.checked_add(path.as_os_str().len().checked_mul(2)?)?;
            if bytes > MAX_PRIORITY_BYTES {
                return None;
            }
        }
        Some(self)
    }
}

/// Both intervals must be complete. A later valid batch cannot repair a lost
/// earlier interval; callers must use an unprioritized full traversal.
pub(super) fn merge_complete_batches(
    earlier: Option<ChangeHints>,
    later: Option<ChangeHints>,
) -> Option<ChangeHints> {
    earlier?.merge(later?)
}

pub(super) struct PendingChanges {
    root: PathBuf,
    state: Mutex<Option<(ChangeHints, usize)>>,
}

impl PendingChanges {
    pub(super) fn new(root: &Path) -> Self {
        Self {
            root: root.to_owned(),
            state: Mutex::new(Some((ChangeHints::default(), 0))),
        }
    }

    fn invalidate(&self) {
        if let Ok(mut state) = self.state.lock() {
            *state = None;
        }
    }

    fn record(&self, event: &Event) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        let Some((hints, bytes)) = state.as_mut() else {
            return;
        };
        if event.paths.is_empty()
            || matches!(event.kind, EventKind::Any | EventKind::Other)
            || (matches!(event.kind, EventKind::Modify(ModifyKind::Name(_)))
                && event.paths.len() != 2)
        {
            eprintln!("zdirstat: direct MFT change hints discarded: ambiguous notification");
            *state = None;
            return;
        }
        use notify::event::DataChange;
        hints.file_updates_only &= event.paths.len() == 1
            && (matches!(
                event.kind,
                EventKind::Modify(ModifyKind::Data(
                    DataChange::Any | DataChange::Content | DataChange::Size
                )) | EventKind::Modify(ModifyKind::Metadata(MetadataKind::WriteTime))
                    | EventKind::Access(AccessKind::Open(AccessMode::Write))
                    | EventKind::Access(AccessKind::Close(AccessMode::Write))
            ) || (cfg!(windows) && matches!(event.kind, EventKind::Modify(ModifyKind::Any))));
        let root = dunce::simplified(&self.root);
        for path in &event.paths {
            let path = dunce::simplified(path);
            if !path.is_absolute()
                || !path.starts_with(root)
                || path
                    .components()
                    .any(|part| matches!(part, std::path::Component::ParentDir))
            {
                eprintln!(
                    "zdirstat: direct MFT change hints discarded: notification path outside the watched scope"
                );
                *state = None;
                return;
            }
            if !hints.paths.contains(path) {
                let size = path.as_os_str().len().saturating_mul(2);
                if hints.paths.len().saturating_add(hints.directories.len()) >= MAX_PRIORITY_PATHS
                    || size > MAX_PRIORITY_BYTES.saturating_sub(*bytes)
                {
                    eprintln!("zdirstat: direct MFT change hints discarded: path limit exceeded");
                    *state = None;
                    return;
                }
                hints.paths.insert(path.to_owned());
                *bytes += size;
            }
            for ancestor in path.ancestors().take_while(|path| path.starts_with(root)) {
                if hints.directories.contains(ancestor) {
                    continue;
                }
                let size = ancestor.as_os_str().len().saturating_mul(2);
                if hints.paths.len().saturating_add(hints.directories.len()) >= MAX_PRIORITY_PATHS
                    || size > MAX_PRIORITY_BYTES.saturating_sub(*bytes)
                {
                    eprintln!(
                        "zdirstat: direct MFT change hints discarded: ancestor limit exceeded"
                    );
                    *state = None;
                    return;
                }
                hints.directories.insert(ancestor.to_owned());
                *bytes += size;
            }
        }
    }

    pub(super) fn take(&self) -> Option<ChangeHints> {
        let pending = self.state.lock().ok()?.take();
        if pending.is_none() {
            eprintln!(
                "zdirstat: direct MFT change hints are incomplete or exceed their limit; using the normal traversal order"
            );
        }
        pending.map(|(hints, _)| hints)
    }

    /// Drain one bounded batch while allowing the same watcher to collect the
    /// next. A lost batch returns no hints; the caller must use a full scan.
    fn drain(&self) -> Option<ChangeHints> {
        let mut state = self.state.lock().ok()?;
        let previous = state.replace((ChangeHints::default(), 0));
        previous.map(|(hints, _)| hints)
    }
}

/// Best-effort observation that remains alive across worker replacement.
/// It improves invalidation and ordering but does not prove journal continuity.
pub(super) struct ContinuousHints {
    #[cfg(windows)]
    _journal: Option<JournalHints>,
    _watch: Mutex<ProvisionalChangeWatch>,
    signal: ProvisionalChangeSignal,
    pending: Arc<PendingChanges>,
}

impl ContinuousHints {
    #[cfg(test)]
    pub(super) fn inject_test_event(&self, event: Event) {
        self.signal.0.record(Ok(event));
    }

    pub(super) fn open(root: &Path) -> io::Result<Self> {
        let pending = Arc::new(PendingChanges::new(root));
        let watch =
            ProvisionalChangeWatch::open_with_change_flag(root, None, Some(pending.clone()))?;
        let signal = watch.signal();
        #[cfg(windows)]
        let journal = JournalHints::open(root, signal.0.clone()).ok();
        Ok(Self {
            #[cfg(windows)]
            _journal: journal,
            _watch: Mutex::new(watch),
            signal,
            pending,
        })
    }

    /// Exercise the real scoped notification watcher without unrelated
    /// volume-wide journal activity invalidating deterministic tests. Journal
    /// delivery and failure handling are tested separately.
    #[cfg(all(test, windows))]
    pub(super) fn open_notification_test(root: &Path) -> io::Result<Self> {
        let pending = Arc::new(PendingChanges::new(root));
        let watch =
            ProvisionalChangeWatch::open_with_change_flag(root, None, Some(pending.clone()))?;
        let signal = watch.signal();
        Ok(Self {
            _journal: None,
            _watch: Mutex::new(watch),
            signal,
            pending,
        })
    }

    pub(super) fn signal(&self) -> ProvisionalChangeSignal {
        self.signal.clone()
    }

    pub(super) fn drain(&self) -> Option<ChangeHints> {
        if self.signal.generation().is_err() {
            return None;
        }
        self.pending.drain()
    }

    /// Fence setup before consuming hints. Notifications arriving during or
    /// after the drain must invalidate the replacement, even if its source
    /// has not finished opening yet.
    pub(super) fn begin_batch(
        &self,
    ) -> io::Result<(ProvisionalChangeSignal, u64, Option<ChangeHints>)> {
        let signal = self.signal();
        let baseline = signal.generation()?;
        let hints = self.drain();
        Ok((signal, baseline, hints))
    }
}

// The journal is a second source of invalidation hints, not a continuity
// proof. Its reader is created and used on its own thread. If access is not
// available, the notification watcher remains in use; after a successful open,
// a read failure invalidates the generation instead of silently losing hints.
#[cfg(windows)]
struct JournalHints {
    stop: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}

#[cfg(windows)]
const MAX_JOURNAL_HINT_WORKERS: usize = 64;
#[cfg(windows)]
static JOURNAL_HINT_WORKERS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

#[cfg(windows)]
struct JournalWorkerSlot;

#[cfg(windows)]
impl JournalWorkerSlot {
    fn acquire() -> io::Result<Self> {
        JOURNAL_HINT_WORKERS
            .try_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                (count < MAX_JOURNAL_HINT_WORKERS).then_some(count + 1)
            })
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "journal hint worker limit reached",
                )
            })?;
        Ok(Self)
    }
}

#[cfg(windows)]
impl Drop for JournalWorkerSlot {
    fn drop(&mut self) {
        JOURNAL_HINT_WORKERS.fetch_sub(1, Ordering::AcqRel);
    }
}

#[cfg(windows)]
trait JournalHintSource {
    fn poll(&mut self, emit: &mut dyn FnMut(Event)) -> io::Result<bool>;
}

#[cfg(windows)]
impl JournalHintSource for crate::daemon::ntfs_journal::JournalWatch {
    fn poll(&mut self, emit: &mut dyn FnMut(Event)) -> io::Result<bool> {
        self.poll(crate::scan::internal_paths::contains, emit)
    }
}

#[cfg(windows)]
impl JournalHints {
    fn open(root: &Path, state: Arc<State>) -> io::Result<Self> {
        let root = root.to_owned();
        Self::start(state, move || {
            Ok(Box::new(crate::daemon::ntfs_journal::JournalWatch::open(
                &root,
            )?))
        })
    }

    fn start(
        state: Arc<State>,
        open: impl FnOnce() -> io::Result<Box<dyn JournalHintSource>> + Send + 'static,
    ) -> io::Result<Self> {
        let slot = JournalWorkerSlot::acquire()?;
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let worker = std::thread::Builder::new()
            .name("zdirstat-mft-journal-hints".into())
            .spawn(move || {
                let _slot = slot;
                if stopped.load(Ordering::Acquire) {
                    return;
                }
                let Ok(mut journal) = open() else {
                    return;
                };
                while !stopped.load(Ordering::Acquire) {
                    let Some(delay) = journal_poll_once(&mut *journal, &state, &stopped) else {
                        break;
                    };
                    std::thread::park_timeout(delay);
                }
            })?;
        Ok(Self {
            stop,
            worker: Some(worker),
        })
    }
}

#[cfg(windows)]
fn journal_poll_once(
    journal: &mut dyn JournalHintSource,
    state: &State,
    stopped: &AtomicBool,
) -> Option<std::time::Duration> {
    let caught_up = match journal.poll(&mut |event| {
        if !stopped.load(Ordering::Acquire) {
            state.record(Ok(event));
        }
    }) {
        Ok(caught_up) => caught_up,
        Err(error) => {
            if !stopped.load(Ordering::Acquire) {
                let detail = match error.to_string().as_str() {
                    "cannot resolve journal entry" => "unresolved journal entry",
                    "unsupported journal change reason" => "unsupported journal change reason",
                    _ => "journal read or translation error",
                };
                eprintln!(
                    "zdirstat: NTFS journal hint polling failed ({detail}; kind: {:?}, OS code: {:?}); invalidating the provisional view",
                    error.kind(),
                    error.raw_os_error()
                );
                state.record(Err(notify::Error::generic(
                    "NTFS journal hints unavailable",
                )));
            }
            return None;
        }
    };
    Some(std::time::Duration::from_millis(if caught_up {
        500
    } else {
        100
    }))
}

#[cfg(windows)]
impl Drop for JournalHints {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            worker.thread().unpark();
            // A volume operation can stall in the kernel. Do not block service
            // shutdown; the bounded slot remains held until the thread exits.
        }
    }
}

#[derive(Default)]
struct State {
    generation: AtomicU64,
    failed: AtomicBool,
    // Keep a generation check from passing while a callback is recording
    // hints for an event that has already reached this process.
    updating: Mutex<()>,
    // 0: no relevant change, 1: observed change, 2: watcher failure.
    changed: Option<Arc<AtomicU8>>,
    pending: Option<Arc<PendingChanges>>,
}

impl State {
    fn record(&self, event: notify::Result<Event>) {
        let Ok(_updating) = self.updating.lock() else {
            self.failed.store(true, Ordering::Release);
            if let Some(changed) = &self.changed {
                changed.store(2, Ordering::Release);
            }
            return;
        };
        let event = match event {
            Ok(event) if !event.need_rescan() => event,
            other => {
                if !self.failed.load(Ordering::Acquire) {
                    let reason = if other.is_ok() {
                        "notification requested a rescan"
                    } else {
                        "notification source reported an error"
                    };
                    eprintln!("zdirstat: direct MFT {reason}; invalidating the provisional view");
                }
                if let Some(pending) = &self.pending {
                    pending.invalidate();
                }
                if let Some(changed) = &self.changed {
                    changed.store(2, Ordering::Release);
                }
                self.failed.store(true, Ordering::Release);
                return;
            }
        };
        // Only directories explicitly registered by this process are
        // excluded. Mixed or pathless events still invalidate the view.
        if !event.paths.is_empty()
            && event
                .paths
                .iter()
                .all(|path| crate::scan::internal_paths::contains(path))
        {
            return;
        }
        // Reading the source itself should not continuously invalidate it.
        // Some backends report every open with an unknown mode, including
        // our own read opens. Ignore those when they include a path, but not
        // pathless unknown opens, explicit write opens or close-after-write
        // events. This remains only best-effort detection.
        let unknown_open = matches!(
            event.kind,
            EventKind::Access(AccessKind::Open(AccessMode::Any))
        );
        if (!unknown_open || !event.paths.is_empty())
            && matches!(
                event.kind,
                EventKind::Access(
                    AccessKind::Read
                        | AccessKind::Open(AccessMode::Read)
                        | AccessKind::Open(AccessMode::Any)
                        | AccessKind::Close(AccessMode::Read)
                ) | EventKind::Modify(ModifyKind::Metadata(MetadataKind::AccessTime))
            )
        {
            return;
        }
        if let Some(changed) = &self.changed {
            let _ = changed.compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire);
        }
        if let Some(pending) = &self.pending {
            pending.record(&event);
        }
        if self
            .generation
            .try_update(Ordering::AcqRel, Ordering::Acquire, |generation| {
                generation.checked_add(1)
            })
            .is_err()
        {
            if let Some(pending) = &self.pending {
                pending.invalidate();
            }
            if let Some(changed) = &self.changed {
                changed.store(2, Ordering::Release);
            }
            self.failed.store(true, Ordering::Release);
        }
    }
    fn generation(&self) -> io::Result<u64> {
        let _updating = self
            .updating
            .lock()
            .map_err(|_| io::Error::other("direct MFT change watcher state is poisoned"))?;
        if self.failed.load(Ordering::Acquire) {
            return Err(io::Error::other(
                "direct MFT change watcher lost continuity",
            ));
        }
        Ok(self.generation.load(Ordering::Acquire))
    }
}

/// A bounded, monotonic indication that a watched scope was observed to
/// change. A returned generation is not evidence that no change occurred.
pub struct ProvisionalChangeWatch {
    state: Arc<State>,
    _watcher: RecommendedWatcher,
}

/// A cloneable signal for a source worker. Dropping the watch invalidates all
/// signals, so a worker cannot silently continue after notifications stop.
#[derive(Clone)]
pub struct ProvisionalChangeSignal(Arc<State>);

impl ProvisionalChangeSignal {
    pub fn generation(&self) -> io::Result<u64> {
        self.0.generation()
    }

    pub fn ensure_unchanged(&self, baseline: u64) -> io::Result<()> {
        if self.generation()? != baseline {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "direct MFT scope changed",
            ));
        }
        Ok(())
    }

    /// Add observed-change checks around an independent continuity proof.
    /// This never upgrades the proof or manufactures one from notifications.
    pub fn check_with<T>(
        &self,
        baseline: u64,
        proof: impl FnOnce() -> io::Result<T>,
    ) -> io::Result<T> {
        self.ensure_unchanged(baseline)?;
        let value = proof()?;
        self.ensure_unchanged(baseline)?;
        Ok(value)
    }
}

impl Drop for ProvisionalChangeWatch {
    fn drop(&mut self) {
        self.state.failed.store(true, Ordering::Release);
    }
}

impl ProvisionalChangeWatch {
    pub fn open(root: &Path) -> io::Result<Self> {
        Self::open_with_change_flag(root, None, None)
    }

    pub(super) fn open_with_change_flag(
        root: &Path,
        changed: Option<Arc<AtomicU8>>,
        pending: Option<Arc<PendingChanges>>,
    ) -> io::Result<Self> {
        if !root.is_absolute()
            || root
                .components()
                .any(|part| matches!(part, std::path::Component::ParentDir))
            || crate::scan::internal_paths::contains(root)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "change watch root must be absolute",
            ));
        }
        let state = Arc::new(State {
            changed,
            pending,
            ..State::default()
        });
        let callback = state.clone();
        let mut watcher = notify::recommended_watcher(move |event| callback.record(event))
            .map_err(io::Error::other)?;
        watcher
            .watch(root, RecursiveMode::Recursive)
            .map_err(io::Error::other)?;
        Ok(Self {
            state,
            _watcher: watcher,
        })
    }

    pub fn generation(&self) -> io::Result<u64> {
        self.state.generation()
    }

    pub fn signal(&self) -> ProvisionalChangeSignal {
        ProvisionalChangeSignal(self.state.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use notify::event::CreateKind;

    #[test]
    fn whole_root_reconciliation_invalidates_hints_but_keeps_watcher_usable() {
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        let pending = Arc::new(PendingChanges::new(&root));
        let state = State {
            pending: Some(pending.clone()),
            ..State::default()
        };
        state.record(Ok(Event::new(EventKind::Modify(ModifyKind::Name(
            notify::event::RenameMode::Any,
        )))
        .add_path(root.to_owned())));
        assert_eq!(state.generation().unwrap(), 1);
        assert!(pending.drain().is_none());
        state.record(Ok(
            Event::new(EventKind::Create(CreateKind::File)).add_path(root.join("later"))
        ));
        assert_eq!(state.generation().unwrap(), 2);
        assert!(pending.drain().unwrap().paths.contains(&root.join("later")));
    }

    #[cfg(windows)]
    #[test]
    fn journal_hints_report_changes_and_invalidate_on_read_failure() {
        struct FakeJournal {
            path: PathBuf,
            emitted: bool,
        }
        impl JournalHintSource for FakeJournal {
            fn poll(&mut self, emit: &mut dyn FnMut(Event)) -> io::Result<bool> {
                if self.emitted {
                    return Err(io::Error::other("journal gap"));
                }
                self.emitted = true;
                emit(Event::new(EventKind::Create(CreateKind::File)).add_path(self.path.clone()));
                Ok(true)
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let state = Arc::new(State::default());
        let path = temp.path().join("file");
        let worker = JournalHints::start(state.clone(), move || {
            Ok(Box::new(FakeJournal {
                path,
                emitted: false,
            }))
        })
        .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while !state.failed.load(Ordering::Acquire) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(state.generation.load(Ordering::Acquire), 1);
        assert!(state.generation().is_err());
        drop(worker);
    }

    #[cfg(windows)]
    #[test]
    fn journal_backlog_is_polled_earlier_without_busy_looping() {
        struct Backlog(u8);
        impl JournalHintSource for Backlog {
            fn poll(&mut self, _: &mut dyn FnMut(Event)) -> io::Result<bool> {
                self.0 += 1;
                match self.0 {
                    1 => Ok(false),
                    2 => Ok(true),
                    _ => Err(io::Error::other("journal gap")),
                }
            }
        }
        let state = State::default();
        let stopped = AtomicBool::new(false);
        let mut source = Backlog(0);
        assert_eq!(
            journal_poll_once(&mut source, &state, &stopped),
            Some(std::time::Duration::from_millis(100))
        );
        assert_eq!(
            journal_poll_once(&mut source, &state, &stopped),
            Some(std::time::Duration::from_millis(500))
        );
        assert_eq!(journal_poll_once(&mut source, &state, &stopped), None);
        assert!(state.generation().is_err());
    }

    #[cfg(windows)]
    #[test]
    fn unavailable_journal_keeps_notification_signal_usable() {
        let state = Arc::new(State::default());
        let worker = JournalHints::start(state.clone(), || {
            Err(io::Error::from(io::ErrorKind::PermissionDenied))
        })
        .unwrap();
        drop(worker);
        assert_eq!(state.generation().unwrap(), 0);
    }

    #[cfg(windows)]
    #[test]
    fn stalled_journal_open_does_not_block_shutdown() {
        let state = Arc::new(State::default());
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let worker = JournalHints::start(state.clone(), move || {
            started_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            Err(io::Error::from(io::ErrorKind::PermissionDenied))
        })
        .unwrap();
        started_rx
            .recv_timeout(std::time::Duration::from_secs(3))
            .unwrap();
        let (dropped_tx, dropped_rx) = std::sync::mpsc::channel();
        let dropping = std::thread::spawn(move || {
            drop(worker);
            dropped_tx.send(()).unwrap();
        });
        let dropped = dropped_rx.recv_timeout(std::time::Duration::from_secs(1));
        release_tx.send(()).unwrap();
        dropping.join().unwrap();
        assert!(dropped.is_ok(), "shutdown waited for stalled journal open");
        assert_eq!(state.generation().unwrap(), 0);
    }

    #[test]
    fn file_change_candidates_never_hide_topology_or_ambiguous_events() {
        use notify::event::{DataChange, RenameMode};
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        let content = || {
            Event::new(EventKind::Modify(ModifyKind::Data(DataChange::Content)))
                .add_path(root.join("file"))
        };
        let pending = PendingChanges::new(&root);
        pending.record(&content());
        let candidate = pending.take().unwrap();
        assert!(candidate.file_updates_only);
        assert_eq!(candidate.paths, HashSet::from([root.join("file")]));

        for event in [
            Event::new(EventKind::Create(CreateKind::File)).add_path(root.join("new")),
            Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Both)))
                .add_path(root.join("old"))
                .add_path(root.join("new")),
            Event::new(EventKind::Modify(ModifyKind::Data(DataChange::Size)))
                .add_path(root.join("a"))
                .add_path(root.join("b")),
        ] {
            let pending = PendingChanges::new(&root);
            pending.record(&content());
            pending.record(&event);
            assert!(!pending.take().unwrap().file_updates_only);
        }

        let generic_data = PendingChanges::new(&root);
        generic_data.record(
            &Event::new(EventKind::Modify(ModifyKind::Data(DataChange::Any)))
                .add_path(root.join("file")),
        );
        assert!(generic_data.take().unwrap().file_updates_only);

        let first = PendingChanges::new(&root);
        let second = PendingChanges::new(&root);
        first.record(&content());
        second.record(&Event::new(EventKind::Create(CreateKind::File)).add_path(root.join("new")));
        assert!(
            !first
                .take()
                .unwrap()
                .merge(second.take().unwrap())
                .unwrap()
                .file_updates_only
        );
        let unknown = PendingChanges::new(&root);
        unknown.record(&Event::new(EventKind::Any));
        assert!(unknown.take().is_none());
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn existing_file_write_is_a_provisional_candidate() {
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        let file = root.join("existing");
        std::fs::write(&file, b"before").unwrap();
        let watch = ContinuousHints::open(&root).unwrap();
        let (signal, initial, _) = watch.begin_batch().unwrap();
        std::fs::write(&file, b"after").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while signal.generation().unwrap() == initial && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            signal.generation().unwrap() > initial,
            "watcher reported no write"
        );
        let (_, _, hints) = watch.begin_batch().unwrap();
        let hints = hints.unwrap();
        assert!(hints.file_updates_only);
        assert!(hints.paths.contains(&file));
    }

    #[test]
    fn lost_hints_force_one_full_traversal_before_new_batch() {
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        let pending = PendingChanges::new(&root);
        pending.record(&Event::new(EventKind::Any));
        assert!(pending.drain().is_none());
        pending
            .record(&Event::new(EventKind::Create(CreateKind::File)).add_path(root.join("later")));
        assert!(
            pending
                .drain()
                .unwrap()
                .directories
                .contains(&root.join("later"))
        );
    }

    #[test]
    fn merged_batches_preserve_exact_paths_and_enforce_shared_limit() {
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        let first = PendingChanges::new(&root);
        let second = PendingChanges::new(&root);
        first.record(&Event::new(EventKind::Create(CreateKind::File)).add_path(root.join("a")));
        second.record(&Event::new(EventKind::Create(CreateKind::File)).add_path(root.join("b")));
        let merged = first.take().unwrap().merge(second.take().unwrap()).unwrap();
        assert_eq!(
            merged.paths,
            HashSet::from([root.join("a"), root.join("b")])
        );
        assert!(merged.directories.contains(&root));

        let oversized = ChangeHints {
            directories: HashSet::new(),
            paths: (0..=MAX_PRIORITY_PATHS)
                .map(|n| root.join(n.to_string()))
                .collect(),
            file_updates_only: false,
        };
        assert!(ChangeHints::default().merge(oversized).is_none());
    }

    #[test]
    fn lost_interval_cannot_be_repaired_by_a_later_valid_batch() {
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        let earlier = PendingChanges::new(&root);
        let later = PendingChanges::new(&root);
        earlier.record(&Event::new(EventKind::Any));
        later.record(&Event::new(EventKind::Create(CreateKind::File)).add_path(root.join("later")));
        assert!(merge_complete_batches(earlier.take(), later.take()).is_none());

        let earlier = PendingChanges::new(&root);
        let later = PendingChanges::new(&root);
        earlier.record(
            &Event::new(EventKind::Create(CreateKind::File)).add_path(root.join("earlier")),
        );
        later.record(&Event::new(EventKind::Any));
        assert!(merge_complete_batches(earlier.take(), later.take()).is_none());
    }

    #[test]
    fn continuous_watcher_retains_changes_across_batch_drains() {
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        let continuous = ContinuousHints::open(&root).unwrap();
        let signal = continuous.signal();
        for name in ["before-replacement", "during-replacement"] {
            let generation = signal.generation().unwrap();
            std::fs::write(root.join(name), b"test").unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
            while signal.generation().unwrap() == generation {
                assert!(
                    std::time::Instant::now() < deadline,
                    "watcher did not report creation"
                );
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            let hints = continuous.drain().unwrap();
            assert!(hints.directories.contains(&root.join(name)));
        }
        continuous
            .signal
            .0
            .record(Err(notify::Error::generic("lost events")));
        assert!(continuous.drain().is_none());
        assert!(signal.generation().is_err());
    }

    #[test]
    fn replacement_baseline_precedes_setup_changes() {
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        let continuous = ContinuousHints::open(&root).unwrap();
        let (signal, baseline, hints) = continuous.begin_batch().unwrap();
        assert!(hints.unwrap().paths.is_empty());
        // Model a notification after draining hints but before the replacement
        // source finishes opening. Its baseline must not absorb the event.
        signal.0.record(Ok(
            Event::new(EventKind::Create(CreateKind::File)).add_path(root.join("during-setup"))
        ));
        assert!(signal.ensure_unchanged(baseline).is_err());
        assert!(
            continuous
                .drain()
                .unwrap()
                .paths
                .contains(&root.join("during-setup"))
        );
    }

    #[test]
    fn priority_hints_are_bounded_scoped_and_include_ancestors() {
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        let pending = PendingChanges::new(&root);
        let path = root.join("a").join("b").join("file");
        pending.record(&Event::new(EventKind::Create(CreateKind::File)).add_path(path.clone()));
        let hints = pending.take().unwrap();
        assert!(hints.directories.contains(&root));
        assert!(hints.directories.contains(&root.join("a")));
        assert!(hints.directories.contains(&root.join("a").join("b")));
        assert!(hints.directories.contains(&path));
        assert_eq!(hints.paths, HashSet::from([path]));
        let moved = PendingChanges::new(&root);
        moved.record(
            &Event::new(EventKind::Modify(ModifyKind::Name(
                notify::event::RenameMode::Both,
            )))
            .add_path(root.join("old").join("item"))
            .add_path(root.join("new").join("item")),
        );
        let hints = moved.take().unwrap();
        assert!(hints.directories.contains(&root.join("old")));
        assert!(hints.directories.contains(&root.join("new")));
        assert_eq!(
            hints.paths,
            HashSet::from([root.join("old").join("item"), root.join("new").join("item")])
        );
        let outside = PendingChanges::new(&root);
        outside.record(
            &Event::new(EventKind::Create(CreateKind::File))
                .add_path(root.parent().unwrap().to_owned()),
        );
        assert!(outside.take().is_none());
        let unpaired = PendingChanges::new(&root);
        unpaired.record(
            &Event::new(EventKind::Modify(ModifyKind::Name(
                notify::event::RenameMode::From,
            )))
            .add_path(root.join("old")),
        );
        assert!(unpaired.take().is_none());
        let pending = Arc::new(PendingChanges::new(&root));
        let state = State {
            pending: Some(pending.clone()),
            ..State::default()
        };
        state.record(Ok(
            Event::new(EventKind::Create(CreateKind::File)).add_path(root.join("item"))
        ));
        state.record(Err(notify::Error::generic("lost events")));
        assert!(pending.take().is_none());
        let oversized = PendingChanges::new(&root);
        for index in 0..=MAX_PRIORITY_PATHS {
            oversized.record(
                &Event::new(EventKind::Create(CreateKind::File))
                    .add_path(root.join(index.to_string())),
            );
        }
        assert!(oversized.take().is_none());
    }

    #[test]
    fn change_flag_distinguishes_changes_from_reads_and_watcher_failure() {
        let flag = Arc::new(AtomicU8::new(0));
        let state = State {
            changed: Some(flag.clone()),
            ..State::default()
        };
        state.record(Ok(Event::new(EventKind::Access(AccessKind::Read))));
        assert_eq!(flag.load(Ordering::Acquire), 0);
        state.record(Err(notify::Error::generic("watcher failed")));
        assert_eq!(flag.load(Ordering::Acquire), 2);
        flag.store(0, Ordering::Release);
        let state = State {
            changed: Some(flag.clone()),
            ..State::default()
        };
        state.record(Ok(Event::new(EventKind::Create(CreateKind::File))));
        assert_eq!(flag.load(Ordering::Acquire), 1);
        state.record(Err(notify::Error::generic("watcher failed after change")));
        state.record(Ok(Event::new(EventKind::Create(CreateKind::File))));
        assert_eq!(flag.load(Ordering::Acquire), 2);
    }

    #[test]
    fn errors_and_overflow_fail_closed_but_read_access_does_not_invalidate() {
        let state = State::default();
        state.record(Ok(Event::new(EventKind::Access(AccessKind::Read))));
        assert_eq!(state.generation().unwrap(), 0);
        state.record(Ok(Event::new(EventKind::Create(CreateKind::File))));
        assert_eq!(state.generation().unwrap(), 1);
        state.record(Err(notify::Error::generic("lost events")));
        assert!(state.generation().is_err());
        let overflow = State {
            generation: AtomicU64::new(u64::MAX),
            ..State::default()
        };
        overflow.record(Ok(Event::new(EventKind::Create(CreateKind::File))));
        assert!(overflow.generation().is_err());
        let rescan = State::default();
        rescan.record(Ok(
            Event::new(EventKind::Any).set_flag(notify::event::Flag::Rescan)
        ));
        assert!(rescan.generation().is_err());
    }

    #[test]
    fn explicit_write_open_invalidates_but_read_and_unknown_opens_do_not() {
        let state = State::default();
        state.record(Ok(Event::new(EventKind::Access(AccessKind::Open(
            AccessMode::Read,
        )))));
        assert_eq!(state.generation().unwrap(), 0);
        state.record(Ok(Event::new(EventKind::Access(AccessKind::Open(
            AccessMode::Write,
        )))));
        assert_eq!(state.generation().unwrap(), 1);
        state.record(Ok(Event::new(EventKind::Access(AccessKind::Open(
            AccessMode::Any,
        )))
        .add_path(PathBuf::from("/fixture/file"))));
        assert_eq!(state.generation().unwrap(), 1);
        state.record(Ok(Event::new(EventKind::Access(AccessKind::Close(
            AccessMode::Write,
        )))));
        assert_eq!(state.generation().unwrap(), 2);
    }

    #[test]
    fn pathless_unknown_open_invalidates_the_provisional_view() {
        let pending = Arc::new(PendingChanges::new(Path::new("/fixture")));
        let state = State {
            pending: Some(pending.clone()),
            ..State::default()
        };
        state.record(Ok(Event::new(EventKind::Access(AccessKind::Open(
            AccessMode::Any,
        )))));
        assert_eq!(state.generation().unwrap(), 1);
        assert!(pending.take().is_none());
    }

    #[test]
    fn generation_waits_until_event_hints_are_recorded() {
        let root = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(root.path()).unwrap();
        let pending = Arc::new(PendingChanges::new(&root));
        let changed = Arc::new(AtomicU8::new(0));
        let state = Arc::new(State {
            pending: Some(pending.clone()),
            changed: Some(changed.clone()),
            ..State::default()
        });
        // Hold the hint lock until the callback has announced the event.
        let hint_lock = pending.state.lock().unwrap();
        let callback_state = state.clone();
        let callback = std::thread::spawn(move || {
            callback_state.record(Ok(
                Event::new(EventKind::Create(CreateKind::File)).add_path(root.join("file"))
            ));
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while changed.load(Ordering::Acquire) == 0 && std::time::Instant::now() < deadline {
            std::thread::yield_now();
        }
        assert_eq!(changed.load(Ordering::Acquire), 1);
        let (sender, receiver) = std::sync::mpsc::channel();
        let (started_sender, started_receiver) = std::sync::mpsc::channel();
        let reader_state = state.clone();
        let reader = std::thread::spawn(move || {
            started_sender.send(()).unwrap();
            sender.send(reader_state.generation()).unwrap();
        });
        started_receiver
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();
        assert!(
            receiver
                .recv_timeout(std::time::Duration::from_millis(50))
                .is_err()
        );
        drop(hint_lock);
        assert_eq!(
            receiver
                .recv_timeout(std::time::Duration::from_secs(2))
                .unwrap()
                .unwrap(),
            1
        );
        callback.join().unwrap();
        reader.join().unwrap();
        assert!(!pending.take().unwrap().paths.is_empty());
    }

    #[test]
    fn real_watcher_observes_a_disposable_file_creation() {
        let temp = tempfile::tempdir().unwrap();
        let watch = ProvisionalChangeWatch::open(temp.path()).unwrap();
        let signal = watch.signal();
        let before = signal.generation().unwrap();
        std::fs::write(temp.path().join("created"), b"test").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while watch.generation().unwrap() == before {
            assert!(
                std::time::Instant::now() < deadline,
                "watcher did not report creation"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(signal.ensure_unchanged(before).is_err());
        drop(watch);
        assert!(signal.generation().is_err());
    }

    #[cfg(windows)]
    #[test]
    fn watcher_observes_repeated_flushed_writes_before_handle_close() {
        use std::io::Write;

        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("open-file");
        let mut file = std::fs::File::create(&path).unwrap();
        let watch = ProvisionalChangeWatch::open(temp.path()).unwrap();
        for byte in *b"ab" {
            // A write may enqueue more than one notification. Wait for the
            // previous burst to settle, reducing the chance that its trailing
            // events make a later write appear to have been observed.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
            let mut previous = watch.generation().unwrap();
            let mut quiet_since = std::time::Instant::now();
            while quiet_since.elapsed() < std::time::Duration::from_millis(200) {
                assert!(
                    std::time::Instant::now() < deadline,
                    "watcher did not settle"
                );
                std::thread::sleep(std::time::Duration::from_millis(10));
                let current = watch.generation().unwrap();
                if current != previous {
                    previous = current;
                    quiet_since = std::time::Instant::now();
                }
            }
            let before = watch.generation().unwrap();
            file.write_all(&[byte]).unwrap();
            file.sync_all().unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
            while watch.generation().unwrap() == before {
                assert!(
                    std::time::Instant::now() < deadline,
                    "open-file write was not observed"
                );
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
    }

    #[test]
    fn only_registered_internal_paths_are_ignored() {
        let temp = tempfile::tempdir().unwrap();
        let internal = temp.path().join("internal");
        std::fs::create_dir(&internal).unwrap();
        let _registration =
            crate::scan::internal_paths::InternalDirectory::register(&internal).unwrap();
        let state = State::default();
        state.record(Ok(
            Event::new(EventKind::Create(CreateKind::File)).add_path(internal.join("staging"))
        ));
        assert_eq!(state.generation().unwrap(), 0);
        state.record(Ok(Event::new(EventKind::Create(CreateKind::File))
            .add_path(internal.join("staging"))
            .add_path(temp.path().join("user-file"))));
        assert_eq!(state.generation().unwrap(), 1);
    }

    #[test]
    fn observed_events_revoke_but_do_not_replace_the_proof() {
        let state = Arc::new(State::default());
        let signal = ProvisionalChangeSignal(state.clone());
        assert_eq!(signal.check_with(0, || Ok(7)).unwrap(), 7);
        assert_eq!(
            signal
                .check_with::<()>(0, || Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "no proof"
                )))
                .unwrap_err()
                .kind(),
            io::ErrorKind::Unsupported
        );
        assert!(
            signal
                .check_with(0, || {
                    state.record(Ok(Event::new(EventKind::Create(CreateKind::File))));
                    Ok(7)
                })
                .is_err()
        );
    }
}
